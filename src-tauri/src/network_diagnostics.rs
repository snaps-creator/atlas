use crate::{
    core::ApiClient,
    model::{Route, Settings},
};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, SocketAddr, ToSocketAddrs, UdpSocket},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    time::Duration,
};

const DNS_HIJACK_TEST_ADDRESS: &str = "203.0.113.53:53";
const IPV6_TEST_ADDRESS: &str = "[2606:4700:4700::1111]:443";
const VPN_TRANSFER: &str = "Передача через выбранный VPN";

fn check(name: &str, ok: Option<bool>, detail: impl Into<String>) -> Value {
    json!({"name":name,"ok":ok,"detail":detail.into()})
}

fn protection_policy_error(settings: &Settings) -> Option<&'static str> {
    if settings.mode != "tun" {
        return Some("TUN Atlas выключен.");
    }
    if settings.routing_mode == crate::model::RoutingMode::Direct {
        return Some("Прямой режим: трафик идёт без VPN.");
    }
    let has_vpn_route = settings.routing_mode == crate::model::RoutingMode::Global || matches!(settings.default_route, Route::Proxy)
        || settings.groups.iter().any(|group| {
            group.enabled && !group.rules.is_empty() && matches!(group.route, Route::Proxy)
        });
    if !has_vpn_route {
        return Some("Нет активных правил или маршрута через VPN.");
    }
    let encrypted_dns = !settings.dns.servers.is_empty()
        && settings.dns.servers.iter().all(|server| {
            let endpoint = server.split('#').next().unwrap_or(server);
            url::Url::parse(endpoint)
                .ok()
                .is_some_and(|url| matches!(url.scheme(), "https" | "tls"))
        });
    if !encrypted_dns {
        return Some("DNS не зашифрован: используйте DNS over HTTPS или DNS over TLS.");
    }
    None
}

pub(crate) fn summarize_protection(settings: &Settings, checks: &[Value]) -> Value {
    if let Some(detail) = protection_policy_error(settings) {
        return json!({"secure":false,"detail":detail,"checkedAt":crate::model::now()});
    }
    let required = [
        "Ядро",
        "TUN / TCP / IPv4",
        "TUN / IPv6",
        "UDP через TUN",
        "DNS / утечки",
        VPN_TRANSFER,
    ];
    let failed = required.iter().find_map(|name| {
        checks
            .iter()
            .find(|item| item["name"] == **name)
            .filter(|item| item["ok"] == false)
    });
    match failed {
        Some(item) => json!({
            "secure":false,
            "detail":item["detail"].as_str().unwrap_or("Защищённый путь трафика не подтверждён."),
            "checkedAt":crate::model::now()
        }),
        None if required.iter().any(|name| !checks.iter().any(|v| v["name"] == **name && v["ok"] == true)) =>
            json!({"secure":null,"detail":"Недостаточно данных по одному или нескольким проверочным соединениям.","checkedAt":crate::model::now()}),
        None => json!({
            "secure":true,
            "detail":"Подтверждены передача через выбранный VPN, маршруты проверочного трафика и перехват DNS.",
            "checkedAt":crate::model::now()
        }),
    }
}

pub fn protection_status(settings: &Settings) -> Value {
    match protection_policy_error(settings) {
        Some(detail) => json!({"secure":false,"detail":detail,"checkedAt":0}),
        None => json!({"secure":null,"detail":"Проверить трафик можно в разделе «Диагностика».","checkedAt":0}),
    }
}

fn tun(c: &Value) -> bool {
    c["metadata"]["type"]
        .as_str()
        .is_some_and(|kind| kind.eq_ignore_ascii_case("tun"))
}

fn chain_has(c: &Value, name: &str) -> bool {
    c["chains"].as_array().is_some_and(|chains| {
        chains
            .iter()
            .filter_map(Value::as_str)
            .any(|chain| chain.eq_ignore_ascii_case(name))
    })
}

fn routed(c: &Value) -> bool {
    tun(c) && chain_has(c, "ATLAS") && !chain_has(c, "DIRECT") && !chain_has(c, "REJECT")
}

fn follows_route(c: &Value, route: &Route) -> bool {
    match route {
        Route::Proxy => routed(c),
        Route::Direct => tun(c) && chain_has(c, "DIRECT") && !chain_has(c, "REJECT"),
        Route::Block => rejected(c),
    }
}

