//! Local, deterministic failure fixtures using the shipped Mihomo and Xray.
use crate::{core::Core, latency::display_probe, model::{Settings, Subscription}};
use serde_json::{json, Value};
use std::{io::{Read, Write}, net::{TcpListener,TcpStream}, sync::{Arc,atomic::{AtomicBool,AtomicUsize,Ordering}}, thread, time::Duration, path::PathBuf};

pub(crate) struct Socks {
    pub port:u16,
    pub mode:Arc<AtomicUsize>, // 0 relay, 1 stalled greeting, 2 stalled traffic
    pub hits:Arc<AtomicUsize>,
    stop:Arc<AtomicBool>,
    worker:Option<thread::JoinHandle<()>>,
}
impl Socks {
    pub fn new() -> Self {
        Self::with_loopback_bridge(false)
    }
    fn with_loopback_bridge(bridge_ipv6:bool) -> Self {
        let listener=TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port=listener.local_addr().unwrap().port();
        let mode=Arc::new(AtomicUsize::new(0));let stop=Arc::new(AtomicBool::new(false));let hits=Arc::new(AtomicUsize::new(0));
        let (m,s,h)=(mode.clone(),stop.clone(),hits.clone());
        let worker=thread::spawn(move || {
            let mut workers:Vec<thread::JoinHandle<()>>=Vec::new();
            while !s.load(Ordering::SeqCst) {
                if let Ok((mut socket,_))=listener.accept() {
                    workers.retain(|job| !job.is_finished());
                socket.set_nonblocking(false).unwrap();
                    let mode=m.load(Ordering::SeqCst); h.fetch_add(1,Ordering::SeqCst);
                    workers.push(thread::spawn(move || {
                        let _=socket.set_read_timeout(Some(Duration::from_secs(2)));
                        let _=socket.set_write_timeout(Some(Duration::from_secs(2)));
                        if mode==1 {thread::sleep(Duration::from_millis(700));return;}
                        let _=(||->std::io::Result<()> {
                            let mut greeting=[0;2];socket.read_exact(&mut greeting)?;
                            let mut methods=vec![0;greeting[1] as usize];socket.read_exact(&mut methods)?;
                            socket.write_all(&[5,0])?;
                            let mut request=[0;4];socket.read_exact(&mut request)?;
                            let host=match request[3] {
                                1=>{let mut ip=[0;4];socket.read_exact(&mut ip)?;std::net::Ipv4Addr::from(ip).to_string()},
                                3=>{let mut n=[0];socket.read_exact(&mut n)?;let mut host=vec![0;n[0] as usize];socket.read_exact(&mut host)?;String::from_utf8_lossy(&host).into_owned()},
                                4=>{let mut ip=[0;16];socket.read_exact(&mut ip)?;std::net::Ipv6Addr::from(ip).to_string()},
                                _=>return Ok(()),
                            };
                            let mut port=[0;2];socket.read_exact(&mut port)?;
                            if mode==2 {socket.write_all(&[5,0,0,1,127,0,0,1,0,0])?;thread::sleep(Duration::from_millis(700));return Ok(());}
                            // Fixtures may only forward to loopback.
                            let host=host.trim_matches(['[',']']);
                            if host!="localhost" && !host.parse::<std::net::IpAddr>().is_ok_and(|ip|ip.is_loopback()) {
                                return Ok(());
                            }
                            let port=u16::from_be_bytes(port);
                            let host=if bridge_ipv6 && host=="::1" {"127.0.0.1"} else {host};
                            let mut target=match host.parse::<std::net::IpAddr>() {
                                Ok(ip)=>TcpStream::connect(std::net::SocketAddr::new(ip,port))?,
                                Err(_)=>TcpStream::connect((host,port))?,
                            };
                            target.set_read_timeout(Some(Duration::from_secs(2)))?;
                            socket.write_all(&[5,0,0,1,127,0,0,1,0,0])?;
                            let mut incoming=socket.try_clone()?;let mut outgoing=target.try_clone()?;
                            let upload=thread::spawn(move || {let _=std::io::copy(&mut incoming,&mut outgoing);let _=outgoing.shutdown(std::net::Shutdown::Write);});
                            if mode>=3 {
                                let cap=if mode==3 {8192} else {45056};
                                let copied=std::io::copy(&mut (&mut target).take(cap),&mut socket);
                                if copied.ok()==Some(cap) {thread::sleep(Duration::from_millis(3300));}
                            } else {let _=std::io::copy(&mut target,&mut socket);}
                            let _=socket.shutdown(std::net::Shutdown::Both);let _=upload.join();
                            Ok(())
                        })();
                    }));
                } else {thread::sleep(Duration::from_millis(5));}
            }
            for worker in workers {let _=worker.join();}
        });
        Self{port,mode,hits,stop,worker:Some(worker)}
    }
    pub fn node(&self,name:&str)->Value {json!({"name":name,"type":"socks5","server":"127.0.0.1","port":self.port})}
}
impl Drop for Socks {fn drop(&mut self){self.stop.store(true,Ordering::SeqCst);let _=self.worker.take().unwrap().join();}}
struct Origin {url:String,status:Arc<AtomicUsize>,hits:Arc<AtomicUsize>,probe_body_bytes:Arc<AtomicUsize>,stop:Arc<AtomicBool>,worker:Option<thread::JoinHandle<()>>}
impl Origin {
    fn new()->Self {
        Self::bind("127.0.0.1:0")
    }
    fn bind(addr:&str)->Self {
        Self::with_delays(addr, vec![20])
    }
    fn with_delays(addr:&str, delays_ms:Vec<u64>)->Self {
        assert!(!delays_ms.is_empty());
        let listener=TcpListener::bind(addr).unwrap();listener.set_nonblocking(true).unwrap();
        let url=format!("http://{}/generate_204",listener.local_addr().unwrap());
        let status=Arc::new(AtomicUsize::new(204));let hits=Arc::new(AtomicUsize::new(0));let stop=Arc::new(AtomicBool::new(false));
        let probe_body_bytes=Arc::new(AtomicUsize::new(0));
        let delivered=probe_body_bytes.clone();
        let (code,h,s)=(status.clone(),hits.clone(),stop.clone());
        let worker=thread::spawn(move || while !s.load(Ordering::SeqCst) {
            if let Ok((mut socket,_))=listener.accept() {
                socket.set_nonblocking(false).unwrap();
                socket.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let mut request=[0;4096];
                let size=socket.read(&mut request).unwrap_or(0);
                if size>0 {
                    let request_number = h.fetch_add(1,Ordering::SeqCst);
                    thread::sleep(Duration::from_millis(delays_ms[request_number % delays_ms.len()]));
                    let line=String::from_utf8_lossy(&request[..size]);
                    if line.starts_with("GET /offline") {
                        let _=socket.write_all(b"HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                        continue;
                    }
                    if line.starts_with("GET /bulk-long") {
                        const BLOCK: [u8;65536]=[7;65536];
                        let _=write!(socket,"HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",128*1024*1024);
                        for _ in 0..2048 {if socket.write_all(&BLOCK).is_err(){break;}}
                        continue;
                    }
                    if line.starts_with("GET /body") || line.starts_with("GET /range") || line.starts_with("GET /bulk") {
                        let bytes=if line.starts_with("GET /bulk"){8*1024*1024}else{crate::transfer_probe::BODY};
                        let headers=if line.starts_with("GET /range") {format!("206 OK\r\nContent-Range: bytes 0-{}/{bytes}",bytes-1)} else {"200 OK".into()};
                        let _=write!(socket,"HTTP/1.1 {headers}\r\nContent-Type: application/octet-stream\r\nContent-Length: {bytes}\r\nConnection: close\r\n\r\n");
                        if socket.write_all(&vec![7;bytes]).is_ok() && line.lines().next().is_some_and(|l|l.contains("atlas_transfer=")) {
                            delivered.fetch_add(bytes,Ordering::Relaxed);
                        }
                        continue;
                    }
                    let _=write!(socket,"HTTP/1.1 {} Test\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",code.load(Ordering::SeqCst));
                }
            } else {thread::sleep(Duration::from_millis(5));}
        });Self{url,status,hits,probe_body_bytes,stop,worker:Some(worker)}
    }
}
impl Drop for Origin {fn drop(&mut self){self.stop.store(true,Ordering::SeqCst);let _=self.worker.take().unwrap().join();}}
fn settings(nodes:Vec<Value>)->Settings {
    let mut s=Settings::default();s.mode="system".into();
    s.subscriptions.push(Subscription {source:Default::default(),options:Default::default(),id:"test".into(),name:"test".into(),masked_url:String::new(),updated_at:0,error:None,servers:nodes});s
}
struct Fixture {core:Core,directory:PathBuf}
fn fixture_engine(name: &str) -> PathBuf {
    std::env::var_os("ATLAS_AUDIT_ENGINE_DIR").map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("resources"))
        .join(name)
}
impl Fixture {
    fn new(s:&Settings)->Self {
        let directory=std::env::temp_dir().join(format!("atlas-certified-{}",uuid::Uuid::new_v4()));std::fs::create_dir_all(&directory).unwrap();
        let binary = fixture_engine("Atlas.Core.exe");
        let mut core=Core::new(binary,directory.clone());core.use_ephemeral_ports().unwrap();core.start(s).unwrap();Self{core,directory}
    }
}
impl Drop for Fixture {fn drop(&mut self){self.core.stop().unwrap();std::fs::remove_dir_all(&self.directory).unwrap();}}

