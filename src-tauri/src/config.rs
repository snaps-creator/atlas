use crate::{model::*, rules};
use serde_json::{json, Value};
#[path = "direct_dns.rs"]
mod direct_dns;
/// Compare only generated network settings, ignoring the selector's initial order.
/// UI preferences must never cause TUN reconfiguration.
pub fn same_network_config(previous: &Settings, next: &Settings) -> bool {
    let runtime_nodes=|settings:&Settings| settings.servers().into_iter().map(|mut node| {
        if let Some(fields)=node.as_object_mut() {fields.remove("extraParams");fields.remove("atlas");}
        node
    }).collect::<Vec<_>>();
    if runtime_nodes(previous)!=runtime_nodes(next) {return false;}
    if previous.auto_test_interval_seconds != next.auto_test_interval_seconds { return false; }
    if previous.auto_search_ping_ms != next.auto_search_ping_ms { return false; }
    if previous.recovery_policy != next.recovery_policy { return false; }
    let mut comparison = next.clone();
    comparison.selected = previous.selected.clone();
    generate(&comparison, "comparison")
        .ok()
        .zip(generate(previous, "comparison").ok())
        .is_some_and(|(a, b)| a == b)
}
pub fn generate(s: &Settings, secret: &str) -> Result<String, String> {
    generate_with_probe(s, secret, None)
}
pub(crate) fn generate_with_probe(s: &Settings, secret: &str, probe: Option<&crate::transfer_probe::Route>) -> Result<String, String> {
    if !s.recovery_policy.valid() { return Err("Некорректная политика восстановления".into()); }
    if !(1..=5000).contains(&s.auto_search_ping_ms) {
        return Err("Порог поиска сервера должен быть от 1 до 5000 мс".into());
    }
    if !(MIN_AUTO_TEST_INTERVAL_SECONDS..=MAX_AUTO_TEST_INTERVAL_SECONDS)
        .contains(&s.auto_test_interval_seconds)
    {
        return Err("Интервал проверки серверов должен быть от 30 секунд до 60 минут".into());
    }
    let mut proxies = s.servers();
    let internal: std::collections::HashSet<_>=proxies.iter().filter(|n|crate::transport_guard::is_variant(n))
        .filter_map(|n|n["name"].as_str().map(str::to_owned)).collect();
    let probe_proxies:Vec<_>=proxies.iter().filter_map(|n|n.get("atlas-probe").filter(|v|v.is_object()).cloned()).collect();
    let xray=proxies.iter().any(|n|n["type"]=="xray" || n["atlas-xray-bridge"]==true);
    // Shape-only validation. Runtime preparation supplies actual authenticated
    // loopback endpoints before any generated configuration can be launched.
    for node in &mut proxies {
        if node["type"]=="xray" {*node=json!({"name":node["name"],"type":"socks5","server":"127.0.0.1","port":9});}
        if let Some(fields) = node.as_object_mut() {
            for key in ["atlas-xray-bridge", "extraParams", "atlas", "atlas-probe", crate::transport_guard::MARKER] { fields.remove(key); }
        }
    }
    if proxies.is_empty() {
        return Err("Сначала добавьте подписку с серверами".into());
    }
    let names: Vec<String> = proxies
        .iter()
        .map(|p| p["name"].as_str().unwrap_or_default().to_owned())
        .collect();
    let mut unique = std::collections::HashSet::new();
    for n in &names {
        if n.is_empty()
            || ["ATLAS", "AUTO", "FAILOVER", "DIRECT", "REJECT", "GLOBAL"].contains(&n.as_str())
            || !unique.insert(n)
        {
            return Err(
                "Названия серверов должны быть уникальными и не совпадать с системными группами"
                    .into(),
            );
        }
    }
    if !["AUTO", "FAILOVER"].contains(&s.selected.as_str()) && !names.contains(&s.selected) {
        return Err("Выбранный сервер отсутствует в подписках".into());
    }
    if s.dns.servers.is_empty() {
        return Err("Укажите хотя бы один DNS-сервер".into());
    }
    for dns in &s.dns.servers {
        if dns.parse::<std::net::IpAddr>().is_err() {
            let u = url::Url::parse(dns).map_err(|_| "Некорректный DNS-сервер")?;
            if !["https", "tls"].contains(&u.scheme()) {
                return Err("DNS должен быть IP-адресом, HTTPS или TLS URL".into());
            }
        }
    }
    let mut selection = vec![s.selected.clone(), "AUTO".into(), "FAILOVER".into()];
    selection.extend(names.iter().filter(|n|!internal.contains(*n)).cloned());
    let mut seen = std::collections::HashSet::new();
    selection.retain(|n| seen.insert(n.clone()));
    // Probe-only adapters never enter selectors or the subscription list.
    for probe in probe_proxies {
        if names.iter().any(|name|probe["name"]==*name) {return Err("Имя сервера конфликтует с внутренней проверкой".into());}
        proxies.push(probe);
    }
    let mut doc: Value = json!({"mixed-port":17890,"allow-lan":false,"bind-address":"127.0.0.1","mode":"rule","log-level":"warning","ipv6":s.dns.ipv6,"find-process-mode":"always","external-controller":"127.0.0.1:19090","secret":secret,"profile":{"store-selected":false},"tun":{"enable":s.mode=="tun","stack":"mixed","auto-route":true,"strict-route":true,"auto-detect-interface":true,"dns-hijack":["any:53"]},"dns":{"enable":true,"listen":"127.0.0.1:11053","ipv6":s.dns.ipv6,"enhanced-mode":if s.dns.fake_ip{"fake-ip"}else{"redir-host"},"fake-ip-range":"198.18.0.1/16","nameserver":s.dns.servers,"default-nameserver":["1.1.1.1","8.8.8.8"]},"proxies":proxies,"proxy-groups":[{"name":"ATLAS","type":"select","proxies":selection},{"name":"AUTO","type":"select","proxies":names},{"name":"FAILOVER","type":"select","proxies":names}],"rules":rules::compile(s)?});
    doc["mode"] = json!(s.routing_mode);
    if let Some(route) = probe {
        route.configure(&mut doc, s)?;
    }
    // Global mode would bypass PROCESS-PATH rules and feed Xray's outbound
    // back into its own SOCKS inbound. Preserve Global/Direct semantics with
    // explicit MATCH rules while allowing the owned Xray path to dial directly.
    if xray {
        doc["mode"]=json!("rule");
        if s.routing_mode==RoutingMode::Global {doc["rules"]=json!(["MATCH,ATLAS"]);}
        if s.routing_mode==RoutingMode::Direct {doc["rules"]=json!(["MATCH,DIRECT"]);}
    }
    // Never invent an IPv4 address for Windows IPv6 connectivity probes.
    // Return real DNS answers (including NODATA); keep routing/IPv6 policy intact.
    doc["dns"]["fake-ip-filter-mode"] = json!("blacklist");
    doc["dns"]["fake-ip-filter"] = json!(["+.msftconnecttest.com", "+.msftncsi.com"]);
    // Pin global traffic to Atlas instead of Mihomo's generated DIRECT default.
    doc["proxy-groups"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name":"GLOBAL","type":"select","proxies":["ATLAS"]}));
    // Preserve the 3.0.3 warm-request metric used by the displayed latency
    // and auto-search threshold. Tunnel health is verified separately.
    doc["unified-delay"] = json!(true);
    if s.mode == "tun" {
        for node in doc["proxies"].as_array_mut().unwrap() {
            if ["ss", "vmess", "vless", "trojan", "socks5"]
                .contains(&node["type"].as_str().unwrap_or(""))
                && node.get("udp").is_none()
            {
                node["udp"] = json!(true);
            }
        }
        // Honor the user's IPv6 policy for outbound dialing as well as DNS.
        // Windows strict-route blocks uncaptured IPv6 when Inet6Address is absent.
        // Stack selection does not change the LAN, DNS, or routing policy.
        doc["tun"]["stack"] = json!(s.tun_stack);
        doc["tun"]["device"] = json!("Atlas-TUN");
        // The top-level Mihomo TUN IPv4 address derives from fake-ip-range.
        // Do not reuse another client's default 198.18.0.1 address.
        doc["dns"]["fake-ip-range"] = json!("198.19.0.1/16");
        doc["tun"]["inet6-address"] = json!(["fd72:6174:6c61::1/126"]);
        doc["tun"]["route-address"] = json!(["0.0.0.0/1", "128.0.0.0/1", "::/1", "8000::/1"]);
        // Office networks must remain on the physical interface even in Global
        // mode and while the VPN core is recovering. Match the guard's LAN policy.
        doc["tun"]["route-exclude-address"] =
            json!(crate::lan_policy::route_exclusions());
        doc["tun"]["dns-hijack"] = json!(["any:53", "tcp://any:53"]);
        doc["tun"]["udp-timeout"] = json!(300);
        doc["tun"]["mtu"] = json!(1500);
        doc["dns"]["nameserver"] = json!(s
            .dns
            .servers
            .iter()
            .map(|server| format!(
                "{}#{}",
                server.split('#').next().unwrap(),
                if s.routing_mode == RoutingMode::Direct {
                    "DIRECT"
                } else {
                    "ATLAS"
                }
            ))
            .collect::<Vec<_>>());
        doc["dns"]["proxy-server-nameserver"] =
            json!(["https://1.1.1.1/dns-query", "https://8.8.8.8/dns-query"]);
        doc["dns"]["default-nameserver"] =
            json!(["1.1.1.1", "8.8.8.8"]);
        // Public destinations remain protected. A real LAN answer uses the
        // existing LAN exclusions without weakening the public route guard.
        // Preserve the user's default route rather than replacing MATCH unconditionally.
        doc["tun"]["disable-icmp-forwarding"] = json!(true);
        // DIRECT must remain usable when the selected VPN cannot connect.
        // Never inherit #ATLAS here: that makes direct traffic depend on VPN DNS.
        doc["dns"]["direct-nameserver"] = json!(s.dns.servers.iter()
            .map(|server| format!("{}#DIRECT", server.split('#').next().unwrap()))
            .collect::<Vec<_>>());
        doc["dns"]["direct-nameserver-follow-policy"] = json!(false);
        direct_dns::configure(s, &mut doc)?;
        let rules = doc["rules"].as_array_mut().unwrap();
        if !s.dns.ipv6 {
            rules.insert(0, json!("IP-CIDR6,::/0,REJECT,no-resolve"));
        }
    }
    serde_yaml::to_string(&doc).map_err(|_| "Ошибка генерации YAML".into())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn defaults_fail_closed_without_nodes() {
        assert!(generate(&Settings::default(), "secret").is_err())
    }
    #[test]
    fn generated_dns_and_route() {
        let mut s = Settings::default();
        s.mode = "system".into();
        s.subscriptions.push(Subscription { source: Default::default(), options: Default::default(),id:"a".into(),name:"test".into(),masked_url:"hidden".into(),updated_at:0,error:None,servers:vec![json!({"name":"test","type":"ss","server":"127.0.0.1","port":443,"cipher":"aes-128-gcm","password":"test"})]});
        let mut metadata=s.clone();
        metadata.subscriptions[0].servers[0]["extraParams"]=json!({"x-durev-prio":"2","custom":"preserved"});
        assert!(same_network_config(&s,&metadata),"provider metadata must not reload TUN");
        assert_eq!(crate::latency::node_identity(&s.servers()[0]),crate::latency::node_identity(&metadata.servers()[0]));
        assert!(!generate(&metadata,"secret").unwrap().contains("extraParams"));
        let mut ui = s.clone();
        ui.theme = "light".into();
        ui.selected = "test".into();
        assert!(
            same_network_config(&s, &ui),
            "theme and selector do not reload TUN"
        );
        ui.dns.servers = vec!["https://9.9.9.9/dns-query".into()];
        assert!(!same_network_config(&s, &ui), "DNS changes must reload");
        ui = s.clone();
        ui.routing_mode = RoutingMode::Global;
        assert!(
            !same_network_config(&s, &ui),
            "routing mode changes must reload"
        );
        let y: Value = serde_yaml::from_str(&generate(&s, "secret").unwrap()).unwrap();
        assert_eq!(y["rules"][0], "MATCH,DIRECT");
        assert_eq!(y["allow-lan"], false);
        assert_eq!(y["unified-delay"], true);
        assert_eq!(y["proxy-groups"][1]["type"], "select");
        assert_eq!(y["proxy-groups"][2]["type"], "select");
        assert!(y["proxy-groups"][1]["url"].is_null());
        assert_eq!(y["dns"]["enhanced-mode"], "fake-ip");
        assert!(!y["proxy-groups"][1]["proxies"]
            .as_array()
            .unwrap()
            .contains(&json!("DIRECT")));
        s.mode = "tun".into();
        s.default_route = Route::Proxy;
        let tun: Value = serde_yaml::from_str(&generate(&s, "secret").unwrap()).unwrap();
        assert_eq!(tun["tun"]["enable"], true);
        assert_eq!(tun["tun"]["stack"], "gvisor");
        let mut mixed_settings = s.clone();
        mixed_settings.tun_stack = TunStack::Mixed;
        assert!(!same_network_config(&s, &mixed_settings));
        let mut mixed: Value = serde_yaml::from_str(&generate(&mixed_settings, "secret").unwrap()).unwrap();
        assert_eq!(mixed["tun"]["stack"], "mixed");
        mixed["tun"]["stack"] = json!("gvisor");
        assert_eq!(mixed, tun, "Changing stack must preserve all other network policies");
        assert_eq!(tun["tun"]["strict-route"], true);
        assert_eq!(tun["tun"]["device"], "Atlas-TUN");
        let exclusions = tun["tun"]["route-exclude-address"].as_array().unwrap();
        let networks: Vec<ipnet::IpNet> = exclusions
            .iter()
            .map(|v| v.as_str().unwrap().parse().unwrap())
            .collect();
        for ip in ["10.1.2.3", "172.31.255.254", "192.168.1.1"] {
            assert!(networks
                .iter()
                .any(|n| n.contains(&ip.parse::<std::net::IpAddr>().unwrap())));
        }
        for ip in ["1.1.1.1", "198.19.0.1", "172.32.0.1"] {
            assert!(!networks
                .iter()
                .any(|n| n.contains(&ip.parse::<std::net::IpAddr>().unwrap())));
        }
        assert_eq!(tun["dns"]["fake-ip-range"], "198.19.0.1/16");
        assert_eq!(tun["dns"]["default-nameserver"], json!(["1.1.1.1", "8.8.8.8"]));
        assert_eq!(tun["tun"]["inet6-address"][0], "fd72:6174:6c61::1/126");
        assert_eq!(tun["ipv6"], false);
        assert_eq!(tun["rules"][0], "IP-CIDR6,::/0,REJECT,no-resolve");
        assert_eq!(
            tun["rules"].as_array().unwrap().last().unwrap(),
            "MATCH,ATLAS"
        );
        assert_eq!(tun["tun"]["dns-hijack"][1], "tcp://any:53");
        assert!(tun["dns"]["nameserver"][0]
            .as_str()
            .unwrap()
            .ends_with("#ATLAS"));
        assert_eq!(tun["proxies"][0]["udp"], true);
        assert!(tun["proxy-groups"][1]["interval"].is_null());
        assert!(tun["proxy-groups"][2]["interval"].is_null());
        s.auto_test_interval_seconds = 60;
        let faster: Value = serde_yaml::from_str(&generate(&s, "secret").unwrap()).unwrap();
        assert_eq!(faster["proxy-groups"], tun["proxy-groups"]);
        let previous=s.clone();
        s.auto_search_ping_ms=220;
        assert!(!same_network_config(&previous,&s));
        assert_eq!(generate(&previous,"secret").unwrap(),generate(&s,"secret").unwrap());
        s.auto_search_ping_ms=0;
        assert!(generate(&s,"secret").is_err());
        s.auto_search_ping_ms=150;
        s.default_route = Route::Direct;
        let direct: Value = serde_yaml::from_str(&generate(&s, "secret").unwrap()).unwrap();
        assert_eq!(
            direct["rules"].as_array().unwrap().last().unwrap(),
            "MATCH,DIRECT"
        );
        s.dns.ipv6 = true;
        let v6: Value = serde_yaml::from_str(&generate(&s, "secret").unwrap()).unwrap();
        assert_eq!(v6["ipv6"], true);
        assert_ne!(v6["rules"][0], "IP-CIDR6,::/0,REJECT,no-resolve");
        s.routing_mode = RoutingMode::Global;
        let global: Value = serde_yaml::from_str(&generate(&s, "secret").unwrap()).unwrap();
        assert_eq!(global["mode"], "global");
        assert_eq!(global["proxy-groups"][3]["proxies"], json!(["ATLAS"]));
        s.routing_mode = RoutingMode::Direct;
        let direct: Value = serde_yaml::from_str(&generate(&s, "secret").unwrap()).unwrap();
        assert_eq!(direct["mode"], "direct");
        assert!(direct["dns"]["nameserver"][0]
            .as_str()
            .unwrap()
            .ends_with("#DIRECT"));
        for config in [&tun, &global, &direct] {
            assert!(config["dns"]["direct-nameserver"].as_array().unwrap().iter()
                .all(|v| v.as_str().unwrap().ends_with("#DIRECT")));
            assert_eq!(config["dns"]["direct-nameserver-follow-policy"], false);
            let networks: Vec<ipnet::IpNet> = config["tun"]["route-exclude-address"]
                .as_array().unwrap().iter().map(|v| v.as_str().unwrap().parse().unwrap()).collect();
            for ip in ["255.255.255.255", "fe80::1", "ff02::1:2", "224.0.0.251", "fd12::5"] {
                assert!(networks.iter().any(|n| n.contains(&ip.parse::<std::net::IpAddr>().unwrap())),
                    "{} captures local maintenance {ip}", config["mode"]);
            }
            assert_eq!(config["allow-lan"], false);
            assert_eq!(config["bind-address"], "127.0.0.1");
        }
        let mut legacy = serde_json::to_value(&s).unwrap();
        legacy.as_object_mut().unwrap().remove("routingMode");
        assert_eq!(
            serde_json::from_value::<Settings>(legacy)
                .unwrap()
                .routing_mode,
            RoutingMode::Rule
        );
    }
}