// The probe is routed by the same rules as other traffic. MATCH is only the
// fallback; e.g. google.com can select ATLAS while the default is DIRECT.
fn configured_route(c: &Value, settings: &Settings) -> Option<Route> {
    match settings.routing_mode {
        crate::model::RoutingMode::Global => return Some(Route::Proxy),
        crate::model::RoutingMode::Direct => return Some(Route::Direct),
        _ => {}
    }
    let kind = c["rule"].as_str()?.replace('-', "").to_uppercase();
    if kind == "MATCH" {
        return Some(settings.default_route.clone());
    }
    let payload = c["rulePayload"].as_str()?;
    settings
        .groups
        .iter()
        .filter(|group| group.enabled)
        .find_map(|group| {
            group
                .rules
                .iter()
                .filter_map(|rule| crate::rules::normalize(rule).ok())
                .find_map(|rule| {
                    let matches = if rule.kind == "PROCESS-DOMAIN" && kind == "AND" {
                        rule.value.split_once('|').is_some_and(|(process, domain)| {
                            payload == format!("((PROCESS-NAME,{process}),(DOMAIN,{domain}))")
                        })
                    } else {
                        let same_kind = rule.kind.replace('-', "") == kind
                            || (rule.kind == "IP-CIDR6" && kind == "IPCIDR");
                        same_kind && rule.value.eq_ignore_ascii_case(payload)
                    };
                    matches.then(|| group.route.clone())
                })
        })
}

fn follows_configured_route(c: &Value, settings: &Settings) -> bool {
    configured_route(c, settings).is_some_and(|route| follows_route(c, &route))
}

fn rejected(c: &Value) -> bool {
    tun(c) && chain_has(c, "REJECT") && !chain_has(c, "DIRECT")
}

fn metadata_port(c: &Value, key: &str) -> Option<u16> {
    c["metadata"][key]
        .as_u64()
        .and_then(|port| u16::try_from(port).ok())
        .or_else(|| {
            c["metadata"][key]
                .as_str()
                .and_then(|port| port.parse().ok())
        })
}

#[derive(Clone, Copy)]
struct ProbeEndpoints {
    local: SocketAddr,
    peer: SocketAddr,
}

impl ProbeEndpoints {
    fn carries_family(self, ipv6: bool) -> bool {
        self.local.ip().to_canonical().is_ipv6() == ipv6 && self.peer.ip().to_canonical().is_ipv6() == ipv6
    }

    fn matches(self, flow: &Value) -> bool {
        self.matches_https(flow, None)
    }

    fn matches_https(self, flow: &Value, fake_host: Option<&str>) -> bool {
        self.matches_flow(flow, "tcp", fake_host)
    }

    fn matches_flow(self, flow: &Value, protocol: &str, fake_host: Option<&str>) -> bool {
        let ip = |key: &str| Some(flow["metadata"][key].as_str()?.parse::<IpAddr>().ok()?.to_canonical());
        // Mihomo removes or replaces destinationIP after translating a fake IP.
        // Only use the authenticated request's hostname for Atlas' own fake pool,
        // with both source fields, the destination port and the core's DNS mode.
        let translated = fake_host.is_some_and(|host|
            matches!(self.peer.ip().to_canonical(), IpAddr::V4(ip) if ip.octets()[..2] == [198, 19])
            && flow["metadata"]["dnsMode"] == "fake-ip"
            && flow["metadata"]["host"].as_str().is_some_and(|value| value.eq_ignore_ascii_case(host)));
        flow["metadata"]["network"].as_str().is_some_and(|value| value.eq_ignore_ascii_case(protocol))
            && ip("sourceIP") == Some(self.local.ip().to_canonical())
            && metadata_port(flow, "sourcePort") == Some(self.local.port())
            && (ip("destinationIP") == Some(self.peer.ip().to_canonical()) || translated)
            && metadata_port(flow, "destinationPort") == Some(self.peer.port())
    }

    fn windows_ipv4_route(self) -> Option<bool> {
        let (IpAddr::V4(source), IpAddr::V4(destination)) = (self.local.ip().to_canonical(), self.peer.ip().to_canonical()) else { return None; };
        crate::network_guard::probe_ipv4_uses_owned_tun(source, destination)
    }
}

