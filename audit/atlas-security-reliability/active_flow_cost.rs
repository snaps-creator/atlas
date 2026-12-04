//! Isolated foreground flow and control sources have separate HTTP origins.
use super::*;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

struct UserFlow {
    running: Arc<AtomicBool>,
    received: Arc<AtomicUsize>,
    origin: Option<thread::JoinHandle<()>>,
    reader: Option<thread::JoinHandle<()>>,
}

impl UserFlow {
    fn start(proxy: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let running = Arc::new(AtomicBool::new(true));
        let serving = running.clone();
        let received = Arc::new(AtomicUsize::new(0));
        let count = received.clone();
        let origin = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut connection = loop {
                if let Ok((s, _)) = listener.accept() { break s; }
                assert!(Instant::now() < deadline, "foreground origin was not reached");
                thread::sleep(Duration::from_millis(10));
            };
            connection.set_nonblocking(false).unwrap();
            connection.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            connection.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut request = [0; 4096];
            assert!(connection.read(&mut request).unwrap() > 0);
            connection.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n").unwrap();
            while serving.load(Ordering::Acquire) {
                if connection.write_all(&[37; 8192]).is_err() { break; }
                thread::sleep(Duration::from_millis(65));
            }
        });
        let http = reqwest::blocking::Client::builder().no_proxy()
            .proxy(reqwest::Proxy::all(proxy).unwrap()).timeout(Duration::from_secs(100)).build().unwrap();
        let reader = thread::spawn(move || {
            let mut reply = http.get(format!("http://{address}/foreground")).send().unwrap().error_for_status().unwrap();
            let mut data = [0; 8192];
            loop {
                let n = reply.read(&mut data).unwrap();
                if n == 0 { break; }
                assert!(data[..n].iter().all(|byte| *byte == 37));
                count.fetch_add(n, Ordering::Release);
            }
        });
        Self { running, received, origin: Some(origin), reader: Some(reader) }
    }
}

impl Drop for UserFlow {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Release);
        let origin = self.origin.take().unwrap().join();
        let reader = self.reader.take().unwrap().join();
        if !thread::panicking() { origin.unwrap(); reader.unwrap(); }
    }
}

