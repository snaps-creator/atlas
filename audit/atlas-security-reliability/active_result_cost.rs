//! Time normal result handling on the service thread, with the network worker
//! already finished. No test changes the monotonic clock or a real VPN.
use super::*;
use crate::model::Subscription;

#[test]
fn transfer_renewal_opens_at_the_lead_boundary_once_for_each_proof() {
    let proof = Instant::now();
    let regular = Some(proof + Duration::from_secs(20));
    let due = proof + BODY_FRESH - Duration::from_millis(PROBE_TIMEOUT);
    assert!(!transfer_renewal_due(Some(proof), regular, due - Duration::from_nanos(1), PROBE_TIMEOUT));
    assert!(transfer_renewal_due(Some(proof), regular, due, PROBE_TIMEOUT));
    assert!(!transfer_renewal_due(Some(proof), Some(due), proof + BODY_FRESH, PROBE_TIMEOUT));
    assert!(!transfer_renewal_due(None, regular, due, PROBE_TIMEOUT));
    let mut confirmed = proof;
    for delay in [40, 800, 220, 1450] {
        let next = confirmed + BODY_FRESH - Duration::from_millis(PROBE_TIMEOUT);
        assert!(transfer_renewal_due(Some(confirmed), Some(confirmed), next, PROBE_TIMEOUT));
        let finished = next + Duration::from_millis(delay);
        assert!(finished < confirmed + BODY_FRESH);
        confirmed = finished;
    }
}

#[test]
fn unfinished_or_failed_renewals_never_extend_existing_proof() {
    let settings = Settings::default();
    let client = crate::core::Core::new(Default::default(),Default::default()).client();
    let name = "candidate".to_owned();
    for answer in [None, Some(Outcome::Slow), Some(Outcome::Stalled), Some(Outcome::ControlUnavailable)] {
        let expired = Instant::now() - BODY_FRESH;
        let mut recovery = Recovery::default();
        recovery.observed_current = Some(name.clone());
        recovery.confirmed = Some((name.clone(),expired));
        let (tx,rx) = mpsc::channel();
        recovery.active = Some(Scheduled{rx,generation:recovery.generation});
        recovery.poll_active(&client,&settings,Instant::now());
        assert!(recovery.status()["confirmedNode"].is_null());
        tx.send(vec![(name.clone(),Some(25),true,0,answer)]).unwrap();
        recovery.poll_active(&client,&settings,Instant::now());
        assert!(recovery.status()["confirmedNode"].is_null());
    }
}

#[test]
#[ignore = "Release-build microbenchmark of service-thread active result processing"]
fn measured_cost_of_recording_one_healthy_sample() {
    for count in [4, 400] {
        let mut settings = Settings::default();
        let servers = (0..count).map(|i| json!({
            "type":"xray","name":format!("node-{i}"),
            "xray":{"outbounds":[{"protocol":"vless","tag":"proxy","settings":{"vnext":[
                {"address":"example.invalid","port":443,"users":[{"id":"synthetic","encryption":"none"}]}]},
                "streamSettings":{"network":"tcp","security":"tls","tlsSettings":{"serverName":"example.invalid"}}}]}
        })).collect();
        settings.subscriptions.push(Subscription {id:"fixture".into(),name:"fixture".into(),source:Default::default(),
            options:Default::default(),masked_url:String::new(),updated_at:0,error:None,servers});
        let name = format!("node-{}",count-1);
        let core = crate::core::Core::new(Default::default(),Default::default());
        let client = core.client();
        let mut recovery = Recovery::default();
        for group in 0..8 {
            let mut sample_times = Vec::with_capacity(60);
            for sequence in 0..60 {
                let (tx,rx)=mpsc::channel();
                tx.send(vec![(name.clone(),Some(39),true,sequence%2,Some(Outcome::Complete))]).unwrap();
                recovery.active=Some(Scheduled{rx,generation:recovery.generation});
                let start=Instant::now();
                recovery.poll_active(&client,&settings,start);
                sample_times.push(start.elapsed().as_nanos() as u64);
            }
            assert_eq!(recovery.observed_current.as_ref(),Some(&name));
            assert_eq!(recovery.status()["confirmedNode"],name);
            sample_times.sort_unstable();
            println!("ACTIVE_RESULT_COST {}",json!({"profiles":count,"group":group,"observations":sample_times.len(),
                "medianNs":(sample_times[29]+sample_times[30])/2,"p95Ns":sample_times[56]}));
        }
    }
}
