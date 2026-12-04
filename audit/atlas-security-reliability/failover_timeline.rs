//! Opt-in wall-clock measurement using the production service tick and the shipped core.
//! Starts a new process per case. No production binary contains these hooks.
use super::*;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

struct Trace { start: Instant, events: Vec<Value> }
static ACTIVE: AtomicBool = AtomicBool::new(false);
static TRACE: OnceLock<Mutex<Option<Trace>>> = OnceLock::new();

fn mark(kind: &str, details: Value) {
    if !ACTIVE.load(Ordering::Acquire) { return; }
    let mut guard = TRACE.get().unwrap().lock().unwrap();
    if let Some(trace) = guard.as_mut() {
        trace.events.push(json!({"us":trace.start.elapsed().as_micros(),"kind":kind,"data":details}));
    }
}
pub(crate) fn observe_event(event: &Value) {
    if !ACTIVE.load(Ordering::Relaxed) { return; }
    let kind = event["kind"].as_str().unwrap_or("");
    if matches!(kind, "ProbeStarted"|"ProbeTimeout"|"ProbeCompleted"|"active_node_confirmation"|
        "path_transfer_sample"|"active_node_sample"|"ActiveConnectionDegraded"|"recovery_started"|
        "CandidateSelected"|"SwitchStarted"|"SwitchSucceeded"|"RecoverySucceeded"|
        "RecoveryRetryScheduled"|"active_monitor_error") {
        mark(kind, json!({"node":event["name"],"proof":event["measurement"],"ok":event["success"],
            "alive":event["responded"],"probeId":event["probeId"],"elapsedMs":event["elapsedMs"]}));
    }
}

// Dedicated user origin allows us to record when the reserve's new TCP connection
// reached the destination independently of headers and the first application block.
fn user_origin() -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let worker = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        mark("user_origin_accept", Value::Null);
        socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            let mut c = [0];
            socket.read_exact(&mut c).unwrap();
            request.push(c[0]);
            assert!(request.len() < 8192);
        }
        thread::sleep(Duration::from_millis(20));
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            crate::transfer_probe::BODY).unwrap();
        socket.write_all(&vec![0x5a; crate::transfer_probe::BODY]).unwrap();
    });
    (format!("http://{addr}/user"), worker)
}

