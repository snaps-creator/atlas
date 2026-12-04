use super::*;
use std::{os::windows::io::AsRawHandle, time::Instant};
use windows_sys::Win32::{
    Foundation::{FILETIME, HANDLE},
    System::Threading::{GetCurrentProcess, GetProcessTimes},
};

#[repr(C)]
#[derive(Default)]
struct Memory {
    size: u32,
    faults: u32,
    peak: usize,
    working: usize,
    remaining: [usize; 6],
}
#[link(name = "kernel32")]
extern "system" {
    fn K32GetProcessMemoryInfo(process: HANDLE, counters: *mut Memory, length: u32) -> i32;
}
fn resources(handle: HANDLE) -> (f64, f64) {
    unsafe {
        let mut times: [FILETIME; 4] = std::mem::zeroed();
        let [a, b, k, u] = &mut times;
        assert_ne!(GetProcessTimes(handle, a, b, k, u), 0);
        let ticks = |v: &FILETIME| (u64::from(v.dwHighDateTime) << 32) | u64::from(v.dwLowDateTime);
        let mut memory = Memory {
            size: std::mem::size_of::<Memory>() as u32,
            ..Memory::default()
        };
        assert_ne!(K32GetProcessMemoryInfo(handle, &mut memory, memory.size), 0);
        (
            (ticks(k) + ticks(u)) as f64 / 10_000.,
            memory.working as f64 / 1048576.,
        )
    }
}