#[path="transfer_benchmark.rs"]
mod transfer_benchmark;
#[path="../../audit/atlas-security-reliability/active_flow_cost.rs"]
mod active_flow_cost;
#[path="../../audit/atlas-security-reliability/failover_timeline.rs"]
pub(crate) mod failover_timeline;

#[test]
fn real_core_success_handshake_failure_traffic_timeout_bad_status_and_recovery() {
    let origin=Origin::new();let socks=Socks::new();let stable=Socks::new();
    let fixture=Fixture::new(&settings(vec![socks.node("flaky"),stable.node("stable"),json!({"name":"bypass","type":"direct"})]));
    let client=fixture.core.client();
    for mode in [0,1,2,0,2,0] {
        socks.mode.store(mode,Ordering::SeqCst);
        let hits=origin.hits.load(Ordering::SeqCst);
        let result=display_probe(&client,"flaky",&origin.url,350);
        if mode==0 {assert_eq!(result.status,"ok","{result:?}");assert!(result.delay.unwrap()>=20);assert_eq!(result.evidence["udp"],"untested");}
        else {assert_ne!(result.status,"ok","{result:?}");assert_eq!(result.delay,None);assert_eq!(origin.hits.load(Ordering::SeqCst),hits);}
        assert_eq!(display_probe(&client,"stable",&origin.url,1000).status,"ok");
    }
    assert!(socks.hits.load(Ordering::SeqCst)>=6);
    for status in [200,302,500] {
        origin.status.store(status,Ordering::SeqCst);
        let result=display_probe(&client,"stable",&origin.url,1000);
        assert_eq!(result.delay,None);assert_eq!(result.evidence["errorKind"],"unexpected_response");
    }
    origin.status.store(204,Ordering::SeqCst);
    let before=origin.hits.load(Ordering::SeqCst);
    let bypass=display_probe(&client,"bypass",&origin.url,1000);
    assert_eq!(bypass.evidence["errorKind"],"outbound_unverified");assert_eq!(origin.hits.load(Ordering::SeqCst),before);
    assert_eq!(display_probe(&client,"stable",&origin.url,1000).status,"ok");
    // A real UDP/STUN timeout is independent from this TCP-only relay.
    let sink=std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let udp=std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    udp.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
    udp.send_to(&[0,1,0,0,0x21,0x12,0xa4,0x42,0,0,0,0,0,0,0,0,0,0,0,1],sink.local_addr().unwrap()).unwrap();
    assert!(udp.recv_from(&mut [0;512]).is_err());
    assert_eq!(display_probe(&client,"stable",&origin.url,1000).status,"ok");
}

