//! Real bundled cores, one shared VLESS server, loopback only. No TUN, WFP,
//! service installation, subscriptions, or OS proxy changes.
use super::*;
use crate::model::{Route, Subscription};
use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

fn isolated_core() -> Core {
    let dir = std::env::temp_dir().join(format!("atlas-multi-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut core = Core::new(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("resources/Atlas.Core.exe"),
        dir,
    );
    // Windows reserves different TCP and UDP ranges. A free TCP port does
    // not imply that Mihomo can bind DNS/mixed UDP on the same number.
    core.use_ephemeral_ports().unwrap();
    core
}

#[test]
#[ignore = "Requires ATLAS_VLESS_TEST_FILE and explicit permission to use the supplied server"]
fn supplied_vless_subscription_reaches_https_after_refresh_and_restart() {
    use std::io::BufRead;
    use base64::Engine;
    let source_path=std::env::var("ATLAS_VLESS_TEST_FILE").expect("Set ATLAS_VLESS_TEST_FILE");
    let source=std::fs::read_to_string(&source_path).expect("Read fixture file");
    let mut publisher=None;
    let mut publisher_job=None;
    let mut certificate=Vec::new();
    let url=if source.trim().starts_with("https://") {source.trim().to_owned()} else {
        let mut child=Command::new("pwsh").creation_flags(0x08000000)
            .args(["-NoProfile","-File"])
            .arg(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../scripts/test-subscription-https-server.ps1"))
            .arg("-SourceFile").arg(source_path).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().expect("Start HTTPS publisher");
        publisher_job=Some(crate::job::Job::attach(&child).unwrap());
        let mut line=String::new();
        std::io::BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
        let ready:Value=serde_json::from_str(&line).expect("HTTPS publisher readiness");
        certificate=base64::engine::general_purpose::STANDARD.decode(ready["certificate"].as_str().unwrap()).unwrap();
        let url=format!("https://127.0.0.1:{}/subscription",ready["port"].as_u64().unwrap());
        publisher=Some(child);url
    };
    let fetch=|| if certificate.is_empty() {crate::subscriptions::download(&url,false,&Default::default())}
        else {crate::subscriptions::download_test_https(&url,&certificate)};
    let downloaded=fetch().unwrap_or_else(|error| panic!("HTTPS subscription download failed: {}",crate::support_report::redact(&error,&[url.clone()])));
    assert!(downloaded.nodes.iter().any(|n|n["xray"]["outbounds"][0]["protocol"]=="vless"));
    let reality=downloaded.nodes.iter().any(|n|n["xray"]["outbounds"][0]["streamSettings"]["security"]=="reality");
    let mut core=isolated_core();
    let directory=core.directory.clone();
    let mut settings=Settings::default();settings.mode="system".into();settings.routing_mode=crate::model::RoutingMode::Global;
    let nodes=crate::subscriptions::reconcile_nodes("live-test",downloaded.nodes,&[]);
    settings.selected=nodes[0]["name"].as_str().unwrap().into();
    settings.subscriptions.push(Subscription { source: Default::default(),id:"live-test".into(),name:"Live acceptance".into(),masked_url:String::new(),updated_at:0,error:None,options:Default::default(),servers:nodes});
    let mut alternative=settings.subscriptions[0].clone();
    alternative.source=crate::model::SubscriptionSource::Vless;alternative.id="vless-test".into();
    alternative.servers=crate::subscriptions::reconcile_nodes("vless-test",fetch().expect("Second source download").nodes,&[]);
    settings.subscriptions.push(alternative);
    crate::model::repository::normalize(&mut settings);
    settings.select_node(&settings.selected.clone()).unwrap();
    let db=directory.join("acceptance.db");
    {let mut store=crate::storage::Store::open(&db).unwrap();store.save(&settings).unwrap();}
    let loaded=crate::storage::Store::open(&db).unwrap().load().unwrap();
    assert!(loaded.selected==settings.selected);assert!(loaded.servers()==settings.servers());
    core.start(&loaded).unwrap_or_else(|_|panic!("Core start failed"));
    let client=reqwest::blocking::Client::builder().no_proxy().proxy(reqwest::Proxy::all(format!("http://127.0.0.1:{}",core.ports[0])).unwrap()).timeout(Duration::from_secs(25)).build().unwrap();
    let check=|| {
        for attempt in 0..3 {
            if let Ok(response)=client.get("https://www.cloudflare.com/cdn-cgi/trace").send() {
                if response.status().is_success() && response.text().unwrap_or_default().contains("ip=") {return;}
            }
            if attempt<2 {thread::sleep(Duration::from_millis(500));}
        }
        panic!("HTTPS through VLESS failed after three bounded attempts");
    };
    println!("Checking initial VLESS connection");
    check();
    for (transport,security) in [("xhttp","reality"),("ws","tls")] {
        let selected=loaded.subscriptions[0].servers.iter().find(|node| {
            let stream=&node["xray"]["outbounds"][0]["streamSettings"];
            stream["network"]==transport && stream["security"]==security
        });
        if let Some(node)=selected {
            println!("Checking live transport: {transport} + {security}");
            core.select(node["name"].as_str().unwrap()).unwrap();check();
            println!("Live transport passed: {transport} + {security}");
        }
    }
    core.select("AUTO").unwrap();core.select(&loaded.selected).unwrap();check();
    let mut refreshed=loaded.clone();
    // Match install_subscription: another subscription may contain the same
    // connection with its own stable name and must keep that name on refresh.
    let source = &loaded.subscriptions[0];
    refreshed.subscriptions[0].servers=crate::subscriptions::reconcile_nodes(&source.id,fetch().expect("Refresh download").nodes,&source.servers);
    crate::model::repository::reconcile_references(&loaded,&mut refreshed);
    assert!(refreshed.servers()==loaded.servers());core.apply(&refreshed).unwrap();check();
    core.stop().unwrap();assert!(core.owned_processes_released());
    core.start(&refreshed).unwrap_or_else(|_|panic!("Restart failed"));check();core.stop().unwrap();
    println!("Live VLESS acceptance passed; REALITY={reality}; HTTPS, selection, refresh, encrypted persistence, stop/restart");
    if let Some(mut publisher)=publisher {crate::process_stop::stop(&mut publisher,||drop(publisher_job),Duration::from_secs(5)).unwrap();}
    drop(core);std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn xray_vless_transports_reach_a_real_loopback_server() {
    use std::io::BufRead;
    use base64::Engine;
    let mut core=isolated_core();
    let id="00000000-0000-0000-0000-000000000001";
    let mut uris=Vec::new();
    let mut nodes=Vec::new();let mut inbounds=Vec::new();let mut reservations=Vec::new();
    for transport in ["tcp","ws","grpc","httpupgrade","xhttp","kcp"] {
        let (tcp,udp)=loop {
            let udp=std::net::UdpSocket::bind(("127.0.0.1",0)).unwrap();
            if let Ok(tcp)=TcpListener::bind(udp.local_addr().unwrap()) {break (tcp,udp);}
        };
        let port=tcp.local_addr().unwrap().port();reservations.push((tcp,udp));
        let uri=format!("vless://{id}@127.0.0.1:{port}?security=none&type={transport}#{transport}");
        let node=crate::subscriptions::parse(&uri).unwrap().remove(0);
        uris.push(uri);
        inbounds.push(json!({"listen":"127.0.0.1","port":port,"protocol":"vless","tag":transport,
            "settings":{"clients":[{"id":id}],"decryption":"none"},
            "streamSettings":node["xray"]["outbounds"][0]["streamSettings"]}));
        nodes.push(node);
    }
    let fixture=core.directory.join("subscription.txt");
    std::fs::write(&fixture,uris.join("\r\n")).unwrap();
    let mut publisher=Command::new("pwsh").creation_flags(0x08000000)
        .args(["-NoProfile","-File"])
        .arg(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../scripts/test-subscription-https-server.ps1"))
        .arg("-SourceFile").arg(&fixture).args(["-Redirect","-Gzip"])
        .stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().unwrap();
    let publisher_job=crate::job::Job::attach(&publisher).unwrap();
    let mut line=String::new();
    std::io::BufReader::new(publisher.stdout.take().unwrap()).read_line(&mut line).unwrap();
    let ready:Value=serde_json::from_str(&line).unwrap();
    let certificate=base64::engine::general_purpose::STANDARD.decode(ready["certificate"].as_str().unwrap()).unwrap();
    let url=format!("https://127.0.0.1:{}/subscription",ready["port"].as_u64().unwrap());
    for (path,reason) in [("unsafe","HTTPS"),("cross-origin","другой источник"),("loop","перенаправлений")] {
        let error=crate::subscriptions::download_test_https(&url.replace("/subscription",&format!("/{path}")),&certificate).err().expect("Unsafe redirect must fail");
        assert!(error.contains(reason),"{error}");
    }
    let downloaded=crate::subscriptions::download_test_https(&url,&certificate).unwrap();
    assert_eq!(downloaded.nodes,nodes);
    let nodes=downloaded.nodes;
    let server_path=core.directory.join("xray-server.json");
    std::fs::write(&server_path,json!({"log":{"loglevel":"warning"},"inbounds":inbounds,"outbounds":[{"protocol":"freedom"}]}).to_string()).unwrap();
    drop(reservations);
    let mut server=Command::new(core.binary.with_file_name("Atlas.Xray.exe")).creation_flags(0x08000000)
        .args(["run","-config"]).arg(server_path).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    let server_job=crate::job::Job::attach(&server).unwrap();
    let origin=TcpListener::bind(("127.0.0.1",0)).unwrap();origin.set_nonblocking(true).unwrap();let origin_port=origin.local_addr().unwrap().port();
    let done=Arc::new(AtomicBool::new(false));let worker_done=done.clone();
    let worker=thread::spawn(move || {
        let deadline=Instant::now()+Duration::from_secs(45);
        while !worker_done.load(Ordering::SeqCst) && Instant::now()<deadline {
            if let Ok((mut stream,_))=origin.accept() {
                stream.set_nonblocking(false).unwrap();stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let mut bytes=[0;4096];let _=stream.read(&mut bytes);
                let _=stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\natlas");
            }
            thread::sleep(Duration::from_millis(5));
        }
    });
    let mut settings=Settings::default();settings.mode="system".into();settings.selected="tcp".into();settings.routing_mode=crate::model::RoutingMode::Global;
    settings.subscriptions.push(Subscription { source: Default::default(),options:Default::default(),id:"fixture".into(),name:"fixture".into(),masked_url:String::new(),updated_at:0,error:None,servers:nodes});
    core.start(&settings).unwrap();
    let client=reqwest::blocking::Client::builder().no_proxy().proxy(reqwest::Proxy::all(format!("http://127.0.0.1:{}",core.ports[0])).unwrap()).timeout(Duration::from_secs(5)).build().unwrap();
    for transport in ["tcp","ws","grpc","httpupgrade","xhttp","kcp"] {
        core.select(transport).unwrap();
        let response=client.get(format!("http://127.0.0.1:{origin_port}/")).send().unwrap_or_else(|e|panic!("{transport}: {e}; {:?}",core.logs));
        assert_eq!(response.text().unwrap(),"atlas","{transport}");
        assert!(server.try_wait().unwrap().is_none());
    }
    let refreshed=crate::subscriptions::download_test_https(&url,&certificate).unwrap();
    assert_eq!(refreshed.nodes,settings.subscriptions[0].servers);
    core.stop().unwrap();
    crate::model::repository::normalize(&mut settings);
    settings.select_node(&settings.selected.clone()).unwrap();
    let db=core.directory.join("acceptance.db");
    {let mut store=crate::storage::Store::open(&db).unwrap();store.save(&settings).unwrap();}
    let loaded=crate::storage::Store::open(&db).unwrap().load().unwrap();
    assert_eq!(loaded.servers(),settings.servers());assert_eq!(loaded.selected,settings.selected);
    core.start(&loaded).unwrap();
    assert_eq!(client.get(format!("http://127.0.0.1:{origin_port}/")).send().unwrap().text().unwrap(),"atlas");
    core.stop().unwrap();done.store(true,Ordering::SeqCst);worker.join().unwrap();
    crate::process_stop::stop(&mut publisher,||drop(publisher_job),Duration::from_secs(5)).unwrap();
    crate::process_stop::stop(&mut server,||drop(server_job),Duration::from_secs(5)).unwrap();
    let directory=core.directory.clone();drop(core);std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn batch_62_nodes_finishes_with_three_successes_and_59_timeouts() { check_batch_62(3); }

#[test]
fn windows_ipv6_probe_gets_no_fake_ipv4_when_upstream_has_no_address() {
    use std::net::UdpSocket;
    let upstream = UdpSocket::bind("127.0.0.1:0").unwrap();
    upstream.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
    let address = upstream.local_addr().unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let worker_done = done.clone();
    let worker = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !worker_done.load(Ordering::SeqCst) && Instant::now() < deadline {
            let mut packet = [0; 4096];
            if let Ok((size, peer)) = upstream.recv_from(&mut packet) {
                let mut response = packet[..size].to_vec();
                response[2] = 0x81; response[3] = 0x80;
                response[6..12].fill(0); // Authoritative fixture: NOERROR / no A record.
                upstream.send_to(&response, peer).unwrap();
            }
        }
    });
    let mut core = isolated_core();
    let mut settings = Settings::default();
    settings.mode = "system".into();
    settings.dns.fake_ip = true;
    settings.dns.ipv6 = false;
    settings.subscriptions.push(Subscription { source: Default::default(), options: Default::default(), id:"fixture".into(), name:"fixture".into(),
        masked_url:String::new(), updated_at:0, error:None,
        servers:vec![json!({"name":"fixture","type":"direct"})] });
    let mut config: Value = serde_yaml::from_str(&crate::config::generate(&settings, &core.secret).unwrap()).unwrap();
    config["external-controller"] = json!(format!("127.0.0.1:{}", core.ports[1]));
    config["mixed-port"] = json!(core.ports[0]);
    config["dns"]["listen"] = json!(format!("127.0.0.1:{}", core.ports[2]));
    config["dns"]["nameserver"] = json!([format!("udp://{address}")]);
    config["dns"]["default-nameserver"] = json!(["127.0.0.1"]);
    let path = core.directory.join("windows-probe.yaml");
    std::fs::write(&path, serde_yaml::to_string(&config).unwrap()).unwrap();
    let child = core.command().arg("-d").arg(&core.directory).arg("-f").arg(path).spawn().unwrap();
    core.job = Some(crate::job::Job::attach(&child).unwrap()); core.child = Some(child);
    let deadline = Instant::now() + Duration::from_secs(5);
    while core.api("GET", "/version", None).is_err() {
        assert!(Instant::now() < deadline); thread::sleep(Duration::from_millis(20));
    }
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    for (name, expected_answers) in [("ipv6.msftconnecttest.com", 0), ("ipv6.msftncsi.com", 0), ("ordinary.invalid", 1)] {
        let mut query = vec![0x12,0x34,1,0,0,1,0,0,0,0,0,0];
        for label in name.split('.') { query.push(label.len() as u8); query.extend(label.as_bytes()); }
        query.extend([0,0,1,0,1]);
        socket.send_to(&query, ("127.0.0.1", core.ports[2])).unwrap();
        let mut response = [0;4096];
        let size = socket.recv(&mut response).unwrap();
        assert!(size >= 12);
        assert_eq!(response[3] & 15, 0, "{name}");
        assert_eq!(u16::from_be_bytes([response[6],response[7]]), expected_answers, "{name}");
    }
    done.store(true, Ordering::SeqCst); worker.join().unwrap();
    core.stop().unwrap(); let dir = core.directory.clone(); drop(core); std::fs::remove_dir_all(dir).unwrap();
}
#[test]
fn batch_62_nodes_all_timeout_finishes() { check_batch_62(0); }
fn check_batch_62(healthy: usize) {
    let origin = TcpListener::bind("127.0.0.1:0").unwrap();
    origin.set_nonblocking(true).unwrap();
    let origin_port = origin.local_addr().unwrap().port();
    let blackhole = TcpListener::bind("127.0.0.1:0").unwrap();
    blackhole.set_nonblocking(true).unwrap();
    let blackhole_port = blackhole.local_addr().unwrap().port();
    let done = Arc::new(AtomicBool::new(false));
    let worker_done = done.clone();
    let worker = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut held = Vec::new();
        while !worker_done.load(Ordering::SeqCst) && Instant::now() < deadline {
            if let Ok((stream, _)) = blackhole.accept() { held.push(stream); }
            if let Ok((mut stream, _)) = origin.accept() {
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
                let mut bytes = [0; 4096];
                let _ = stream.read(&mut bytes);
                let _ = stream.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n");
            }
            thread::sleep(Duration::from_millis(1));
        }
        held.len()
    });
    let mut core = isolated_core();
    let names: Vec<String> = (0..62).map(|i| format!("node-{i}")).collect();
    let nodes: Vec<Value> = names.iter().enumerate().map(|(i, name)| {
        if i < healthy { json!({"name":name,"type":"direct"}) }
        else { json!({"name":name,"type":"socks5","server":"127.0.0.1","port":blackhole_port}) }
    }).collect();
    let config = json!({"external-controller":format!("127.0.0.1:{}",core.ports[1]),
        "secret":core.secret,"proxies":nodes,"rules":["MATCH,DIRECT"],
        "proxy-groups":[{"name":"AUTO","type":"url-test","proxies":names,
        "url":format!("http://127.0.0.1:{origin_port}/"),"interval":0,"lazy":true}]});
    let path = core.directory.join("batch.yaml");
    std::fs::write(&path, serde_yaml::to_string(&config).unwrap()).unwrap();
    let child = core.command().arg("-d").arg(&core.directory).arg("-f").arg(path).spawn().unwrap();
    core.job = Some(crate::job::Job::attach(&child).unwrap());
    core.child = Some(child);
    let deadline = Instant::now() + Duration::from_secs(5);
    while core.api("GET", "/version", None).is_err() {
        assert!(Instant::now() < deadline, "batch fixture readiness");
        thread::sleep(Duration::from_millis(25));
    }
    let started = Instant::now();
    let result = crate::latency::batch_at(core.client(), &names, &format!("http://127.0.0.1:{origin_port}/"));
    let elapsed = started.elapsed();
    // Preserve the actual controller path on failure, after cleaning up the
    // fixture. An early unwrap used to discard this diagnostic evidence.
    let events = core.client().logs().unwrap_or_default();
    done.store(true, Ordering::SeqCst);
    let accepted = worker.join().unwrap();
    core.stop().unwrap();
    let directory = core.directory.clone(); drop(core);
    std::fs::remove_dir_all(directory).unwrap();
    let result = result.unwrap_or_else(|error| panic!("62-node group failed after {elapsed:?}: {error}\n{}", events.join("\n")));
    assert!(elapsed < Duration::from_secs(10), "62 nodes took {elapsed:?}");
    assert!(accepted >= 62 - healthy, "all stalled nodes must actually be contacted: {accepted}");
    assert_eq!(result.as_object().unwrap().len(), 62);
    assert_eq!(result.as_object().unwrap().values().filter(|r| r["status"] == "ok").count(), healthy);
    assert_eq!(result.as_object().unwrap().values().filter(|r| r["status"] == "unreachable").count(), 62 - healthy);
    eprintln!("62 nodes, {healthy} healthy endpoints: {elapsed:?}");
}

#[test]
fn direct_dns_survives_a_dead_vpn_with_real_core() {
    // Exercise the generated TUN DNS policy with TUN disabled in this fixture.
    // Both DNS and the HTTP origin are loopback-only; the VPN port is closed.
    let dns = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    dns.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
    let dns_address = dns.local_addr().unwrap();
    let dns_done = Arc::new(AtomicBool::new(false));
    let worker_done = dns_done.clone();
    let responder = thread::spawn(move || {
        let mut buffer = [0u8; 4096];
        let deadline = Instant::now() + Duration::from_secs(15);
        while !worker_done.load(Ordering::SeqCst) && Instant::now() < deadline {
            let (size, peer) = match dns.recv_from(&mut buffer) {
                Ok(packet) => packet,
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => continue,
                Err(e) => panic!("fixture DNS receive: {e}"),
            };
            let mut end = 12;
            while buffer[end] != 0 { end += 1 + buffer[end] as usize; }
            end += 5;
            assert!(end <= size);
            assert_eq!(&buffer[end - 4..end - 2], &[0, 1]); // A question
            let mut answer = buffer[..end].to_vec();
            answer[2..4].copy_from_slice(&[0x81, 0x80]);
            answer[6..8].copy_from_slice(&[0, 1]);
            answer[8..12].fill(0);
            answer.extend_from_slice(&[0xc0, 0x0c, 0, 1, 0, 1, 0, 0, 0, 30, 0, 4, 127, 0, 0, 1]);
            dns.send_to(&answer, peer).unwrap();
            }
    });
    let origin = TcpListener::bind("127.0.0.1:0").unwrap();
    origin.set_nonblocking(true).unwrap();
    let origin_port = origin.local_addr().unwrap().port();
    let origin_worker = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok((mut stream, _)) = origin.accept() {
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let mut data = [0; 4096];
                // TCP reads are not HTTP message boundaries. Closing after the
                // first fragment can reset unread headers and fabricate a 502.
                let mut headers = Vec::new();
                while !headers.windows(4).any(|v| v == b"\r\n\r\n") {
                    assert!(headers.len() < 16384, "fixture header limit");
                    let size = stream.read(&mut data).unwrap();
                    assert!(size > 0, "fixture peer closed before HTTP headers");
                    headers.extend_from_slice(&data[..size]);
                }
                stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").unwrap();
                stream.shutdown(std::net::Shutdown::Write).unwrap();
                while stream.read(&mut data).is_ok_and(|size| size > 0) {}
                return;
            }
            assert!(Instant::now() < deadline, "DIRECT never reached origin");
            thread::sleep(Duration::from_millis(10));
        }
    });
    let mut core = isolated_core();
    let mut settings = Settings::default();
    settings.selected = "dead-vpn".into();
    settings.default_route = Route::Direct;
    settings.dns.servers = vec!["1.1.1.1".into()];
    settings.subscriptions.push(Subscription { source: Default::default(), options: Default::default(),
        id: "fixture".into(), name: "fixture".into(), masked_url: "hidden".into(),
        updated_at: 0, error: None,
        servers: vec![json!({"name":"dead-vpn","type":"ss","server":"127.0.0.1",
            "port":1,"cipher":"aes-128-gcm","password":"fixture"})],
    });
    let mut doc: Value = serde_yaml::from_str(&config::generate(&settings, &core.secret).unwrap()).unwrap();
    doc["tun"]["enable"] = json!(false);
    doc["mixed-port"] = json!(core.ports[0]);
    doc["external-controller"] = json!(format!("127.0.0.1:{}", core.ports[1]));
    doc["dns"]["listen"] = json!(format!("127.0.0.1:{}", core.ports[2]));
    // Substitute only the resolver address, retaining the generated proxy suffix.
    for field in ["nameserver", "direct-nameserver"] {
        for value in doc["dns"][field].as_array_mut().unwrap() {
            *value = json!(value.as_str().unwrap().replace("1.1.1.1", &format!("udp://{dns_address}")));
        }
    }
    doc["dns"]["default-nameserver"] = json!(["127.0.0.1"]);
    doc["dns"]["proxy-server-nameserver"] = json!(["127.0.0.1"]);
    doc["proxy-groups"].as_array_mut().unwrap().retain(|group| group["name"] == "ATLAS");
    doc["proxy-groups"][0]["proxies"] = json!(["dead-vpn"]);
    let path = core.directory.join("dns-fixture.yaml");
    std::fs::write(&path, serde_yaml::to_string(&doc).unwrap()).unwrap();
    let log_path = core.directory.join("fixture.log");
    let log = std::fs::File::create(&log_path).unwrap();
    let child = core.command().stdout(log.try_clone().unwrap()).stderr(log).arg("-d").arg(&core.directory).arg("-f").arg(path).spawn().unwrap();
    core.job = Some(crate::job::Job::attach(&child).unwrap());
    core.child = Some(child);
    let deadline = Instant::now() + Duration::from_secs(5);
    while core.api("GET", "/version", None).is_err() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(25));
    }
    let http = reqwest::blocking::Client::builder().no_proxy()
        .proxy(reqwest::Proxy::http(format!("http://127.0.0.1:{}", core.ports[0])).unwrap())
        .timeout(Duration::from_secs(5)).build().unwrap();
    let response = http.get(format!("http://direct-fixture.invalid:{origin_port}/")).send().unwrap();
    assert_eq!(response.status(), 200, "DIRECT must not use the failed VPN for DNS: {}", std::fs::read_to_string(&log_path).unwrap_or_default());
    assert_eq!(response.text().unwrap(), "ok");
    dns_done.store(true, Ordering::SeqCst);
    responder.join().unwrap();
    origin_worker.join().unwrap();
    core.stop().unwrap();
    let directory = core.directory.clone();
    drop(core);
    std::fs::remove_dir_all(directory).unwrap();
}