// Capture while the probe runs; short-lived flows may disappear after it finishes.
fn observe<T>(client: &ApiClient, operation: impl FnOnce() -> T) -> (T, Vec<Value>) {
    let baseline: HashSet<String> = client
        .api("GET", "/connections", None)
        .ok()
        .and_then(|value| value["connections"].as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|connection| connection["id"].as_str().map(str::to_owned))
        .collect();
    let done = Arc::new(AtomicBool::new(false));
    let entries = Arc::new(Mutex::new(HashMap::new()));
    let stop = done.clone();
    let out = entries.clone();
    let api = client.clone();
    let (ready_tx, ready_rx) = mpsc::sync_channel(1);
    let worker = std::thread::spawn(move || {
        let _ = ready_tx.send(());
        while !stop.load(Ordering::Relaxed) {
            if let Ok(value) = api.api("GET", "/connections", None) {
                if let Some(list) = value["connections"].as_array() {
                    let mut stored = out.lock().unwrap();
                    for connection in list {
                        if let Some(id) = connection["id"].as_str() {
                            if baseline.contains(id) {
                                continue;
                            }
                            stored.insert(id.to_owned(), connection.clone());
                        }
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    });
    let _ = ready_rx.recv_timeout(Duration::from_secs(1));
    let value = operation();
    std::thread::sleep(Duration::from_millis(100));
    done.store(true, Ordering::Relaxed);
    let _ = worker.join();
    let captured = entries.lock().unwrap().values().cloned().collect();
    (value, captured)
}

fn tls_connector() -> Result<tokio_rustls::TlsConnector, ()> {
    use tokio_rustls::rustls;
    let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions().map_err(|_| ())?.with_root_certificates(roots).with_no_client_auth();
    Ok(tokio_rustls::TlsConnector::from(Arc::new(config)))
}

fn https_probe<T: Send + 'static>(host: &'static str, ipv6: bool,
    inspect: impl FnOnce(ProbeEndpoints) -> T + Send + 'static) -> Result<(String, T), ()> {
    use http_body_util::{BodyExt, Empty, Limited};
    use hyper::{body::Bytes, client::conn::http1, Request};
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|_| ())?;
    runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(10), async {
            let targets: Vec<_> = tokio::net::lookup_host((host, 443)).await.map_err(|_| ())?
                .filter(|a| a.ip().to_canonical().is_ipv6() == ipv6).collect();
            let stream = tokio::net::TcpStream::connect(&targets[..]).await.map_err(|_| ())?;
            let endpoints = ProbeEndpoints { local: stream.local_addr().map_err(|_| ())?, peer: stream.peer_addr().map_err(|_| ())? };
            if !endpoints.carries_family(ipv6) { return Err(()); }
            let tls = tls_connector()?.connect(host.try_into().map_err(|_| ())?, stream).await.map_err(|_| ())?;
            // The server is waiting for our request. Its flow cannot vanish
            // because a small HTTP response finished between controller reads.
            let evidence = tokio::task::spawn_blocking(move || inspect(endpoints)).await.map_err(|_| ())?;
            let (mut sender, connection) = http1::handshake(hyper_util::rt::TokioIo::new(tls)).await.map_err(|_| ())?;
            tokio::spawn(connection);
            let request = Request::builder().uri(format!("/?atlas={}", uuid::Uuid::new_v4()))
                .header("Host", host).header("Cache-Control", "no-store")
                .body(Empty::<Bytes>::new()).map_err(|_| ())?;
            let response = sender.send_request(request).await.map_err(|_| ())?;
            if !response.status().is_success() { return Err(()); }
            let body = Limited::new(response.into_body(), 64).collect().await.map_err(|_| ())?.to_bytes();
            Ok((read_ip_body(&body[..])?, evidence))
        }).await.map_err(|_| ())?
    })
}

fn read_ip_body(input: impl std::io::Read) -> Result<String, ()> {
    use std::io::Read;
    let mut text = String::new();
    input.take(65).read_to_string(&mut text).map_err(|_| ())?;
    if text.len() > 64 { return Err(()); }
    text.trim().parse::<IpAddr>().map(|ip| ip.to_string()).map_err(|_| ())
}

// Keep our socket alive through the controller's final observation so its local
// endpoint cannot be reassigned to another connection during attribution.
fn authenticated_tls_probe(target: SocketAddr) -> (bool, Option<std::net::TcpStream>, Option<i32>) {
    use tokio_rustls::rustls;
    let mut held = None;
    let mut connect_error = None;
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
        return (false, None, None);
    };
    let authenticated = runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(8), async {
            let stream = tokio::net::TcpStream::connect(target).await
                .map_err(|err| connect_error = err.raw_os_error()).ok()?.into_std().ok()?;
            held = stream.try_clone().ok();
            let stream = tokio::net::TcpStream::from_std(stream).ok()?;
            let name = rustls::pki_types::ServerName::IpAddress(target.ip().into());
            tls_connector().ok()?.connect(name, stream).await.ok()?;
            Some(())
        }).await.is_ok_and(|result| result.is_some())
    });
    (authenticated, held, connect_error)
}

fn disabled_ipv6_result(connected: bool, source: Option<SocketAddr>, target: SocketAddr, entries: &[Value]) -> Option<bool> {
    if connected { return Some(false); }
    let source = source?;
    let endpoints = ProbeEndpoints { local: source, peer: target };
    let flows: Vec<_> = entries.iter().filter(|flow| endpoints.matches(flow)).collect();
    if flows.iter().any(|flow| !rejected(flow) && !routed(flow)) {
        return Some(false);
    }
    (!flows.is_empty() && flows.iter().all(|flow| rejected(flow))).then_some(true)
}

fn ipv6_block_id(client: &ApiClient) -> Option<u64> {
    client.broker_client()?.call("ipv6_block_id", Value::Null).ok()?.as_u64()
}

fn windows_block_confirmed(error: Option<i32>, before: Option<u64>, after: Option<u64>) -> bool {
    // WSAEACCES, WSAENETUNREACH or WSAEHOSTUNREACH, from connect() itself.
    // A timeout, TLS error, missing permission or replaced filter is inconclusive.
    matches!(error, Some(10013 | 10051 | 10065)) && before.is_some() && before == after
}

