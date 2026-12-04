//! Opt-in peer diagnostics. No routing changes, remote shell or VPN control.
use ring::{
    aead, pbkdf2,
    rand::{SecureRandom, SystemRandom},
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    io::{Read, Write},
    net::{IpAddr, SocketAddr, TcpListener, TcpStream, UdpSocket},
    num::NonZeroU32,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

pub const PORT: u16 = 17943;
const LIMIT: usize = 16 * 1024 * 1024;
const REQUEST_AAD: &[u8] = b"atlas-lan-diagnostics/request/v1";
const RESPONSE_AAD: &[u8] = b"atlas-lan-diagnostics/response/v1";
const SALT: &[u8] = b"Atlas LAN diagnostics v1 password key";
const DISCOVER_REQUEST: &[u8] = b"atlas-lan-discover/request/v1";
const DISCOVER_RESPONSE: &[u8] = b"atlas-lan-discover/response/v1";
#[path = "lan_presence.rs"]
mod presence;
#[path = "lan_exchange.rs"]
mod exchange;

#[derive(Clone, Serialize, Deserialize)]
struct Peer {
    id: String,
    address: String,
    name: String,
    reported_name: String,
    last_seen: u64,
}
#[derive(Clone, Serialize, Deserialize)]
struct Config {
    id: String,
    name: String,
    enabled: bool,
    #[serde(default)]
    allow_changes: bool,
    key: Option<[u8; 32]>,
    peers: Vec<Peer>,
    #[serde(default)]
    pending_addresses: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    presence_server: Option<String>,
    #[serde(default)]
    presence_custom: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    presence_devices: Vec<presence::Device>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    known_hosts: Vec<IpAddr>,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            name: std::env::var("COMPUTERNAME").unwrap_or("Atlas".into()),
            enabled: false,
            allow_changes: false,
            key: None,
            peers: vec![],
            pending_addresses: vec![],
            presence_server: None,
            presence_custom: false,
            presence_devices: vec![],
            known_hosts: vec![],
        }
    }
}
struct State {
    config: Config,
    sessions: HashMap<String, Instant>,
    next_login: Instant,
    next_capture: Instant,
    requests: HashMap<String, Instant>,
    capture_running: bool,
    capture_completed: Option<u64>,
    capture_id: Option<String>,
    capture_result: Option<Value>,
    capture_error: Option<String>,
    listener_error: Option<String>,
    discovery_error: Option<String>,
    pending_errors: HashMap<String, String>,
    presence: presence::Live,
    load_error: Option<String>,
    legacy_sync_warning: Option<String>,
}
#[derive(Clone)]
pub struct Lan {
    state: Arc<Mutex<State>>,
    directory: PathBuf,
    access: crate::support_report::Access,
    published: crate::published_state::PublishedState,
    manager: Arc<Mutex<Option<Arc<dyn Fn(&Value)->Result<Value,String> + Send + Sync>>>>,
}