fn measure(mode: &str, active: bool, repeat: u8) {
    let route = Socks::new();
    let jitter = std::env::var("ATLAS_AUDIT_COST_JITTER").as_deref() == Ok("1");
    let primary = if jitter { Origin::with_delays("127.0.0.1:0", vec![35,170,325]) } else { Origin::new() };
    let alternate = if jitter { Origin::with_delays("127.0.0.1:0", vec![260,70,125]) } else { Origin::new() };
    let xray = std::env::var("ATLAS_AUDIT_COST_TRANSPORT").as_deref() == Ok("xray");
    let node = if xray {
        json!({"type":"xray","name":"measure","server":"127.0.0.1","port":route.port,"xraySimple":true,"xray":{"outbounds":[
            {"tag":"proxy","protocol":"socks","settings":{"servers":[{"address":"127.0.0.1","port":route.port}]}}]}})
    } else { route.node("measure") };
    let mut settings = settings(vec![node]);
    settings.selected = mode.into();
    settings.default_route = crate::model::Route::Proxy;
    if jitter { settings.auto_search_ping_ms = 1000; }
    let fixture = Fixture::new(&settings);
    let client = fixture.core.client().with_controls(&primary.url, &alternate.url);
    client.transfer.set_sources(&primary.url.replace("generate_204","body"), &alternate.url.replace("generate_204","range"));
    let flow = active.then(|| UserFlow::start(&client.mixed_proxy_url()));
    let served_bytes = || flow.as_ref().map_or(0, |f| f.received.load(Ordering::Acquire));
    let controls = || primary.probe_body_bytes.load(Ordering::Relaxed) + alternate.probe_body_bytes.load(Ordering::Relaxed);
    let mut recovery = crate::resilient_selection::Recovery::default();
    let start = Instant::now();
    while active && served_bytes() < 65536 {
        assert!(start.elapsed() < Duration::from_secs(5), "no foreground payload at startup");
        thread::sleep(Duration::from_millis(50));
    }
    let at = Instant::now();
    let mut checkpoints = Vec::new();
    let mut last = 0;
    let mut ever_confirmed = false;
    let mut missing_since = None;
    let mut longest_gap = Duration::ZERO;
    while at.elapsed() < Duration::from_secs(73) {
        recovery.tick(client.clone(), &settings);
        let confirmed = recovery.status()["confirmedNode"] == "measure";
        if confirmed {
            ever_confirmed = true;
            if let Some(since) = missing_since.take() {
                longest_gap = longest_gap.max(Instant::now().duration_since(since));
            }
        } else if ever_confirmed {
            missing_since.get_or_insert_with(Instant::now);
        }
        if at.elapsed().as_secs() >= last + 10 {
            last = at.elapsed().as_secs();
            let connections = client.controller_api("GET","/connections?atlas_sample=1",None,None).unwrap();
            let largest = connections["connections"].as_array().into_iter().flatten()
                .filter(|r| r["chains"].as_array().is_some_and(|c|c.iter().any(|n|n=="measure")))
                .max_by_key(|r| r["download"].as_u64().unwrap_or(0));
            let ingress = largest.and_then(|r|r["metadata"]["remoteDestination"].as_str()).unwrap_or("");
            checkpoints.push(json!({"elapsedSeconds":last,"userBytes":served_bytes(),"probeBytes":controls(),
                "trackedBytes":largest.and_then(|r|r["download"].as_u64()),"hasIngressIp":ingress.parse::<std::net::IpAddr>().is_ok(),
                "hasIngressSocket":ingress.parse::<std::net::SocketAddr>().is_ok(),"trackedChain":largest.map(|r|&r["chains"]),
                "confirmedNode":recovery.status()["confirmedNode"]}));
        }
        thread::sleep(Duration::from_millis(100));
    }
    let elapsed = at.elapsed();
    let user_bytes = served_bytes();
    let probe_bytes = controls();
    let requests = primary.hits.load(Ordering::Relaxed) + alternate.hits.load(Ordering::Relaxed);
    let end = Instant::now();
    while recovery.status()["confirmedNode"] != "measure" {
        assert!(end.elapsed() < Duration::from_secs(15), "fresh confirmation did not return");
        recovery.tick(client.clone(), &settings);
        thread::sleep(Duration::from_millis(100));
    }
    let reconfirm = end.elapsed();
    if let Some(since) = missing_since { longest_gap = longest_gap.max(since.elapsed()); }
    assert_eq!(client.api("GET",&format!("/proxies/{mode}"),None).unwrap()["now"],"measure");
    assert_eq!(longest_gap, Duration::ZERO, "fresh proof lapsed during successful control checks");
    assert!(!active || user_bytes > 4*1024*1024, "foreground stream did not persist");
    if active && !xray {
        assert_eq!(probe_bytes, crate::transfer_probe::BODY, "expected only the initial transfer check");
    } else {
        assert!(probe_bytes >= 2*crate::transfer_probe::BODY, "expected a new pinned check after expiry");
    }
    println!("ACTIVE_FLOW_COST {}",json!({"mode":mode,"active":active,"repeat":repeat,"elapsedMs":elapsed.as_millis(),
        "transport":if xray {"xray"} else {"native"},"variedControlLatency":jitter,
        "longestExpiredConfirmationMs":longest_gap.as_millis(),"reconfirmationAfterWindowMs":reconfirm.as_millis(),
        "userBytes":user_bytes,"probeBytes":probe_bytes,"controlRequests":requests,
        "sourceStreams":if active {1} else {0},"checkpoints":checkpoints}));
}

#[test]
#[ignore = "Measures real monitoring intervals on isolated loopback over four paired conditions"]
fn measured_probe_cost_with_and_without_one_sustained_application_download() {
    let repeat = std::env::var("ATLAS_AUDIT_COST_REPEAT").unwrap_or_else(|_| "1".into()).parse().unwrap();
    thread::scope(|group| {
        for mode in ["AUTO","FAILOVER"] {
            for active in [true,false] {
                group.spawn(move || measure(mode,active,repeat));
            }
        }
    });
}