fn start_server(core: &mut Core, port: u16, id: &str) {
    let path = core.directory.join("server.yaml");
    let config = json!({
        "external-controller":format!("127.0.0.1:{}",core.ports[1]), "secret":core.secret,
        "log-level":"debug", "allow-lan":false, "mode":"rule", "rules":["MATCH,DIRECT"],
        "listeners":[{"name":"shared-vless", "type":"vless", "listen":"127.0.0.1", "port":port,
            "allow-insecure":true,
            "users":[{"username":"fixture", "uuid":id}]}]
    });
    std::fs::write(&path, serde_yaml::to_string(&config).unwrap()).unwrap();
    let log = std::fs::File::create(core.directory.join("server.log")).unwrap();
    let child = core
        .command()
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .arg("-d")
        .arg(&core.directory)
        .arg("-f")
        .arg(path)
        .spawn()
        .unwrap();
    core.job = Some(crate::job::Job::attach(&child).unwrap());
    core.child = Some(child);
    let deadline = Instant::now() + Duration::from_secs(5);
    while core.api("GET", "/version", None).is_err()
        || std::net::TcpStream::connect(("127.0.0.1", port)).is_err()
    {
        assert!(Instant::now() < deadline, "fixture server readiness");
        thread::sleep(Duration::from_millis(50));
    }
}