#[test]
fn automatic_modes_keep_the_working_manual_route_on_entry() {
    let origin=Origin::new();let amsterdam=Socks::new();let reserve=Socks::new();
    let mut s=settings(vec![amsterdam.node("Amsterdam"),reserve.node("reserve")]);
    s.default_route=crate::model::Route::Proxy;
    let fixture=Fixture::new(&s);
    let client=fixture.core.client();
    let selected=|group:&str|client.api("GET",&format!("/proxies/{group}"),None).unwrap()["now"].clone();
    assert_eq!(selected("AUTO"),"Amsterdam");
    assert_eq!(selected("FAILOVER"),"Amsterdam");
    amsterdam.mode.store(1,Ordering::SeqCst);
    assert_ne!(display_probe(&client,"Amsterdam",&origin.url,200).status,"ok");
    let failures=amsterdam.hits.load(Ordering::SeqCst);
    let http=reqwest::blocking::Client::builder().no_proxy()
        .proxy(reqwest::Proxy::all(client.mixed_proxy_url()).unwrap())
        .timeout(Duration::from_secs(2)).pool_max_idle_per_host(0).build().unwrap();
    for mode in ["reserve","AUTO","FAILOVER"] {
        let before=reserve.hits.load(Ordering::SeqCst);
        fixture.core.select(mode).unwrap();
        assert_eq!(selected("ATLAS"),mode);
        if mode!="reserve" {assert_eq!(selected(mode),"reserve");}
        assert_eq!(http.get(&origin.url).send().unwrap().status().as_u16(),204);
        assert!(reserve.hits.load(Ordering::SeqCst)>before);
        assert_eq!(amsterdam.hits.load(Ordering::SeqCst),failures);
    }
}

