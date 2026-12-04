//! Explicit audit of the current user's subscribed Xray routes. Never start Mihomo, TUN or the service.
use super::*;
use serde_json::{json, Value};
use std::{
    fs,
    io::{Read, Write},
    path::PathBuf,
    time::{Duration, Instant},
};
const STATUS: &str = "https://cp.cloudflare.com/generate_204";
const TRACE4: &str = "https://1.1.1.1/cdn-cgi/trace";
const TRACE6: &str = "https://[2606:4700:4700::1111]/cdn-cgi/trace";
const DOWNLOAD: &str = "https://speed.cloudflare.com/__down?bytes=1048576";

fn audit_route_key(source: &str, node: &Value) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(format!("{source}\0{}", crate::model::repository::identity(node)).as_bytes()))
}

#[test]
#[ignore = "Read only encrypted local state and identify snapshots matching a completed round"]
fn match_profile_cohort() {
    use std::collections::HashSet;
    let database = PathBuf::from(std::env::var_os("ATLAS_AUDIT_DB").unwrap());
    let reference: Value = serde_json::from_slice(&fs::read(std::env::var_os("ATLAS_AUDIT_REFERENCE").unwrap()).unwrap()).unwrap();
    let expected: HashSet<_> = reference["profiles"].as_array().unwrap().iter()
        .map(|r| r["routeKey"].as_str().unwrap()).collect();
    let connection = Connection::open_with_flags(database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let mut query = connection.prepare("SELECT -1,payload FROM state WHERE id=1 UNION ALL SELECT id,payload FROM backups ORDER BY 1 DESC").unwrap();
    let mut results = Vec::new();
    let destination = std::env::var_os("ATLAS_AUDIT_SEALED_OUTPUT");
    let mut subset = Settings::default();
    subset.dns.ipv6 = reference["clientIpv6"].as_bool().unwrap_or(false);
    let mut recovered = std::collections::BTreeSet::new();
    for record in query.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?))).unwrap() {
        let (id, blob) = record.unwrap();
        let settings = decode_settings(&crypt(&blob, false).unwrap()).unwrap();
        let keys: HashSet<_> = settings.subscriptions.iter().flat_map(|s|
            s.servers.iter().map(|n| audit_route_key(&s.id, n))).collect();
        let matching = keys.iter().filter(|k| expected.contains(k.as_str())).count();
        results.push(json!({"snapshot":id,"total":keys.len(),"matching":matching}));
        if destination.is_some() {
            for mut source in settings.subscriptions {
                source.servers.retain(|node| {
                    let key = audit_route_key(&source.id, node);
                    expected.contains(key.as_str()) && recovered.insert(key)
                });
                if source.servers.is_empty() { continue; }
                if let Some(existing) = subset.subscriptions.iter_mut().find(|s| s.id == source.id) {
                    existing.servers.extend(source.servers);
                } else {
                    source.masked_url.clear();
                    source.error = None;
                    subset.subscriptions.push(source);
                }
            }
        }
    }
    if let Some(destination) = destination {
        assert!(!recovered.is_empty());
        let sealed = crypt(&serde_json::to_vec(&subset).unwrap(), true).unwrap();
        let mut file = fs::OpenOptions::new().create_new(true).write(true).open(destination).unwrap();
        file.write_all(&sealed).unwrap();
        file.sync_all().unwrap();
        println!("RECOVERED {}", json!({"expected":expected.len(),"recovered":recovered}));
    }
    println!("COHORT {}", json!({"expected":expected.len(),"snapshots":results}));
}

