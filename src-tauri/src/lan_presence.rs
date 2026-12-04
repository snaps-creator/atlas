//! Each opted-in Atlas contacts the designated PC itself. The receiver does
//! not use a reported address for automatic probes or proxy traffic.
use super::*;

const INTERVAL: Duration = Duration::from_secs(5);
const ONLINE_FOR: Duration = Duration::from_secs(90);
const MAX_DEVICES: usize = 256;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Protocol {
    Presence,
    Status,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Device {
    pub(super) id: String,
    name: String,
    pub(super) address: IpAddr,
    pub(super) via: IpAddr,
    last_seen: u64,
}

struct Beat {
    received: Instant,
    received_at: u64,
    sent_at: u64,
    last_reverse: Option<Instant>,
}

#[derive(Default)]
pub(super) struct Live {
    beats: HashMap<String, Beat>,
    pub(super) send_error: Option<String>,
    pub(super) jobs: HashMap<String, std::collections::VecDeque<exchange::Job>>,
}

impl Live {
    pub(super) fn forget(&mut self, id: &str) {
        self.beats.remove(id);
        self.jobs.remove(id);
    }

    pub(super) fn can_call(&self, id: &str) -> bool {
        self.beats.get(id).and_then(|beat| beat.last_reverse).is_some_and(|at| at.elapsed() < ONLINE_FOR)
    }

    fn online(&self, id: &str, now: Instant) -> bool {
        self.beats
            .get(id)
            .is_some_and(|b| now.saturating_duration_since(b.received) < ONLINE_FOR)
    }

    pub(super) fn devices(&self, config: &Config, now: Instant) -> Vec<Value> {
        config
            .presence_devices
            .iter()
            .map(|device| {
                let mut row = json!(device);
                row["reverse"] = json!(self.can_call(&device.id));
                row["online"] = json!(self.online(&device.id, now));
                if let Some(beat) = self.beats.get(&device.id) {
                    row["last_seen"] = json!(beat.received_at);
                }
                row
            })
            .collect()
    }
}

pub(super) fn server_setting(value: &str) -> Result<String, String> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(String::new());
    }
    Ok(address(value)?.ip().to_string())
}

impl Lan {
    pub(super) fn start_presence(&self, stop: Arc<AtomicBool>) {
        self.start_presence_on(stop, PORT);
    }

    fn start_presence_on(&self, stop: Arc<AtomicBool>, port: u16) -> std::thread::JoinHandle<()> {
        let lan = self.clone();
        std::thread::spawn(move || {
            std::thread::scope(|scope| {
                let (done, completed) = std::sync::mpsc::channel();
                let mut active = HashMap::<IpAddr, std::thread::ScopedJoinHandle<'_, ()>>::new();
                let mut next = HashMap::<IpAddr, (Instant, Protocol)>::new();
                let mut own = crate::lan_discovery::targets();
                let mut interfaces_checked = Instant::now();
                while !stop.load(Ordering::Acquire) {
                    if interfaces_checked.elapsed() >= Duration::from_secs(5) {
                        let current = crate::lan_discovery::targets();
                        if current != own {
                            own = current;
                            next.clear();
                        }
                        interfaces_checked = Instant::now();
                    }
                    while let Ok((ip, result)) = completed.try_recv() {
                        if let Some(worker) = active.remove(&ip) { let _ = worker.join(); }
                        let result: Result<Protocol, String> = result;
                        let protocol = result.as_ref().copied().unwrap_or(Protocol::Presence);
                        let delay = if matches!(result, Ok(Protocol::Presence)) { INTERVAL } else { Duration::from_secs(30) };
                        next.insert(ip, (Instant::now() + delay, protocol));
                        let mut state = lan.state.lock().unwrap();
                        if state.config.presence_server.as_deref().is_some_and(|s| s == ip.to_string()) {
                            state.presence.send_error = result.err();
                        }
                    }
                    let targets = lan.presence_targets();
                    next.retain(|ip,_| targets.contains(ip));
                    let mut due: Vec<_> = targets.into_iter().filter(|ip| !active.contains_key(ip) &&
                        !own.iter().any(|(local,_)| IpAddr::V4(*local)==*ip) &&
                        next.get(ip).is_none_or(|(at, _)| Instant::now() >= *at)).collect();
                    due.sort_by_key(|ip| next.get(ip).map(|(at, _)| *at));
                    for ip in due.into_iter().take(8usize.saturating_sub(active.len())) {
                        let done=done.clone();
                        let lan=&lan;
                        let protocol = next.get(&ip).map_or(Protocol::Presence, |(_, protocol)| *protocol);
                        active.insert(ip,scope.spawn(move || {
                            let result = lan.contact_for_discovery(SocketAddr::new(ip, port), protocol);
                            let _=done.send((ip,result));
                        }));
                    }
                    std::thread::sleep(Duration::from_millis(500));
                }
            });
        })
    }