#[test]
fn transfer_pinned_real_core_stalls_at_different_offsets_and_recovers_autonomously() {
    use crate::transfer_probe::Outcome;
    let origin=Origin::new();let other=Origin::new();
    let broken=Socks::new();let good=Socks::new();
    let mut s=settings(vec![broken.node("broken"),good.node("reserve")]);
    s.auto_search_ping_ms=1;
    let fixture=Fixture::new(&s);
    let client=fixture.core.client().with_controls(&origin.url,&other.url);
    let body=origin.url.replace("generate_204","body");
    let range=other.url.replace("generate_204","range");
    client.transfer.set_sources(&body,&range);
    let config:Value=serde_yaml::from_slice(&std::fs::read(fixture.directory.join("candidate.yaml")).unwrap()).unwrap();
    let listener=&config["listeners"][0];
    assert_eq!(listener["listen"],"127.0.0.1");
    let anonymous=reqwest::blocking::Client::builder().no_proxy().proxy(reqwest::Proxy::all(
        format!("http://127.0.0.1:{}",listener["port"].as_u64().unwrap())).unwrap()).build().unwrap();
    assert_eq!(anonymous.get(&body).send().unwrap().status().as_u16(),407);
    let selected=||client.api("GET","/proxies/AUTO",None).unwrap()["now"].clone();
    assert_eq!(selected(),"broken");
    let stop=AtomicBool::new(false);
    let before=good.hits.load(Ordering::Acquire);
    assert_eq!(client.transfer.check(&client,"reserve",&stop,0),Outcome::Complete,"{:?}",client.logs());
    assert!(good.hits.load(Ordering::Acquire)>before);
    assert_eq!(broken.hits.load(Ordering::Acquire),0);assert_eq!(selected(),"broken");
    client.transfer.set_sources("http://127.0.0.1:1/down",&range);
    assert_eq!(client.transfer.check(&client,"reserve",&stop,0),Outcome::Complete);
    client.transfer.set_sources(&body,&range);
    broken.mode.store(3,Ordering::Release);
    assert_eq!(display_probe(&client,"broken",&origin.url,1500).status,"ok");
    assert_eq!(client.transfer.check(&client,"broken",&stop,0),Outcome::Stalled);
    let direct=reqwest::blocking::Client::builder().no_proxy().proxy(reqwest::Proxy::all(client.mixed_proxy_url()).unwrap()).build().unwrap();
    assert_eq!(direct.get(&body).send().unwrap().bytes().unwrap().len(),crate::transfer_probe::BODY);
    assert_eq!(selected(),"broken");
    broken.mode.store(4,Ordering::Release);
    let mut recovery=crate::resilient_selection::Recovery::default();
    let start=std::time::Instant::now();
    loop {
        recovery.tick(client.clone(),&s);
        if recovery.status()["phase"]=="CONNECTED_HEALTHY" && selected()=="reserve" {break;}
        assert!(start.elapsed()<Duration::from_secs(25),"{:?} {:?}",recovery.status(),client.logs());
        thread::sleep(Duration::from_millis(30));
    }
    let log=client.logs().unwrap();
    for offset in [8192,45056] {
        assert!(log.iter().filter_map(|l|serde_json::from_str::<Value>(l.strip_prefix("ATLAS_EVENT ")?).ok())
            .any(|v|v["measurement"]["outcome"]=="stalled" && v["measurement"]["bytes"].as_u64().is_some_and(|b|b<offset && b>offset-512)));
    }
    println!("automatic_recovery_ms={}",start.elapsed().as_millis());
    for _ in 0..10 {recovery.tick(client.clone(),&s);}
    assert_eq!(selected(),"reserve");
}