fn dns_query() -> Result<(u16, Option<bool>), ()> {
    let socket = UdpSocket::bind("0.0.0.0:0").map_err(|_| ())?;
    let source_port = socket.local_addr().map_err(|_| ())?.port();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|_| ())?;
    // TEST-NET-3 is not a public DNS resolver. A valid response from this
    // destination proves that Atlas intercepted the packet before the Internet.
    socket.connect(DNS_HIJACK_TEST_ADDRESS).map_err(|_| ())?;
    let route = ProbeEndpoints { local: socket.local_addr().map_err(|_| ())?, peer: socket.peer_addr().map_err(|_| ())? };
    let before = route.windows_ipv4_route();
    let id = uuid::Uuid::new_v4();
    let mut query = vec![
        id.as_bytes()[0],
        id.as_bytes()[1],
        1,
        0,
        0,
        1,
        0,
        0,
        0,
        0,
        0,
        0,
    ];
    for label in format!("{}.example.com", id.simple()).split('.') {
        query.push(label.len() as u8);
        query.extend_from_slice(label.as_bytes());
    }
    query.extend_from_slice(&[0, 0, 1, 0, 1]);
    socket.send(&query).map_err(|_| ())?;
    let mut response = [0u8; 4096];
    let size = socket.recv(&mut response).map_err(|_| ())?;
    std::thread::sleep(Duration::from_millis(300));
    if size < query.len() || response[..2] != query[..2] || response[2] & 0x80 == 0
        || response[4..6] != [0, 1] || response[12..query.len()] != query[12..] {
        return Err(());
    }
    let after = route.windows_ipv4_route();
    Ok((source_port, before.filter(|value| Some(*value) == after)))
}