#[test]
#[ignore = "Phase II monotonic timeline. Run one scenario per isolated process."]
fn measured_failover_timeline() {
    let mode = std::env::var("ATLAS_AB_MODE").unwrap();
    assert!(matches!(mode.as_str(), "AUTO"|"FAILOVER"));
    let fault = std::env::var("ATLAS_AB_FAULT").unwrap();
    assert!(matches!(fault.as_str(), "known"|"cold_stall"|"established_stall"|"established_hard"));
    let count:usize = std::env::var("ATLAS_AB_COUNT").unwrap().parse().unwrap();
    assert!([4,400].contains(&count));
    let warm = std::env::var("ATLAS_AB_WARM").unwrap()=="1";
    let primary=Socks::new();
    let reserve=Socks::new();
    let controls=[Origin::new(), Origin::new()];
    let mut nodes=vec![primary.node("active")];
    nodes.extend((1..count).map(|n| reserve.node(&format!("reserve-{n}"))));
    let mut settings=settings(nodes);
    settings.selected=mode.clone();
    settings.default_route=crate::model::Route::Proxy;
    let fixture=Fixture::new(&settings);
    let client=fixture.core.client().with_controls(&controls[0].url,&controls[1].url);
    client.transfer.set_sources(&controls[0].url.replace("generate_204","body"),
        &controls[1].url.replace("generate_204","range"));
    let mut recovery=crate::resilient_selection::Recovery::default();
    if warm {
        let deadline=Instant::now()+Duration::from_secs(20);
        while !recovery.status()["standby"].is_string(){
            recovery.tick(client.clone(),&settings);
            assert!(Instant::now()<deadline,"reserve did not settle");
            thread::sleep(Duration::from_millis(100));
        }
        assert_eq!(recovery.status()["confirmedNode"],"active");
    }
    let proxy=reqwest::blocking::Client::builder().no_proxy().proxy(reqwest::Proxy::all(client.mixed_proxy_url()).unwrap())
        .timeout(Duration::from_secs(3)).build().unwrap();
    let (url,user)=user_origin();
    let start=Instant::now();
    *TRACE.get_or_init(|| Mutex::new(None)).lock().unwrap()=Some(Trace{start,events:Vec::new()});
    ACTIVE.store(true,Ordering::Release);
    primary.mode.store(if fault.ends_with("stall"){4}else{1},Ordering::Release);
    mark("fault_injected",Value::Null);
    if fault=="known" {
        let display=display_probe(&client,"active",crate::latency::DISPLAY_URL,250);
        assert_eq!(display.status,"unreachable");
        mark("display_recorded",Value::Null);
        thread::sleep(Duration::from_millis(100));
    }
    let mut delivered=false;
    let mut first_tick=true;
    loop {
        assert!(start.elapsed()<Duration::from_secs(60),"{:?}",recovery.status());
        if first_tick {mark("first_tick",Value::Null); first_tick=false;}
        recovery.tick(client.clone(),&settings);
        let selected=client.api("GET",&format!("/proxies/{mode}"),None).unwrap()["now"].clone();
        if !delivered && selected!="active" {
            let before=reserve.hits.load(Ordering::Acquire);
            mark("user_request",Value::Null);
            let mut response=proxy.get(&url).send().unwrap().error_for_status().unwrap();
            mark("user_headers",Value::Null);
            let mut first=[0u8;8192];
            let n=response.read(&mut first).unwrap();
            assert!(n>0 && first[..n].iter().all(|b|*b==0x5a));
            mark("user_first_block",json!({"bytes":n}));
            let mut body=Vec::new();response.read_to_end(&mut body).unwrap();
            assert_eq!(body.len()+n,crate::transfer_probe::BODY);
            assert!(body.iter().all(|b|*b==0x5a));
            assert!(reserve.hits.load(Ordering::Acquire)>before);
            mark("user_full_body",json!({"bytes":body.len()+n}));
            delivered=true;
        }
        if delivered && recovery.status()["confirmedNode"]==selected {
            mark("confirmation_observed",selected);
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    user.join().unwrap();
    ACTIVE.store(false,Ordering::Release);
    let timeline=TRACE.get().unwrap().lock().unwrap().take().unwrap();
    println!("AB_TIMELINE {}",json!({"mode":mode,"fault":fault,"profiles":count,"warm":warm,"events":timeline.events}));
}

#[test]
fn display_timeout_and_one_bad_control_keep_the_working_route() {
    for bad in 0..2 {
        let primary = Socks::new();
        let reserve = Socks::new();
        let origins = [Origin::new(), Origin::new()];
        let mut s=settings(vec![primary.node("active"),reserve.node("reserve")]);
        s.default_route=crate::model::Route::Proxy;
        let f=Fixture::new(&s);
        let client=f.core.client().with_controls(&origins[0].url,&origins[1].url);
        client.transfer.set_sources(&origins[0].url.replace("generate_204","body"),
            &origins[1].url.replace("generate_204","range"));
        // Induce a real recorded timeout, then restore the relay before the
        // service runs. Exactly one independent control endpoint remains bad.
        primary.mode.store(1,Ordering::Release);
        assert_eq!(display_probe(&client,"active",crate::latency::DISPLAY_URL,250).status,"unreachable");
        primary.mode.store(0,Ordering::Release);
        origins[bad].status.store(503,Ordering::Release);
        let mut recovery=crate::resilient_selection::Recovery::default();
        let start=Instant::now();
        loop {
            recovery.tick(client.clone(),&s);
            assert_eq!(client.api("GET","/proxies/AUTO",None).unwrap()["now"],"active");
            if recovery.status()["confirmedNode"]=="active" { break }
            assert!(start.elapsed()<Duration::from_secs(7),"{:?}",recovery.status());
            thread::sleep(Duration::from_millis(20));
        }
        assert!(origins.iter().map(|o|o.probe_body_bytes.load(Ordering::Relaxed)).sum::<usize>()>=crate::transfer_probe::BODY);
    }
}

#[test]
fn successful_primary_control_does_not_wait_for_a_stalled_secondary_control() {
    let primary=Socks::new();
    let reserve=Socks::new();
    let origin=Origin::with_delays("127.0.0.1:0",vec![140]);
    let gate=TcpListener::bind("127.0.0.1:0").unwrap();
    let alternate=format!("http://{}/generate_204",gate.local_addr().unwrap());
    gate.set_nonblocking(true).unwrap();
    let (release, wait)=std::sync::mpsc::channel();
    let accepted=Arc::new(AtomicBool::new(false));
    let accepted_worker=accepted.clone();
    let worker=thread::spawn(move || loop {
        if wait.try_recv().is_ok() {break}
        if let Ok((_connection,_))=gate.accept() {
            accepted_worker.store(true,Ordering::Release);
            let _=wait.recv_timeout(Duration::from_secs(6));
            break
        }
        thread::sleep(Duration::from_millis(5));
    });
    let mut s=settings(vec![primary.node("active"),reserve.node("reserve")]);
    s.auto_search_ping_ms=5000;
    let fixture=Fixture::new(&s);
    let client=fixture.core.client().with_controls(&origin.url,&alternate);
    client.transfer.set_sources(&origin.url.replace("generate_204","body"),&origin.url.replace("generate_204","range"));
    primary.mode.store(1,Ordering::Release);
    assert_eq!(display_probe(&client,"active",crate::latency::DISPLAY_URL,250).status,"unreachable");
    primary.mode.store(0,Ordering::Release);
    let mut recovery=crate::resilient_selection::Recovery::default();
    // The relay keeps the silent control alive for 2 s. A working primary
    // and its full body each take 140 ms. Sample well inside that interval.
    let deadline=Instant::now()+Duration::from_millis(1250);
    while recovery.status()["confirmedNode"]!="active" && Instant::now()<deadline {
        recovery.tick(client.clone(),&s);
        thread::sleep(Duration::from_millis(15));
    }
    let confirmed=recovery.status()["confirmedNode"]=="active";
    let in_flight=accepted.load(Ordering::Acquire);
    let _=release.send(());
    worker.join().unwrap();
    assert!(in_flight,"the independent control must have started for this scenario");
    assert!(confirmed,"a complete verified body on the selected route must settle the timeout while the second control is pending");
}



