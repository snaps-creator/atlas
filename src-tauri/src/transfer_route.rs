use crate::{core::ApiClient, model::Settings};
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    net::TcpListener,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

pub(crate) const BODY: usize = 256 * 1024;
#[derive(Default)]
pub(crate) struct Passive {
    previous: Option<(u64, String, std::collections::HashMap<String, u64>)>,
    ingress: std::collections::HashSet<std::net::IpAddr>,
}
impl Passive {
    pub(crate) fn observe(&mut self, epoch: u64, name: &str, connections: &Value) -> (bool, bool) {
        let mut counts = std::collections::HashMap::new();
        let mut ingress = std::collections::HashSet::new();
        let before = self
            .previous
            .as_ref()
            .filter(|(generation, node, _)| *generation == epoch && node == name);
        let mut complete = false;
        for entry in connections["connections"]
            .as_array()
            .into_iter()
            .flatten()
            .take(128)
        {
            let meta = &entry["metadata"];
            let Some(chain) = entry["chains"].as_array() else {
                continue;
            };
            if meta["network"] != "tcp"
                || meta["inboundName"]
                    .as_str()
                    .unwrap_or("")
                    .starts_with("atlas-transfer-")
                || !chain.iter().any(|v| v == name)
                || chain.iter().any(|v| v == "DIRECT" || v == "REJECT")
                || !chain
                    .iter()
                    .any(|v| v == "ATLAS" || v == "AUTO" || v == "FAILOVER")
            {
                continue;
            }
            let (Some(id), Some(bytes)) = (entry["id"].as_str(), entry["download"].as_u64()) else {
                continue;
            };
            let Some(ip) = meta["remoteDestination"]
                .as_str()
                .and_then(|s| s.parse::<std::net::IpAddr>().ok())
            else {
                continue;
            };
            ingress.insert(ip);
            let key = format!("{id}/{ip}");
            if let Some(prior) = before.and_then(|(_, _, c)| c.get(&key)) {
                complete |= bytes.saturating_sub(*prior) >= BODY as u64;
            }
            counts.insert(key, bytes);
        }
        let changed = before.is_some()
            && !ingress.is_empty()
            && !self.ingress.is_empty()
            && self.ingress.is_disjoint(&ingress);
        if !ingress.is_empty() {
            self.ingress = ingress;
        }
        self.previous = Some((epoch, name.into(), counts));
        (complete, changed)
    }
}
const HEADERS: Duration = Duration::from_secs(5);
const IDLE: Duration = Duration::from_secs(3);
const TOTAL: Duration = Duration::from_secs(12);

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Outcome {
    Complete,
    Stalled,
    Incomplete,
    NoBody,
    Slow,
    ControlUnavailable,
    LocalError,
    Cancelled,
    Budget,
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Measurement {
    pub outcome: Outcome,
    bytes: usize,
    first_byte_ms: Option<u128>,
    last_progress_ms: Option<u128>,
    elapsed_ms: u128,
}
impl Measurement {
    fn new(outcome: Outcome) -> Self {
        Self {
            outcome,
            bytes: 0,
            first_byte_ms: None,
            last_progress_ms: None,
            elapsed_ms: 0,
        }
    }
}

#[derive(Clone)]
struct Source {
    url: String,
    range: bool,
}
pub(crate) struct Route {
    port: OnceLock<u16>,
    group: String,
    password: String,
    slot: Mutex<()>,
    attempts: Mutex<VecDeque<Instant>>,
    sources: Mutex<[Source; 2]>,
}
impl Default for Route {
    fn default() -> Self {
        Self {
            port: OnceLock::new(),
            group: format!("atlas-transfer-{}", uuid::Uuid::new_v4().simple()),
            password: uuid::Uuid::new_v4().to_string(),
            slot: Mutex::new(()),
            attempts: Mutex::new(VecDeque::new()),
            sources: Mutex::new([
                Source {
                    url: if cfg!(test) {
                        "http://127.0.0.1:1/body".into()
                    } else {
                        format!("https://speed.cloudflare.com/__down?bytes={BODY}")
                    },
                    range: false,
                },
                Source {
                    url: if cfg!(test) {
                        "http://127.0.0.1:1/range"
                    } else {
                        "https://download.sysinternals.com/files/ProcessExplorer.zip"
                    }
                    .into(),
                    range: true,
                },
            ]),
        }
    }
}
impl Route {
    pub(crate) fn configure(&self, doc: &mut Value, settings: &Settings) -> Result<(), String> {
        let port = *self.port.get_or_init(|| {
            TcpListener::bind(("127.0.0.1", 0))
                .ok()
                .and_then(|l| l.local_addr().ok())
                .map_or(0, |addr| addr.port())
        });
        if port == 0 {
            return Ok(());
        } // Monitoring failure must not prevent a working connection.
        let mut names = vec![json!("REJECT")];
        for node in settings.servers() {
            if crate::probe_state::validate_route(&node).is_ok() {
                if let Some(name) = node["atlas-probe"]["name"]
                    .as_str()
                    .or(node["name"].as_str())
                {
                    names.push(json!(name));
                }
            }
        }
        doc["proxy-groups"]
            .as_array_mut()
            .ok_or("Missing core selectors")?
            .push(json!({"name":self.group,"type":"select","hidden":true,"proxies":names}));
        doc["listeners"] = json!([{"name":self.group,"type":"http","listen":"127.0.0.1","port":port,
            "users":[{"username":"atlas","password":self.password}],"proxy":self.group}]);
        Ok(())
    }
    #[cfg(test)]
    pub(crate) fn disable_for_baseline(&self) {
        self.port.set(0).unwrap();
    }
    #[cfg(test)]
    pub(crate) fn fixture(port: u16) -> Self {
        let mut route = Self::default();
        route.group = "atlas-test-transfer".into();
        let _ = route.port.set(port);
        route.set_sources(
            "http://fixture.invalid/body",
            "http://fixture.invalid/range",
        );
        route
    }
    #[cfg(test)]
    pub(crate) fn set_sources(&self, first: &str, second: &str) {
        *self.sources.lock().unwrap() = [
            Source {
                url: first.into(),
                range: false,
            },
            Source {
                url: second.into(),
                range: true,
            },
        ];
    }
    fn admit(&self) -> bool {
        let mut times = self.attempts.lock().unwrap();
        times.retain(|at| at.elapsed() < Duration::from_secs(60));
        if times.len() >= 8 {
            return false;
        }
        times.push_back(Instant::now());
        true
    }
    pub(crate) fn check(
        &self,
        client: &ApiClient,
        name: &str,
        cancelled: &AtomicBool,
        first: usize,
    ) -> Outcome {
        if cancelled.load(Ordering::Acquire) {
            return Outcome::Cancelled;
        }
        let Ok(_slot) = self.slot.try_lock() else {
            return Outcome::Budget;
        };
        let Some(snapshot) = client.transfer_target(name) else {
            return Outcome::LocalError;
        };
        let Some(port) = self.port.get().copied().filter(|p| *p != 0) else {
            return Outcome::LocalError;
        };
        let group = format!("/proxies/{}", self.group);
        let selected = || {
            client
                .controller_api("GET", &group, None, Some(cancelled))
                .is_ok_and(|v| v["now"] == snapshot.1)
        };
        if client
            .controller_api(
                "PUT",
                &group,
                Some(json!({"name":snapshot.1})),
                Some(cancelled),
            )
            .is_err()
            || !selected()
        {
            return Outcome::LocalError;
        }
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return Outcome::LocalError;
        };
        let Ok(proxy) = reqwest::Proxy::all(format!("http://127.0.0.1:{port}")) else {
            return Outcome::LocalError;
        };
        let Ok(http) = reqwest::Client::builder()
            .no_proxy()
            .no_gzip().no_brotli().no_deflate().no_zstd()
            .proxy(proxy.basic_auth("atlas", &self.password))
            .redirect(reqwest::redirect::Policy::none())
            .build()
        else {
            return Outcome::LocalError;
        };
        let sources = self.sources.lock().unwrap().clone();
        let mut incomplete = 0;
        let mut empty = 0;
        for index in [first % 2, (first + 1) % 2] {
            if !self.admit() {
                return Outcome::Budget;
            }
            let measured = runtime.block_on(measure(
                &http,
                &sources[index],
                cancelled,
                HEADERS,
                IDLE,
                TOTAL,
            ));
            if cancelled.load(Ordering::Acquire)
                || client.transfer_target(name).as_ref() != Some(&snapshot)
            {
                return Outcome::Cancelled;
            }
            if !selected() {
                return Outcome::LocalError;
            }
            client.event(json!({"kind":"path_transfer_sample","at":crate::model::now(),"control":index,"measurement":measured}));
            match measured.outcome {
                Outcome::Complete | Outcome::Cancelled | Outcome::LocalError | Outcome::Slow => {
                    return measured.outcome
                }
                Outcome::Stalled | Outcome::Incomplete => incomplete += 1,
                Outcome::NoBody => empty += 1,
                _ => {}
            }
        }
        Self::body_failure(incomplete, empty)
    }

    fn body_failure(incomplete: usize, empty: usize) -> Outcome {
        if incomplete == 2 {
            Outcome::Stalled
        } else if incomplete + empty == 2 {
            Outcome::Incomplete
        } else {
            // Only one independent source returned usable headers. Its failed
            // body alone cannot establish a fault on the selected VPN route.
            Outcome::ControlUnavailable
        }
    }
}