pub fn run(settings: &Settings, client: ApiClient) -> Vec<Value> {
    let session_before = client.recovery_command("status", Value::Null).ok();
    let alive = client.api("GET", "/version", None).is_ok();
    let mut results = vec![check(
        "Ядро",
        Some(alive),
        if alive {
            "Доступно"
        } else {
            "Не запущено"
        },
    )];
    if !alive {
        return results;
    }

    let mut tcp_targets = vec![("TUN / TCP / IPv4", "api4.ipify.org", false)];
    if settings.dns.ipv6 {
        tcp_targets.push(("TUN / IPv6", "api6.ipify.org", true));
    }
    for (name, host, ipv6) in tcp_targets {
        let controller = client.clone();
        let fake_host = settings.dns.fake_ip.then_some(host);
        let response = https_probe(host, ipv6, move |endpoints| {
            let table = controller.api("GET", "/connections", None).ok()?;
            Some(table["connections"].as_array()?.iter().filter(|flow| endpoints.matches_https(flow, fake_host))
                .cloned().collect::<Vec<_>>())
        });
        let observed = response.as_ref().ok();
        let valid = observed.and_then(|(ip, _)| ip.parse::<IpAddr>().ok()).is_some_and(|ip| ip.is_ipv6() == ipv6);
        let route = observed.and_then(|(_, flows)| flows.as_ref()).filter(|flows| !flows.is_empty())
            .map(|flows| flows.iter().all(|flow| follows_configured_route(flow, settings)));
        let ok = if valid && settings.mode == "tun" { route } else { Some(false) };
        let detail = if let Some((ip, _)) = observed.filter(|_| ok == Some(true)) {
            format!(
                "Ответ {} через TUN по настроенным правилам. Запрос выполнен без системного прокси.",
                ip
            )
        } else if valid && route == Some(false) {
            "Ответ получен, но путь проверочного соединения расходится с настроенным правилом Atlas.".into()
        } else if valid {
            "Ответ получен. Маршрут проверочного TCP-соединения подтвердить не удалось.".into()
        } else {
            "HTTPS-запрос не завершился через проверяемый сетевой путь.".into()
        };
        results.push(check(name, ok, detail));
    }

    if !settings.dns.ipv6 {
        let target: SocketAddr = IPV6_TEST_ADDRESS.parse().unwrap();
        let before = ipv6_block_id(&client);
        let ((connected, socket, error), entries) = observe(&client, || authenticated_tls_probe(target));
        let source = socket.as_ref().and_then(|s| s.local_addr().ok());
        let flow_result = disabled_ipv6_result(connected, source, target, &entries);
        let filter_proved = before.is_some() && flow_result.is_none() && socket.is_none()
            && windows_block_confirmed(error, before, ipv6_block_id(&client));
        let safe = if settings.mode == "tun" { flow_result.or(filter_proved.then_some(true)) } else { Some(false) };
        let detail = match safe {
            Some(true) if filter_proved => "Исходящее IPv6-соединение не установлено. До и после попытки подтверждён активный блокирующий фильтр IPv6 ядра Atlas в Windows.",
            Some(true) => "Проверочный IPv6-поток отклонён правилом Atlas.",
            Some(false) if connected => "При выключенном IPv6 установлено защищённое TLS-соединение через IPv6.",
            Some(false) => "Проверочный IPv6-поток прошёл вне ожидаемого правила Atlas.",
            None => "Ответа по IPv6 нет. Причину отсутствия ответа подтвердить не удалось.",
        };
        results.push(check("TUN / IPv6", safe, detail));
    }

    let mut udp_endpoints = None;
    let (udp, entries) = observe(&client, || -> Result<(), ()> {
        let address = ("stun.l.google.com", 19302)
            .to_socket_addrs()
            .map_err(|_| ())?
            .find(|address| address.is_ipv4())
            .ok_or(())?;
        let socket = UdpSocket::bind("0.0.0.0:0").map_err(|_| ())?;
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .map_err(|_| ())?;
        socket.connect(address).map_err(|_| ())?;
        udp_endpoints = Some(ProbeEndpoints { local: socket.local_addr().map_err(|_| ())?, peer: address });
        let mut query = vec![0, 1, 0, 0, 0x21, 0x12, 0xa4, 0x42];
        query.extend_from_slice(&uuid::Uuid::new_v4().as_bytes()[..12]);
        socket.send(&query).map_err(|_| ())?;
        let mut response = [0u8; 1024];
        let size = socket.recv(&mut response).map_err(|_| ())?;
        std::thread::sleep(Duration::from_millis(300));
        if size < 20 || response[..2] != [1, 1] || response[4..20] != query[4..20] {
            return Err(());
        }
        Ok(())
    });
    let udp_route = udp_endpoints.and_then(|pair| {
        let mut matching = entries.iter().filter(|c| pair.matches_flow(c, "udp", settings.dns.fake_ip.then_some("stun.l.google.com"))).peekable();
        matching.peek()?;
        Some(matching.all(|c| follows_configured_route(c, settings)))
    });
    results.push(check(
        "UDP через TUN",
        udp_route.map(|ok| udp.is_ok() && ok),
        if udp.is_ok() && udp_route == Some(true) {
            "Ответ STUN и запись этого UDP-соединения подтверждают передачу через TUN по настроенному маршруту."
        } else if udp.is_err() {
            "STUN-сервер не ответил: передача UDP не подтверждена. Это не доказывает утечку."
        } else if udp_route.is_none() {
            "Ответ STUN получен, но тестовый UDP-поток не найден в Atlas."
        } else {
            "Ответ STUN получен, но путь UDP не соответствует сработавшему правилу Atlas."
        },
    ));

    let (dns, dns_entries) = observe(&client, dns_query);
    let dns_port = dns.as_ref().ok().map(|(port, _)| *port);
    let dns_flows: Vec<_> = dns_entries
        .iter()
        .filter(|connection| {
            connection["metadata"]["network"] == "udp"
                && metadata_port(connection, "sourcePort") == dns_port
        })
        .collect();
    let unexpected_route = dns_flows
        .iter()
        .any(|connection| chain_has(connection, "DIRECT") || chain_has(connection, "REJECT"));
    let dns_ok = if dns.is_err() || settings.mode != "tun" || unexpected_route { Some(false) }
        else { dns.ok().and_then(|(_, route)| route) };
    results.push(check(
        "DNS / утечки",
        dns_ok,
        if dns_ok == Some(true) {
            "Запрос к зарезервированному TEST-NET DNS-адресу получил корректный ответ: DNS фактически перехвачен Atlas до выхода в Интернет."
        } else if dns.is_err() {
            "Atlas не перехватил тестовый DNS-запрос к зарезервированному адресу."
        } else if !unexpected_route {
            "Получен DNS-ответ, но маршрут к проверочному адресу через интерфейс Atlas не подтверждён."
        } else {
            "DNS-ответ получен, но обнаружен DIRECT/REJECT вместо защищённой обработки Atlas."
        },
    ));

    let session_after = client.recovery_command("status", Value::Null).ok();
    let confirmed = session_before.as_ref().zip(session_after.as_ref())
        .and_then(|(before, after)| verified_transfer(before, after));
    results.push(check(VPN_TRANSFER, confirmed, match confirmed {
        Some(true) => "Служба подтвердила передачу данных через активный VPN-узел в текущем сеансе.",
        Some(false) => "К концу проверки сетевой сеанс или защита Atlas были выключены.",
        None => "Свежего подтверждения передачи для этого узла и сетевого сеанса нет.",
    }));
    results
}