    #[cfg(test)]
    fn announce_to(&self, server: SocketAddr) -> Result<(), String> {
        self.contact_for_discovery(server, Protocol::Presence).map(|_| ())
    }

    fn contact_for_discovery(&self, server: SocketAddr, first: Protocol) -> Result<Protocol, String> {
        // Older Atlas closes an unrecognised presence request. It still supports
        // authenticated status. Keep using status until it advertises the newer protocol.
        for protocol in [Protocol::Presence, Protocol::Status] {
            if first == Protocol::Status && protocol == Protocol::Presence { continue; }
            let mut socket = TcpStream::connect_timeout(&server, Duration::from_secs(3))
                .map_err(|e| format!("Нет связи с {server} ({e})"))?;
            let local_ip = socket.local_addr().map_err(|e| e.to_string())?.ip();
            let nonce = uuid::Uuid::new_v4().to_string();
            let (key, packet) = {
                let state = self.state.lock().unwrap();
                let cfg = &state.config;
                if !exchange::targets(cfg).contains(&server.ip()) {
                    return Err("Адрес или разрешение обмена изменились".into());
                }
                let key = cfg.key.ok_or("Не настроен пароль")?;
                let action = if protocol == Protocol::Presence { "presence" } else { "status" };
                let packet = json!({"action":action,"registerPresence":true,"id":nonce,"at":crate::model::now(),
                    "deviceId":cfg.id,"name":cfg.name,"address":local_ip,"reverse":true,
                    "hosts":exchange::observed_hosts(cfg, server.ip())});
                (key, seal(&key, &packet, REQUEST_AAD)?)
            };
            write_frame(&mut socket, &packet)?;
            let bytes = match read_frame(&mut socket, 512 * 1024) {
                Err(_) if protocol == Protocol::Presence => continue,
                result => result?,
            };
            let reply = open(&key, &bytes, RESPONSE_AAD)?;
            if reply["id"] != nonce { return Err("Ответ относится к другому запросу".into()); }
            if reply["presenceAccepted"] == true {
                self.accept_presence_reply(&mut socket, &reply, key, server.ip())?;
                return Ok(Protocol::Presence);
            }
            if protocol == Protocol::Status {
                if !self.presence_targets().contains(&server.ip()) {
                    return Err("Адрес или разрешение обмена изменились".into());
                }
                let report = &reply["report"];
                let identity = json!({"deviceId":report["deviceId"], "name":report["name"], "address":server.ip()});
                self.record_presence(&identity, key, server.ip(), crate::model::now(), false)?;
                return Ok(Protocol::Status);
            }
        }
        Err("Принимающий Atlas не подтвердил регистрацию".into())
    }

    pub(super) fn receive_presence(
        &self,
        message: &Value,
        key: [u8; 32],
        source: IpAddr,
        sent_at: u64,
    ) -> Result<(), String> {
        self.record_presence(message, key, source, sent_at, true)
    }