fn sample(route: &Value, url: &str) -> Value {
    let Some(port) = route["port"].as_u64().filter(|p| (1..=65535).contains(p)) else {
        return json!({"reason":"local_port"});
    };
    let Some((user, password)) = route["username"].as_str().zip(route["password"].as_str()) else {
        return json!({"reason":"local_auth"});
    };
    if route["server"] != "127.0.0.1"
        || route["type"] != "socks5"
        || ![user, password]
            .iter()
            .all(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return json!({"reason":"unexpected_local_adapter"});
    }
    // Credentials only address the ephemeral local SOCKS worker. Never log URLs from the proxy object.
    let proxy = reqwest::Proxy::all(format!("socks5h://{user}:{password}@127.0.0.1:{port}"))
        .expect("local SOCKS URL");
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .proxy(proxy)
        .use_rustls_tls()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(4))
        .timeout(Duration::from_secs(if url == DOWNLOAD { 25 } else { 6 }))
        .build()
        .expect("audit HTTP client");
    let start = Instant::now();
    let mut response = match client.get(url).header("Accept-Encoding", "identity").send() {
        Ok(r) => r,
        Err(e) => {
            return json!({"reason":if e.is_timeout() {"timeout"} else if e.is_connect() {"connect_or_tls"} else {"request"},
            "totalMs":start.elapsed().as_millis()})
        }
    };
    let elapsed = start.elapsed().as_millis();
    if url == DOWNLOAD {
        let http = response.status().as_u16();
        let mut bytes = 0;
        let mut chunk = [0u8; 16 * 1024];
        let mut first = None;
        let reason = loop {
            if http != 200 { break "http_status"; }
            match response.read(&mut chunk) {
                Ok(0) => break if bytes == 1_048_576 { "complete" } else { "short_body" },
                Ok(n) => {
                    first.get_or_insert_with(|| start.elapsed().as_millis());
                    bytes += n;
                    if bytes > 1_048_576 { break "oversize"; }
                }
                Err(_) => break "read_error",
            }
        };
        return json!({"http":http,"headersMs":elapsed,"firstByteMs":first,"bytes":bytes,
            "totalMs":start.elapsed().as_millis(),"reason":reason});
    }
    let mut body = Vec::new();
    if response.by_ref().take(8193).read_to_end(&mut body).is_err() || body.len() > 8192 {
        return json!({"reason":"invalid_or_incomplete_body","totalMs":start.elapsed().as_millis()});
    }
    let mut row = json!({"http":response.status().as_u16(),"headersMs":elapsed,
        "totalMs":start.elapsed().as_millis(),"bytes":body.len()});
    if url != STATUS && response.status() == 200 {
        let text = String::from_utf8_lossy(&body);
        let ip = text
            .lines()
            .find_map(|s| s.strip_prefix("ip="))
            .and_then(|s| s.parse::<std::net::IpAddr>().ok());
        if let Some(ip) = ip {
            row["exitIp"] = json!(ip);
        }
        let country = text
            .lines()
            .find_map(|s| s.strip_prefix("loc="))
            .filter(|s| s.len() == 2 && s.bytes().all(|b| b.is_ascii_uppercase()));
        if let Some(country) = country {
            row["edgeReportedCountry"] = json!(country);
        }
    }
    row
}

fn protocol(node: &Value) -> &str {
    let outbounds = &node["xray"]["outbounds"];
    let proto = if node["type"] == "xray" {
        let index = crate::probe_state::profile_outbound(&node["xray"])
            .map(|(i, _)| i)
            .unwrap_or(0);
        outbounds[index]["protocol"].as_str()
    } else {
        node["type"].as_str()
    };
    match proto {
        Some(
            p @ ("vless" | "vmess" | "trojan" | "shadowsocks" | "socks" | "wireguard" | "hysteria2"
            | "http" | "ss" | "tuic"),
        ) => p,
        _ => "other",
    }
}