#[test]
fn transfer_control_outage_keeps_selection_and_cancel_releases_single_slot() {
    use crate::transfer_probe::Outcome;
    let origin=Origin::new();let independent=Origin::new();let one=Socks::new();let two=Socks::new();
    let mut s=settings(vec![one.node("current"),two.node("other")]);
    let fixture=Fixture::new(&s);let client=fixture.core.client().with_controls(&origin.url,&origin.url);
    client.transfer.set_sources(&origin.url.replace("generate_204","offline"),&independent.url.replace("generate_204","offline"));
    let mut recovery=crate::resilient_selection::Recovery::default();
    let at=std::time::Instant::now();
    loop {
        recovery.tick(client.clone(),&s);
        if recovery.status()["transfer"]=="control_unavailable" {break;}
        assert!(at.elapsed()<Duration::from_secs(5),"{:?}",client.logs());thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(recovery.status()["phase"],"TRANSFER_PENDING");
    assert_eq!(client.api("GET","/proxies/AUTO",None).unwrap()["now"],"current");
    let calls=origin.hits.load(Ordering::Relaxed);
    for _ in 0..20 {recovery.tick(client.clone(),&s);}
    assert_eq!(origin.hits.load(Ordering::Relaxed),calls);
    client.transfer.set_sources(&origin.url.replace("generate_204","body"),&origin.url.replace("generate_204","range"));
    two.mode.store(3,Ordering::Release);
    let flag=Arc::new(AtomicBool::new(false));let cancel=flag.clone();let worker=client.clone();
    let job=thread::spawn(move||worker.transfer.check(&worker,"other",&cancel,0));
    let start=std::time::Instant::now();
    while two.hits.load(Ordering::Relaxed)==0 {assert!(start.elapsed()<Duration::from_secs(4));thread::sleep(Duration::from_millis(10));}
    assert_eq!(client.transfer.check(&client,"current",&flag,0),Outcome::Budget);
    flag.store(true,Ordering::Release);
    assert_eq!(job.join().unwrap(),Outcome::Cancelled);assert!(start.elapsed()<Duration::from_secs(2));
    s.routing_mode=crate::model::RoutingMode::Direct;
    recovery.network_changed();recovery.tick(client.clone(),&s);
    assert_eq!(recovery.status()["transfer"],Value::Null);
    assert_eq!(client.api("GET","/proxies/AUTO",None).unwrap()["now"],"current");
}

#[test]
fn transfer_v4_v6_no_leak_with_offline_subscription_and_no_working_reserve() {
    use crate::model::{Route,Rule,RuleGroup};
    let ipv4=Origin::new();let ipv6=Origin::new();let direct=Origin::bind("127.0.0.2:0");
    let blocked=Origin::bind("127.0.0.3:0");
    // The application and actual core use an IPv6 destination. Only the test
    // SOCKS exit bridges ::1 to the IPv4 origin, allowing a host with IPv6 blocked.
    let v6_url=ipv6.url.replace("127.0.0.1","[::1]");
    let one=Socks::with_loopback_bridge(true);let two=Socks::with_loopback_bridge(true);
    let mut s=settings(vec![one.node("one"),two.node("two")]);
    s.dns.ipv6=true;
    s.subscriptions[0].error=Some("Subscription endpoint offline".into());
    for (kind,value,route) in [("IP-CIDR","127.0.0.2/32",Route::Direct),("IP-CIDR","127.0.0.3/32",Route::Block),
        ("IP-CIDR","127.0.0.1/32",Route::Proxy),("IP-CIDR6","::1/128",Route::Proxy)] {
        s.groups.push(RuleGroup{id:value.into(),name:value.into(),description:String::new(),enabled:true,route,
            rules:vec![Rule{kind:kind.into(),value:value.into(),no_resolve:kind.starts_with("IP-")}]});
    }
    let fixture=Fixture::new(&s);let client=fixture.core.client();
    crate::broker::protected_start(&client,&fixture.directory,&s).unwrap();
    let http=reqwest::blocking::Client::builder().no_proxy().proxy(reqwest::Proxy::all(client.mixed_proxy_url()).unwrap())
        .timeout(Duration::from_secs(3)).build().unwrap();
    let ok=|url:&str|http.get(url).send().is_ok_and(|r|r.status().as_u16()==204);
    assert_eq!(reqwest::blocking::Client::builder().no_proxy().build().unwrap().get(&blocked.url).send().unwrap().status().as_u16(),204);
    assert!(ok(&ipv4.url));
    let v6=http.get(&v6_url).send().map(|r|(r.status().as_u16(),r.text().unwrap_or_default()));
    assert!(matches!(v6,Ok((204,_))),"IPv6 {v6:?}, SOCKS hits {}, origin hits {}, logs {:?}",one.hits.load(Ordering::SeqCst),ipv6.hits.load(Ordering::SeqCst),client.logs());
    assert!(one.hits.load(Ordering::SeqCst)>=2);
    one.mode.store(2,Ordering::Release);two.mode.store(2,Ordering::Release);
    for node in ["one","two"] {
        client.api("PUT","/proxies/AUTO",Some(json!({"name":node}))).unwrap();
        let before=(ipv4.hits.load(Ordering::Acquire),ipv6.hits.load(Ordering::Acquire));
        assert!(!ok(&ipv4.url));assert!(!ok(&v6_url));assert!(!ok(&blocked.url));assert_eq!(blocked.hits.load(Ordering::Acquire),1);
        assert_eq!(before,(ipv4.hits.load(Ordering::Acquire),ipv6.hits.load(Ordering::Acquire)));
        assert!(ok(&direct.url));
    }
}

#[test]
fn real_core_303_metric_excludes_first_request_setup_time() {
    let listener=TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint=format!("http://127.0.0.1:{}/generate_204",listener.local_addr().unwrap().port());
    let origin=thread::spawn(move || {
        let deadline=std::time::Instant::now()+Duration::from_secs(10);
        let mut hits=0;
        for _ in 0..2 {
            let mut socket=loop {
                if let Ok((socket,_))=listener.accept() {break socket;}
                assert!(std::time::Instant::now()<deadline,"missing probe connection");
                thread::sleep(Duration::from_millis(5));
            };
            socket.set_nonblocking(false).unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            for request in 0..2 {
                let mut bytes=Vec::new();let mut buf=[0;1024];
                while !bytes.windows(4).any(|w|w==b"\r\n\r\n") {
                    let n=socket.read(&mut buf).unwrap_or(0);if n==0 {break;}
                    bytes.extend_from_slice(&buf[..n]);
                }
                if bytes.is_empty() {break;}
                hits+=1;
                thread::sleep(Duration::from_millis(if request==0 {450} else {25}));
                socket.write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: keep-alive\r\n\r\n").unwrap();
            }
        }
        hits
    });
    let relay=Socks::new();let fixture=Fixture::new(&settings(vec![relay.node("warm")]));
    let client=fixture.core.client();
    let warm=display_probe(&client,"warm",&endpoint,2000);
    let path=fixture.directory.join("candidate.yaml");
    let mut config:Value=serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(config["unified-delay"],true);
    config["unified-delay"]=json!(false);
    std::fs::write(&path,serde_yaml::to_string(&config).unwrap()).unwrap();
    client.api("PUT","/configs?force=true",Some(json!({"path":path}))).unwrap();
    let cold=display_probe(&client,"warm",&endpoint,2000);
    assert_eq!(origin.join().unwrap(),3);
    assert_eq!(warm.status,"ok","{warm:?}");assert_eq!(cold.status,"ok","{cold:?}");
    assert!(warm.delay.unwrap()>=20 && warm.delay.unwrap()<300,"{warm:?}");
    assert!(cold.delay.unwrap()>=400,"{cold:?}");
    assert_eq!(crate::latency::DISPLAY_URL,"http://cp.cloudflare.com/generate_204");
    assert_eq!(crate::latency::TUNNEL_URL,"https://cp.cloudflare.com/generate_204");
}

#[test]
fn real_https_204_verified_tls_timeout_and_recovery_through_concrete_proxy() {
    use std::os::windows::process::CommandExt;
    let root=PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_owned();
    let directory=root.join("temp").join(format!("health-https-{}",uuid::Uuid::new_v4()));
    // A clean checkout has no ignored temp directory yet.
    std::fs::create_dir_all(&directory).unwrap();
    let generated=std::process::Command::new("pwsh").creation_flags(0x08000000)
        .args(["-NoProfile","-File"]).arg(root.join("scripts/atlas-health-fixture-cert.ps1"))
        .arg("-Directory").arg(&directory).output().unwrap();
    assert!(generated.status.success(),"{}",String::from_utf8_lossy(&generated.stderr));
    let mut child=std::process::Command::new("node").creation_flags(0x08000000)
        .arg(root.join("scripts/atlas-health-https-fixture.mjs")).arg(&directory).spawn().unwrap();
    let job=crate::job::Job::attach(&child).unwrap();
    let outcome=std::panic::catch_unwind(||{
        let deadline=std::time::Instant::now()+Duration::from_secs(8);
        while !directory.join("ready.json").exists(){assert!(std::time::Instant::now()<deadline);thread::sleep(Duration::from_millis(20));}
        let ready:Value=serde_json::from_slice(&std::fs::read(directory.join("ready.json")).unwrap()).unwrap();
        let endpoint=format!("https://127.0.0.1:{}/generate_204",ready["port"].as_u64().unwrap());
        let socks=Socks::new();let fixture=Fixture::new(&settings(vec![socks.node("https-node")]));
        let client=fixture.core.client();
        // First require actual TLS authentication failure. Never install a CA
        // globally or use skip-cert-verify. Only this disposable core trusts it.
        let untrusted=display_probe(&client,"https-node",&endpoint,1500);
        assert_ne!(untrusted.status,"ok");assert_eq!(untrusted.delay,None);
        let path=fixture.directory.join("candidate.yaml");
        let mut config:Value=serde_yaml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        config["tls"]=json!({"custom-certifactes":[std::fs::read_to_string(directory.join("cert.pem")).unwrap()]});
        std::fs::write(&path,serde_yaml::to_string(&config).unwrap()).unwrap();
        client.api("PUT","/configs?force=true",Some(json!({"path":path}))).unwrap();
        let mut records=Vec::new();
        for mode in [0,1,2,0] {
            socks.mode.store(mode,Ordering::SeqCst);
            let result=display_probe(&client,"https-node",&endpoint,500);
            if mode==0 {assert_eq!(result.status,"ok","{result:?}");assert!(result.delay.unwrap()>=25);}
            else {assert_eq!(result.status,"unreachable","{result:?}");assert_eq!(result.evidence["errorKind"],"timeout");assert_eq!(result.delay,None);}
            records.push(serde_json::to_value(result).unwrap());
        }
        let hits:Value=serde_json::from_slice(&std::fs::read(directory.join("hits.json")).unwrap()).unwrap();
        assert_eq!(hits["hits"],2);assert_eq!(hits["method"],"HEAD");
        assert_eq!(hits["url"],"/generate_204?atlas_probe=1");assert!(hits["tls"].as_str().unwrap().starts_with("TLSv"));
        assert!(socks.hits.load(Ordering::SeqCst)>=5);
        std::fs::write(directory.join("evidence.json"),serde_json::to_vec_pretty(&json!({"untrustedRejected":true,"records":records,"origin":hits})).unwrap()).unwrap();
    });
    crate::process_stop::stop(&mut child,||drop(job),Duration::from_secs(3)).unwrap();
    for name in ["key.pem","cert.pem"] {let _=std::fs::remove_file(directory.join(name));}
    if let Err(error)=outcome {std::panic::resume_unwind(error);}
}

#[test]
fn real_xray_vless_outbound_carries_probe_and_rejects_wrong_credentials() {
    use std::os::windows::process::CommandExt;
    let origin=Origin::new();
    let reservation=TcpListener::bind("127.0.0.1:0").unwrap();let port=reservation.local_addr().unwrap().port();drop(reservation);
    let directory=std::env::temp_dir().join(format!("atlas-xray-origin-{}",uuid::Uuid::new_v4()));std::fs::create_dir(&directory).unwrap();
    let id="7e57438c-bc90-4eb1-a388-372785b9b1a2";
    let config=json!({"log":{"loglevel":"none"},"inbounds":[{"listen":"127.0.0.1","port":port,"protocol":"vless","settings":{"clients":[{"id":id}],"decryption":"none"}}],"outbounds":[{"protocol":"freedom"}]});
    let path=directory.join("server.json");std::fs::write(&path,config.to_string()).unwrap();
    let binary=fixture_engine("Atlas.Xray.exe");
    let mut child=std::process::Command::new(binary).creation_flags(0x08000000).args(["run","-config"]).arg(&path)
        .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
    let job=crate::job::Job::attach(&child).unwrap();
    let outcome=std::panic::catch_unwind(|| {
        let deadline=std::time::Instant::now()+Duration::from_secs(5);
        while TcpStream::connect(("127.0.0.1",port)).is_err() {assert!(std::time::Instant::now()<deadline);thread::sleep(Duration::from_millis(20));}
        let node=crate::xray_config::uri(&format!("vless://{id}@127.0.0.1:{port}?security=none&type=tcp#xray-good")).unwrap().unwrap();
        let mut bad=node.clone();bad["name"]=json!("xray-bad");bad["xray"]["outbounds"][0]["settings"]["vnext"][0]["users"][0]["id"]=json!(uuid::Uuid::new_v4().to_string());
        let full = |mut n:Value,name:&str| {
            n["name"]=json!(name);n["xraySimple"]=json!(false);
            n["xray"]["outbounds"].as_array_mut().unwrap().push(json!({"tag":"direct","protocol":"freedom"}));
            n["xray"]["routing"]=json!({"rules":[{"type":"field","network":"tcp,udp","outboundTag":"direct"}]});n
        };
        let full_good=full(node.clone(),"profile-good");let full_bad=full(bad.clone(),"profile-bad");
        let fixture=Fixture::new(&settings(vec![node,bad,full_good,full_bad]));
        let client=fixture.core.client();let stop=AtomicBool::new(false);
        client.transfer.set_sources(&origin.url.replace("generate_204","body"),&origin.url.replace("generate_204","range"));
        assert_eq!(client.transfer.check(&client,"profile-good",&stop,0),crate::transfer_probe::Outcome::Complete);
        assert_ne!(client.transfer.check(&client,"profile-bad",&stop,0),crate::transfer_probe::Outcome::Complete);
        for _ in 0..3 {
            let ok=display_probe(&fixture.core.client(),"xray-good",&origin.url,1500);
            assert_eq!(ok.status,"ok","{ok:?}");
            let bad=display_probe(&fixture.core.client(),"xray-bad",&origin.url,350);
            assert_ne!(bad.status,"ok");assert!(bad.delay.is_none());
        }
        // The ordinary profile deliberately routes to DIRECT and answers.
        // Certification must bypass those rules and test its concrete VLESS.
        let path=format!("/proxies/profile-bad/delay?timeout=1000&url={}",crate::latency::encode_name(&origin.url));
        assert!(fixture.core.api("GET",&path,None).unwrap()["delay"].as_u64().is_some());
        assert_eq!(display_probe(&fixture.core.client(),"profile-good",&origin.url,1500).status,"ok");
        let bad=display_probe(&fixture.core.client(),"profile-bad",&origin.url,350);
        assert_ne!(bad.status,"ok");assert!(bad.delay.is_none());
        // The pinned health inbound must not rewrite the provider's ordinary
        // routing, even after its dedicated VLESS probe has failed.
        assert!(fixture.core.api("GET",&path,None).unwrap()["delay"].as_u64().is_some());
    });
    crate::process_stop::stop(&mut child,||drop(job),Duration::from_secs(2)).unwrap();std::fs::remove_dir_all(directory).unwrap();
    if let Err(error)=outcome {std::panic::resume_unwind(error);}
}