fn request(proxy_port: u16, origin_port: u16) -> std::io::Result<String> {
    let mut socket = std::net::TcpStream::connect(("127.0.0.1", proxy_port))?;
    socket.set_read_timeout(Some(Duration::from_secs(3)))?;
    socket.set_write_timeout(Some(Duration::from_secs(3)))?;
    socket.write_all(&[5, 1, 0])?;
    let mut greeting = [0; 2];
    socket.read_exact(&mut greeting)?;
    assert_eq!(greeting, [5, 0]);
    let mut connect = vec![5, 1, 0, 1, 127, 0, 0, 1];
    connect.extend(origin_port.to_be_bytes());
    socket.write_all(&connect)?;
    let mut response = [0; 10];
    socket.read_exact(&mut response)?;
    if response[1] != 0 {
        return Err(std::io::Error::other("SOCKS connection rejected"));
    }
    assert_eq!(response[3], 1);
    socket.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
    let mut body = String::new();
    socket.read_to_string(&mut body)?;
    if !body.starts_with("HTTP/1.1 200") {
        return Err(std::io::Error::other(format!("origin did not answer: {body:?}")));
    }
    Ok(body.split_once("\r\n\r\n").unwrap().1.to_owned())
}

fn http_proxy_request(proxy_port: u16, origin_port: u16) -> Result<String, String> {
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .proxy(
            reqwest::Proxy::http(format!("http://127.0.0.1:{proxy_port}"))
                .map_err(|e| e.to_string())?,
        )
        .timeout(Duration::from_secs(3))
        .build()
        .map_err(|e| e.to_string())?;
    client
        .get(format!("http://127.0.0.1:{origin_port}/"))
        .send()
        .and_then(|response| response.error_for_status())
        .and_then(|response| response.text())
        .map_err(|e| e.to_string())
}