    pub(super) fn record_presence(&self, message: &Value, key: [u8;32], source: IpAddr, sent_at:u64, incoming:bool) -> Result<(), String> {
        let id = uuid::Uuid::parse_str(message["deviceId"].as_str().unwrap_or(""))
            .map_err(|_| "Неверный ID компьютера")?
            .to_string();
        let label = name(message["name"].as_str().unwrap_or(""))?;
        let ip = address(message["address"].as_str().unwrap_or(""))?.ip();
        if !local(source) || (ip.is_loopback() && !source.is_loopback()) {
            return Err("Неверный адрес устройства".into());
        }
        let mut state = self.state.lock().unwrap();
        if !state.config.enabled || state.config.key != Some(key) {
            return Err("Доступ к диагностике изменился".into());
        }
        if id == state.config.id {
            return Ok(());
        }
        let now = Instant::now();
        let wall = crate::model::now();
        if !incoming && state.presence.can_call(&id) &&
            state.config.presence_devices.iter().any(|d| d.id == id && d.address != d.via && d.address != ip) {
            // A successful outgoing observation must not replace a working reverse path with the gateway address.
            return Ok(());
        }
        // One replay fence per sender, independent of the quota for management requests.
        if incoming && state.presence.beats.get(&id).is_some_and(|b| {
            b.sent_at >= sent_at && now.duration_since(b.received) < Duration::from_secs(240)
        }) {
            return Err("Устаревшее сообщение о присутствии".into());
        }
        let previous = state
            .config
            .presence_devices
            .iter()
            .position(|p| p.id == id);
        let checkpoint = previous.is_none_or(|i| {
            let old = &state.config.presence_devices[i];
            old.name != label
                || old.address != ip
                || old.via != source
                || !state.presence.online(&id, now)
                || wall.abs_diff(old.last_seen) >= 300
        });
        // Consume introductions only after this sender has authenticated and passed
        // the replay check. Commit new hints with the device row in the same write.
        let discovered = if incoming { exchange::new_hosts(&state.config, &message["hosts"], source) } else { Vec::new() };
        if checkpoint || !discovered.is_empty() {
            let mut next = state.config.clone();
            next.known_hosts.extend(discovered);
            if ip == source {
                if let Some(saved) = next.peers.iter_mut().find(|p| p.id == id) {
                    saved.address = source.to_string();
                    if saved.name == saved.reported_name {
                        saved.name = label.clone();
                    }
                    saved.reported_name = label.clone();
                }
            }
            if let Some(old)=previous.map(|i|&state.config.presence_devices[i]) {
                if ip==source && old.address==old.via && old.address!=ip
                    && !next.peers.iter().any(|p| address(&p.address).is_ok_and(|a|a.ip()==old.address))
                    && !next.presence_devices.iter().any(|d|d.id!=id && d.address==old.address) {
                    next.known_hosts.retain(|hint|*hint!=old.address);
                }
            }
            let row = Device {
                id: id.clone(),
                name: label,
                address: ip,
                via: source,
                last_seen: wall,
            };
            let mut evicted = None;
            if let Some(i) = previous {
                next.presence_devices[i] = row;
            } else {
                if next.presence_devices.len() >= MAX_DEVICES {
                    let oldest = next
                        .presence_devices
                        .iter()
                        .enumerate()
                        .filter(|(_, d)| !state.presence.online(&d.id, now))
                        .min_by_key(|(_, d)| d.last_seen)
                        .map(|(i, _)| i)
                        .ok_or("Список активных устройств заполнен")?;
                    evicted = Some(next.presence_devices.swap_remove(oldest).id);
                }
                next.presence_devices.push(row);
            }
            self.persist(&next)?;
            state.config = next;
            if let Some(id) = evicted {
                state.presence.forget(&id);
            }
        }
        let prior = state.presence.beats.get(&id);
        let fence = if incoming { sent_at } else { prior.map_or(0, |b| b.sent_at) };
        let last_reverse = if incoming {
            (message["reverse"] == true).then_some(now)
        } else {
            prior.and_then(|b| b.last_reverse)
        };
        state.presence.beats.insert(
            id,
            Beat {
                received: now,
                received_at: wall,
                sent_at:fence,
                last_reverse,
            },
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(root: &Path, label: &str) -> (Lan, Value) {
        let path = root.join(label);
        std::fs::create_dir_all(&path).unwrap();
        let lan = Lan::new(path, Default::default(), Default::default());
        let token = lan
            .command("lan_unlock", json!({"password":"test-office-key"}))
            .unwrap()["token"]
            .clone();
        lan.command(
            "lan_save",
            json!({"token":token,"enabled":true,"name":label,"presenceServer":"127.0.0.1"}),
        )
        .unwrap();
        (lan, token)
    }

    fn exchange(sender: &Lan, receiver: &Lan) -> Result<(), String> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let destination = listener.local_addr().unwrap();
        std::thread::scope(|scope| {
            let server = scope.spawn(move || receiver.serve(&mut listener.accept().unwrap().0));
            let outgoing = sender.announce_to(destination);
            let incoming = server.join().unwrap();
            outgoing.and(incoming)
        })
    }

    fn accept_with_deadline(listener: &TcpListener) -> TcpStream {
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match listener.accept() {
                Ok((socket, _)) => {
                    socket.set_nonblocking(false).unwrap();
                    return socket;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                    std::thread::sleep(Duration::from_millis(10)),
                Err(e) => panic!("test socket did not receive a connection: {e}"),
            }
        }
    }

    #[test]
    fn opening_a_normal_report_introduces_the_caller_and_respects_its_sharing_setting() {
        let root = std::env::temp_dir().join(format!("atlas-report-discovery-{}", uuid::Uuid::new_v4()));
        let (desktop, desktop_token) = fixture(&root, "TEST-DESKTOP");
        let (laptop, laptop_token) = fixture(&root, "TEST-LAPTOP");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = listener.local_addr().unwrap();
        let id = laptop.state.lock().unwrap().config.id.clone();

        for enabled in [false, true] {
            laptop.command("lan_save", json!({"token":laptop_token,"enabled":enabled})).unwrap();
            std::thread::scope(|scope| {
                let server = scope.spawn(|| desktop.serve(&mut accept_with_deadline(&listener)));
                let report = laptop.fetch_from(&json!({"address":"127.0.0.1"}), endpoint).unwrap();
                assert_eq!(report["name"], "TEST-DESKTOP");
                server.join().unwrap().unwrap();
            });
            let state = desktop.command("lan_state", json!({"token":desktop_token})).unwrap();
            let rows = state["presenceDevices"].as_array().unwrap();
            if enabled {
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0]["id"], id);
                assert_eq!(rows[0]["name"], "TEST-LAPTOP");
                assert_eq!(rows[0]["online"], true);
                assert_eq!(rows[0]["reverse"], false);
            } else {
                assert!(rows.is_empty());
            }
        }
        assert!(desktop.state.lock().unwrap().config.peers.is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn registration_finds_an_older_status_only_pc_and_renegotiates_after_its_upgrade() {
        let root = std::env::temp_dir().join(format!("atlas-status-discovery-{}", uuid::Uuid::new_v4()));
        let (wifi, token) = fixture(&root, "wifi");
        let (wired, _) = fixture(&root, "wired");
        let key = wired.state.lock().unwrap().config.key.unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = listener.local_addr().unwrap();
        std::thread::scope(|scope| {
            let server = scope.spawn(|| {
                let mut old = accept_with_deadline(&listener);
                let req = open(&key, &read_frame(&mut old, 512*1024).unwrap(), REQUEST_AAD).unwrap();
                assert_eq!(req["action"], "presence");
                drop(old);
                let mut old = accept_with_deadline(&listener);
                let req = open(&key, &read_frame(&mut old, 512*1024).unwrap(), REQUEST_AAD).unwrap();
                assert_eq!(req["action"], "status");
                let reply = wired.local_response(&req, key).unwrap();
                write_frame(&mut old, &seal(&key, &reply, RESPONSE_AAD).unwrap()).unwrap();
            });
            assert!(matches!(wifi.contact_for_discovery(endpoint, Protocol::Presence), Ok(Protocol::Status)));
            server.join().unwrap();
        });
        let state = wifi.command("lan_state", json!({"token":token})).unwrap();
        assert_eq!(state["presenceDevices"][0]["name"], "wired");
        assert_eq!(state["presenceDevices"][0]["online"], true);
        assert_eq!(state["peers"], json!([]));
        assert!(exchange::observed_hosts(&wifi.state.lock().unwrap().config, "127.0.0.2".parse().unwrap()).contains(&endpoint.ip()));
        std::thread::scope(|scope| {
            let server = scope.spawn(|| wired.serve(&mut accept_with_deadline(&listener)));
            assert!(matches!(wifi.contact_for_discovery(endpoint, Protocol::Status), Ok(Protocol::Presence)));
            server.join().unwrap().unwrap();
        });
        let wifi_id = wifi.state.lock().unwrap().config.id.clone();
        assert!(wired.state.lock().unwrap().presence.can_call(&wifi_id));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn background_worker_discovers_an_unsaved_second_pc_and_returns_the_wifi_report_after_seed_exit() {
        let root = std::env::temp_dir().join(format!("atlas-office-start-{}", uuid::Uuid::new_v4()));
        let (seed, _) = fixture(&root, "wired-seed");
        let (desktop, desktop_token) = fixture(&root, "TEST-DESKTOP");
        let (laptop, laptop_token) = fixture(&root, "TEST-LAPTOP");
        let seed_listener = TcpListener::bind("127.0.0.2:0").unwrap();
        let port = seed_listener.local_addr().unwrap().port();
        let desktop_listener = TcpListener::bind(("127.0.0.3", port)).unwrap();
        let desktop_addr = desktop_listener.local_addr().unwrap();
        // Model the office preset on a freshly started laptop. Its peer list is empty.
        laptop.command("lan_save", json!({"token":laptop_token,"presenceServer":"127.0.0.2"})).unwrap();
        laptop.command("lan_lock", json!({"token":laptop_token})).unwrap();
        std::thread::scope(|scope| {
            let server = scope.spawn(|| desktop.serve(&mut accept_with_deadline(&desktop_listener)));
            seed.fetch_from(&json!({"address":"127.0.0.3","statusOnly":true}), desktop_addr).unwrap();
            server.join().unwrap().unwrap();
        });
        let stop = Arc::new(AtomicBool::new(false));
        let worker = laptop.start_presence_on(stop.clone(), port);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            seed.serve(&mut accept_with_deadline(&seed_listener)).unwrap();
            drop(seed_listener);
            drop(seed);
            desktop.serve(&mut accept_with_deadline(&desktop_listener)).unwrap();
            let snapshot = desktop.command("lan_state", json!({"token":desktop_token})).unwrap();
            let wifi = snapshot["presenceDevices"].as_array().unwrap().iter()
                .find(|row| row["name"] == "TEST-LAPTOP").unwrap();
            assert_eq!(wifi["online"], true);
            assert_eq!(wifi["reverse"], true);
            // serve() finished writing the reply on the desktop. Wait for the
            // independent laptop worker to consume and persist that reply.
            let deadline = Instant::now() + Duration::from_secs(5);
            while !laptop.state.lock().unwrap().config.presence_devices.iter().any(|p| p.name == "TEST-DESKTOP") {
                assert!(Instant::now() < deadline, "laptop did not save the responding desktop");
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(laptop.state.lock().unwrap().config.peers.is_empty());
            std::thread::scope(|scope| {
                // No incoming listener on the laptop. Read through its next outgoing registration.
                let call = scope.spawn(|| desktop.fetch_from(&json!({"address":"127.0.0.1","expectedId":wifi["id"]}),
                    SocketAddr::new("127.0.0.1".parse().unwrap(), port)));
                let deadline = Instant::now() + Duration::from_secs(8);
                desktop_listener.set_nonblocking(true).unwrap();
                loop {
                    match desktop_listener.accept() {
                        Ok((mut s,_)) => { s.set_nonblocking(false).unwrap(); desktop.serve(&mut s).unwrap(); break; }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                            std::thread::sleep(Duration::from_millis(10)),
                        Err(e) => panic!("missing laptop heartbeat: {e}"),
                    }
                }
                let report = call.join().unwrap().unwrap();
                assert_eq!(report["name"], "TEST-LAPTOP");
                assert_eq!(report["deviceId"], wifi["id"]);
                assert!(report["history"].is_object());
            });
        }));
        stop.store(true, Ordering::Release);
        worker.join().unwrap();
        std::fs::remove_dir_all(root).unwrap();
        if let Err(failure) = result { std::panic::resume_unwind(failure); }
    }

