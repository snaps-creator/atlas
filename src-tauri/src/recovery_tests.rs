use super::*;
use std::{io::{Read,Write}, net::TcpListener, sync::{Arc,Mutex,atomic::{AtomicBool,Ordering}}};

struct Fixture {
    client: ApiClient, settings: Settings, selected: Arc<Mutex<String>>,
    requests: Arc<Mutex<Vec<String>>>,
    display_status: Arc<std::sync::atomic::AtomicU16>, reject_next_selection: Arc<AtomicBool>,
    traffic: Arc<AtomicBool>, stop: Arc<AtomicBool>, worker: Option<std::thread::JoinHandle<()>>,
}
impl Fixture {
    fn new(fast_delay: u64, traffic_ok: bool) -> Self {
        Self::with_secondary(fast_delay,traffic_ok,None)
    }
    fn with_secondary(fast_delay: u64, traffic_ok: bool, secondary_delay: Option<u64>) -> Self {
        Self::with_delays(200, fast_delay, traffic_ok, secondary_delay)
    }
    fn with_delays(active_delay: u64, fast_delay: u64, traffic_ok: bool, secondary_delay: Option<u64>) -> Self {
        let listener=TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let client=ApiClient::loopback_fixture(listener.local_addr().unwrap().port());
        let selected=Arc::new(Mutex::new("slow".to_owned()));
        let traffic=Arc::new(AtomicBool::new(traffic_ok));
        let stop=Arc::new(AtomicBool::new(false));
        let requests=Arc::new(Mutex::new(Vec::new()));let observed=requests.clone();
        let (selection,healthy,done)=(selected.clone(),traffic.clone(),stop.clone());
        let display_status=Arc::new(std::sync::atomic::AtomicU16::new(200));
        let remote_status=display_status.clone();
        let reject_next_selection=Arc::new(AtomicBool::new(false));
        let reject=reject_next_selection.clone();
        let worker=std::thread::spawn(move || {
            let mut pinned=String::new();
            while !done.load(Ordering::SeqCst) {
                let Ok((mut socket,_))=listener.accept() else { std::thread::sleep(Duration::from_millis(1));continue; };
                socket.set_nonblocking(false).unwrap();
                socket.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let mut input=Vec::new(); let mut buf=[0;4096];
                loop {
                    let n=socket.read(&mut buf).unwrap_or(0); if n==0 {break;} input.extend_from_slice(&buf[..n]);
                    let text=String::from_utf8_lossy(&input);
                    if let Some(end)=text.find("\r\n\r\n") {
                        let length=text[..end].lines().find_map(|l|l.to_ascii_lowercase().strip_prefix("content-length: ").and_then(|v|v.parse::<usize>().ok())).unwrap_or(0);
                        if input.len()>=end+4+length {break;}
                    }
                }
                let request=String::from_utf8_lossy(&input);
                observed.lock().unwrap().push(request.lines().next().unwrap_or("").to_owned());
                let mut code=200;
                if request.starts_with("GET http://fixture.invalid/body") || request.starts_with("GET http://fixture.invalid/range") {
                    if healthy.load(Ordering::SeqCst) {
                        let size=crate::transfer_probe::BODY;
                        let status=if request.contains("/range?") {format!("206 Test\r\nContent-Range: bytes 0-{}/{size}",size-1)} else {"200 Test".into()};
                        let _=write!(socket,"HTTP/1.1 {status}\r\nContent-Length: {size}\r\nConnection: close\r\n\r\n");
                        let _=socket.write_all(&vec![1;size]);
                    } else {
                        let size=crate::transfer_probe::BODY;
                        let status=if request.contains("/range?") {format!("206 Test\r\nContent-Range: bytes 0-{}/{size}",size-1)}else{"200 OK".into()};
                        let _=write!(socket,"HTTP/1.1 {status}\r\nContent-Length: {size}\r\nConnection: close\r\n\r\nshort");
                    }
                    continue;
                }
                let body=if request.starts_with("PUT /proxies/atlas-test-transfer ") {
                    let v:Value=serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
                    pinned=v["name"].as_str().unwrap().into();json!({})
                } else if request.starts_with("GET /proxies/atlas-test-transfer ") {
                    json!({"now":pinned})
                } else if request.starts_with("PUT ") && reject.swap(false,Ordering::SeqCst) {
                    code=503; Value::Null
                } else if request.starts_with("PUT ") {
                    if let Some(body)=request.split("\r\n\r\n").nth(1) {
                        if let Ok(v)=serde_json::from_str::<Value>(body) { *selection.lock().unwrap()=v["name"].as_str().unwrap().into(); }
                    }
                    json!({})
                } else if request.starts_with("GET http://") {
                    code=if healthy.load(Ordering::SeqCst) {204} else {503}; Value::Null
                } else if request.contains("/slow/delay?") && request.contains("url=http%3A") && remote_status.load(Ordering::SeqCst)!=200 {
                    code=remote_status.load(Ordering::SeqCst);Value::Null
                } else if request.contains("/slow/delay?") && request.contains("url=http%3A") && !healthy.load(Ordering::SeqCst) {
                    code=504; Value::Null
                } else if request.contains("/delay?") {
                    json!({"delay":if request.contains("/slow/") {active_delay} else if request.contains("/guarded/") {40}
                        else if request.contains("www.google.com") {secondary_delay.unwrap_or(fast_delay)} else {fast_delay}})
                } else if request.starts_with("GET /proxies/AUTO ") || request.starts_with("GET /proxies/FAILOVER ") {
                    if *selection.lock().unwrap()=="guarded" && !healthy.load(Ordering::SeqCst) {json!({"now":"slow"})} else {json!({"now":*selection.lock().unwrap()})}
                } else {
                    let mut health=json!({"type":"Socks5","alive":true,"extra":{}});
                    for endpoint in crate::latency::ENDPOINTS.into_iter().chain([crate::latency::DISPLAY_URL]) {health["extra"][format!("{endpoint}?atlas_probe=1")]=json!({"alive":true});}
                    let current = selection.lock().unwrap().clone();
                    fixture_proxy_response(&request,json!({"proxies":{"AUTO":{"now":current},"FAILOVER":{"now":current},"slow":health.clone(),"guarded":health.clone(),"fast":health}}))
                };
                let body=if code==204 {String::new()} else {body.to_string()};
                let _=write!(socket,"HTTP/1.1 {code} Test\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}",body.len());
            }
        });
        let mut settings=Settings::default();
        settings.subscriptions.push(crate::model::Subscription {source:Default::default(),options:Default::default(),id:"fixture".into(),name:"fixture".into(),masked_url:String::new(),updated_at:0,error:None,
            servers:vec![json!({"name":"slow","type":"socks5","server":"127.0.0.1","port":1}),json!({"name":"fast","type":"socks5","server":"127.0.0.1","port":2})]});
        // Scenario fixture models real mixed-listener HTTP traffic locally;
        // TLS authentication itself is covered by probe_integration_tests.
        let client=client.with_probe_settings(&settings);
        Self{client,settings,selected,requests,display_status,reject_next_selection,traffic,stop,worker:Some(worker)}
    }
    fn drive(&self, recovery: &mut Recovery, phase: Phase) {
        let deadline=Instant::now()+Duration::from_secs(5);
        while recovery.phase!=phase {
            recovery.tick(self.client.clone(),&self.settings);
            assert!(Instant::now()<deadline,"wanted {phase:?}, got {:?}: {:?}",recovery.phase,self.client.logs());
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}
fn add_guarded(f: &mut Fixture) {
    f.settings.subscriptions[0].servers.push(json!({"name":"guarded","type":"socks5","server":"127.0.0.1","port":3,"atlasRecoveryVariant":"slow"}));
    f.client=f.client.clone().with_probe_settings(&f.settings);
}
#[test] fn ordinary_candidate_wins_without_probing_fragmented_path() {
    let mut f=Fixture::new(60,true);add_guarded(&mut f);
    let report=verify_replacement(&f.client,&f.settings,&HashSet::new(),None,Default::default());
    assert_eq!(report["candidate"],"fast");assert_eq!(report["transportFallback"],false);
    assert!(!f.requests.lock().unwrap().iter().any(|r|r.contains("/guarded/")));
    let requests=f.requests.lock().unwrap();let fast:Vec<_>=requests.iter().filter(|r|r.contains("/fast/delay?")).collect();
    assert_eq!(fast.len(),2);assert!(fast[0].contains("cp.cloudflare.com"));assert!(fast[1].contains("www.google.com"));
}
#[test] fn eligible_display_rtt_accepts_a_working_candidate_with_a_slower_secondary() {
    let f=Fixture::with_secondary(50,true,Some(700));
    let report=verify_replacement(&f.client,&f.settings,&HashSet::new(),None,Default::default());
    assert_eq!(report["candidate"],"fast");assert!(report["error"].is_null());
    assert_eq!(*f.selected.lock().unwrap(),"slow");
    let fast=report["results"].as_array().unwrap().iter().find(|r|r["name"]=="fast").unwrap();
    assert_eq!(fast["controls"][0]["delay"],50);assert_eq!(fast["controls"][1]["delay"],700);
}
#[test] fn fragmented_path_is_verified_after_normal_candidates_and_rolls_back() {
    let mut f=Fixture::new(300,true);add_guarded(&mut f);
    let report=verify_replacement(&f.client,&f.settings,&HashSet::new(),None,Default::default());
    assert_eq!(report["candidate"],"guarded");assert_eq!(report["transportFallback"],true);
    let requests=f.requests.lock().unwrap().clone();
    let guard=requests.iter().position(|r|r.contains("/guarded/delay")).unwrap();
    assert!(requests[..guard].iter().any(|r|r.contains("/slow/delay")));
    assert!(requests[..guard].iter().any(|r|r.contains("/fast/delay")));
    assert_eq!(requests.iter().filter(|r|r.contains("/guarded/delay")).count(),2);
    let mut recovery=Recovery::default();recovery.observed_current=Some("slow".into());
    f.traffic.store(false,Ordering::SeqCst);
    recovery.propose_for_test(report);f.drive(&mut recovery,Phase::RefreshingSubscriptions);
    assert_eq!(*f.selected.lock().unwrap(),"slow");
    assert!(f.client.logs().unwrap().iter().any(|line|line.contains("SwitchFailed")));
}
#[test] fn manual_pin_never_commits_a_pending_fragmented_candidate() {
    let mut f=Fixture::new(300,true);add_guarded(&mut f);f.settings.selected="slow".into();
    let mut r=Recovery::default();r.propose_for_test(json!({"candidate":"guarded","results":[]}));
    r.tick(f.client.clone(),&f.settings);
    assert_eq!(*f.selected.lock().unwrap(),"slow");
    assert!(!f.requests.lock().unwrap().iter().any(|r|r.starts_with("PUT ")));
}
impl Drop for Fixture { fn drop(&mut self) {self.stop.store(true,Ordering::SeqCst);self.worker.take().unwrap().join().unwrap();} }
fn sample(recovery: &mut Recovery, fixture: &Fixture, delay: Option<u64>, alive: bool) {
    let (tx,rx)=mpsc::channel(); tx.send(vec![("slow".into(),delay,alive,DISPLAY_CONTROL,Some(if alive {Outcome::Complete} else {Outcome::Stalled}))]).unwrap();
    recovery.active=Some(Scheduled{rx,generation:recovery.generation});
    recovery.poll_active(&fixture.client,&fixture.settings,Instant::now());
}
#[test] fn active_monitor_runs_every_ten_seconds_and_renews_once_before_expiry() {
    let f=Fixture::with_delays(40,60,true,None);let mut r=Recovery::default();let begin=Instant::now();
    let renewal = BODY_FRESH - Duration::from_millis(probe_timeout(&f.settings));
    let scheduled = [Duration::ZERO, ACTIVE_CHECK_INTERVAL, ACTIVE_CHECK_INTERVAL * 2, renewal, renewal + ACTIVE_CHECK_INTERVAL];
    for offset in scheduled {
        let at=begin+offset;
        if offset != Duration::ZERO {
            let previous = r.last_active;
            r.monitor(f.client.clone(), &f.settings, at - Duration::from_millis(1));
            assert!(r.active.is_none());
            assert_eq!(r.last_active, previous);
        }
        r.monitor(f.client.clone(),&f.settings,at);
        assert_eq!(r.last_active,Some(at));assert!(r.active.is_some());
        r.monitor(f.client.clone(),&f.settings,at+Duration::from_secs(1));
        assert_eq!(r.last_active,Some(at));
        let deadline=Instant::now()+Duration::from_secs(5);
        while r.active.is_some() {
            r.poll_active(&f.client,&f.settings,at);
            assert!(Instant::now()<deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        if offset == renewal { assert_eq!(r.confirmed, Some(("slow".to_owned(), at))); }
    }
    let requests=f.requests.lock().unwrap();
    let probes:Vec<_>=requests.iter().filter(|r|r.contains("/delay?")).collect();
    assert_eq!(probes.len(), scheduled.len(), "Each scheduled visit must issue one short check");
    for (index, request) in probes.iter().enumerate() {
        let host = if index % 2 == 0 { "cp.cloudflare.com" } else { "www.google.com" };
        assert!(request.contains(host));
    }
}
#[test] fn healthy_ticks_do_not_launch_a_second_reserve_or_quarantine_scan() {
    let f=Fixture::new(60,true);let mut r=Recovery::default();let now=Instant::now();
    r.last_active=Some(now);r.last_environment_check=Some(now);
    r.observed_current=Some("slow".into());
    r.blocked.insert(node_key(&f.settings.servers()[1]),Quarantine{probe_after:now,failures:1});
    for _ in 0..100 { r.tick(f.client.clone(),&f.settings); }
    assert!(r.pending.is_none() && r.active.is_none());assert!(!r.needed);
    assert_eq!(*f.selected.lock().unwrap(),"slow");
}
#[test] fn new_display_timeout_rechecks_cached_transfer_before_deciding_to_switch() {
    for traffic_recovers in [false,true] {
        let f=Fixture::new(60,false);
        let mut r=Recovery::default();
        let previous=Instant::now()-Duration::from_secs(45);
        r.observed_current=Some("slow".into());
        r.confirmed=Some(("slow".into(),previous));
        r.last_transfer=Some(("slow".into(),previous,Outcome::Complete));
        let ping=crate::latency::display_probe(&f.client,"slow",crate::latency::DISPLAY_URL,500);
        assert_eq!(ping.status,"unreachable","{ping:?}");
        assert!(f.client.display_timeout_age("slow").is_some());
        assert!(f.client.display_timeout_age("fast").is_none());
        f.traffic.store(traffic_recovers,Ordering::SeqCst);
        r.monitor(f.client.clone(),&f.settings,Instant::now());
        let deadline=Instant::now()+Duration::from_secs(5);
        while r.active.is_some() {
            r.poll_active(&f.client,&f.settings,Instant::now());
            assert!(Instant::now()<deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(f.requests.lock().unwrap().iter().any(|r|r.starts_with("GET http://fixture.invalid/body")));
        assert_eq!(r.samples["slow"].alive,traffic_recovers);
        assert_eq!(r.needed,!traffic_recovers);
    }
}
#[test]
fn display_timeout_and_one_partial_body_do_not_start_a_false_search() {
    let f=Fixture::new(60,false);
    let mut r=Recovery::default();
    f.client.transfer.set_sources("http://fixture.invalid/body","http://fixture.invalid/unavailable");
    let previous=Instant::now()-Duration::from_secs(4);
    r.observed_current=Some("slow".into());
    r.established_node=Some("slow".into());
    r.confirmed=Some(("slow".into(),previous));
    let ping=crate::latency::display_probe(&f.client,"slow",crate::latency::DISPLAY_URL,500);
    assert_eq!(ping.status,"unreachable");
    r.monitor(f.client.clone(),&f.settings,Instant::now());
    let deadline=Instant::now()+Duration::from_secs(5);
    while r.active.is_some() {
        r.poll_active(&f.client,&f.settings,Instant::now());
        assert!(Instant::now()<deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(r.last_transfer.as_ref().unwrap().2,Outcome::ControlUnavailable);
    assert_eq!(r.confirmed.as_ref().unwrap().1,previous);
    assert!(r.samples["slow"].alive);
    assert!(!r.needed);
}
#[test]
fn a_skipped_transfer_is_retried_on_the_next_active_poll() {
    let f=Fixture::new(60,true);
    let mut r=Recovery::default();
    let now=Instant::now();
    r.observed_current=Some("slow".into());
    r.confirmed=Some(("slow".into(),now-BODY_FRESH-ACTIVE_CHECK_INTERVAL));
    r.last_active=Some(now-ACTIVE_CHECK_INTERVAL);
    r.last_transfer=Some(("slow".into(),now-ACTIVE_CHECK_INTERVAL,Outcome::Budget));
    r.monitor(f.client.clone(),&f.settings,now);
    let deadline=Instant::now()+Duration::from_secs(5);
    while r.active.is_some() {
        r.poll_active(&f.client,&f.settings,Instant::now());
        assert!(Instant::now()<deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(r.last_transfer.as_ref().unwrap().2,Outcome::Complete);
    assert_eq!(r.status()["confirmedNode"],"slow");
}
#[test] fn threshold_timeout_and_emergency_priority() {
    let f=Fixture::new(60,true);let mut r=Recovery::default();
    sample(&mut r,&f,Some(80),true);assert!(!r.needed);
    sample(&mut r,&f,Some(150),true);assert!(!r.needed);
    sample(&mut r,&f,Some(200),true);assert!(!r.needed);
    sample(&mut r,&f,Some(200),true);assert!(!r.needed);
    sample(&mut r,&f,Some(200),true);assert!(r.needed);
    r.last_switch=Some(Instant::now());r.retry_at=Some(Instant::now()+Duration::from_secs(100));
    sample(&mut r,&f,None,false);assert_eq!(r.slow_samples,0);assert!(r.retry_at.is_none());
    f.drive(&mut r,Phase::ConnectedHealthy);
}
#[test]
fn lowering_live_threshold_from_150_to_70_rechecks_109_ms_and_switches_only_to_a_verified_candidate() {
    for (mode, candidate_ms, expected) in [("AUTO", 60, "fast"), ("FAILOVER", 60, "fast"), ("AUTO", 85, "slow")] {
        let mut f = Fixture::new(candidate_ms, true);
        let mut old_profile = serde_json::to_value(&f.settings).unwrap();
        old_profile["autoOptimize"] = json!(false);
        old_profile["selected"] = json!(mode);
        f.settings = serde_json::from_value(old_profile).unwrap();
        let mut r = Recovery::default();
        for control in [DISPLAY_CONTROL, 1, DISPLAY_CONTROL, 1, DISPLAY_CONTROL] {
            let (tx, rx) = mpsc::channel();
            tx.send(vec![("slow".into(), Some(109), true, control, Some(Outcome::Complete))]).unwrap();
            r.active = Some(Scheduled { rx, generation: r.generation });
            r.poll_active(&f.client, &f.settings, Instant::now());
        }
        assert!(!r.needed);
        f.settings.auto_search_ping_ms = 70;
        r.latency_policy_changed(&f.settings);
        assert_eq!(r.slow_samples, 3);
        assert!(r.needed);
        r.tick(f.client.clone(), &f.settings);
        f.drive(&mut r, Phase::ConnectedHealthy);
        assert_eq!(*f.selected.lock().unwrap(), expected);
        assert!(f.requests.lock().unwrap().iter().any(|line| line.contains("/fast/delay?")));
    }
}
#[test]
fn both_modes_compare_live_measurements_to_the_configured_inclusive_limit() {
    let mut results = Vec::new();
    for mode in ["AUTO", "FAILOVER"] {
        for (limit, current_ms, candidate_ms, expected) in [
            (70, 81, 0, "fast"), (70, 81, 1, "fast"), (70, 81, 35, "fast"),
            (70, 81, 69, "fast"), (70, 81, 70, "fast"), (70, 81, 71, "slow"),
            (95, 100, 95, "fast"), (95, 100, 96, "slow"), (70, 70, 60, "slow"),
        ] {
            let mut f = Fixture::with_delays(current_ms, candidate_ms, true, None);
            f.settings.auto_search_ping_ms = limit;
            f.settings.selected = mode.into();
            let card = crate::latency::display_probe(&f.client, "slow", crate::latency::DISPLAY_URL, 1000);
            assert_eq!(card.delay, Some(current_ms));
            let mut r = Recovery::default();
            for _ in 0..3 {
                // Advance the scheduler to its next due check without waiting ten real seconds.
                r.last_active = None;
                r.monitor(f.client.clone(), &f.settings, Instant::now());
                let deadline = Instant::now() + Duration::from_secs(4);
                while r.active.is_some() {
                    r.poll_active(&f.client, &f.settings, Instant::now());
                    assert!(Instant::now() < deadline);
                    std::thread::sleep(Duration::from_millis(5));
                }
                assert_eq!(r.status()["active"]["delay"], current_ms);
            }
            assert_eq!(r.needed, current_ms > limit);
            if r.needed {
                r.tick(f.client.clone(), &f.settings);
                f.drive(&mut r, Phase::ConnectedHealthy);
            }
            let selected = f.selected.lock().unwrap().clone();
            println!("PING_LIMIT mode={mode} setting={limit} current={current_ms} candidate={candidate_ms} selected={selected}");
            results.push((mode, limit, current_ms, candidate_ms, expected, selected));
        }
    }
    for (mode, limit, current, candidate, expected, selected) in results {
        assert_eq!(selected, expected, "{mode}: setting {limit}, current {current}, candidate {candidate}");
    }
}

#[test] fn replacement_is_confirmed_by_real_proxy_traffic() {
    let f=Fixture::new(60,true);let mut r=Recovery::default();
    for _ in 0..3 {sample(&mut r,&f,Some(200),true);}
    f.drive(&mut r,Phase::Verifying);
    assert_ne!(r.phase,Phase::ConnectedHealthy);
    f.drive(&mut r,Phase::ConnectedHealthy);
    assert_eq!(*f.selected.lock().unwrap(),"fast");
    assert!(f.client.logs().unwrap().iter().any(|line|line.contains("RecoverySucceeded")));
}
#[test] fn broken_tunnel_rolls_back_and_refreshes_once() {
    let f=Fixture::new(60,false);let mut r=Recovery::default();
    sample(&mut r,&f,None,false);
    f.drive(&mut r,Phase::RefreshingSubscriptions);
    assert_eq!(*f.selected.lock().unwrap(),"slow");
    assert!(!f.client.logs().unwrap().iter().any(|line|line.contains("RecoverySucceeded")));
    let id=r.operation.clone().unwrap();
    let ticket=r.refresh_ticket.clone().unwrap();
    // Establish the failed active path before backoff. A first new timeout
    // after a previously healthy sample is intentionally allowed to preempt it;
    // this assertion covers repeated evidence of the same failure.
    sample(&mut r,&f,None,false);
    assert!(r.refresh_finished(&ticket,false,&f.client));
    f.drive(&mut r,Phase::WaitingRetry);
    assert_eq!(f.client.logs().unwrap().iter().filter(|line|line.contains("SubscriptionRefreshStarted")).count(),1);
    assert!(!r.refresh_finished(&ticket,true,&f.client));
    for _ in 0..10 { sample(&mut r,&f,None,false);r.tick(f.client.clone(),&f.settings); }
    assert_eq!(r.operation.as_deref(),Some(id.as_str()));
    assert_eq!(r.phase,Phase::WaitingRetry);
}
#[test] fn refresh_rescan_can_recover_and_manual_selection_cancels_old_operation() {
    let f=Fixture::new(60,false);let mut r=Recovery::default();
    sample(&mut r,&f,None,false);f.drive(&mut r,Phase::RefreshingSubscriptions);
    let ticket=r.refresh_ticket.clone().unwrap();
    r.configuration_changed();
    f.traffic.store(true,Ordering::SeqCst);
    assert!(r.refresh_finished(&ticket,true,&f.client));
    f.drive(&mut r,Phase::ConnectedHealthy);
    r.invalidate();assert!(!r.refresh_finished(&ticket,true,&f.client));
    assert_eq!(r.phase,Phase::Disconnected);
}
#[test] fn no_candidate_above_threshold_can_replace_current_path() {
    let f=Fixture::new(300,true);let mut r=Recovery::default();
    for _ in 0..3 {sample(&mut r,&f,Some(200),true);}f.drive(&mut r,Phase::ConnectedHealthy);
    assert_eq!(*f.selected.lock().unwrap(),"slow");
}
#[test] fn cached_reserve_can_recover_while_subscription_download_is_pending() {
    let f=Fixture::new(60,false);let mut r=Recovery::default();
    sample(&mut r,&f,None,false);
    f.drive(&mut r,Phase::RefreshingSubscriptions);
    let ticket=r.refresh_ticket.clone().unwrap();
    assert!(r.retry_at.unwrap() < r.refresh_deadline.unwrap());
    // The first round also saw the reserve stall. Model the retry after its
    // quarantine expires, while the same subscription fetch is still pending.
    let reserve=f.settings.servers().into_iter().find(|node|node["name"]=="fast").unwrap();
    let until=&mut r.blocked.get_mut(&node_key(&reserve)).unwrap().probe_after;
    assert!(*until < r.refresh_deadline.unwrap());
    *until=Instant::now();
    f.traffic.store(true,Ordering::SeqCst);
    r.retry_at=Some(Instant::now());
    f.drive(&mut r,Phase::ConnectedHealthy);
    assert_eq!(*f.selected.lock().unwrap(),"fast");
    assert!(!r.refresh_finished(&ticket,true,&f.client));
}
#[test] fn bounded_backoff_and_legacy_settings_defaults() {
    let p=crate::model::RecoveryPolicy::default();
    assert_eq!((1..=7).map(|n|p.retry_delay(n)).collect::<Vec<_>>(),vec![10,20,40,80,160,300,300]);
    let mut legacy=serde_json::to_value(Settings::default()).unwrap();legacy.as_object_mut().unwrap().remove("recoveryPolicy");
    assert_eq!(serde_json::from_value::<Settings>(legacy).unwrap().recovery_policy,p);
    let mut settings=Settings::default();assert_eq!(probe_timeout(&settings),1500);
    settings.auto_search_ping_ms=5000;assert!(probe_timeout(&settings)>5000);
}
#[test] fn later_refresh_uses_new_ticket_and_rejects_late_completion() {
    let f=Fixture::new(300,true);let mut r=Recovery::default();
    let now=Instant::now();let policy=crate::model::RecoveryPolicy::default();
    r.operation=Some("same-incident".into());
    r.exhausted(&f.client,now,&policy);
    let first=r.refresh_ticket.clone().unwrap();
    assert!(r.refresh_finished(&first,false,&f.client));
    r.exhausted(&f.client,now,&policy);assert_eq!(r.phase,Phase::WaitingRetry);
    r.refreshed=false;
    r.exhausted(&f.client,now+Duration::from_secs(policy.refresh_interval_seconds),&policy);
    let second=r.refresh_ticket.clone().unwrap();assert_ne!(first,second);
    assert!(!r.refresh_finished(&first,true,&f.client));
    assert!(r.refresh_finished(&second,true,&f.client));
}