/// Local, read-only description of the measured outbounds. Copy only public
/// transport categories and a recognized city, never arbitrary provider labels.
#[test]
#[ignore = "Explicit read-only inventory of the current user's subscribed profiles"]
fn subscribed_profile_inventory() {
    let file = std::env::var_os("ATLAS_AUDIT_DB").expect("supply source DB");
    let target = std::env::var_os("ATLAS_AUDIT_RESULTS").expect("supply a new output file");
    let store = Store {
        db: Connection::open_with_flags(file, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap(),
    };
    let settings = store.load().unwrap();
    let mut rows = Vec::new();
    for (si, subscription) in settings.subscriptions.iter().enumerate() {
        for (ni, node) in subscription.servers.iter().enumerate() {
            let profile = &node["xray"];
            let outbound = crate::probe_state::profile_outbound(profile)
                .map(|(i, _)| &profile["outbounds"][i]);
            let stream = outbound
                .map(|o| &o["streamSettings"])
                .unwrap_or(&Value::Null);
            let transport = match stream["network"].as_str() {
                Some(
                    value @ ("tcp" | "raw" | "grpc" | "xhttp" | "splithttp" | "ws" | "httpupgrade"
                    | "h2" | "kcp" | "quic"),
                ) => value,
                None => "default",
                _ => "other",
            };
            let security = match stream["security"].as_str() {
                Some(value @ ("tls" | "reality" | "none")) => value,
                None => "unspecified",
                _ => "other",
            };
            let lower = node["name"].as_str().unwrap_or_default().to_lowercase();
            let city = [
                "амстердам",
                "берлин",
                "цирих",
                "цюрих",
                "париж",
                "алматы",
                "лондон",
                "франкфурт",
                "дублин",
                "стокгольм",
                "москва",
                "варшава",
                "будапешт",
                "рим",
                "прага",
                "бухарест",
                "загреб",
                "софия",
                "брюссель",
                "вена",
                "хельсинки",
            ]
            .into_iter()
            .find(|name| lower.contains(name));
            rows.push(
                json!({"id":format!("S{:02}-N{:03}", si+1, ni+1), "protocol":protocol(node),
                "providerLabelCity":city, "stream":transport, "security":security,
                "tlsAllowInsecure":stream["tlsSettings"]["allowInsecure"].as_bool(),
                "simple":node["xraySimple"]==true}),
            );
        }
    }
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)
        .unwrap();
    serde_json::to_writer_pretty(file, &rows).unwrap();
}