#[test]
fn independent_clients_share_vless_server_and_recover_after_its_restart() {
    let origin = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin_port = origin.local_addr().unwrap().port();
    origin.set_nonblocking(true).unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let worker_done = done.clone();
    let worker = thread::spawn(move || {
        let mut connections = Vec::new();
        while !worker_done.load(Ordering::SeqCst) {
            if let Ok((mut stream, _)) = origin.accept() {
                // One slow peer's half-close must not hold up the other clients.
                // This origin receives concurrent traffic through eight proxies.
                connections.push(thread::spawn(move || {
                    // Windows accept inherits the listener's nonblocking mode.
                    // A read timeout alone does not turn WSAEWOULDBLOCK into a wait.
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(1)))
                        .unwrap();
                    // VLESS may split HTTP headers across TCP reads. Closing with
                    // unread request bytes resets the connection and fabricates 502s.
                    let mut request = Vec::new();
                    let mut buffer = [0; 1024];
                    while request.len() < 8192 && !request.windows(4).any(|v| v == b"\r\n\r\n") {
                        match stream.read(&mut buffer) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => request.extend_from_slice(&buffer[..n]),
                        }
                    }
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    );
                    let _ = stream.shutdown(std::net::Shutdown::Write);
                    // Drain the peer's close instead of aborting a socket with
                    // pending input; Windows otherwise can turn fixture teardown into RST.
                    while stream.read(&mut buffer).is_ok_and(|n| n > 0) {}
                }));
            }
            thread::sleep(Duration::from_millis(2));
        }
        for connection in connections {
            connection.join().unwrap();
        }
    });
    let reservation = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = reservation.local_addr().unwrap().port();
    let id = uuid::Uuid::new_v4().to_string();
    let mut server = isolated_core();
    drop(reservation);
    start_server(&mut server, port, &id);
    let mut clients = Vec::new();
    let mut settings = Settings::default();
    settings.mode = "system".into();
    settings.default_route = Route::Proxy;
    settings.selected = "shared".into();
    settings.subscriptions.push(Subscription { source: Default::default(), options: Default::default(),
        id:"fixture".into(), name:"fixture".into(), masked_url:"hidden".into(), updated_at:0, error:None,
        servers:vec![json!({"name":"shared", "type":"vless", "server":"127.0.0.1", "port":port, "uuid":id, "tls":false})],
    });
    for _ in 0..8 {
        let mut c = isolated_core();
        c.start(&settings).unwrap();
        clients.push(c);
    }
    let ports: Vec<_> = clients.iter().map(|c| c.ports[0]).collect();
    let check_all = |phase: &str| {
        thread::scope(|scope| {
            let workers: Vec<_> = ports
                .iter()
                .enumerate()
                .map(|(index, port)| {
                    let core = &clients[index];
                    scope.spawn(move || {
                        let response = request(*port, origin_port);
                        match response {
                            Ok(text) => {
                                assert_eq!(text, "ok", "{phase}: {:?}", core.client().logs());
                            }
                            Err(e) => panic!("{phase}: {e:?}; {:?}", core.client().logs()),
                        }
                        assert_eq!(
                            http_proxy_request(*port, origin_port).unwrap_or_else(|e| panic!(
                                "{phase} HTTP proxy: {e}; {:?}",
                                core.client().logs()
                            )),
                            "ok"
                        );
                    })
                })
                .collect();
            for worker in workers {
                worker.join().unwrap();
            }
        })
    };
    for _ in 0..5 {
        check_all("before restart");
    }
    server.stop().unwrap();
    thread::scope(|scope| {
        for port in &ports {
            scope.spawn(move || {
                assert!(request(*port, origin_port).is_err());
                assert!(http_proxy_request(*port, origin_port).is_err());
            });
        }
    });
    // Keep all client processes and their selectors; only the shared server restarts.
    start_server(&mut server, port, &id);
    for _ in 0..5 {
        check_all("after restart");
    }
    clients[0].stop().unwrap();
    for (index, port) in ports.iter().enumerate().skip(1) {
        assert_eq!(
            request(*port, origin_port).unwrap(),
            "ok",
            "remaining client {index}: {:?}",
            clients[index].client().logs()
        );
    }
    done.store(true, Ordering::SeqCst);
    worker.join().unwrap();
    clients.push(server);
    for mut core in clients {
        core.stop().unwrap();
        let dir = core.directory.clone();
        drop(core);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn recovery_accepts_one_working_control_and_encoded_names_on_real_vless() {
    let origin=TcpListener::bind("127.0.0.1:0").unwrap();
    let origin_port=origin.local_addr().unwrap().port();origin.set_nonblocking(true).unwrap();
    let done=Arc::new(AtomicBool::new(false));let done_worker=done.clone();
    let reject=Arc::new(AtomicBool::new(false));let reject_worker=reject.clone();
    let fail_all=Arc::new(AtomicBool::new(false));let fail_all_worker=fail_all.clone();
    let worker=thread::spawn(move || {
        let mut jobs=Vec::new();
        while !done_worker.load(Ordering::SeqCst) {
            if let Ok((mut stream,_))=origin.accept() {
                let reject=reject_worker.clone();
                let fail_all=fail_all_worker.clone();
                jobs.push(thread::spawn(move || {
                    stream.set_nonblocking(false).unwrap();stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                    let mut request=Vec::new();let mut buffer=[0;1024];
                    while request.len()<8192 && !request.windows(4).any(|v|v==b"\r\n\r\n") {
                        match stream.read(&mut buffer) {Ok(0)|Err(_)=>return,Ok(n)=>request.extend_from_slice(&buffer[..n])}
                    }
                    let refused=fail_all.load(Ordering::SeqCst) || (reject.load(Ordering::SeqCst) && String::from_utf8_lossy(&request).contains("/second"));
                    let response=if refused {b"HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".as_slice()}
                        else {b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n".as_slice()};
                    // Mihomo's delay API rejects a measured 0 ms with HTTP 503,
                    // even if the origin responded. Give loopback a nonzero RTT
                    // so this fixture tests HTTP status handling, not rounding.
                    thread::sleep(Duration::from_millis(20));
                    let _=stream.write_all(response);let _=stream.shutdown(std::net::Shutdown::Write);
                    while stream.read(&mut buffer).is_ok_and(|n|n>0) {}
                }));
            }
            thread::sleep(Duration::from_millis(1));
        }
        for j in jobs {j.join().unwrap();}
    });
    let reservation=TcpListener::bind("127.0.0.1:0").unwrap();let port=reservation.local_addr().unwrap().port();drop(reservation);
    let id=uuid::Uuid::new_v4().to_string();let mut server=isolated_core();start_server(&mut server,port,&id);
    let name="🇸🇪 Швеция + A/B · regression";
    let mut settings=Settings::default();settings.mode="system".into();settings.selected=name.into();
    settings.subscriptions.push(Subscription { source: Default::default(), options: Default::default(),id:"fixture".into(),name:"fixture".into(),masked_url:"".into(),updated_at:0,error:None,
        servers:vec![json!({"name":name,"type":"vless","server":"127.0.0.1","port":port,"uuid":id,"tls":false})]});
    let mut client=isolated_core();client.start(&settings).unwrap();
    let first=format!("http://127.0.0.1:{origin_port}/first");let second=format!("http://127.0.0.1:{origin_port}/second");
    let path=format!("/proxies/{}/delay?timeout=1000&expected=204&url={}",crate::latency::encode_name(name),crate::latency::encode_name(&first));
    assert!(client.api("GET",&path,None).unwrap()["delay"].as_u64().is_some(),"names with spaces, plus and slash must resolve through real API");
    let selected_before=client.api("GET","/proxies/ATLAS",None).unwrap()["now"].clone();
    let verified=crate::resilient_selection::verify(&client.client(),&settings,&Default::default(),&[&first,&second]);
    assert_eq!(verified["candidate"],name,"{verified}");assert_eq!(verified["results"][0]["checks"].as_array().unwrap().len(),4);
    reject.store(true,Ordering::SeqCst);
    let display = crate::latency::display_probe(&client.client(), name, &second, 10000);
    assert_eq!(display.status,"error","Unexpected HTTP status must never certify latency: {display:?}");
    assert_eq!(display.delay,None);
    assert_eq!(display.evidence["errorKind"],"unexpected_response");
    assert_eq!(display.attempts,1);
    let missing = crate::latency::display_probe(&client.client(), "missing + /", &first, 10000);
    assert_eq!(missing.status,"error","404 is a controller error, not a server timeout");
    let mut batch_names: Vec<String> = (0..12).map(|i|format!("missing {i}")).collect();
    batch_names.push(name.into());
    let batch = crate::latency::display_batch_at(client.client(), &batch_names, &first, 10000).unwrap();
    assert_eq!(batch.as_object().unwrap().len(),13);
    assert_eq!(batch[name]["status"],"ok","failed members must not hide a working node in a later batch slot");
    assert_eq!(batch["missing 0"]["status"],"error");
    let rejected=crate::resilient_selection::verify(&client.client(),&settings,&Default::default(),&[&first,&second]);
    assert_eq!(rejected["candidate"],name,"one failed control must not condemn a working VPN node: {rejected}");
    assert!(rejected["results"][0]["checks"].as_array().unwrap().iter().any(|c|c["result"]["error"].is_string()));
    fail_all.store(true,Ordering::SeqCst);
    let failed=crate::resilient_selection::verify_names(&client.client(),&[name.into()],&[&first,&second]);
    assert!(failed["candidate"].is_null(),"two failed controls cannot release quarantine: {failed}");
    let mut quarantine=crate::resilient_selection::Recovery::default();
    quarantine.propose_for_test(failed);
    quarantine.tick(client.client(),&settings);
    assert_eq!(quarantine.quarantined_count(),1);
    fail_all.store(false,Ordering::SeqCst);
    let repaired=crate::resilient_selection::verify_names(&client.client(),&[name.into()],&[&first,&second]);
    assert_eq!(repaired["candidate"],name,"recovered node must pass both series: {repaired}");
    quarantine.propose_for_test(repaired);
    quarantine.tick(client.client(),&settings);
    assert_eq!(quarantine.quarantined_count(),0,"only confirmed recheck releases quarantine");
    assert_eq!(client.api("GET","/proxies/ATLAS",None).unwrap()["now"],selected_before,"worker must not mutate selector");
    let mut recovery=crate::resilient_selection::Recovery::default();
    let mut automatic=settings.clone();automatic.selected="AUTO".into();
    client.select("AUTO").unwrap();
    recovery.propose_for_test(verified.clone());
    recovery.tick(client.client(),&automatic);
    assert_eq!(client.api("GET","/proxies/ATLAS",None).unwrap()["now"],"AUTO","service keeps the selected group");
    assert_eq!(client.api("GET","/proxies/AUTO",None).unwrap()["now"],name,"service commits the verified group member");
    recovery.propose_for_test(verified);
    recovery.invalidate();client.select("AUTO").unwrap();
    recovery.tick(client.client(),&automatic);
    assert_eq!(client.api("GET","/proxies/ATLAS",None).unwrap()["now"],"AUTO","stale verification cannot overwrite a newer selection");
    done.store(true,Ordering::SeqCst);worker.join().unwrap();
    for mut c in [client,server] {c.stop().unwrap();let dir=c.directory.clone();drop(c);std::fs::remove_dir_all(dir).unwrap();}
}

#[test]
fn real_core_dns_evidence_distinguishes_nxdomain_from_servfail() {
    let dns=std::net::UdpSocket::bind("127.0.0.1:0").unwrap();dns.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
    let address=dns.local_addr().unwrap();let done=Arc::new(AtomicBool::new(false));let worker_done=done.clone();
    let worker=thread::spawn(move || {
        while !worker_done.load(Ordering::SeqCst) {
            let mut packet=[0;4096];
            if let Ok((size,peer))=dns.recv_from(&mut packet) {
                let missing=packet.windows(7).any(|w|w==b"missing");
                let mut response=packet[..size].to_vec();
                response[2]=0x81;response[3]=if missing {0x83}else {0x82};response[6..12].fill(0);
                let _=dns.send_to(&response,peer);
            }
        }
    });
    let mut core=isolated_core();
    let config=json!({"external-controller":format!("127.0.0.1:{}",core.ports[1]),"secret":core.secret,
        "dns":{"enable":true,"listen":format!("127.0.0.1:{}",core.ports[2]),"nameserver":[format!("udp://{address}")],"default-nameserver":["127.0.0.1"],"enhanced-mode":"fake-ip"},
        "rules":["MATCH,DIRECT"]});
    let path=core.directory.join("dns-evidence.yaml");std::fs::write(&path,serde_yaml::to_string(&config).unwrap()).unwrap();
    let child=core.command().arg("-d").arg(&core.directory).arg("-f").arg(path).spawn().unwrap();
    core.job=Some(crate::job::Job::attach(&child).unwrap());core.child=Some(child);
    let deadline=Instant::now()+Duration::from_secs(5);
    while core.api("GET","/version",None).is_err() {assert!(Instant::now()<deadline);thread::sleep(Duration::from_millis(20));}
    core.logs.lock().unwrap().push_back("[TCP] dial DIRECT --> missing.invalid:443 error: dns resolve failed".into());
    let evidence=crate::support_probes::upstream_dns(&core.client());
    let missing=evidence["results"].as_array().unwrap().iter().find(|v|v["name"]=="missing.invalid").unwrap();
    assert_eq!(missing["classification"],"NXDOMAIN","{evidence}");
    assert!(evidence["results"].as_array().unwrap().iter().any(|v|v["classification"] == "SERVFAIL"),"{evidence}; {:?}",core.client().logs());
    done.store(true,Ordering::SeqCst);worker.join().unwrap();core.stop().unwrap();let dir=core.directory.clone();drop(core);std::fs::remove_dir_all(dir).unwrap();
}