fn verified_transfer(before: &Value, after: &Value) -> Option<bool> {
    if after["running"] == false || after["guard"] == false { return Some(false); }
    if before["guard"] != true || after["guard"] != true || after["running"] != true { return None; }
    let node = after["recovery"]["active"]["name"].as_str()?;
    let session = before["sessionId"].as_str()?;
    let pid = before["corePid"].as_u64()?;
    let epoch = before["networkEpoch"].as_u64()?;
    (!node.is_empty() && !session.is_empty() && after["sessionId"] == session
        && before["running"] == true && after["corePid"] == pid && after["networkEpoch"] == epoch
        && before["recovery"]["active"]["name"] == node && after["recovery"]["phase"] == "CONNECTED_HEALTHY"
        && after["recovery"]["confirmedNode"] == node).then_some(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_tcp_accept_is_not_remote_https_connectivity() {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let server = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            while std::time::Instant::now() < deadline {
                if let Ok((mut socket, _)) = listener.accept() {
                    socket.set_nonblocking(false).unwrap();
                    socket
                        .set_read_timeout(Some(Duration::from_secs(1)))
                        .unwrap();
                    let mut hello = [0; 1024];
                    let _ = socket.read(&mut hello);
                    return true; // Accept TCP, then reject without a TLS response.
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            false
        });
        let (authenticated, held, error) = authenticated_tls_probe(address);
        assert!(!authenticated);
        assert_eq!(error, None);
        assert!(held.and_then(|s| s.local_addr().ok()).is_some_and(|local| local.ip().is_loopback()));
        assert!(server.join().unwrap());
    }

    #[test]
    fn ip_response_is_bounded_and_contains_only_an_ip() {
        assert_eq!(read_ip_body(&b"2001:db8::8\n"[..]).unwrap(), "2001:db8::8");
        assert!(read_ip_body(&b"unexpected body"[..]).is_err());
        let mut large = std::io::Cursor::new([b' '; 256]);
        assert!(read_ip_body(&mut large).is_err());
        assert_eq!(large.position(), 65);
    }

    fn protected_checks() -> Vec<Value> {
        [
            "Ядро",
            "TUN / TCP / IPv4",
            "TUN / IPv6",
            "UDP через TUN",
            "DNS / утечки",
            VPN_TRANSFER,
        ]
        .into_iter()
        .map(|name| check(name, Some(true), "ok"))
        .collect()
    }

    #[test]
    fn probes_follow_rule_overrides_instead_of_default_route() {
        let mut settings = Settings::default();
        settings.default_route = Route::Direct;
        settings.groups = crate::rules::import("rules:\n - DOMAIN-SUFFIX,google.com,ATLAS\n - IP-CIDR,192.0.2.0/24,DIRECT,no-resolve\n - DOMAIN,blocked.example,REJECT").unwrap().groups;
        let mut flow = json!({"metadata":{"type":"Tun","network":"udp"},"rule":"DomainSuffix","rulePayload":"google.com","chains":["node","ATLAS"]});
        assert!(follows_configured_route(&flow, &settings));
        flow["chains"] = json!(["DIRECT"]);
        assert!(!follows_configured_route(&flow, &settings));
        settings.default_route = Route::Proxy;
        flow["rule"] = json!("IPCIDR");
        flow["rulePayload"] = json!("192.0.2.0/24");
        assert!(follows_configured_route(&flow, &settings));
        flow["rule"] = json!("Match");
        assert!(!follows_configured_route(&flow, &settings));
        flow["chains"] = json!(["node", "ATLAS"]);
        assert!(follows_configured_route(&flow, &settings));
        flow["rule"] = json!("Domain");
        flow["rulePayload"] = json!("blocked.example");
        assert!(!follows_configured_route(&flow, &settings));
        flow["chains"] = json!(["REJECT"]);
        assert!(follows_configured_route(&flow, &settings));
        flow["rulePayload"] = json!("unknown.example");
        assert!(!follows_configured_route(&flow, &settings));
        flow["rule"] = json!("DomainSuffix");
        flow["rulePayload"] = json!("google.com");
        flow["chains"] = json!(["node", "ATLAS"]);
        settings.groups[0].enabled = false;
        assert!(!follows_configured_route(&flow, &settings));
    }

    #[test]
    fn local_proxy_and_direct_are_not_tun_evidence() {
        assert!(!routed(
            &json!({"metadata":{"type":"HTTP"},"chains":["ATLAS"]})
        ));
        assert!(!routed(
            &json!({"metadata":{"type":"Tun"},"chains":["DIRECT"]})
        ));
        assert!(routed(
            &json!({"metadata":{"type":"Tun"},"chains":["node","ATLAS"]})
        ));
        assert!(follows_route(
            &json!({"metadata":{"type":"Tun"},"chains":["DIRECT"]}),
            &Route::Direct
        ));
    }

    #[test]
    fn simultaneous_https_to_the_same_ip_does_not_identify_the_probe() {
        let endpoints = ProbeEndpoints { local: "192.0.2.7:53245".parse().unwrap(), peer: "198.18.0.42:443".parse().unwrap() };
        assert!(endpoints.carries_family(false));
        assert!(!endpoints.carries_family(true));
        let mapped = ProbeEndpoints { local: "[::ffff:192.0.2.7]:53245".parse().unwrap(), peer: "[::ffff:198.18.0.42]:443".parse().unwrap() };
        assert!(mapped.carries_family(false));
        assert!(!mapped.carries_family(true));
        let mut flow = json!({"metadata":{"network":"TCP","host":"api4.ipify.org","sourceIP":"192.0.2.7",
            "sourcePort":53245,"destinationIP":"198.18.0.42","destinationPort":"443"}});
        assert!(endpoints.matches(&flow));
        assert!(mapped.matches(&flow));
        flow["metadata"]["sourcePort"] = json!(53246);
        assert!(!endpoints.matches(&flow));
        flow["metadata"]["sourcePort"] = json!(53245);
        flow["metadata"]["destinationIP"] = Value::Null;
        assert!(!endpoints.matches(&flow));
    }

    #[test]
    fn fake_ip_translation_keeps_the_exact_source_and_authenticated_host() {
        let endpoints = ProbeEndpoints { local: "198.19.0.1:50001".parse().unwrap(), peer: "198.19.0.22:443".parse().unwrap() };
        let host = Some("api4.ipify.org");
        let flow = json!({"metadata":{"network":"tcp","sourceIP":"198.19.0.1","sourcePort":"50001",
            "destinationPort":443,"destinationIP":"","dnsMode":"fake-ip","host":"api4.ipify.org"}});
        assert!(endpoints.matches_https(&flow, host));
        assert!(!endpoints.matches_https(&flow, None));
        for (field, value) in [("host", json!("other.test")), ("dnsMode", json!("normal")),
            ("sourceIP", json!("198.19.0.2")), ("sourcePort", json!(50002)), ("destinationPort", json!(80))] {
            let mut other = flow.clone();
            other["metadata"][field] = value;
            assert!(!endpoints.matches_https(&other, host));
        }
        let physical = ProbeEndpoints { peer: "192.0.2.1:443".parse().unwrap(), ..endpoints };
        assert!(!physical.matches_https(&flow, host));
    }

    #[test]
    fn only_a_stable_windows_block_and_a_kernel_connect_error_confirm_ipv6() {
        assert!(windows_block_confirmed(Some(10013), Some(12), Some(12)));
        assert!(windows_block_confirmed(Some(10051), Some(12), Some(12)));
        assert!(!windows_block_confirmed(Some(10060), Some(12), Some(12)));
        assert!(!windows_block_confirmed(None, Some(12), Some(12)));
        assert!(!windows_block_confirmed(Some(10013), Some(12), Some(13)));
        assert!(!windows_block_confirmed(Some(10051), None, None));
    }

    #[test]
    fn direct_rule_success_cannot_substitute_for_transfer_on_the_active_node() {
        let state = json!({"running":true,"guard":true,"corePid":123,"networkEpoch":9,"sessionId":"session",
            "recovery":{"active":{"name":"one"},"phase":"CONNECTED_HEALTHY","confirmedNode":"one"}});
        assert_eq!(verified_transfer(&state, &state), Some(true));
        for (key, val) in [("corePid",json!(124)),("sessionId",json!("new")),("networkEpoch",json!(10))] {
            let mut changed = state.clone(); changed[key] = val;
            assert_eq!(verified_transfer(&state, &changed), None);
        }
        let mut stale = state.clone(); stale["recovery"]["confirmedNode"] = json!("old");
        assert_eq!(verified_transfer(&state, &stale), None);
        stale["guard"] = json!(false);
        assert_eq!(verified_transfer(&state, &stale), Some(false));
    }

    #[test]
    #[ignore = "Read-only acceptance on a connected Windows Atlas with IPv6 disabled"]
    fn live_windows_ipv6_block() {
        let core = std::env::var_os("ATLAS_TEST_ACTIVE_CORE").expect("Path to the active Atlas.Core.exe");
        let before = crate::ipv6_filter::active_block(core.as_ref());
        let (connected, held, error) = authenticated_tls_probe(IPV6_TEST_ADDRESS.parse().unwrap());
        let after = crate::ipv6_filter::active_block(core.as_ref());
        println!("IPv6 filter before={before:?} after={after:?} TLS={connected} connect_error={error:?}");
        assert!(!connected && held.is_none() && windows_block_confirmed(error, before, after));
    }

    #[test]
    #[ignore = "Makes an external authenticated IPv4 request on the connected Windows host"]
    fn live_ipify_transport() {
        let (answer, pair) = https_probe("api4.ipify.org", false, |pair| pair).expect("Authenticated IPv4 response");
        assert!(answer.parse::<IpAddr>().unwrap().is_ipv4());
        assert!(pair.carries_family(false));
        assert_eq!(pair.windows_ipv4_route(), Some(true), "IPv4 must traverse the TUN owned by Atlas");
    }

    #[test]
    #[ignore = "Checks actual DNS interception on the connected Windows host"]
    fn live_dns_through_atlas_interface() {
        let (_, route) = dns_query().expect("Valid response echoing the unique DNS question");
        assert_eq!(route, Some(true));
    }

    #[test]
    fn response_transport_exposes_both_actual_socket_endpoints() {
        use hyper_util::client::legacy::connect::HttpInfo;
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let target = listener.local_addr().unwrap();
        let responder = std::thread::spawn(move || {
            let (mut connection, peer) = listener.accept().unwrap();
            connection.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut request = [0; 1024];
            assert!(connection.read(&mut request).unwrap() > 0);
            connection.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n").unwrap();
            peer
        });
        let http = reqwest::blocking::Client::builder().no_proxy().timeout(Duration::from_secs(3)).build().unwrap();
        let response = http.get(format!("http://{target}")).send().unwrap();
        let info = response.extensions().get::<HttpInfo>().unwrap();
        assert_eq!(info.local_addr(), responder.join().unwrap());
        assert_eq!(info.remote_addr(), target);
    }

    #[test]
    fn protection_accepts_selective_rules_with_encrypted_dns_and_real_checks() {
        let mut settings = Settings::default();
        settings.default_route = Route::Proxy;
        assert_eq!(
            summarize_protection(&settings, &protected_checks())["secure"],
            true
        );

        settings.default_route = Route::Direct;
        assert_eq!(
            summarize_protection(&settings, &protected_checks())["secure"],
            false
        );
        settings.groups.push(crate::model::RuleGroup {
            id: "proxy".into(),
            name: "proxy".into(),
            description: String::new(),
            enabled: true,
            route: Route::Proxy,
            rules: vec![crate::model::Rule {
                kind: "DOMAIN".into(),
                value: "example.com".into(),
                no_resolve: false,
            }],
        });
        assert_eq!(
            summarize_protection(&settings, &protected_checks())["secure"],
            true
        );
        settings.default_route = Route::Proxy;
        settings.dns.servers = vec!["1.1.1.1".into()];
        assert_eq!(
            summarize_protection(&settings, &protected_checks())["secure"],
            false
        );

        settings.dns.servers = vec!["https://1.1.1.1/dns-query".into()];
        let mut checks = protected_checks();
        checks[3]["ok"] = json!(false);
        assert_eq!(summarize_protection(&settings, &checks)["secure"], false);
    }

    #[test]
    fn missing_or_unknown_checks_never_report_protected() {
        let mut settings = Settings::default();
        settings.default_route = Route::Proxy;
        assert!(summarize_protection(&settings, &[])["secure"].is_null());
        for index in 0..protected_checks().len() {
            let mut checks = protected_checks();
            checks.remove(index);
            assert!(summarize_protection(&settings, &checks)["secure"].is_null());
            let mut checks = protected_checks();
            checks[index]["ok"] = Value::Null;
            assert!(summarize_protection(&settings, &checks)["secure"].is_null());
        }
        let passive = protection_status(&settings);
        assert!(passive["secure"].is_null());
        assert_eq!(passive["checkedAt"], 0);
        settings.dns.servers = vec!["1.1.1.1".into()];
        assert_eq!(protection_status(&settings)["secure"], false);
        settings.dns.servers = vec!["https://1.1.1.1/dns-query".into()];
        let mut checks = protected_checks();
        checks[1]["ok"] = Value::Null;
        checks[4]["ok"] = json!(false);
        assert_eq!(summarize_protection(&settings, &checks)["secure"], false);
    }

    #[test]
    fn disabled_ipv6_only_attributes_the_held_sockets_full_tcp_tuple() {
        let target: SocketAddr = IPV6_TEST_ADDRESS.parse().unwrap();
        let source: SocketAddr = "[2001:db8::7]:53245".parse().unwrap();
        let blocked = json!({"metadata":{"type":"Tun","network":"tcp","sourceIP":source.ip().to_string(),
            "sourcePort":source.port(),"destinationIP":target.ip().to_string(),"destinationPort":target.port()},
            "chains":["REJECT"]});
        let outcome = |entries: &[Value]| disabled_ipv6_result(false, Some(source), target, entries);
        assert_eq!(outcome(&[]), None);
        assert_eq!(outcome(std::slice::from_ref(&blocked)), Some(true));
        assert_eq!(disabled_ipv6_result(false, None, target, std::slice::from_ref(&blocked)), None);
        assert_eq!(disabled_ipv6_result(true, None, target, &[]), Some(false));
        for (key, value) in [("sourceIP", json!("2001:db8::8")), ("sourcePort", json!(53246)),
            ("destinationIP", json!("2001:db8::9")), ("destinationPort", json!(853)), ("network", json!("udp"))] {
            let mut unrelated = blocked.clone();
            unrelated["metadata"][key] = value;
            assert_eq!(outcome(std::slice::from_ref(&unrelated)), None);
            let mut checks = protected_checks();
            checks[2]["ok"] = json!(outcome(&[unrelated]));
            let mut settings = Settings::default();
            settings.default_route = Route::Proxy;
            assert!(summarize_protection(&settings, &checks)["secure"].is_null());
        }
        let mut routed = blocked.clone();
        routed["chains"] = json!(["node", "ATLAS"]);
        assert_eq!(outcome(std::slice::from_ref(&routed)), None);
        routed["chains"] = json!(["DIRECT"]);
        assert_eq!(outcome(&[blocked, routed]), Some(false));
    }
}