#[test]
fn healthy_standby_skips_the_cold_search_on_timeout() {
    let f = Fixture::new(45,true);
    let mut r = Recovery::default();
    sample(&mut r,&f,Some(45),true);
    r.last_active=Some(Instant::now());
    let deadline=Instant::now()+Duration::from_secs(5);
    while r.standby.ready.is_none() {
        r.tick(f.client.clone(),&f.settings);
        assert!(Instant::now()<deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(*f.selected.lock().unwrap(),"slow");
    let before=f.requests.lock().unwrap().len();
    let start=Instant::now();
    sample(&mut r,&f,None,false);
    f.drive(&mut r,Phase::ConnectedHealthy);
    assert_eq!(*f.selected.lock().unwrap(),"fast");
    let requests=f.requests.lock().unwrap().clone();
    let handoff=requests[before..].iter().position(|r|r.starts_with("PUT /proxies/AUTO ")).expect("selector switched");
    assert!(!requests[before..before+handoff].iter().any(|r|r.contains("/delay?") || r.contains("fixture.invalid/body") || r.contains("fixture.invalid/range")));
    println!("WARM_SELECTOR_MS {}",start.elapsed().as_millis());
    r.network_changed();
    assert!(r.standby.ready.is_none());
}

#[test]
fn a_cached_standby_that_lost_transfer_is_not_reported_healthy_after_handoff() {
    let f = Fixture::new(45, true);
    let mut recovery = Recovery::default();
    sample(&mut recovery, &f, Some(45), true);
    recovery.last_active = Some(Instant::now());
    let deadline = Instant::now() + Duration::from_secs(5);
    while recovery.standby.ready.is_none() {
        recovery.tick(f.client.clone(), &f.settings);
        assert!(Instant::now() < deadline, "reserve preparation timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
    f.traffic.store(false, Ordering::Release);
    sample(&mut recovery, &f, None, false);
    loop {
        recovery.tick(f.client.clone(), &f.settings);
        if *f.selected.lock().unwrap() == "fast" && recovery.verification.is_none() {
            break;
        }
        assert!(Instant::now() < deadline, "selector handoff timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_ne!(recovery.phase, Phase::ConnectedHealthy);
    assert!(recovery.confirmed.is_none());
    assert!(!f.client.logs().unwrap().iter().any(|line| line.contains("RecoverySucceeded")));
}

#[test]
fn display_transport_error_challenges_recent_body_once_in_both_automatic_modes_and_manual() {
    for mode in ["AUTO", "FAILOVER", "slow"] {
        for (http_status, working) in [(503, true), (504, true), (503, false)] {
            let mut f = Fixture::new(60, working);
            f.settings.selected = mode.into();
            let mut r = Recovery::default();
            sample(&mut r, &f, Some(45), true);
            r.last_active = Some(Instant::now());
            if working { r.standby.ready=Some(("fast".into(),Instant::now())); }
            f.display_status.store(http_status, Ordering::SeqCst);
            let display = crate::latency::display_probe(&f.client, "slow", crate::latency::DISPLAY_URL, 500);
            assert_eq!(display.status, if http_status==504 {"unreachable"} else {"error"});
            let deadline = Instant::now()+Duration::from_secs(3);
            loop {
                r.tick(f.client.clone(), &f.settings);
                if r.last_display_error.is_some() && r.active.is_none() {break;}
                assert!(Instant::now()<deadline,"missed fresh display error in {mode}");
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(f.requests.lock().unwrap().iter().any(|line| line.contains("fixture.invalid/body") || line.contains("fixture.invalid/range")));
            assert_eq!(r.samples["slow"].alive,working);
            if working {
                assert_eq!(r.phase,Phase::ConnectedHealthy);
                assert_eq!(*f.selected.lock().unwrap(),"slow");
                r.tick(f.client.clone(), &f.settings);
                assert!(r.active.is_none(), "same error must not reschedule probes");
            } else if mode=="slow" {
                assert_eq!(r.phase,Phase::Degraded);
                assert_eq!(*f.selected.lock().unwrap(),"slow");
            } else {
                assert!(r.operation.is_some());
            }
        }
    }
}

#[test]
fn an_optimization_cooldown_keeps_monitoring_for_a_complete_outage() {
    let f = Fixture::new(60, false);
    let mut r = Recovery::default();
    for _ in 0..3 {sample(&mut r,&f,Some(220),true);}
    r.last_switch=Some(Instant::now());
    r.request_path_check();
    let deadline=Instant::now()+Duration::from_secs(3);
    while r.operation.is_none() {
        r.tick(f.client.clone(),&f.settings);
        assert!(Instant::now()<deadline, "working-path optimization blocked emergency detection");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(r.slow_samples,0);
    assert!(!r.samples["slow"].alive);
}

#[test]
fn selector_rejection_tries_another_candidate_before_refreshing_subscriptions() {
    let mut f = Fixture::new(60, true);
    add_guarded(&mut f);
    let mut r = Recovery::default();
    sample(&mut r, &f, None, false);
    r.operation = Some("test-incident".into());
    // Present an otherwise valid candidate whose PUT is not reflected in /proxies.
    // Route changes are verified by readback; the fixture rejects the first write.
    f.reject_next_selection.store(true, Ordering::SeqCst);
    r.propose_for_test(json!({"candidate":"guarded","results":[]}));
    f.drive(&mut r, Phase::ConnectedHealthy);
    assert_eq!(*f.selected.lock().unwrap(),"fast");
    assert!(!f.client.logs().unwrap().iter().any(|s|s.contains("SubscriptionRefreshStarted")));
}

#[test]
fn restored_primary_completes_recovery_during_backoff_or_subscription_refresh() {
    for phase in [Phase::WaitingRetry,Phase::RefreshingSubscriptions] {
        let f=Fixture::new(60,true);
        let mut r=Recovery::default();
        sample(&mut r,&f,None,false);
        r.operation=Some("outage".into());
        r.phase=phase;
        r.refresh_ticket=Some("outdated-refresh".into());
        r.retry_at=Some(Instant::now()+Duration::from_secs(300));
        r.request_path_check();
        f.drive(&mut r,Phase::ConnectedHealthy);
        assert!(r.operation.is_none() && r.retry_at.is_none());
        assert!(!r.refresh_finished("outdated-refresh",true,&f.client));
        assert_eq!(*f.selected.lock().unwrap(),"slow");
    }
}

#[test]
fn a_failed_path_cancels_an_inflight_latency_only_search() {
    let f=Fixture::new(60,true);
    let mut r=Recovery::default();
    let (send,rx)=mpsc::channel();
    let cancelled=Arc::new(AtomicBool::new(false));
    r.pending=Some(Pending{rx,generation:r.generation,repair_only:false,optimizing:true,cancelled:cancelled.clone()});
    r.operation=Some("started-for-latency".into());
    r.retry_at=Some(Instant::now()+Duration::from_secs(300));
    sample(&mut r,&f,None,false);
    assert!(cancelled.load(Ordering::Acquire) && r.pending.is_none() && r.retry_at.is_none());
    assert!(send.send(json!({"candidate":"old-proposal"})).is_err());
    f.drive(&mut r,Phase::ConnectedHealthy);
    assert_eq!(*f.selected.lock().unwrap(),"fast");
}