#[test]
#[ignore = "Explicit, read-only subscription audit with ephemeral Xray workers and bounded anonymous client requests"]
fn subscribed_routes() {
    let file = PathBuf::from(std::env::var_os("ATLAS_AUDIT_DB").expect("supply source DB"));
    let binary = PathBuf::from(
        std::env::var_os("ATLAS_AUDIT_CORE").expect("supply verified engine directory"),
    );
    let target =
        PathBuf::from(std::env::var_os("ATLAS_AUDIT_RESULTS").expect("supply a new JSON path"));
    assert!(!target.exists(), "choose a new results file");
    let store = Store {
        db: Connection::open_with_flags(file, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("readonly profile"),
    };
    let original = store.load().expect("read current profile via Atlas");
    drop(store);
    let started = crate::model::now();
    let trace = std::env::var("ATLAS_AUDIT_PUBLIC_TRACE").as_deref() == Ok("1");
    let measure_download = std::env::var("ATLAS_AUDIT_PUBLIC_DOWNLOAD").as_deref() == Ok("1");
    let mut rows = Vec::new();
    let mut subset = crate::model::Settings::default();
    subset.dns.ipv6 = original.dns.ipv6;
    // Match Atlas' user-mode offline probe. The optional comparison pins the
    // physical interface like the service does. Neither run starts a TUN.
    let pinned = std::env::var("ATLAS_AUDIT_PIN_INTERFACE").as_deref() == Ok("1");
    subset.mode = if pinned { "tun" } else { "system" }.into();
    let pilot = std::env::var("ATLAS_AUDIT_PILOT").as_deref() == Ok("1");
    let directory =
        std::env::temp_dir().join(format!("atlas-client-audit-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&directory).expect("private scratch");
    'subscriptions: for (si, subscription) in original.subscriptions.iter().enumerate() {
        for (batch_index, nodes) in subscription.servers.chunks(4).enumerate() {
            let mut sub = subscription.clone();
            sub.servers = nodes
                .iter()
                .filter(|n| n["type"] == "xray" && crate::probe_state::validate_route(n).is_ok())
                .cloned()
                .collect();
            subset.subscriptions = vec![sub];
            let setup = Instant::now();
            let logs =
                std::sync::Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new()));
            let runtime = if subset.subscriptions[0].servers.is_empty() {
                None
            } else {
                crate::xray_runtime::Prepared::new(&subset, &binary, &directory)
                    .and_then(|prepared| {
                        let adapters = prepared.settings.servers();
                        prepared
                            .start_logged(logs.clone())
                            .map(|runtime| (runtime, adapters))
                    })
                    .ok()
            };
            let startup_ms = setup.elapsed().as_millis();
            let completed = std::thread::scope(|scope| {
                let mut tasks = Vec::new();
                for (within, node) in nodes.iter().enumerate() {
                    let id = format!("S{:02}-N{:03}", si + 1, batch_index * 4 + within + 1);
                    // The ordinal is for display. Only join rounds when the
                    // subscription and effective outbound are still identical.
                    let route_key = audit_route_key(&subscription.id, node);
                    let adapter = runtime
                        .as_ref()
                        .and_then(|(_, list)| list.iter().find(|p| p["name"] == node["name"]));
                    tasks.push(scope.spawn(move || {
                        let mut row=json!({"id":id,"routeKey":route_key,"protocol":protocol(node),"adapter":if node["type"]=="xray" {"xray"} else {"other"},
                            "status":"BLOCKED","at":crate::model::now(),"batchSetupMs":startup_ms});
                        let eligible=crate::probe_state::validate_route(node).is_ok();
                        if !eligible {row["reason"]=json!("unconfirmed_provider_route"); return row;}
                        let Some(adapter)=adapter else {row["reason"]=json!("adapter_unavailable");return row;};
                        let route=if node["xraySimple"]==true {adapter} else {&adapter["atlas-probe"]};
                        let samples:Vec<_>=(0..2).map(|_|sample(route,STATUS)).collect();
                        let successes=samples.iter().filter(|item|item["http"]==204 && item["bytes"]==0).count();
                        row["status"]=json!(if successes==2 {"PASS"} else if successes==1 {"PARTIALLY VERIFIED"} else {"FAIL"});
                        row["https204"]=json!(samples);
                        if trace {
                            row["trace4"]=json!([sample(route,TRACE4),sample(route,TRACE4)]);
                            row["trace6"]=sample(route,TRACE6);
                        }
                        if measure_download {
                            row["download1MiB"] = sample(route, DOWNLOAD);
                        }
                        row
                    }));
                }
                tasks
                    .into_iter()
                    .map(|t| t.join().unwrap())
                    .collect::<Vec<_>>()
            });
            if let Some((mut engine, _)) = runtime {
                engine.stop().expect("isolated worker shutdown");
            }
            let logs = logs.lock().unwrap();
            let mut diagnostics = std::collections::BTreeMap::new();
            for line in logs.iter() {
                let lower = line.to_ascii_lowercase();
                for token in [
                    "bind",
                    "permission",
                    "denied",
                    "network is unreachable",
                    "timed out",
                    "timeout",
                    "reset",
                    "refused",
                    "failed to dial",
                    "failed to process outbound",
                    "no such host",
                    "wsasend",
                    "wsaconnect",
                    "certificate",
                    "failed to find an available destination",
                ] {
                    if lower.contains(token) {
                        *diagnostics.entry(token).or_insert(0u32) += 1;
                    }
                }
            }
            for mut row in completed {
                row["batchWorkerDiagnostics"] = json!(diagnostics);
                rows.push(row);
            }

            println!("atlas audit profiles {}", rows.len());
            if pilot {
                break 'subscriptions;
            }
        }
    }
    if !pilot {
        assert_eq!(rows.len(), original.servers().len());
    }
    fs::remove_dir(&directory).expect("scratch must be empty after worker cleanup");
    let report = json!({"started":started,"ended":crate::model::now(),"sourceSubscriptions":original.subscriptions.len(),
        "clientIpv6":original.dns.ipv6,"client":"reqwest rustls via SOCKS5h","physicalInterfaceRequested":pinned,"pilot":pilot,"publicTrace":trace,"maxWorkers":4,"profiles":rows});
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)
        .unwrap();
    serde_json::to_writer_pretty(&mut file, &report).unwrap();
    file.write_all(b"\n").unwrap();
}