    #[test]
    fn a_locked_client_registers_on_its_own_background_timer() {
        let root =
            std::env::temp_dir().join(format!("atlas-auto-presence-{}", uuid::Uuid::new_v4()));
        let (receiver, token) = fixture(&root, "TEST-DESKTOP");
        let (sender, sender_token) = fixture(&root, "WIFI");
        sender
            .command("lan_lock", json!({"token":sender_token}))
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let worker = sender.start_presence_on(stop.clone(), listener.local_addr().unwrap().port());
        let deadline = Instant::now() + Duration::from_secs(5);
        let result = loop {
            match listener.accept() {
                Ok((mut socket, _)) => {
                    socket.set_nonblocking(false).unwrap();
                    break receiver.serve(&mut socket);
                }
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(10))
                }
                Err(e) => break Err(e.to_string()),
            }
        };
        stop.store(true, Ordering::Release);
        worker.join().unwrap();
        result.unwrap();
        let snapshot = receiver
            .command("lan_state", json!({"token":token}))
            .unwrap();
        assert_eq!(snapshot["presenceDevices"][0]["name"], "WIFI");
        assert_eq!(snapshot["presenceDevices"][0]["online"], true);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn one_office_preset_survives_upgrades_and_respects_an_explicit_opt_out() {
        let root =
            std::env::temp_dir().join(format!("atlas-presence-profile-{}", uuid::Uuid::new_v4()));
        let (pc, token) = fixture(&root, "office");
        let mut fields = serde_json::to_value(&pc.state.lock().unwrap().config).unwrap();
        fields.as_object_mut().unwrap().remove("presence_server");
        fields.as_object_mut().unwrap().remove("presence_custom");
        let legacy: Config = serde_json::from_value(fields).unwrap();
        pc.persist(&legacy).unwrap();
        let imported = load_config_with_preset(&pc.directory, Some("192.168.41.97")).unwrap().config;
        assert_eq!(imported.presence_server.as_deref(), Some("192.168.41.97"));
        assert_eq!(imported.id, legacy.id);
        assert_eq!(imported.key, legacy.key);
        assert_eq!(
            load_config_with_preset(&pc.directory, None)
                .unwrap()
                .config
                .presence_server,
            imported.presence_server
        );
        pc.state.lock().unwrap().config = imported;
        pc.command("lan_save", json!({"token":token,"presenceServer":""}))
            .unwrap();
        assert_eq!(
            load_config_with_preset(&pc.directory, Some("192.168.41.97"))
                .unwrap()
                .config
                .presence_server
                .as_deref(),
            Some("")
        );
        pc.command("lan_save",json!({"token":token,"presenceServer":null})).unwrap();
        assert_eq!(load_config_with_preset(&pc.directory,Some("192.168.41.97")).unwrap().config.presence_server,None);
        assert!(pc
            .command(
                "lan_save",
                json!({"token":token,"presenceServer":"8.8.8.8"})
            )
            .is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn peer_identity_follows_a_dhcp_change_and_only_an_observed_address_can_be_dialled() {
        let root=std::env::temp_dir().join(format!("atlas-dhcp-{}",uuid::Uuid::new_v4()));
        let (receiver,_)=fixture(&root,"office");
        let key=receiver.state.lock().unwrap().config.key.unwrap();
        let id=uuid::Uuid::new_v4().to_string();
        let old="192.168.41.97".parse::<IpAddr>().unwrap();
        let new="192.168.41.109".parse::<IpAddr>().unwrap();
        let wifi="192.168.42.111".parse::<IpAddr>().unwrap();
        let now=crate::model::now();
        receiver.state.lock().unwrap().config.known_hosts.push(old);
        for (seq,ip) in [old,new].into_iter().enumerate() {
            receiver.receive_presence(&json!({"deviceId":id,"name":"TEST-DESKTOP","address":ip,"reverse":true}),
                key,ip,now+seq as u64).unwrap();
        }
        assert!(receiver.presence_targets().contains(&new));
        assert!(!receiver.presence_targets().contains(&old));
        assert_eq!(receiver.state.lock().unwrap().config.presence_devices.len(),1);
        receiver.receive_presence(&json!({"deviceId":uuid::Uuid::new_v4().to_string(),"name":"wifi","address":wifi,"reverse":true}),
            key,"192.168.41.53".parse().unwrap(),now).unwrap();
        assert!(!receiver.presence_targets().contains(&wifi));
        let reopened=Lan::new(root.join("office"),Default::default(),Default::default());
        assert!(reopened.presence_targets().contains(&new));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_learned_peer_remains_reachable_after_seed_shutdown_and_client_restart() {
        let root=std::env::temp_dir().join(format!("atlas-mesh-{}",uuid::Uuid::new_v4()));
        let (seed,_)=fixture(&root,"seed");
        let (wired,_)=fixture(&root,"wired");
        let (wifi,_)=fixture(&root,"wifi");
        let wired_listener=TcpListener::bind("127.0.0.2:0").unwrap();
        let endpoint=wired_listener.local_addr().unwrap();
        // The seed first learns the wired device via an authenticated status exchange.
        std::thread::scope(|scope| {
            let server=scope.spawn(||wired.serve(&mut wired_listener.accept().unwrap().0));
            seed.fetch_from(&json!({"address":"127.0.0.2","statusOnly":true}),endpoint).unwrap();
            server.join().unwrap().unwrap();
        });
        exchange(&wifi,&seed).unwrap();
        let id=wifi.state.lock().unwrap().config.id.clone();
        drop(seed); drop(wifi);
        let wifi=Lan::new(root.join("wifi"), Default::default(), Default::default());
        assert!(wifi.presence_targets().contains(&endpoint.ip()));
        std::thread::scope(|scope| {
            let server=scope.spawn(||wired.serve(&mut wired_listener.accept().unwrap().0));
            wifi.announce_to(endpoint).unwrap();
            server.join().unwrap().unwrap();
        });
        let state=wired.state.lock().unwrap();
        assert!(state.presence.can_call(&id));
        assert!(state.config.presence_devices.iter().any(|d|d.name=="wifi"));
        drop(state);
        assert!(wifi.state.lock().unwrap().config.presence_devices.iter().any(|d|d.name=="wired"));
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn wifi_initiated_connection_carries_reports_and_enforces_write_permission() {
        let root=std::env::temp_dir().join(format!("atlas-reverse-{}",uuid::Uuid::new_v4()));
        let (desktop,_)=fixture(&root,"DESKTOP");
        let (laptop,token)=fixture(&root,"LAPTOP");
        let key=laptop.state.lock().unwrap().config.key.unwrap();
        let id=laptop.state.lock().unwrap().config.id.clone();
        let nat="192.168.41.53".parse().unwrap();
        let device=json!({"deviceId":id,"name":"LAPTOP","address":"192.168.42.111","reverse":true});
        let calls=Arc::new(AtomicUsize::new(0));
        let count=calls.clone();
        *laptop.manager.lock().unwrap()=Some(Arc::new(move |_| {
            count.fetch_add(1,Ordering::SeqCst); Ok(json!({"saved":true}))
        }));
        for (action,allow) in [("report",false),("manage",false),("manage",true)] {
            desktop.receive_presence(&device,key,nat,crate::model::now()-2).unwrap();
            laptop.command("lan_save",json!({"token":token,"allowChanges":allow})).unwrap();
            let request=json!({"id":uuid::Uuid::new_v4().to_string(),"action":action,"operation":"rules_save",
                "expectedId":id,"at":crate::model::now()});
            std::thread::scope(|scope| {
                let task=scope.spawn(|| desktop.exchange_with_peer(address("192.168.42.111").unwrap(),&request,key,Duration::from_secs(2)));
                let deadline=Instant::now()+Duration::from_secs(3);
                while desktop.state.lock().unwrap().presence.jobs.get(&id).is_none_or(|q|q.is_empty()) {
                    assert!(Instant::now()<deadline); std::thread::sleep(Duration::from_millis(5));
                }
                exchange(&laptop,&desktop).unwrap();
                let reply=task.join().unwrap().unwrap();
                if action=="report" { assert_eq!(reply["report"]["name"],"LAPTOP"); }
                else if allow {assert_eq!(reply["management"]["value"]["saved"],true);}
                else {assert!(reply["management"]["error"].is_string());}
            });
            desktop.state.lock().unwrap().presence.beats.get_mut(&id).unwrap().sent_at=0;
        }
        assert_eq!(calls.load(Ordering::SeqCst),1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_bridge_can_introduce_a_peer_in_its_outgoing_registration() {
        let root = std::env::temp_dir().join(format!("atlas-outgoing-introduction-{}", uuid::Uuid::new_v4()));
        let (bridge, _) = fixture(&root, "bridge");
        let (wired, _) = fixture(&root, "wired");
        let (wifi, _) = fixture(&root, "wifi");
        let listener = TcpListener::bind("127.0.0.2:0").unwrap();
        let endpoint = listener.local_addr().unwrap();
        std::thread::scope(|scope| {
            let responder = scope.spawn(|| wired.serve(&mut listener.accept().unwrap().0));
            bridge.fetch_from(&json!({"address":"127.0.0.2","statusOnly":true}), endpoint).unwrap();
            responder.join().unwrap().unwrap();
        });

        assert!(!wifi.presence_targets().contains(&endpoint.ip()));
        exchange(&bridge, &wifi).unwrap();
        drop(bridge);
        drop(wifi);
        let wifi = Lan::new(root.join("wifi"), Default::default(), Default::default());
        assert!(wifi.presence_targets().contains(&endpoint.ip()));
        std::thread::scope(|scope| {
            let responder = scope.spawn(|| wired.serve(&mut listener.accept().unwrap().0));
            let wired_id = wired.state.lock().unwrap().config.id.clone();
            let report = wifi.fetch_from(&json!({"address":"127.0.0.2","expectedId":wired_id}), endpoint).unwrap();
            assert_eq!(report["deviceId"], wired_id);
            assert_eq!(report["name"], "wired");
            responder.join().unwrap().unwrap();
        });
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn two_clients_contact_the_controller_independently_and_only_the_silent_one_expires() {
        let root = std::env::temp_dir().join(format!("atlas-presence-{}", uuid::Uuid::new_v4()));
        let (receiver, token) = fixture(&root, "TEST-DESKTOP");
        let (first, first_token) = fixture(&root, "TEST-LAPTOP");
        let (second, second_token) = fixture(&root, "SECOND");
        first
            .command("lan_lock", json!({"token":first_token}))
            .unwrap();
        second
            .command("lan_lock", json!({"token":second_token}))
            .unwrap();
        let key = second.state.lock().unwrap().config.key.unwrap();
        let first_id = first.state.lock().unwrap().config.id.clone();
        let second_id = second.state.lock().unwrap().config.id.clone();
        exchange(&first, &receiver).unwrap();
        exchange(&second, &receiver).unwrap();
        drop(first);
        let state = || {
            receiver
                .command("lan_state", json!({"token":token}))
                .unwrap()
        };
        let snapshot = state();
        let initial = snapshot["presenceDevices"].as_array().unwrap();
        assert_eq!(initial.len(), 2);
        assert!(initial.iter().all(|row| row["online"] == true));
        assert_eq!(initial[0]["via"], initial[1]["via"]);
        assert_eq!(snapshot["peers"], json!([])); // Registration alone does not add a user-saved device.
        {
            // Advance the first client's lease to its deadline without sleeping for 90 seconds.
            let mut s = receiver.state.lock().unwrap();
            s.presence.beats.get_mut(&first_id).unwrap().received -= ONLINE_FOR;
            s.presence.beats.get_mut(&second_id).unwrap().sent_at -= 1;
        }
        exchange(&second, &receiver).unwrap();
        let snapshot = state();
        let rows = snapshot["presenceDevices"].as_array().unwrap();
        assert!(rows
            .iter()
            .any(|r| r["id"] == first_id && r["online"] == false));
        assert!(rows
            .iter()
            .any(|r| r["id"] == second_id && r["online"] == true));

        // Both PCs can arrive through one NAT. Keep their identity and own address distinct.
        let message = json!({"deviceId":second_id,"name":"SECOND","address":"192.168.42.45"});
        let stamp = crate::model::now() + 1;
        let nat = "192.168.41.53".parse().unwrap();
        receiver
            .receive_presence(&message, key, nat, stamp)
            .unwrap();
        assert!(receiver
            .receive_presence(&message, key, nat, stamp)
            .is_err());
        assert!(receiver
            .receive_presence(&message, [0; 32], nat, stamp + 1)
            .is_err());
        let snapshot = state();
        let rows = snapshot["presenceDevices"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().any(|r| r["id"] == second_id
            && r["address"] == "192.168.42.45"
            && r["via"] == "192.168.41.53"));
        let reopened = Lan::new(root.join("TEST-DESKTOP"), Default::default(), Default::default());
        let s = reopened.state.lock().unwrap();
        let restored = s.presence.devices(&s.config, Instant::now());
        assert_eq!(restored.len(), 2);
        assert!(restored.iter().all(|r| r["online"] == false));
        drop(s);
        receiver
            .command("lan_remove", json!({"token":token,"id":first_id}))
            .unwrap();
        assert_eq!(state()["presenceDevices"].as_array().unwrap().len(), 1);
        receiver
            .command("lan_save", json!({"token":token,"enabled":false}))
            .unwrap();
        assert!(exchange(&second, &receiver).is_err());
        assert_eq!(state()["presenceDevices"][0]["online"], false);
        std::fs::remove_dir_all(root).unwrap();
    }
}