async fn measure(
    http: &reqwest::Client,
    source: &Source,
    cancelled: &AtomicBool,
    headers: Duration,
    idle: Duration,
    total: Duration,
) -> Measurement {
    let started = Instant::now();
    let mut evidence = Measurement::new(Outcome::ControlUnavailable);
    let mut last_byte = None;
    let transfer = async {
        let Ok(mut url) = reqwest::Url::parse(&source.url) else {
            return Outcome::LocalError;
        };
        url.query_pairs_mut()
            .append_pair("atlas_transfer", &uuid::Uuid::new_v4().simple().to_string());
        let mut request = http
            .get(url)
            .header("Accept-Encoding", "identity")
            .header("Cache-Control", "no-cache, no-store");
        if source.range {
            request = request.header("Range", format!("bytes=0-{}", BODY - 1));
        }
        let Ok(Ok(mut body)) = tokio::time::timeout(headers, request.send()).await else {
            return Outcome::ControlUnavailable;
        };
        let h = body.headers();
        if super::validate_body(
            body.status().as_u16(),
            if source.range { 206 } else { 200 },
            h,
            body.content_length(),
            BODY,
        )
        .is_err()
            || h.get("content-type")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.starts_with("text/"))
        {
            return Outcome::ControlUnavailable;
        }
        if source.range {
            let range = h
                .get("content-range")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.split_once('/'));
            if !range.is_some_and(|(prefix, size)| {
                prefix == format!("bytes 0-{}", BODY - 1)
                    && size.parse::<usize>().is_ok_and(|n| n >= BODY)
            }) {
                return Outcome::ControlUnavailable;
            }
        }
        let framed = body.content_length() == Some(BODY as u64);
        loop {
            let bytes = evidence.bytes;
            match tokio::time::timeout(idle, body.chunk()).await {
                Ok(Ok(Some(chunk))) if !chunk.is_empty() => {
                    if chunk.len() > BODY - bytes {
                        return Outcome::ControlUnavailable;
                    }
                    evidence.bytes += chunk.len();
                    last_byte = Some(Instant::now());
                    let ms = started.elapsed().as_millis();
                    evidence.first_byte_ms.get_or_insert(ms);
                    evidence.last_progress_ms = Some(ms);
                    if framed && evidence.bytes == BODY {
                        return Outcome::Complete;
                    }
                }
                Ok(Ok(Some(_))) => continue,
                Ok(Ok(None)) if bytes == BODY => return Outcome::Complete,
                Err(_) if bytes > 0 => return Outcome::Stalled,
                Ok(_) if bytes > 0 => return Outcome::Incomplete,
                _ => return Outcome::NoBody,
            }
        }
    };
    let outcome = tokio::select! {
        value=tokio::time::timeout(total,transfer)=>value.ok(),
        _=async {while !cancelled.load(Ordering::Acquire) {tokio::time::sleep(Duration::from_millis(50)).await;}}=>Some(Outcome::Cancelled)
    };
    evidence.outcome = outcome.unwrap_or_else(|| match last_byte {
        Some(at) if at.elapsed() < idle => Outcome::Slow,
        Some(_) => Outcome::Stalled,
        None => Outcome::ControlUnavailable,
    });
    evidence.elapsed_ms = started.elapsed().as_millis();
    evidence
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn both_sources_must_supply_evidence_before_declaring_a_body_failure() {
        assert_eq!(Route::body_failure(1, 0), Outcome::ControlUnavailable);
        assert_eq!(Route::body_failure(0, 1), Outcome::ControlUnavailable);
        assert_eq!(Route::body_failure(0, 0), Outcome::ControlUnavailable);
        assert_eq!(Route::body_failure(1, 1), Outcome::Incomplete);
        assert_eq!(Route::body_failure(0, 2), Outcome::Incomplete);
        assert_eq!(Route::body_failure(2, 0), Outcome::Stalled);
    }
    use std::{
        io::{Read, Write},
        thread,
    };

    fn timed_body(
        chunks: usize,
        interval: Duration,
        idle: Duration,
        total: Duration,
        encoding: &str,
    ) -> Measurement {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let source = Source {
            url: format!("http://{}/bytes", listener.local_addr().unwrap()),
            range: false,
        };
        listener.set_nonblocking(true).unwrap();
        let encoding = encoding.to_owned();
        let server = thread::spawn(move || {
            let start = Instant::now();
            let mut s = loop {
                if let Ok((s, _)) = listener.accept() {
                    break s;
                }
                assert!(
                    start.elapsed() < Duration::from_secs(4),
                    "client never reached local fixture"
                );
                thread::sleep(Duration::from_millis(2));
            };
            s.set_nonblocking(false).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            s.set_write_timeout(Some(Duration::from_millis(400)))
                .unwrap();
            s.read(&mut [0; 2048]).unwrap();
            write!(s,"HTTP/1.1 200 OK\r\nContent-Length: {BODY}\r\nContent-Encoding: {encoding}\r\nConnection: close\r\n\r\n").unwrap();
            for _ in 0..chunks {
                if s.write_all(&[1; 8192]).is_err() {
                    break;
                }
                thread::sleep(interval);
            }
            thread::sleep(interval);
        });
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let out = rt.block_on(measure(
            &reqwest::Client::builder().no_proxy().build().unwrap(),
            &source,
            &AtomicBool::new(false),
            Duration::from_secs(2),
            idle,
            total,
        ));
        drop(rt);
        server.join().unwrap();
        out
    }
    #[test]
    fn slow_progress_headers_only_partial_eof_and_compression() {
        let ms = Duration::from_millis;
        let progressing = timed_body(32, ms(30), ms(150), ms(330), "identity");
        assert_eq!(progressing.outcome, Outcome::Slow);
        assert!(progressing.bytes >= 8192 && progressing.bytes < BODY);
        assert_eq!(
            timed_body(32, ms(6), ms(300), ms(2000), "identity").outcome,
            Outcome::Complete
        );
        assert_eq!(
            timed_body(0, ms(220), ms(130), ms(1800), "identity").outcome,
            Outcome::NoBody
        );
        let partial = timed_body(2, ms(0), ms(300), ms(1800), "identity");
        assert_eq!(partial.outcome, Outcome::Incomplete);
        assert!(partial.first_byte_ms.is_some() && partial.bytes == 16384);
        assert_eq!(
            timed_body(32, ms(1), ms(300), ms(1800), "gzip").outcome,
            Outcome::ControlUnavailable
        );
    }
    #[test]
    fn passive_proof_requires_one_flow_same_epoch_concrete_node_and_ingress() {
        let sample = |paths: &[(&str, usize)], chain: Value, ip: &str| {
            json!({"connections":paths.iter().map(|(id,bytes)|
            json!({"id":id,"download":bytes,"metadata":{"network":"tcp","remoteDestination":ip},"chains":chain})).collect::<Vec<_>>()})
        };
        let mut passive = Passive::default();
        let vpn = json!(["n", "AUTO", "ATLAS"]);
        let observations =
            |amount| sample(&[("a", amount), ("b", amount)], vpn.clone(), "192.0.2.1");
        assert!(!passive.observe(1, "n", &observations(0)).0);
        assert!(!passive.observe(1, "n", &observations(BODY / 2)).0);
        assert!(!passive.observe(2, "n", &observations(BODY * 2)).0);
        assert!(passive.observe(2, "n", &observations(BODY * 3)).0);
        assert_eq!(
            passive.observe(2, "n", &sample(&[("a", BODY * 5)], vpn, "192.0.2.2")),
            (false, true)
        );
        assert!(
            !passive
                .observe(
                    2,
                    "n",
                    &sample(&[("a", BODY * 7)], json!(["DIRECT"]), "192.0.2.2")
                )
                .0
        );
    }
}