fn derive(password: &str) -> Result<[u8; 32], String> {
    if !(8..=256).contains(&password.len()) {
        return Err("Пароль должен содержать от 8 до 256 байт".into());
    }
    let mut key = [0; 32];
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA256,
        NonZeroU32::new(600_000).unwrap(),
        SALT,
        password.as_bytes(),
        &mut key,
    );
    Ok(key)
}
fn same_key(a: &[u8; 32], b: &[u8; 32]) -> bool {
    // Constant-time comparison through HMAC verification, without exposing the key.
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, a);
    let tag = ring::hmac::sign(&key, b"unlock");
    ring::hmac::verify(
        &ring::hmac::Key::new(ring::hmac::HMAC_SHA256, b),
        b"unlock",
        tag.as_ref(),
    )
    .is_ok()
}
fn seal(key: &[u8; 32], value: &Value, aad: &[u8]) -> Result<Vec<u8>, String> {
    let mut nonce = [0; 12];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| "Нет системной случайности")?;
    let mut bytes = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    if bytes.len() > LIMIT {
        return Err("Отчёт превышает лимит".into());
    }
    let cipher = aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_256_GCM, key).unwrap());
    cipher
        .seal_in_place_append_tag(
            aead::Nonce::assume_unique_for_key(nonce),
            aead::Aad::from(aad),
            &mut bytes,
        )
        .map_err(|_| "Ошибка шифрования")?;
    Ok([nonce.to_vec(), bytes].concat())
}
fn open(key: &[u8; 32], bytes: &[u8], aad: &[u8]) -> Result<Value, String> {
    if bytes.len() < 28 || bytes.len() > LIMIT + 28 {
        return Err("Неверный размер пакета".into());
    }
    let nonce: [u8; 12] = bytes[..12].try_into().unwrap();
    let mut data = bytes[12..].to_vec();
    let cipher = aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_256_GCM, key).unwrap());
    let plain = cipher
        .open_in_place(
            aead::Nonce::assume_unique_for_key(nonce),
            aead::Aad::from(aad),
            &mut data,
        )
        .map_err(|_| "Неверный пароль или повреждённый пакет")?;
    serde_json::from_slice(plain).map_err(|_| "Неверный формат отчёта".into())
}
fn local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => v.is_private() || v.is_loopback() || v.is_link_local(),
        _ => false,
    }
}
fn address(value: &str) -> Result<SocketAddr, String> {
    let ip: IpAddr = value
        .parse()
        .map_err(|_| "Укажите локальный IPv4-адрес компьютера")?;
    if !local(ip) {
        return Err("Разрешены только локальные IPv4-адреса".into());
    }
    Ok(SocketAddr::new(ip, PORT))
}
fn name(value: &str) -> Result<String, String> {
    let value = value.trim();
    if value.is_empty() || value.chars().count() > 80 || value.chars().any(char::is_control) {
        return Err("Имя должно содержать 1–80 символов без управляющих знаков".into());
    }
    Ok(value.into())
}
fn read_frame(stream: &mut TcpStream, limit: usize) -> Result<Vec<u8>, String> {
    read_frame_for(stream,limit,Duration::from_secs(8))
}
fn read_frame_for(stream: &mut TcpStream, limit: usize, timeout: Duration) -> Result<Vec<u8>, String> {
    let deadline = Instant::now() + timeout;
    fn read(stream: &mut TcpStream, data: &mut [u8], deadline: Instant) -> Result<(), String> {
        let mut offset = 0;
        while offset < data.len() {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .filter(|v| !v.is_zero())
                .ok_or("Истекло время чтения")?;
            stream
                .set_read_timeout(Some(remaining))
                .map_err(|e| e.to_string())?;
            let n = stream
                .read(&mut data[offset..])
                .map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("Соединение закрыто".into());
            }
            offset += n;
        }
        Ok(())
    }
    let mut header = [0; 4];
    read(stream, &mut header, deadline)?;
    let size = u32::from_be_bytes(header) as usize;
    if size < 28 || size > limit {
        return Err("Неверный размер пакета".into());
    }
    let mut data = vec![0; size];
    read(stream, &mut data, deadline)?;
    Ok(data)
}
fn write_frame(stream: &mut TcpStream, data: &[u8]) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(8);
    let framed = [(data.len() as u32).to_be_bytes().as_slice(), data].concat();
    let mut offset = 0;
    while offset < framed.len() {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .filter(|v| !v.is_zero())
            .ok_or("Истекло время отправки")?;
        stream
            .set_write_timeout(Some(remaining))
            .map_err(|e| e.to_string())?;
        let n = stream.write(&framed[offset..]).map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("Соединение закрыто".into());
        }
        offset += n;
    }
    Ok(())
}
// The installer snapshots atlas.db before activating a new desktop. Keep the
// DPAPI ciphertext there so rollback restores the LAN identity and both grants together.
#[derive(Default)]
struct LoadedConfig {
    config: Config,
    legacy_sync_warning: Option<String>,
}
fn load_config(directory: &Path) -> Result<LoadedConfig, String> {
    load_config_with_preset(directory, option_env!("ATLAS_LAN_PRESENCE_SERVER"))
}
fn load_config_with_preset(directory: &Path, presence_preset: Option<&str>) -> Result<LoadedConfig, String> {
    let mut db = Connection::open(directory.join("atlas.db")).map_err(|e| e.to_string())?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(|e| e.to_string())?;
    tx.execute_batch("CREATE TABLE IF NOT EXISTS lan_profile(id INTEGER PRIMARY KEY CHECK(id=1), payload BLOB NOT NULL)")
        .map_err(|e| e.to_string())?;
    tx.execute_batch("CREATE TABLE IF NOT EXISTS lan_legacy_sync(id INTEGER PRIMARY KEY CHECK(id=1))")
        .map_err(|e| e.to_string())?;
    let saved: Option<Vec<u8>> = tx.query_row("SELECT payload FROM lan_profile WHERE id=1", [], |r| r.get(0))
        .optional().map_err(|e| e.to_string())?;
    let decode = |bytes: &[u8]| -> Result<Config, String> {
        serde_json::from_slice(&crate::storage::crypt(bytes, false)?).map_err(|e| e.to_string())
    };
    let mut config = match saved {
        Some(bytes) => decode(&bytes)?,
        None => match std::fs::read(directory.join("lan-diagnostics.bin")).or_else(|error| {
            // Older Atlas flushed the encrypted profile here before the rename.
            // Prefer the committed profile whenever it exists.
            if error.kind() == std::io::ErrorKind::NotFound {
                std::fs::read(directory.join("lan-diagnostics.bin.tmp"))
            } else { Err(error) }
        }) {
            Ok(legacy) => {
                let config = decode(&legacy)?;
                tx.execute("INSERT INTO lan_profile(id,payload) VALUES(1,?1)", [&legacy]).map_err(|e| e.to_string())?;
                config
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Config::default(),
            Err(e) => return Err(e.to_string()),
        },
    };
    if !config.presence_custom && config.presence_server.is_none() {
        if let Some(server) = presence_preset.filter(|s| !s.is_empty()) {
            config.presence_server = Some(presence::server_setting(server)?);
            let bytes = crate::storage::crypt(&serde_json::to_vec(&config).map_err(|e| e.to_string())?, true)?;
            tx.execute("INSERT INTO lan_profile(id,payload) VALUES(1,?1) ON CONFLICT(id) DO UPDATE SET payload=excluded.payload", [&bytes])
                .map_err(|e| e.to_string())?;
        }
    }
    let legacy_sync_warning = sync_legacy_password(directory, &tx)?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(LoadedConfig { config, legacy_sync_warning })
}

// Older desktop builds read the sidecar. If a password reset was interrupted
// after the database commit, finish its sidecar replacement on the next open.
fn sync_legacy_password(directory: &Path, db: &rusqlite::Transaction<'_>) -> Result<Option<String>, String> {
    // Hold the same write transaction from reading the latest pending profile
    // through marking it synced, including when another instance is restarting.
    let pending: Option<Vec<u8>> = db.query_row(
        "SELECT payload FROM lan_profile JOIN lan_legacy_sync USING(id) WHERE id=1", [], |r| r.get(0)
    ).optional().map_err(|e| e.to_string())?;
    let Some(bytes) = pending else { return Ok(None) };
    let temporary = directory.join(format!("lan-reset-{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temporary, directory.join("lan-diagnostics.bin"))
    })();
    if let Err(error) = result {
        let _ = std::fs::remove_file(temporary);
        // The SQLite profile is authoritative. Keep the pending row so the
        // next launch can repair the legacy copy without resetting LAN access.
        return Ok(Some(format!("Копия пароля для прежней версии Atlas ожидает записи. Atlas повторит попытку при следующем запуске. {error}")));
    }
    db.execute("DELETE FROM lan_legacy_sync WHERE id=1", []).map_err(|e| e.to_string())?;
    Ok(None)
}

impl Lan {
    pub fn new(
        directory: PathBuf,
        access: crate::support_report::Access,
        published: crate::published_state::PublishedState,
    ) -> Self {
        let loaded = load_config(&directory);
        let load_error = loaded.as_ref().err().cloned();
        let loaded = loaded.unwrap_or_default();
        Self {
            directory,
            access,
            published,
            manager: Default::default(),
            state: Arc::new(Mutex::new(State {
                config: loaded.config,
                sessions: HashMap::new(),
                next_login: Instant::now(),
                next_capture: Instant::now(),
                requests: HashMap::new(),
                capture_running: false,
                capture_completed: None,
                capture_id: None,
                capture_result: None,
                capture_error: None,
                listener_error: None,
                discovery_error: None,
                pending_errors: HashMap::new(),
                presence: Default::default(),
                load_error,
                legacy_sync_warning: loaded.legacy_sync_warning,
            })),
        }
    }
    fn persist(&self, config: &Config) -> Result<(), String> {
        let bytes = crate::storage::crypt(
            &serde_json::to_vec(config).map_err(|e| e.to_string())?,
            true,
        )?;
        let db = Connection::open_with_flags(self.directory.join("atlas.db"), rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
            .map_err(|e| e.to_string())?;
        db.execute("INSERT INTO lan_profile(id,payload) VALUES(1,?1) ON CONFLICT(id) DO UPDATE SET payload=excluded.payload", [&bytes])
            .map(|_| ()).map_err(|e| e.to_string())
    }
    pub fn start(&self, shutdown: Arc<AtomicBool>) {
        self.start_discovery(shutdown.clone());
        self.start_presence(shutdown.clone());
        let discoverer = self.clone();
        let stopped = shutdown.clone();
        std::thread::spawn(move || {
            let mut last = None::<Instant>;
            let mut networks = Vec::new();
            let mut check_interfaces = Instant::now();
            while !stopped.load(Ordering::Acquire) {
                let enabled = { let state = discoverer.state.lock().unwrap();
                    state.config.enabled && state.config.key.is_some() && state.config.presence_server.as_deref() != Some("") };
                if enabled && Instant::now() >= check_interfaces {
                    let current = crate::lan_discovery::targets();
                    if current != networks {
                        networks = current;
                        last = None;
                    }
                    check_interfaces = Instant::now() + Duration::from_secs(5);
                }
                if enabled && last.is_none_or(|at| at.elapsed() >= Duration::from_secs(120)) {
                    last = Some(Instant::now());
                    let _ = discoverer.discover();
                } else if !enabled { last = None; }
                std::thread::sleep(Duration::from_secs(1));
            }
        });
        let retry = self.clone();
        let stop = shutdown.clone();
        std::thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                retry.retry_pending(&stop, |payload| retry.fetch(payload));
                for _ in 0..30 {
                    if stop.load(Ordering::Acquire) { return; }
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
        });
        let this = self.clone();
        std::thread::spawn(move || {
            let active = Arc::new(AtomicUsize::new(0));
            let mut listener = None;
            while !shutdown.load(Ordering::SeqCst) {
                let enabled = this.state.lock().unwrap().config.enabled;
                if !enabled {
                    listener = None;
                    std::thread::sleep(Duration::from_millis(250));
                    continue;
                }
                if listener.is_none() {
                    match TcpListener::bind(("0.0.0.0", PORT)).and_then(|l| {
                        l.set_nonblocking(true)?;
                        Ok(l)
                    }) {
                        Ok(l) => {
                            listener = Some(l);
                            this.state.lock().unwrap().listener_error = None;
                        }
                        Err(e) => {
                            this.state.lock().unwrap().listener_error = Some(e.to_string());
                            std::thread::sleep(Duration::from_secs(2));
                            continue;
                        }
                    }
                }
                if let Ok((mut stream, peer)) = listener.as_ref().unwrap().accept() {
                    if local(peer.ip()) && active.load(Ordering::SeqCst) < 4 {
                        active.fetch_add(1, Ordering::SeqCst);
                        let active = active.clone();
                        let this = this.clone();
                        std::thread::spawn(move || {
                            let _ = stream.set_nonblocking(false);
                            let _ = this.serve(&mut stream);
                            active.fetch_sub(1, Ordering::SeqCst);
                        });
                    }
                }
                std::thread::sleep(Duration::from_millis(30));
            }
        });
    }
    fn retry_pending(&self, stop: &AtomicBool, fetch: impl Fn(&Value) -> Result<Value, String> + Sync) {
        let addresses = self.state.lock().unwrap().config.pending_addresses.clone();
        // Only retry addresses explicitly saved on this PC. A status response has
        // to authenticate before fetch_from can promote the address to a peer.
        for batch in addresses.chunks(3) {
            if stop.load(Ordering::Acquire) { return; }
            std::thread::scope(|scope| {
                for ip in batch {
                    let fetch = &fetch;
                    scope.spawn(move || {
                        if !stop.load(Ordering::Acquire) {
                            if let Err(error) = fetch(&json!({"address":ip,"statusOnly":true,"pendingOnly":true})) {
                                let mut state = self.state.lock().unwrap();
                                if state.config.pending_addresses.contains(ip) {
                                    state.pending_errors.insert(ip.clone(), error);
                                }
                            }
                        }
                    });
                }
            });
        }
    }

    fn start_discovery(&self, shutdown: Arc<AtomicBool>) {
        let this=self.clone();
        std::thread::spawn(move || {
            let mut socket:Option<UdpSocket>=None;
            let mut buffer=[0u8;1024];
            while !shutdown.load(Ordering::SeqCst) {
                let (enabled,key,id,device_name)={let s=this.state.lock().unwrap();
                    (s.config.enabled,s.config.key,s.config.id.clone(),s.config.name.clone())};
                if !enabled {socket=None;std::thread::sleep(Duration::from_millis(250));continue;}
                if socket.is_none() {
                    match UdpSocket::bind(("0.0.0.0",crate::lan_discovery::PORT)).and_then(|s|{s.set_nonblocking(true)?;Ok(s)}) {
                        Ok(s)=>{socket=Some(s);this.state.lock().unwrap().discovery_error=None;}
                        Err(e)=>{this.state.lock().unwrap().discovery_error=Some(e.to_string());std::thread::sleep(Duration::from_secs(2));continue;}
                    }
                }
                if let (Some(socket),Some(key))=(&socket,key) {
                    if let Ok((size,peer))=socket.recv_from(&mut buffer) {
                        if local(peer.ip()) {
                            if let Some(reply)=discovery_reply(&key,&buffer[..size],&id,&device_name) {let _=socket.send_to(&reply,peer);}
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
    }
    fn discover(&self)->Result<Value,String> {
        let (key, own_id, direct_targets) = {
            let state = self.state.lock().unwrap();
            let config = &state.config;
            let targets = config.pending_addresses.iter().chain(config.peers.iter().map(|p| &p.address))
                .filter_map(|ip| address(ip).ok()).map(|addr| addr.ip())
                .collect::<std::collections::BTreeSet<_>>();
            (config.key.ok_or("Нет пароля")?, config.id.clone(), targets)
        };
        let request_id=uuid::Uuid::new_v4().to_string();
        let packet=seal(&key,&json!({"id":request_id,"at":crate::model::now()}),DISCOVER_REQUEST)?;
        let mut sockets=Vec::new();
        for (ip,broadcast) in crate::lan_discovery::targets() {
            if let Ok(s)=UdpSocket::bind((ip,0)) {
                if s.set_broadcast(true).and_then(|_|s.set_nonblocking(true)).is_ok() {
                    let _=s.set_ttl(1);
                    if s.send_to(&packet,(broadcast,crate::lan_discovery::PORT)).is_ok() {sockets.push((s,IpAddr::V4(broadcast),false));}
                }
            }
        }
        for ip in direct_targets {
            if let Ok(socket) = UdpSocket::bind(("0.0.0.0", 0)) {
                if socket.set_nonblocking(true).and_then(|_| socket.send_to(&packet, (ip, crate::lan_discovery::PORT))).is_ok() {
                    sockets.push((socket, ip, true));
                }
            }
        }
        if sockets.is_empty() {return Err("Не найден доступный локальный IPv4-интерфейс для поиска".into());}
        let deadline=Instant::now()+Duration::from_secs(3);
        let mut repeat=false;
        let mut found=HashMap::<String,Peer>::new();
        let mut buffer=[0u8;1024];
        while Instant::now()<deadline {
            if !repeat && deadline.saturating_duration_since(Instant::now())<Duration::from_secs(2) {
                for (s,broadcast,_) in &sockets {let _=s.send_to(&packet,(*broadcast,crate::lan_discovery::PORT));} repeat=true;
            }
            for (socket,destination,unicast) in &sockets {
                // Bounded receive work even on a noisy LAN.
                for _ in 0..32 {
                    let Ok((size,peer))=socket.recv_from(&mut buffer) else {break};
                    if (*unicast && peer.ip()!=*destination) || !local(peer.ip()) || peer.port()!=crate::lan_discovery::PORT {continue;}
                    let Ok(reply)=open(&key,&buffer[..size],DISCOVER_RESPONSE) else {continue};
                    if reply["requestId"]!=request_id {continue;}
                    let Some(id)=reply["id"].as_str().filter(|id|*id!=own_id && uuid::Uuid::parse_str(id).is_ok()) else {continue};
                    let Ok(device_name)=name(reply["name"].as_str().unwrap_or("")) else {continue};
                    if found.len()<256 {found.insert(id.into(),Peer{id:id.into(),address:peer.ip().to_string(),name:device_name.clone(),reported_name:device_name,last_seen:crate::model::now()});}
                }
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let mut s=self.state.lock().unwrap();
        let mut config=s.config.clone();let mut changed=false;
        for saved in &mut config.peers {if let Some(peer)=found.get(&saved.id) {
            changed|=saved.address!=peer.address;saved.address=peer.address.clone();
        }}
        if config.enabled && config.key==Some(key) && config.presence_server.as_deref()!=Some("") {
            for ip in found.values().filter_map(|p| address(&p.address).ok().map(|a|a.ip())) {
                if !config.known_hosts.contains(&ip) && config.known_hosts.len()<64 {
                    config.known_hosts.push(ip); changed=true;
                }
            }
        }
        if changed {self.persist(&config)?;s.config=config;}
        let mut peers:Vec<_>=found.into_values().collect();peers.sort_by(|a,b|a.name.cmp(&b.name));
        Ok(json!({"peers":peers}))
    }
    fn serve(&self, stream: &mut TcpStream) -> Result<(), String> {
        let key = {
            let s = self.state.lock().unwrap();
            if !s.config.enabled {
                return Err("Обмен выключен".into());
            }
            s.config.key.ok_or("Не настроен пароль")?
        };
        let request = open(&key, &read_frame(stream, 512*1024)?, REQUEST_AAD)?;
        let at = request["at"].as_u64().ok_or("Нет времени запроса")?;
        if crate::model::now().abs_diff(at) > 120 {
            return Err("Проверьте время на компьютерах".into());
        }
        request["id"]
            .as_str()
            .filter(|s| uuid::Uuid::parse_str(s).is_ok())
            .ok_or("Нет ID запроса")?;
        if request["action"] == "presence" || (request["action"] == "status" && request["registerPresence"] == true) {
            let source = stream.peer_addr().map_err(|e| e.to_string())?.ip();
            self.receive_presence(&request, key, source, at)?;
            return self.reply_to_presence(stream, &request, key);
        }
        let response = self.local_response(&request, key)?;
        write_frame(stream, &seal(&key, &response, RESPONSE_AAD)?)?;
        if response["report"].is_object() && request["sender"].is_object() {
            // Identity arrived inside a successful, replay-checked normal request.
            // Its LAN address can differ from the address observed on the socket.
            let sender = &request["sender"];
            let identity = json!({"deviceId":sender["deviceId"],"name":sender["name"],"address":sender["address"]});
            let _ = self.record_presence(&identity, key, stream.peer_addr().map_err(|e| e.to_string())?.ip(), at, false);
        }
        Ok(())
    }
    fn local_response(&self, request: &Value, key: [u8; 32]) -> Result<Value, String> {
        let id = request["id"].as_str().filter(|id| uuid::Uuid::parse_str(id).is_ok()).ok_or("Нет ID запроса")?;
        if request["at"].as_u64().is_none_or(|at| crate::model::now().abs_diff(at) > 120) {
            return Err("Проверьте время на компьютерах".into());

        }
        {
            let mut s = self.state.lock().unwrap();
            if !s.config.enabled || s.config.key != Some(key) {
                return Err("Доступ к диагностике изменился. Подключитесь заново.".into());
            }
            s.requests
                .retain(|_, at| at.elapsed() < Duration::from_secs(240));
            if s.requests.contains_key(id) || s.requests.len() >= 512 {
                return Err("Повторный запрос или превышен лимит".into());
            }
            s.requests.insert(id.into(), Instant::now());
        }
        let action = request["action"].as_str().unwrap_or("");
        if request["expectedId"].as_str().is_some_and(|expected| !expected.is_empty() && expected != self.state.lock().unwrap().config.id)
            && action != "manage" { return Ok(json!({"id":id,"error":"По этому IP отвечает другой компьютер. Обновите список."})); }
        if action=="manage" {
            if request["expectedId"].as_str()!=Some(self.state.lock().unwrap().config.id.as_str()) {
                return Ok(json!({"id":id,"management":{"error":"По этому IP отвечает другой компьютер. Обновите список."}}));
            }
            let allowed=self.state.lock().unwrap().config.allow_changes;
            let operation=request["operation"].as_str().unwrap_or("");
            let result=if operation!="view" && !allowed {
                Err("На этом ПК запрещено изменение настроек по локальной сети".into())
            } else {
                let manager=self.manager.lock().unwrap().clone();
                manager.ok_or_else(||"Обновите Atlas на управляемом ПК".to_owned()).and_then(|f|f(&request))
            };
            let value=match result {Ok(value)=>json!({"value":value,"allowChanges":allowed}),Err(error)=>json!({"error":error})};
            return Ok(json!({"id":id,"management":value}));
        }
        if !matches!(action, "status" | "report" | "capture") {
            return Err("Неизвестная операция".into());
        }
        if action == "capture" {
            if let Err(error)=self.capture() {
                return Ok(json!({"id":id,"error":error}));
            }
        }
        let response = json!({"id":id,"report":self.report(action!="status")});
        Ok(response)
    }
    fn capture(&self) -> Result<(),String> {
        let c=self.access.get().ok_or("Состояние Atlas ещё не готово. Повторите сбор позже.")?;
        {
            let mut s = self.state.lock().unwrap();
            if s.capture_running {return Ok(());}
            if Instant::now() < s.next_capture {return Err("Повторный сбор будет доступен через минуту".into());}
            s.capture_running = true;
            s.capture_id = Some(uuid::Uuid::new_v4().to_string());
            s.capture_error = None;
            s.capture_result = None;
            s.next_capture = Instant::now() + Duration::from_secs(60);
        }
        let this = self.clone();
        std::thread::spawn(move || {
            let directory=this.directory.clone();
            let result=std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let failure=std::fs::read_to_string(directory.join("last-session-failure.json")).ok()
                    .and_then(|s|serde_json::from_str::<Value>(&s).ok()).unwrap_or(Value::Null);
                let mut incident=crate::support_report::automatic_incident(c.client,c.secrets,c.revision);
                incident["failedEndpointChecks"]=crate::support_probes::failed_endpoint_checks(&failure);
                incident
            }));
            let mut s = this.state.lock().unwrap();
            s.capture_running = false;
            match result {Ok(value)=>{s.capture_result=Some(value);s.capture_completed=Some(crate::model::now());},
                Err(_)=>s.capture_error=Some("Сбор диагностики прерван. Повторите сбор.".into())}
        });
        Ok(())
    }
    fn report(&self, detailed: bool) -> Value {
        let (id, name, running, completed, capture_id, capture_result, capture_error, allow_changes) = {
            let s = self.state.lock().unwrap();
            (
                s.config.id.clone(),
                s.config.name.clone(),
                s.capture_running,
                s.capture_completed,
                s.capture_id.clone(),
                if detailed {s.capture_result.clone()}else{None},
                s.capture_error.clone(),
                s.config.allow_changes,
            )
        };
        let published = self.published.get();
        let mut result = json!({"deviceId":id,"name":name,"at":crate::model::now(),"version":env!("CARGO_PKG_VERSION"),
            "status":published["status"],"running":published["running"],"selected":published["settings"]["selected"],
            "captureRunning":running,"captureCompletedAt":completed});
            result["schema"]=json!(2);
            result["buildId"]=json!(env!("ATLAS_BUILD_ID"));
            result["captureId"]=json!(capture_id);
            result["captureError"]=json!(capture_error);
            result["allowChanges"]=json!(allow_changes);
            if detailed {result["incident"]=json!(capture_result);}
        if detailed {
            let history = crate::incident_history::snapshot_for_report();
            let context=self.access.get();
            result["subscriptionStatus"]=context.as_ref().map(|c|c.configuration["subscriptionStatus"].clone()).unwrap_or(json!({"error":"No published configuration"}));
            result["configuration"]=context.as_ref().map(|c|c.configuration.clone()).unwrap_or(Value::Null);
            result["lastSessionFailure"]=std::fs::read_to_string(self.directory.join("last-session-failure.json")).ok()
                .and_then(|s|serde_json::from_str::<Value>(&s).ok()).unwrap_or(Value::Null);
            result["startupSearch"]=std::fs::read_to_string(self.directory.join("startup-search.json")).ok()
                .and_then(|s|serde_json::from_str::<Value>(&s).ok()).unwrap_or(Value::Null);
            let mut total = 0;
            let mut entries = Vec::new();
            let mut omitted = 0;
            for entry in history["entries"].as_array().into_iter().flatten().rev() {
                let size = entry.to_string().len();
                if total + size > 1024*1024 {
                    omitted += 1;
                    continue;
                }
                total += size;
                entries.push(entry.clone());
            }
            entries.reverse();
            result["history"] = json!({"entries":entries,"omittedEntries":omitted,"droppedEntries":history["droppedEntries"]});
            result["coverage"]=json!({"captureComplete":!running && completed.is_some() && result["captureError"].is_null() && result["incident"].is_object(),"historyComplete":omitted==0 && history["droppedEntries"]==0,
                "meaning":"Current capture, saved failure and subscription state are separate from the bounded event history. Windows path obeys TUN; it is not an independent physical bypass."});
        }
        let secrets = self.access.get().map(|c| c.secrets).unwrap_or_default();
        let mut safe=crate::support_report::redact_value(&result,&secrets);
        // The generic VPN redactor masks UUIDs. This independently generated device
        // identity is public protocol metadata, not a subscription credential.
        safe["deviceId"] = result["deviceId"].clone();
        safe["captureId"] = result["captureId"].clone();
        safe
    }
    pub fn set_manager(&self, manager: impl Fn(&Value)->Result<Value,String> + Send + Sync + 'static) {
        *self.manager.lock().unwrap()=Some(Arc::new(manager));
    }
    pub(crate) fn recover_password(&self, password: &str, verify_owner: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
        let previous = {
            let state = self.state.lock().unwrap();
            if let Some(error) = &state.load_error { return Err(error.clone()); }
            state.config.key.ok_or("Сначала задайте пароль локальной сети")?
        };
        let key = derive(password)?;
        verify_owner()?;
        let mut state = self.state.lock().unwrap();
        if state.config.key != Some(previous) { return Err("Пароль уже изменился. Откройте раздел заново.".into()); }
        let mut config = state.config.clone();
        config.key = Some(key);
        config.known_hosts.clear();
        let bytes = crate::storage::crypt(&serde_json::to_vec(&config).map_err(|e| e.to_string())?, true)?;
        let mut db = Connection::open_with_flags(self.directory.join("atlas.db"), rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
            .map_err(|e| e.to_string())?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(|e| e.to_string())?;
        if tx.execute("UPDATE lan_profile SET payload=?1 WHERE id=1", [&bytes]).map_err(|e| e.to_string())? != 1 {
            return Err("Сохранённый профиль изменился. Откройте Atlas заново.".into());
        }
        tx.execute("INSERT OR IGNORE INTO lan_legacy_sync(id) VALUES(1)", []).map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        state.config = config;
        state.presence = Default::default();
        state.sessions.clear();
        state.next_login = Instant::now();
        let mirror = (|| -> Result<Option<String>, String> {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(|e| e.to_string())?;
            let warning = sync_legacy_password(&self.directory, &tx)?;
            tx.commit().map_err(|e| e.to_string())?;
            Ok(warning)
        })();
        state.legacy_sync_warning = mirror.unwrap_or_else(|e| Some(format!("Не удалось синхронизировать пароль с прежней версией Atlas. {e}")));
        // The owner-authorized change was committed. The UI now authenticates
        // with the new password and displays any legacy-copy warning in lan_state.
        Ok(())
    }
    pub fn command(&self, action: &str, payload: Value) -> Result<Value, String> {
        if action == "lan_info" {
            let s = self.state.lock().unwrap();
            return Ok(json!({"configured":s.config.key.is_some(),"loadError":s.load_error}));
        }
        if action == "lan_unlock" {
            {
                let mut s = self.state.lock().unwrap();
                if let Some(e) = &s.load_error {
                    return Err(e.clone());
                }
                if Instant::now() < s.next_login {
                    return Err("Повторите вход через несколько секунд".into());
                }
                s.next_login = Instant::now() + Duration::from_secs(2);
            }
            let key = derive(payload["password"].as_str().unwrap_or(""))?;
            let mut s = self.state.lock().unwrap();
            if let Some(expected) = s.config.key {
                if !same_key(&expected, &key) {
                    return Err("Пароль не совпадает с сохранённым на этом ПК. Введите пароль локальной сети, заданный в этом профиле Windows.".into());
                }
            } else {
                if payload["initialize"] == false {
                    return Err("На этом ПК ещё нет пароля локальной сети. Откройте раздел заново, чтобы задать его.".into());
                }
                let mut config = s.config.clone();
                config.key = Some(key);
                self.persist(&config)?;
                s.config = config;
            }
            let token = uuid::Uuid::new_v4().to_string();
            s.sessions.retain(|_, until| *until > Instant::now());
            if s.sessions.len() >= 8 {
                s.sessions.clear();
            }
            s.sessions
                .insert(token.clone(), Instant::now() + Duration::from_secs(1800));
            return Ok(json!({"token":token}));
        }
        let token = payload["token"].as_str().unwrap_or("");
        {
            let s = self.state.lock().unwrap();
            if !s.sessions.get(token).is_some_and(|t| *t > Instant::now()) {
                return Err("Введите пароль заново".into());
            }
        }
        match action {
            "lan_discover" => self.discover(),
            "lan_trust_get" => Ok(json!({"networks":crate::lan_trust::saved()?.unwrap_or_default()})),
            "lan_firewall" | "lan_trust_set" => {
                use base64::Engine;
                let desktop = std::env::current_exe().map_err(|e| e.to_string())?;
                let exe = desktop
                    .to_string_lossy()
                    .trim_start_matches(r"\\?\")
                    .replace('\'', "''");
                let encoded = if action == "lan_trust_set" {
                    let values: Vec<String> = serde_json::from_value(payload["networks"].clone()).map_err(|_| "Некорректный список подсетей")?;
                    crate::lan_trust::encoded_script(&desktop,&values,false)?
                } else {
                    let script = format!("$atlasExe = '{exe}'\n{}", include_str!("lan_firewall.ps1"));
                    base64::engine::general_purpose::STANDARD.encode(script.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<_>>())
                };
                let mut command = std::process::Command::new(crate::lan_trust::powershell()?);
                command.args(["-NoProfile","-NonInteractive","-Command",&format!("$ErrorActionPreference='Stop'; $p=Start-Process (Join-Path $PSHOME powershell.exe) -Verb RunAs -WindowStyle Hidden -ArgumentList '-NoProfile -NonInteractive -EncodedCommand {encoded}' -PassThru -Wait; if($p.ExitCode -ne 0){{throw 'Firewall configuration failed'}}; 'ATLAS_LAN_FIREWALL_OK'")]);
                let text = crate::support_report::run_bounded(command, Duration::from_secs(60))?;
                if !text.lines().any(|line| line.trim() == "ATLAS_LAN_FIREWALL_OK") {
                    return Err("Правило не подтверждено. Возможно, запрос Windows был отменён или истекло время ожидания.".into());
                }
                if action == "lan_trust_set" {
                    return Ok(json!({"networks":crate::lan_trust::saved()?.ok_or("Windows не подтвердил сохранение подсетей")?}));
                }
                Ok(json!({"message":"Правила приёма Atlas включены. Сохранены выбранные в Windows профили и адреса."}))
            }
            "lan_lock" => {
                self.state.lock().unwrap().sessions.remove(token);
                Ok(Value::Null)
            }
            "lan_state" => {
                let s = self.state.lock().unwrap();
                Ok(
                    json!({"id":s.config.id,"name":s.config.name,"enabled":s.config.enabled,"allowChanges":s.config.allow_changes,"peers":s.config.peers,"pendingAddresses":s.config.pending_addresses,"pendingErrors":s.pending_errors,"listenerError":s.listener_error,"discoveryError":s.discovery_error,"port":PORT,
                        "legacySyncWarning":s.legacy_sync_warning,"presenceServer":s.config.presence_server.as_deref().unwrap_or(""),"presenceEnabled":s.config.presence_server.as_deref()!=Some(""),"presenceDevices":s.presence.devices(&s.config,Instant::now()),"presenceError":s.presence.send_error}),
                )
            }
            "lan_track_address" | "lan_forget_address" => {
                let ip = address(payload["address"].as_str().ok_or("Нет адреса")?)?.ip().to_string();
                let mut state = self.state.lock().unwrap();
                let mut config = state.config.clone();
                if action == "lan_forget_address" {
                    config.pending_addresses.retain(|value| value != &ip);
                    state.pending_errors.remove(&ip);
                } else if !config.pending_addresses.contains(&ip) && !config.peers.iter().any(|p| p.address == ip) {
                    if config.pending_addresses.len() + config.peers.len() >= 32 {return Err("В списке уже 32 компьютера".into());}
                    config.pending_addresses.push(ip);
                } else { return Ok(Value::Null); }
                self.persist(&config)?;
                state.config = config;
                Ok(Value::Null)
            }
            "lan_save" => {
                let mut s = self.state.lock().unwrap();
                let mut c = s.config.clone();
                if let Some(value) = payload.get("name") { c.name = name(value.as_str().ok_or("Нет имени")?)?; }
                if let Some(value) = payload.get("enabled") { c.enabled = value.as_bool().ok_or("Нет режима обмена")?; }
                if let Some(value) = payload.get("allowChanges") { c.allow_changes = value.as_bool().ok_or("Нет разрешения на изменение")?; }
                if let Some(value) = payload.get("presenceServer") {
                    c.presence_custom = true;
                    c.presence_server = if value.is_null() { None } else {
                        Some(presence::server_setting(value.as_str().ok_or("Укажите IP компьютера")?)?)
                    };
                }
                self.persist(&c)?;
                if !c.enabled { s.presence = Default::default(); }
                if c.presence_server != s.config.presence_server { s.presence.send_error = None; }
                s.config = c;
                Ok(Value::Null)
            }
            "lan_rename" | "lan_remove" => {
                let mut s = self.state.lock().unwrap();
                let mut c = s.config.clone();
                let id = payload["id"].as_str().ok_or("Нет ID")?;
                if action == "lan_remove" {
                    uuid::Uuid::parse_str(id).map_err(|_| "Неверный ID")?;
                    let removed: Vec<_> = c.peers.iter().filter(|p|p.id==id).filter_map(|p| address(&p.address).ok().map(|a|a.ip()))
                        .chain(c.presence_devices.iter().filter(|d|d.id==id).map(|d|d.address)).collect();
                    c.known_hosts.retain(|ip|!removed.contains(ip));
                    c.peers.retain(|p| p.id != id);
                    c.presence_devices.retain(|p| p.id != id);
                } else {
                    let p = c
                        .peers
                        .iter_mut()
                        .find(|p| p.id == id)
                        .ok_or("Компьютер не найден")?;
                    p.name = name(payload["name"].as_str().unwrap_or(""))?;
                }
                self.persist(&c)?;
                s.config = c;
                if action == "lan_remove" {
                    s.presence.forget(id);
                    let _ = std::fs::remove_file(self.directory.join(format!("lan-report-{id}.bin")));
                }
                Ok(Value::Null)
            }
            "lan_fetch" => self.fetch(&payload),
            "lan_manage" => self.manage(&payload),
            "lan_download" => {
                let report=payload.get("report").ok_or("Нет отчёта")?;
                let path=save_download(report)?;
                Ok(json!({"path":path}))
            }
            "lan_cached" => {
                let id = payload["id"].as_str().ok_or("Нет ID")?;
                uuid::Uuid::parse_str(id).map_err(|_| "Неверный ID")?;
                let bytes = std::fs::read(self.directory.join(format!("lan-report-{id}.bin")))
                    .map_err(|_| "Сохранённого отчёта нет")?;
                serde_json::from_slice(&crate::storage::crypt(&bytes, false)?)
                    .map_err(|e| e.to_string())
            }
            _ => Err("Неизвестная команда диагностики".into()),
        }
    }
    fn fetch(&self, payload: &Value) -> Result<Value, String> {
        let address_text = payload["address"].as_str().ok_or("Нет адреса")?;
        self.fetch_from(payload, address(address_text)?)
    }
    fn manage(&self, payload: &Value) -> Result<Value,String> {
        let address=address(payload["address"].as_str().ok_or("Нет адреса")?)?;
        let key=self.state.lock().unwrap().config.key.ok_or("Не настроен пароль")?;
        // Negotiate support before sending any write to older Atlas installations.
        let mut status_payload=payload.clone();status_payload["statusOnly"]=json!(true);
        let status=self.fetch(&status_payload)?;
        if status["schema"].as_u64().unwrap_or(0)<2 {return Err("Обновите Atlas на управляемом ПК: правила и подписки по сети не поддерживаются".into());}
        let id=uuid::Uuid::new_v4().to_string();

        let request=json!({"id":id,"at":crate::model::now(),"action":"manage","operation":payload["operation"],
            "expectedId":payload["expectedId"],"payload":payload["payload"]});
        if request.to_string().len()>500*1024 {return Err("Слишком большой запрос настроек".into());}
        let response=self.exchange_with_peer(address, &request, key, Duration::from_secs(300))?;
        if response["id"]!=id {return Err("Ответ относится к другому запросу".into());}
        if let Some(error)=response["error"].as_str() {return Err(error.into());}
        let result=&response["management"];
        if let Some(error)=result["error"].as_str() {return Err(error.into());}
        if result.get("value").is_none() {return Err("Обновите Atlas на управляемом ПК: удалённое управление не поддерживается".into());}
        Ok(result.clone())
    }
    fn fetch_from(&self, payload: &Value, peer_address: SocketAddr) -> Result<Value, String> {
        let address_text = payload["address"].as_str().ok_or("Нет адреса")?;
        let key = self
            .state
            .lock()
            .unwrap()
            .config
            .key
            .ok_or("Не настроен пароль")?;
        let id = uuid::Uuid::new_v4().to_string();
        let action = if payload["capture"] == true {
            "capture"
        } else if payload["statusOnly"] == true {
            "status"
        } else {
            "report"
        };
        let request=json!({"id":id,"at":crate::model::now(),"action":action,"expectedId":payload["expectedId"]});
        let response=self.exchange_with_peer(peer_address, &request, key, Duration::from_secs(8))?;
        if response["id"] != id {
            return Err("Ответ относится к другому запросу".into());
        }
        if let Some(error)=response["error"].as_str() {return Err(error.into());}
        let report = &response["report"];
        let device = report["deviceId"].as_str().ok_or("Нет ID компьютера")?;
        uuid::Uuid::parse_str(device).map_err(|_| "Неверный ID компьютера")?;
        if let Some(expected) = payload["expectedId"].as_str() {
            if !expected.is_empty() && expected != device {
                return Err("По этому IP отвечает другой компьютер. Добавьте его отдельно.".into());
            }
        }
        let reported_name = name(report["name"].as_str().unwrap_or("Atlas"))?;
        let mut s = self.state.lock().unwrap();
        if s.config.key != Some(key) { return Err("Пароль изменился. Подключитесь заново.".into()); }
        let mut c = s.config.clone();
        if payload["savedOnly"] == true && !c.peers.iter().any(|p| p.id == device && p.address == address_text) {
            return Err("Компьютер удалён или его адрес изменился".into());
        }
        // An in-flight retry cannot restore a manually forgotten address.
        if payload["pendingOnly"] == true && !c.pending_addresses.iter().any(|ip| ip == address_text)
            && !c.peers.iter().any(|p| p.id == device && p.address == address_text) {
            return Err("Ожидание этого адреса отменено".into());
        }
        c.pending_addresses.retain(|ip| ip != address_text);
        if let Some(p) = c.peers.iter_mut().find(|p| p.id == device) {
            p.address = address_text.into();
            p.reported_name = reported_name;
            p.last_seen = crate::model::now();
        } else {
            if c.peers.len() >= 32 {
                return Err("В списке уже 32 компьютера".into());
            }
            c.peers.push(Peer {
                id: device.into(),
                address: address_text.into(),
                name: reported_name.clone(),
                reported_name,
                last_seen: crate::model::now(),
            });
        }
        self.persist(&c)?;
        s.config = c;
        s.pending_errors.remove(address_text);
        if action != "status" {
            let bytes = crate::storage::crypt(
                &serde_json::to_vec(report).map_err(|e| e.to_string())?,
                true,
            )?;
            std::fs::write(
                self.directory.join(format!("lan-report-{device}.bin")),
                bytes,
            )
            .map_err(|e| e.to_string())?;
        }
        Ok(report.clone())
    }
}

fn save_download(report: &Value) -> Result<String,String> {
    use windows_sys::Win32::{UI::Shell::{SHGetKnownFolderPath,FOLDERID_Downloads},System::Com::CoTaskMemFree};
    use std::os::windows::ffi::OsStringExt;
    let mut raw=std::ptr::null_mut();
    let directory=unsafe {
        if SHGetKnownFolderPath(&FOLDERID_Downloads,0,std::ptr::null_mut(),&mut raw)<0 || raw.is_null() {
            return Err("Не удалось определить папку «Загрузки» Windows".into());
        }
        let mut len=0;while *raw.add(len)!=0 {len+=1;}
        let path=PathBuf::from(std::ffi::OsString::from_wide(std::slice::from_raw_parts(raw,len)));
        CoTaskMemFree(raw.cast());path
    };
    save_download_to(report,&directory).map(|p|p.to_string_lossy().into_owned())
}
fn save_download_to(report: &Value, directory: &std::path::Path) -> Result<PathBuf,String> {
    use std::io::Write;
    if report["captureRunning"]==true || report["captureError"].as_str().is_some() || report["captureCompletedAt"].as_u64().is_none() || !report["incident"].is_object() {
        return Err("Сбор ещё не завершён; неполный отчёт не сохранён".into());
    }
    let device=report["deviceId"].as_str().ok_or("Нет ID компьютера")?;
    uuid::Uuid::parse_str(device).map_err(|_|"Неверный ID компьютера")?;
    let bytes=serde_json::to_vec_pretty(report).map_err(|e|e.to_string())?;
    if bytes.len()>LIMIT {return Err("Отчёт превышает допустимый размер".into());}
    let path=directory.join(format!("atlas-lan-{device}-{}-{}.json",crate::model::now(),uuid::Uuid::new_v4()));
    let mut file=std::fs::OpenOptions::new().write(true).create_new(true).open(&path).map_err(|e|format!("Не удалось сохранить в «Загрузки»: {e}"))?;
    if let Err(error)=file.write_all(&bytes).and_then(|_|file.sync_all()) {drop(file);let _=std::fs::remove_file(&path);return Err(error.to_string());}
    Ok(path)
}

fn discovery_reply(key:&[u8;32],packet:&[u8],id:&str,device_name:&str)->Option<Vec<u8>> {
    let request=open(key,packet,DISCOVER_REQUEST).ok()?;
    if !request["at"].as_u64().is_some_and(|at|crate::model::now().abs_diff(at)<=120) ||
        !request["id"].as_str().is_some_and(|v|uuid::Uuid::parse_str(v).is_ok()) {return None;}
    seal(key,&json!({"requestId":request["id"],"id":id,"name":device_name}),DISCOVER_RESPONSE).ok()
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn remote_writes_require_opt_in_and_matching_device_identity() {
        let directory=std::env::temp_dir().join(format!("atlas-lan-management-{}",uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let host=Lan::new(directory.clone(),Default::default(),Default::default());let key=[43;32];
        {let mut state=host.state.lock().unwrap();state.config.enabled=true;state.config.key=Some(key);}
        let calls=Arc::new(AtomicUsize::new(0));let count=calls.clone();
        host.set_manager(move |_| {count.fetch_add(1,Ordering::SeqCst);Ok(json!({"revision":1,"groups":[],"subscriptions":[]}))});
        let exchange=|operation:&str,expected:Value| {
            let listener=TcpListener::bind("127.0.0.1:0").unwrap();let address=listener.local_addr().unwrap();let remote=host.clone();
            let worker=std::thread::spawn(move || {let (mut stream,_)=listener.accept().unwrap();remote.serve(&mut stream).unwrap();});
            let mut stream=TcpStream::connect(address).unwrap();
            let request=json!({"id":uuid::Uuid::new_v4().to_string(),"at":crate::model::now(),"action":"manage","operation":operation,"expectedId":expected,"payload":{}});
            write_frame(&mut stream,&seal(&key,&request,REQUEST_AAD).unwrap()).unwrap();
            let response=open(&key,&read_frame(&mut stream,LIMIT+28).unwrap(),RESPONSE_AAD).unwrap();worker.join().unwrap();response
        };
        let id=json!(host.state.lock().unwrap().config.id);
        assert!(exchange("rules_save",id.clone())["management"]["error"].is_string());assert_eq!(calls.load(Ordering::SeqCst),0);
        assert!(exchange("view",id.clone())["management"]["value"].is_object());assert_eq!(calls.load(Ordering::SeqCst),1);
        host.state.lock().unwrap().config.allow_changes=true;
        assert!(exchange("rules_save",json!(uuid::Uuid::new_v4().to_string()))["management"]["error"].is_string());assert_eq!(calls.load(Ordering::SeqCst),1);
        assert!(exchange("rules_save",id)["management"]["value"].is_object());assert_eq!(calls.load(Ordering::SeqCst),2);
        std::fs::remove_dir_all(directory).unwrap();
    }
    #[test]
    fn downloads_reject_incomplete_capture_and_never_overwrite_a_report() {
        let directory=std::env::temp_dir().join(format!("atlas-lan-download-{}",uuid::Uuid::new_v4()));std::fs::create_dir_all(&directory).unwrap();
        let mut report=json!({"deviceId":uuid::Uuid::new_v4().to_string(),"captureRunning":true,"captureCompletedAt":1,"incident":{"test":"ready"}});
        assert!(save_download_to(&report,&directory).is_err());
        report["captureRunning"]=json!(false);
        let first=save_download_to(&report,&directory).unwrap();let second=save_download_to(&report,&directory).unwrap();assert_ne!(first,second);
        assert_eq!(serde_json::from_slice::<Value>(&std::fs::read(first).unwrap()).unwrap(),report);
        report["deviceId"]=json!("../../escape");assert!(save_download_to(&report,&directory).is_err());
        std::fs::remove_dir_all(directory).unwrap();
    }
    #[test]
    fn complete_incident_is_exported_separately_from_history() {
        let directory=std::env::temp_dir().join(format!("atlas-lan-incident-{}",uuid::Uuid::new_v4()));std::fs::create_dir_all(&directory).unwrap();
        let host=Lan::new(directory.clone(),Default::default(),Default::default());
        {let mut state=host.state.lock().unwrap();state.capture_completed=Some(123);state.capture_id=Some("capture-id".into());state.capture_result=Some(json!({"evidence":{"windows":{"text":"full capture"}}}));}
        let report=host.report(true);
        assert_eq!(report["incident"]["evidence"]["windows"]["text"],"full capture");assert_eq!(report["captureId"],"capture-id");
        assert_eq!(report["coverage"]["captureComplete"],true);
        assert!(report["subscriptionStatus"]["error"].is_string());
        std::fs::remove_dir_all(directory).unwrap();
    }
    #[test]
    fn discovery_returns_only_authenticated_names_and_correlates_nonce() {
        let key=[7;32];let id=uuid::Uuid::new_v4().to_string();
        let packet=seal(&key,&json!({"id":id,"at":crate::model::now()}),DISCOVER_REQUEST).unwrap();
        let reply=discovery_reply(&key,&packet,"device-id","Бухгалтерия").unwrap();
        let decoded=open(&key,&reply,DISCOVER_RESPONSE).unwrap();
        assert_eq!(decoded["name"],"Бухгалтерия");assert_eq!(decoded["requestId"],id);
        assert!(discovery_reply(&[8;32],&packet,"id","Name").is_none());
        assert!(discovery_reply(&key,&reply,"id","Name").is_none());
        let stale=seal(&key,&json!({"id":id,"at":0}),DISCOVER_REQUEST).unwrap();
        assert!(discovery_reply(&key,&stale,"id","Name").is_none());
    }
    #[test]
    fn encrypted_frames_reject_wrong_password_tampering_and_reflection() {
        let key = derive("test-password").unwrap();
        let other = derive("different-password").unwrap();
        let v = json!({"id":"test","private":"diagnostics"});
        let mut encrypted = seal(&key, &v, REQUEST_AAD).unwrap();
        assert!(!encrypted.windows(11).any(|w| w == b"diagnostics"));
        assert_eq!(open(&key, &encrypted, REQUEST_AAD).unwrap(), v);
        assert!(open(&other, &encrypted, REQUEST_AAD).is_err());
        assert!(open(&key, &encrypted, RESPONSE_AAD).is_err());
        encrypted[15] ^= 1;
        assert!(open(&key, &encrypted, REQUEST_AAD).is_err());
        assert!(same_key(&key, &key));
        assert!(!same_key(&key, &other));
    }
    #[test]
    fn public_targets_and_bad_names_are_rejected() {
        assert!(address("192.168.1.2").is_ok());
        assert!(address("127.0.0.1").is_ok());
        for v in ["8.8.8.8", "example.com", "http://192.168.1.2", "::1"] {
            assert!(address(v).is_err());
        }
        assert_eq!(
            name("  Офис • бухгалтерия  ").unwrap(),
            "Офис • бухгалтерия"
        );
        assert!(name("a\nb").is_err());
    }
    #[test]
    fn password_recovery_requires_owner_and_preserves_legacy_and_current_profiles() {
        let root = std::env::temp_dir().join(format!("atlas-lan-reset-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let legacy = Config { enabled:true, allow_changes:true, name:"Ноутбук".into(),
            key:Some(derive("old fixture password").unwrap()), ..Default::default() };
        let old_bytes = crate::storage::crypt(&serde_json::to_vec(&legacy).unwrap(), true).unwrap();
        std::fs::write(root.join("lan-diagnostics.bin.tmp"), &old_bytes).unwrap();
        let lan = Lan::new(root.clone(), Default::default(), Default::default());
        let token = lan.command("lan_unlock", json!({"password":"old fixture password","initialize":false})).unwrap()["token"].clone();
        assert!(lan.recover_password("new fixture password", || Err("canceled".into())).is_err());
        assert!(lan.command("lan_state", json!({"token":token})).is_ok());
        assert_eq!(load_config(&root).unwrap().config.key, legacy.key);
        assert!(lan.command("lan_recover_password", json!({"token":token,"verified":true,"password":"new fixture password"})).is_err());
        lan.recover_password("new fixture password", || Ok(())).unwrap();
        assert!(lan.command("lan_state",json!({"token":token})).is_err());
        let new_key = Some(derive("new fixture password").unwrap());
        let restored = load_config(&root).unwrap().config;
        assert_eq!(restored.key, new_key);
        assert!(restored.enabled && restored.allow_changes);
        assert_eq!(restored.id, legacy.id);
        let current = std::fs::read(root.join("lan-diagnostics.bin")).unwrap();
        let old_reader: Config = serde_json::from_slice(&crate::storage::crypt(&current, false).unwrap()).unwrap();
        assert_eq!(old_reader.key, new_key);
        // Simulate interruption between the authoritative commit and sidecar write.
        let db = Connection::open(root.join("atlas.db")).unwrap();
        db.execute("INSERT INTO lan_legacy_sync(id) VALUES(1)", []).unwrap();
        drop(db);
        std::fs::write(root.join("lan-diagnostics.bin"), old_bytes).unwrap();
        let again = Lan::new(root.clone(), Default::default(), Default::default());
        assert!(again.command("lan_unlock", json!({"password":"new fixture password","initialize":false})).is_ok());
        assert_eq!(std::fs::read(root.join("lan-diagnostics.bin")).unwrap(), current);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn locked_legacy_copy_preserves_current_login_and_retries_after_restart() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = std::env::temp_dir().join(format!("atlas-locked-lan-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let sidecar = root.join("lan-diagnostics.bin");
        let config = Config { enabled: true, allow_changes: false, key: Some(derive("first fixture password").unwrap()), ..Default::default() };
        let old = crate::storage::crypt(&serde_json::to_vec(&config).unwrap(), true).unwrap();
        std::fs::write(&sidecar, &old).unwrap();
        let open = || Lan::new(root.clone(), Default::default(), Default::default());
        let handle = std::fs::OpenOptions::new().read(true).share_mode(1).open(&sidecar).unwrap();
        let lan = open();
        lan.recover_password("second fixture password", || Ok(())).unwrap();
        let state = |lan: &Lan| {
            let auth = lan.command("lan_unlock",json!({"password":"second fixture password","initialize":false})).unwrap();
            lan.command("lan_state", json!({"token": auth["token"]})).unwrap()
        };
        assert!(state(&lan)["legacySyncWarning"].is_string());
        drop(lan);
        let lan = open();
        assert_eq!(lan.command("lan_info", json!({})).unwrap()["configured"], true);
        let current = state(&lan);
        assert_eq!(current["id"], config.id);
        assert_eq!(current["enabled"], true);
        assert_eq!(current["allowChanges"], false);
        assert!(current["legacySyncWarning"].is_string());
        assert!(open().command("lan_unlock",json!({"password":"first fixture password","initialize":false})).is_err());
        drop(handle);
        let retried = state(&open());
        assert!(retried["legacySyncWarning"].is_null());
        let bytes = std::fs::read(&sidecar).unwrap();
        let legacy: Config = serde_json::from_slice(&crate::storage::crypt(&bytes, false).unwrap()).unwrap();
        assert_eq!(legacy.key, Some(derive("second fixture password").unwrap()));
        assert_eq!((legacy.id,legacy.enabled,legacy.allow_changes), (config.id,true,false));
        let db = Connection::open(root.join("atlas.db")).unwrap();
        db.execute("UPDATE lan_profile SET payload=x'00' WHERE id=1", []).unwrap();
        drop(db);
        let damaged = open();
        assert!(damaged.command("lan_info", json!({})).unwrap()["loadError"].is_string());
        assert!(damaged.command("lan_unlock",json!({"password":"second fixture password","initialize":false})).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn legacy_password_and_permissions_survive_migration_snapshot_and_restart() {
        let root = std::env::temp_dir().join(format!("atlas-lan-migration-{}", uuid::Uuid::new_v4()));
        let snapshot = root.join("snapshot");
        std::fs::create_dir_all(&snapshot).unwrap();
        let password = "Сеть 00000001! ";
        let id = uuid::Uuid::new_v4().to_string();
        let legacy = json!({"id":id, "name":"Office","enabled":true,"allow_changes":true,
            "key":derive(password).unwrap(),"peers":[]});
        let old = crate::storage::crypt(&serde_json::to_vec(&legacy).unwrap(), true).unwrap();
        std::fs::write(root.join("lan-diagnostics.bin"), &old).unwrap();
        let login = |dir: &Path| {
            let lan = Lan::new(dir.into(), Default::default(), Default::default());
            let token = lan.command("lan_unlock", json!({"password":password, "initialize":false})).unwrap()["token"].clone();
            (lan, token)
        };
        let (lan, token) = login(&root);
        let state = lan.command("lan_state", json!({"token":token})).unwrap();
        assert_eq!((&state["enabled"], &state["allowChanges"], &state["id"]), (&json!(true), &json!(true), &json!(id)));
        lan.command("lan_save", json!({"token":token,"allowChanges":false})).unwrap();
        lan.command("lan_save", json!({"token":token,"name":"Office 2"})).unwrap();
        assert_eq!(std::fs::read(root.join("lan-diagnostics.bin")).unwrap(), old);
        let db = Connection::open(root.join("atlas.db")).unwrap();
        db.execute("VACUUM INTO ?1", [snapshot.join("atlas.db").to_str().unwrap()]).unwrap();
        drop(db);
        let (restored, token) = login(&snapshot);
        let state = restored.command("lan_state", json!({"token":token})).unwrap();
        assert_eq!((&state["enabled"], &state["allowChanges"]), (&json!(true), &json!(false)));
        assert_eq!(state["name"], "Office 2");
        restored.command("lan_save", json!({"token":token,"enabled":false})).unwrap();
        let (again, token) = login(&snapshot);
        let state = again.command("lan_state", json!({"token":token})).unwrap();
        assert_eq!((&state["enabled"], &state["allowChanges"]), (&json!(false), &json!(false)));
        let wrong = Lan::new(snapshot, Default::default(), Default::default());
        assert!(wrong.command("lan_unlock", json!({"password":password.trim()})).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn saved_address_reconnects_after_restart_while_diagnostics_is_locked() {
        let root = std::env::temp_dir().join(format!("atlas-lan-retry-{}", uuid::Uuid::new_v4()));
        let instance = |name: &str| {
            let path = root.join(name);
            std::fs::create_dir_all(&path).unwrap();
            Lan::new(path, Default::default(), Default::default())
        };
        let host = instance("host");
        let viewer = instance("viewer");
        let login = |lan: &Lan| lan.command("lan_unlock", json!({"password":"fixture-pass"})).unwrap()["token"].clone();
        host.command("lan_save", json!({"token":login(&host),"enabled":true,"name":"Test Wi-Fi"})).unwrap();
        viewer.command("lan_track_address", json!({"token":login(&viewer),"address":"127.0.0.1"})).unwrap();
        drop(viewer);
        let viewer = instance("viewer");
        let stop = AtomicBool::new(false);
        viewer.retry_pending(&stop, |_| Err("offline".into()));
        assert_eq!(viewer.state.lock().unwrap().config.pending_addresses, ["127.0.0.1"]);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| host.serve(&mut listener.accept().unwrap().0).unwrap());
            viewer.retry_pending(&stop, |p| viewer.fetch_from(p, addr));
        });
        let state = viewer.state.lock().unwrap();
        assert!(state.sessions.is_empty());
        assert!(state.config.pending_addresses.is_empty());
        assert_eq!(state.config.peers.len(), 1);
        let peer = &state.config.peers[0];
        assert_eq!(peer.name, "Test Wi-Fi");
        assert_eq!(peer.id, host.state.lock().unwrap().config.id);
        assert!(!viewer.directory.join(format!("lan-report-{}.bin", peer.id)).exists());
        let id = peer.id.clone();
        drop(state);
        let token = login(&viewer);
        viewer.command("lan_remove", json!({"token":token,"id":id})).unwrap();
        for guard in [json!({"savedOnly":true,"expectedId":id}), json!({"pendingOnly":true})] {
            let mut payload = guard;
            payload["statusOnly"] = json!(true);
            payload["address"] = json!("127.0.0.1");
            std::thread::scope(|scope| {
                scope.spawn(|| host.serve(&mut listener.accept().unwrap().0).unwrap());
                assert!(viewer.fetch_from(&payload, addr).is_err());
            });
        }
        assert!(viewer.state.lock().unwrap().config.peers.is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn peer_exchange_names_cache_and_auth_survive_restart() {
        fn instance() -> Lan {
            let directory =
                std::env::temp_dir().join(format!("atlas-lan-test-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&directory).unwrap();
            Lan::new(directory, Default::default(), Default::default())
        }
        let host = instance();
        let viewer = instance();
        assert!(host.command("lan_state", json!({})).is_err());
        let host_token = host
            .command("lan_unlock", json!({"password":"test-password"}))
            .unwrap()["token"]
            .clone();
        host.command(
            "lan_save",
            json!({"token":host_token,"name":"Офис","enabled":true}),
        )
        .unwrap();
        let viewer_token = viewer
            .command("lan_unlock", json!({"password":"test-password"}))
            .unwrap()["token"]
            .clone();
        for ip in ["10.42.17.9","127.0.0.1","10.42.17.9"] {
            viewer.command("lan_track_address", json!({"token":viewer_token,"address":ip})).unwrap();
        }
        assert!(viewer.command("lan_track_address", json!({"token":viewer_token,"address":"8.8.8.8"})).is_err());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let remote = host.clone();
        let worker = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            remote.serve(&mut stream).unwrap();
        });
        let report = viewer
            .fetch_from(&json!({"address":"127.0.0.1"}), addr)
            .unwrap();
        worker.join().unwrap();
        assert_eq!(report["name"], "Офис");
        let id = report["deviceId"].clone();
        viewer
            .command(
                "lan_rename",
                json!({"token":viewer_token,"id":id,"name":"Бухгалтерия"}),
            )
            .unwrap();
        let restarted = Lan::new(
            viewer.directory.clone(),
            Default::default(),
            Default::default(),
        );
        assert!(restarted
            .command("lan_state", json!({"token":viewer_token}))
            .is_err());
        let token = restarted
            .command("lan_unlock", json!({"password":"test-password"}))
            .unwrap()["token"]
            .clone();
        let state = restarted
            .command("lan_state", json!({"token":token}))
            .unwrap();
        assert_eq!(state["pendingAddresses"], json!(["10.42.17.9"]));
        restarted.command("lan_forget_address",json!({"token":token,"address":"10.42.17.9"})).unwrap();
        assert_eq!(restarted.command("lan_state",json!({"token":token})).unwrap()["pendingAddresses"],json!([]));
        assert_eq!(state["peers"][0]["name"], "Бухгалтерия");
        assert_eq!(state["peers"][0]["id"], id);
        assert_eq!(
            restarted
                .command("lan_cached", json!({"token":token,"id":id}))
                .unwrap()["deviceId"],
            id
        );
        restarted
            .command("lan_lock", json!({"token":token}))
            .unwrap();
        assert!(restarted
            .command("lan_state", json!({"token":token}))
            .is_err());
        let bytes: Vec<u8> = Connection::open(viewer.directory.join("atlas.db")).unwrap()
            .query_row("SELECT payload FROM lan_profile WHERE id=1", [], |r| r.get(0)).unwrap();
        assert!(!bytes
            .windows("Бухгалтерия".len())
            .any(|w| w == "Бухгалтерия".as_bytes()));
        std::fs::remove_dir_all(&viewer.directory).unwrap();
        std::fs::remove_dir_all(&host.directory).unwrap();
    }
    #[test]
    fn replay_and_oversized_frames_are_rejected() {
        let directory = std::env::temp_dir().join(format!("atlas-lan-replay-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        let host = Lan::new(directory.clone(), Default::default(), Default::default());
        let key = [9; 32];
        {
            let mut s = host.state.lock().unwrap();
            s.config.enabled = true;
            s.config.key = Some(key);
        }
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let packet=seal(&key,&json!({"id":uuid::Uuid::new_v4().to_string(),"at":crate::model::now(),"action":"status"}),REQUEST_AAD).unwrap();
        let worker = std::thread::spawn(move || {
            for i in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let r = host.serve(&mut stream);
                if i == 0 {
                    assert!(r.is_ok());
                } else {
                    assert!(r.is_err());
                }
            }
        });
        {
            let mut s = TcpStream::connect(addr).unwrap();
            write_frame(&mut s, &packet).unwrap();
            assert!(open(&key, &read_frame(&mut s, LIMIT + 28).unwrap(), RESPONSE_AAD).is_ok());
        }
        {
            let mut s = TcpStream::connect(addr).unwrap();
            write_frame(&mut s, &packet).unwrap();
            assert!(read_frame(&mut s, LIMIT + 28).is_err());
        }
        {
            let mut s = TcpStream::connect(addr).unwrap();
            s.write_all(&5000u32.to_be_bytes()).unwrap();
            assert!(read_frame(&mut s, LIMIT + 28).is_err());
        }
        worker.join().unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }
}