// Explicit long-running laboratory exercise. The same controller, selection
// state and isolated child process stay alive for the entire observation.
#[test]
#[ignore]
fn continuous_core_soak() {
    use windows_sys::Win32::System::Threading::{GetProcessHandleCount, GetProcessIoCounters, IO_COUNTERS};

    let seconds = std::env::var("ATLAS_AUDIT_SOAK_SECONDS").unwrap().parse::<u64>().unwrap();
    assert!((4..=72 * 3600).contains(&seconds));
    let active = Socks::new();
    let reserve = Socks::new();
    let origin = Origin::new();
    let alternate = Origin::new();
    let mut s = settings(vec![active.node("primary"), reserve.node("reserve")]);
    s.default_route = crate::model::Route::Proxy;
    let fixture = Fixture::new(&s);
    let client = fixture.core.client().with_controls(&origin.url, &alternate.url);
    let body = origin.url.replace("generate_204", "body");
    client.transfer.set_sources(&body, &alternate.url.replace("generate_204", "range"));
    let http = reqwest::blocking::Client::builder().no_proxy()
        .proxy(reqwest::Proxy::all(client.mixed_proxy_url()).unwrap())
        .timeout(Duration::from_secs(6)).build().unwrap();
    let mut recovery = crate::resilient_selection::Recovery::default();
    let child = fixture.core.child.as_ref().unwrap();
    let handle = child.as_raw_handle() as HANDLE;
    let host = unsafe { GetCurrentProcess() };
    let handles = |process| {
        let mut n = 0;
        assert_ne!(unsafe { GetProcessHandleCount(process, &mut n) }, 0);
        n
    };
    let every = Duration::from_secs((seconds / 3).clamp(1, 60));
    let start = Instant::now();
    let mut next = start;
    let mut samples = 0u64;
    let mut first_selection = None;
    loop {
        recovery.tick(client.clone(), &s);
        let elapsed = start.elapsed();
        if Instant::now() >= next || elapsed >= Duration::from_secs(seconds) {
            let selection = client.api("GET", "/proxies/AUTO", None).unwrap()["now"].as_str().unwrap().to_owned();
            assert_eq!(first_selection.get_or_insert_with(|| selection.clone()), &selection);
            let through = if selection == "primary" { &active } else { assert_eq!(selection, "reserve"); &reserve };
            let before = through.hits.load(Ordering::Acquire);
            let at = Instant::now();
            let reply = http.get(&body).send().unwrap().error_for_status().unwrap().bytes().unwrap();
            assert_eq!(reply.len(), crate::transfer_probe::BODY);
            assert!(through.hits.load(Ordering::Acquire) > before);
            let (core_cpu_ms, core_mb) = resources(handle);
            let (host_cpu_ms, host_mb) = resources(host);
            let mut io: IO_COUNTERS = unsafe { std::mem::zeroed() };
            assert_ne!(unsafe { GetProcessIoCounters(handle, &mut io) }, 0);
            samples += 1;
            println!("SOAK_SAMPLE {}", json!({
                "elapsedSeconds":elapsed.as_secs_f64(), "sample":samples,"corePid":child.id(),
                "selected":selection,"phase":recovery.status()["phase"],"bodyBytes":reply.len(),
                "bodyMs":at.elapsed().as_secs_f64()*1000., "coreWorkingMiB":core_mb,
                "coreCpuMs":core_cpu_ms, "coreHandles":handles(handle), "harnessWorkingMiB":host_mb,
                "harnessCpuMs":host_cpu_ms, "harnessHandles":handles(host),
                "coreReadBytesAllIo":io.ReadTransferCount,"coreWriteBytesAllIo":io.WriteTransferCount,
                "originRequests":origin.hits.load(Ordering::Acquire)+alternate.hits.load(Ordering::Acquire)
            }));
            next = Instant::now() + every;
        }
        if elapsed >= Duration::from_secs(seconds) { break; }
        thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(recovery.status()["phase"], "CONNECTED_HEALTHY");
    println!("SOAK_COMPLETE {}", json!({"seconds":seconds,"samples":samples}));
}

#[test]
#[ignore]
fn compare_stalled_recovery_for_small_and_large_pools() {
    let origin = Origin::new();
    let other = Origin::new();
    for count in [4, 400] {
        let failed = Socks::new();
        let reserve = Socks::new();
        let mut nodes = vec![failed.node("stalled")];
        nodes.extend((1..count).map(|index| reserve.node(&format!("reserve-{index}"))));
        let mut s = settings(nodes);
        s.auto_search_ping_ms = 1;
        let fixture = Fixture::new(&s);
        let client = fixture.core.client().with_controls(&origin.url, &other.url);
        client.transfer.set_sources(
            &origin.url.replace("generate_204", "body"),
            &other.url.replace("generate_204", "range"),
        );
        failed.mode.store(4, Ordering::Release);
        for control in [&origin.url, &other.url] {
            assert_eq!(
                display_probe(&client, "stalled", control, 1500).status,
                "ok"
            );
            assert!(client.tunnel_responds_at(control, 1500));
        }
        assert_eq!(
            client.api("GET", "/proxies/AUTO", None).unwrap()["now"],
            "stalled"
        );
        let mut recovery = crate::resilient_selection::Recovery::default();
        let at = Instant::now();
        loop {
            recovery.tick(client.clone(), &s);
            if recovery.status()["phase"] == "CONNECTED_HEALTHY" {
                break;
            }
            assert!(
                at.elapsed() < Duration::from_secs(25),
                "{:?}",
                recovery.status()
            );
            thread::sleep(Duration::from_millis(35));
        }
        assert_ne!(
            client.api("GET", "/proxies/AUTO", None).unwrap()["now"],
            "stalled"
        );
        println!(
            "TRANSFER_REPAIR {}",
            json!({"profiles":count,"beforeLegacyChecksPassing":2,"afterMs":at.elapsed().as_millis()})
        );
    }
}
// Time through the normal mixed proxy from a recorded timeout to a complete user response.
#[test]
#[ignore]
fn first_user_transfer_after_timeout() {
    let origin=Origin::new();
    let other=Origin::new();
    for count in [4,400] {
        for warm in [false,true] {
            let failed=Socks::new();
            let reserve=Socks::new();
            let mut nodes=vec![failed.node("active")];
            nodes.extend((1..count).map(|n|reserve.node(&format!("reserve-{n}"))));
            let mut s=settings(nodes);
            s.default_route=crate::model::Route::Proxy;
            let fixture=Fixture::new(&s);
            let client=fixture.core.client().with_controls(&origin.url,&other.url);
            let body=origin.url.replace("generate_204","body");
            client.transfer.set_sources(&body,&other.url.replace("generate_204","range"));
            let proxy=reqwest::blocking::Client::builder().no_proxy().proxy(reqwest::Proxy::all(client.mixed_proxy_url()).unwrap())
                .timeout(Duration::from_secs(3)).build().unwrap();
            let mut recovery=crate::resilient_selection::Recovery::default();
            let deadline=Instant::now()+Duration::from_secs(20);
            let body_count=||origin.probe_body_bytes.load(Ordering::Relaxed)+other.probe_body_bytes.load(Ordering::Relaxed);
            let start_bytes=body_count();
            if warm {
                while !recovery.status()["standby"].is_string() {
                    recovery.tick(client.clone(),&s);
                    assert!(Instant::now()<deadline,"standby not confirmed: {:?}",recovery.status());
                    thread::sleep(Duration::from_millis(100));
                }
            }
            let prepared_bytes=body_count()-start_bytes;
            failed.mode.store(1,Ordering::Release);
            let timeout=display_probe(&client,"active",crate::latency::DISPLAY_URL,250);
            assert_eq!(timeout.status,"unreachable","{:?}",timeout.error);
            let at=Instant::now();
            loop {
                thread::sleep(Duration::from_millis(100));
                recovery.tick(client.clone(),&s);
                if client.api("GET","/proxies/AUTO",None).unwrap()["now"]!="active" {break;}
                assert!(at.elapsed()<Duration::from_secs(25),"{:?}",recovery.status());
            }
            let before=reserve.hits.load(Ordering::Acquire);
            let bytes=proxy.get(&body).send().unwrap().error_for_status().unwrap().bytes().unwrap();
            assert_eq!(bytes.len(),crate::transfer_probe::BODY);
            assert!(reserve.hits.load(Ordering::Acquire)>before);
            let first_body_ms = at.elapsed().as_millis();
            let bytes_at_first = body_count()-start_bytes-prepared_bytes;
            while recovery.status()["phase"] != "CONNECTED_HEALTHY" {
                assert!(at.elapsed() < Duration::from_secs(25), "{:?}", recovery.status());
                recovery.tick(client.clone(), &s);
                if recovery.status()["phase"] != "CONNECTED_HEALTHY" {
                    thread::sleep(Duration::from_millis(100));
                }
            }
            println!("FIRST_USER_BODY {}",json!({"profiles":count,"warm":warm,"ms":first_body_ms,"bytes":bytes.len(),
                "healthyProbeBytes":prepared_bytes,"recoveryProbeBytes":bytes_at_first,
                "confirmedMs":at.elapsed().as_millis(),"probeBytesByConfirmation":body_count()-start_bytes-prepared_bytes}));
        }
    }
}
// Explicit local benchmark. Both arms use the shipped binary, identical origins,
// full production settings, and isolated loopback ports. The fixture replaces WFP.
#[test]
#[ignore]
fn compare_transfer_service_costs() {
    let origin = Origin::new();
    let other = Origin::new();
    let ordinary = Socks::new();
    for count in [4, 400] {
        for repeat in 0..5 {
            for after in [repeat % 2 == 1, repeat % 2 == 0] {
                let mut settings = settings(
                    (0..count)
                        .map(|n| ordinary.node(&format!("profile-{n}")))
                        .collect(),
                );
                settings.default_route = crate::model::Route::Proxy;
                let directory = std::env::temp_dir()
                    .join(format!("atlas-transfer-bench-{}", uuid::Uuid::new_v4()));
                std::fs::create_dir_all(&directory).unwrap();
                let mut core = Core::new(
                    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("resources/Atlas.Core.exe"),
                    directory.clone(),
                );
                core.use_ephemeral_ports().unwrap();
                if !after {
                    core.client().transfer.disable_for_baseline();
                }
                let start = Instant::now();
                core.start(&settings).unwrap();
                let fixture = Fixture { core, directory };
                let client = fixture.core.client().with_controls(&origin.url, &other.url);
                let body = origin.url.replace("generate_204", "body");
                let range = other.url.replace("generate_204", "range");
                client.transfer.set_sources(&body, &range);
                let core_ms = start.elapsed().as_secs_f64() * 1000.;
                let core_handle = fixture.core.child.as_ref().unwrap().as_raw_handle() as HANDLE;
                let parent = unsafe { GetCurrentProcess() };
                let before_cpu = resources(parent).0 + resources(core_handle).0;
                let body_before=origin.probe_body_bytes.load(Ordering::Relaxed)+other.probe_body_bytes.load(Ordering::Relaxed);
                let count_before =
                    origin.hits.load(Ordering::Relaxed) + other.hits.load(Ordering::Relaxed);
                if after {
                    crate::broker::protected_start(&client, &fixture.directory, &settings).unwrap();
                } else {
                    crate::broker::confirm_route(
                        &client,
                        &fixture.directory,
                        &settings,
                        &[&origin.url, &other.url],
                    )
                    .unwrap();
                }
                let proxy = reqwest::blocking::Client::builder()
                    .no_proxy()
                    .proxy(reqwest::Proxy::all(client.mixed_proxy_url()).unwrap())
                    .timeout(Duration::from_secs(12))
                    .build()
                    .unwrap();
                let mut recovery = crate::resilient_selection::Recovery::default();
                if after {
                    recovery.tick(client.clone(), &settings);
                }
                let before_hits = ordinary.hits.load(Ordering::Relaxed);
                let first = proxy.get(&body).send().unwrap();
                assert_eq!(first.bytes().unwrap().len(), crate::transfer_probe::BODY);
                assert!(ordinary.hits.load(Ordering::Relaxed) > before_hits);
                let first_ms = start.elapsed().as_secs_f64() * 1000.;
                if after {
                    while recovery.status()["phase"] != "CONNECTED_HEALTHY" {
                        recovery.tick(client.clone(), &settings);
                        thread::sleep(Duration::from_millis(5));
                        assert!(
                            start.elapsed() < Duration::from_secs(12),
                            "{:?}",
                            client.logs()
                        );
                    }
                } else {
                    assert_eq!(
                        display_probe(&client, "profile-0", &origin.url, 1500).status,
                        "ok"
                    );
                    assert!(client.tunnel_responds_at(&origin.url, 1500));
                }
                let confirmed = start.elapsed().as_secs_f64() * 1000.;
                let requests = origin.hits.load(Ordering::Relaxed)
                    + other.hits.load(Ordering::Relaxed)
                    - count_before
                    - 1;
                let checked_bytes=origin.probe_body_bytes.load(Ordering::Relaxed)+other.probe_body_bytes.load(Ordering::Relaxed)-body_before;
                let short_burst = || {
                    let at = Instant::now();
                    for _ in 0..3 {
                        let reply = proxy.get(origin.url.replace("generate_204", "bulk")).send().unwrap();
                        assert_eq!(reply.bytes().unwrap().len(), 8 * 1024 * 1024);
                    }
                    24. * 1048576. * 8. / at.elapsed().as_secs_f64() / 1e6
                };
                let mbps = short_burst();
                let (app_cpu, app_mem) = resources(parent);
                let (core_cpu, core_mem) = resources(core_handle);
                // The new path admits users earlier. Compare steady transfer
                // at the same core age and avoid buffering the body in the harness.
                thread::sleep(Duration::from_secs(2).saturating_sub(start.elapsed()));
                let warm_burst_mbps=short_burst();
                let warm_time=Instant::now();
                let copied=proxy.get(origin.url.replace("generate_204","bulk-long")).send().unwrap()
                    .copy_to(&mut std::io::sink()).unwrap();
                assert_eq!(copied,128*1024*1024);
                let steady_mbps=copied as f64*8./warm_time.elapsed().as_secs_f64()/1e6;
                println!(
                    "TRANSFER_BENCH {}",
                    json!({"profiles":count,"after":after,"repeat":repeat,"coreMs":core_ms,
                    "firstMs":first_ms,"confirmationMs":confirmed,"controlRequests":requests,"controlBodyBytes":checked_bytes,
                    "mbps":mbps,"warmBurstMbps":warm_burst_mbps,"steadyMbps":steady_mbps,"coreWorkingMiB":core_mem,"testHostWorkingMiB":app_mem,"cpuMs":core_cpu+app_cpu-before_cpu})
                );
            }
        }
    }
}

// Measure from failure of an already healthy path. No synthetic timeout,
// UI polling, forced scheduler tick or backdated evidence is injected.
fn elapsed_from_actual_failure(mode: &str, fault: usize, limit: Duration) {
    let primary = Socks::new();
    let reserve = Socks::new();
    let origin = Origin::new();
    let alternate = Origin::new();
    let mut s = settings(vec![primary.node("primary"), reserve.node("reserve")]);
    s.selected = mode.into();
    s.default_route = crate::model::Route::Proxy;
    let fixture = Fixture::new(&s);
    let client = fixture.core.client().with_controls(&origin.url, &alternate.url);
    let body = origin.url.replace("generate_204", "body");
    client.transfer.set_sources(&body, &alternate.url.replace("generate_204","range"));
    let mut recovery = crate::resilient_selection::Recovery::default();
    let deadline = Instant::now()+Duration::from_secs(10);
    while recovery.status()["standby"]!="reserve" {
        recovery.tick(client.clone(),&s);
        assert!(Instant::now()<deadline, "reserve preparation: {:?}",recovery.status());
        thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(recovery.status()["confirmedNode"],"primary");
    let http=reqwest::blocking::Client::builder().no_proxy().proxy(reqwest::Proxy::all(client.mixed_proxy_url()).unwrap())
        .timeout(Duration::from_secs(3)).build().unwrap();
    let start=Instant::now();
    primary.mode.store(fault,Ordering::Release);
    let mut first_body = None;
    loop {
        recovery.tick(client.clone(),&s);
        assert!(start.elapsed()<limit, "{mode} fault {fault}: {:?}",recovery.status());
        if first_body.is_none() && client.api("GET",&format!("/proxies/{mode}"),None).unwrap()["now"]=="reserve" {
            let before = reserve.hits.load(Ordering::Acquire);
            let response=http.get(&body).send().unwrap().error_for_status().unwrap().bytes().unwrap();
            assert_eq!(response.len(),crate::transfer_probe::BODY);
            assert!(reserve.hits.load(Ordering::Acquire)>before);
            first_body=Some(start.elapsed());
        }
        if first_body.is_some() && recovery.status()["confirmedNode"]=="reserve" {break;}
        thread::sleep(Duration::from_millis(100));
    }
    println!("ACTUAL_OUTAGE mode={mode} fault={fault} firstBodyMs={} confirmedMs={}",first_body.unwrap().as_millis(),start.elapsed().as_millis());
}
#[test]
#[ignore="Real elapsed time on isolated loopback; rerun for monitoring cadence changes"]
fn auto_recovers_after_handshake_dies_without_a_display_test() {
    elapsed_from_actual_failure("AUTO",1,Duration::from_secs(25));
}
#[test]
#[ignore="Real elapsed time across freshness window on isolated loopback"]
fn failover_recovers_after_body_stalls_without_a_display_test() {
    elapsed_from_actual_failure("FAILOVER",4,Duration::from_secs(50));
}
#[test]
#[ignore="Real elapsed time on isolated loopback; rerun for monitoring cadence changes"]
fn failover_recovers_after_handshake_dies_without_a_display_test() {
    elapsed_from_actual_failure("FAILOVER",1,Duration::from_secs(25));
}
#[test]
#[ignore="Real elapsed time across freshness window on isolated loopback"]
fn auto_recovers_after_body_stalls_without_a_display_test() {
    elapsed_from_actual_failure("AUTO",4,Duration::from_secs(50));
}
