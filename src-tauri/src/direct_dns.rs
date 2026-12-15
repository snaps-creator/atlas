//! Split DNS for explicit domain rules only. A real address can leave TUN
//! only if Windows and the existing WFP policy both allow the destination.
use crate::{
    model::{Route, RoutingMode, Settings},
    rules,
};
use serde_json::{json, Value};

pub(super) fn configure(settings: &Settings, doc: &mut Value) -> Result<(), String> {
    if settings.routing_mode != RoutingMode::Rule || !settings.dns.fake_ip {
        return Ok(());
    }
    // Each run of equal actions is one inline provider. DNS policy and
    // fake-ip-filter share the same matchers, including in legacy priority mode.
    let mut runs: Vec<(bool, Vec<String>)> = Vec::new();
    for (rule, route) in rules::ordered(settings)? {
        let direct = route == Route::Direct;
        let item = match rule.kind.as_str() {
            "DOMAIN" | "DOMAIN-SUFFIX" | "DOMAIN-KEYWORD" => {
                format!("{},{}", rule.kind, rule.value)
            }
            // Windows shares DNS answers across processes. Keep a protected
            // process+domain name synthetic for every application.
            "PROCESS-DOMAIN" if !direct => {
                let (_, host) = rule
                    .value
                    .split_once('|')
                    .ok_or("Некорректное правило приложения")?;
                format!("DOMAIN,{host}")
            }
            // A public address still enters TUN, so the existing process and
            // CIDR rules apply there. Never turn a process name into a wildcard
            // DNS rule. LAN is already outside TUN. If a higher-priority CIDR
            // explicitly protects part of it, keep the original DNS policy.
            "IP-CIDR" | "IP-CIDR6" if !direct => {
                let net = rule
                    .value
                    .parse::<ipnet::IpNet>()
                    .map_err(|_| "Некорректная сеть")?;
                if crate::lan_policy::PREFIXES.iter().any(|prefix| {
                    let lan: ipnet::IpNet = prefix.parse().expect("static LAN prefix");
                    lan.contains(&net.network()) || net.contains(&lan.network())
                }) {
                    break;
                }
                continue;
            }
            _ => continue,
        };
        if runs.last().is_none_or(|run| run.0 != direct) {
            runs.push((direct, Vec::new()));
        }
        runs.last_mut().unwrap().1.push(item);
    }
    if !runs.iter().any(|(direct, _)| *direct) {
        return Ok(());
    }

    let mut filter = vec![
        "DOMAIN-SUFFIX,msftconnecttest.com,real-ip".to_owned(),
        "DOMAIN-SUFFIX,msftncsi.com,real-ip".to_owned(),
    ];
    let upstream = doc["dns"]["nameserver"].clone();
    for (index, (direct, payload)) in runs.into_iter().enumerate() {
        // Fixed-width keys preserve policy order in serde_json's sorted map.
        let name = format!("atlas-dns-{index:010}");
        doc["rule-providers"][&name] = json!({
            "type":"inline","behavior":"classical","payload":payload
        });
        let action = if direct { "real-ip" } else { "fake-ip" };
        filter.push(format!("RULE-SET,{name},{action}"));
        doc["dns"]["nameserver-policy"][format!("rule-set:{name}")] = if direct {
            json!(["system"])
        } else {
            upstream.clone()
        };
    }
    filter.push("MATCH,fake-ip".into());
    doc["dns"]["fake-ip-filter-mode"] = json!("rule");
    doc["dns"]["fake-ip-filter"] = json!(filter);
    // DIRECT can re-resolve a mapped destination. Keep the same split DNS
    // decision on this second lookup (notably with office split-horizon DNS).
    doc["dns"]["direct-nameserver-follow-policy"] = json!(true);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn settings(input: &str) -> Settings {
        let mut s = Settings::default();
        s.groups = rules::import(input).unwrap().groups;
        s.subscriptions.push(
            serde_json::from_value(json!({
                "id":"a","name":"test","maskedUrl":"","updatedAt":0,
                "servers":[{"name":"test","type":"socks5","server":"127.0.0.1","port":9}]
            }))
            .unwrap(),
        );
        s
    }
    fn render(s: &Settings) -> Value {
        serde_yaml::from_str(&super::super::generate(s, "fixture").unwrap()).unwrap()
    }
    #[test]
    fn bundled_core_splits_real_and_fake_answers() {
        use std::{net::UdpSocket, os::windows::process::CommandExt, time::Duration};
        let directory = std::env::temp_dir().join(format!("atlas-split-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let binary =
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("resources/Atlas.Core.exe");
        let s = settings(MIXED);
        let core = crate::core::Core::new(binary.clone(), directory.clone());
        // Validate production YAML without activating a second TUN.
        let path = core.validate(&s).unwrap();
        let mut doc = render(&s);
        let bind = || UdpSocket::bind("127.0.0.1:0").unwrap();
        let office = bind();
        let listener = bind();
        let addr = listener.local_addr().unwrap();
        let client = bind();
        client
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        office
            .set_read_timeout(Some(Duration::from_secs(4)))
            .unwrap();
        doc["tun"] = json!({"enable":false});
        doc["mixed-port"] = json!(0);
        doc["external-controller"] = json!("");
        doc["dns"]["listen"] = json!(addr.to_string());
        doc["dns"]["nameserver-policy"]["rule-set:atlas-dns-0000000001"] =
            json!([office.local_addr().unwrap().to_string()]);
        for key in [
            "nameserver",
            "direct-nameserver",
            "proxy-server-nameserver",
            "default-nameserver",
        ] {
            doc["dns"][key] = json!(["127.0.0.1:9"]);
        }
        doc["dns"]["nameserver-policy"]["rule-set:atlas-dns-0000000000"] = json!(["127.0.0.1:9"]);
        std::fs::write(&path, serde_yaml::to_string(&doc).unwrap()).unwrap();
        drop(listener);
        let mut child = std::process::Command::new(binary)
            .args(["-d"])
            .arg(&directory)
            .arg("-f")
            .arg(&path)
            .creation_flags(0x08000000)
            .spawn()
            .unwrap();
        let job = crate::job::Job::attach(&child).unwrap();
        let upstream = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for _ in 0..2 {
                let mut buf = [0u8; 2048];
                let (_, peer) = office.recv_from(&mut buf).unwrap();
                let end = 12 + buf[12..].iter().position(|c| *c == 0).unwrap();
                seen.push(buf[12..end].to_vec());
                let mut answer = buf[..end + 5].to_vec();
                answer[2..12].copy_from_slice(&[0x81, 0x80, 0, 1, 0, 1, 0, 0, 0, 0]);
                answer
                    .extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 30, 0, 4, 192, 168, 1, 78]);
                office.send_to(&answer, peer).unwrap();
            }
            seen
        });
        let lookup = |name: &str| {
            let mut q = vec![1u8, 2, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
            for part in name.split('.') {
                q.push(part.len() as u8);
                q.extend_from_slice(part.as_bytes());
            }
            q.extend_from_slice(&[0, 0, 1, 0, 1]);
            let mut buf = [0u8; 2048];
            for _ in 0..8 {
                client.send_to(&q, addr).unwrap();
                if let Ok((n, peer)) = client.recv_from(&mut buf) {
                    if peer == addr && n >= q.len() + 16 && buf[6..8] == [0, 1] {
                        return buf[n - 4..n].to_vec();
                    }
                }
                std::thread::sleep(Duration::from_millis(80));
            }
            panic!("DNS timeout for {name}");
        };
        for name in [
            "secure.office.test",
            "blocked.office.test",
            "private.office.test",
            "other.test",
        ] {
            assert_eq!(&lookup(name)[..2], &[198, 19], "{name}");
        }
        for name in ["site.office.test", "one.test"] {
            assert_eq!(lookup(name), [192, 168, 1, 78], "{name}");
        }
        assert_eq!(
            upstream.join().unwrap(),
            [
                b"\x04site\x06office\x04test".to_vec(),
                b"\x03one\x04test".to_vec()
            ]
        );
        drop(job);
        child.wait().unwrap();
        drop(core);
        std::fs::remove_dir_all(directory).unwrap();
    }
    const MIXED: &str = "rules: ['DOMAIN-SUFFIX,office.test,DIRECT','DOMAIN,blocked.office.test,REJECT','DOMAIN,secure.office.test,VPN','DOMAIN-KEYWORD,private,VPN','DOMAIN,one.test,DIRECT','PROCESS-NAME,app.exe,VPN','PROCESS-NAME,deny.exe,REJECT','IP-CIDR,203.0.113.0/24,VPN']";
    #[test]
    fn protected_paths_unchanged() {
        let mut s = settings(MIXED);
        let current = render(&s);
        assert_eq!(current["dns"]["direct-nameserver-follow-policy"], true);
        let generated = current["rules"].as_array().unwrap();
        assert_eq!(
            &generated[1..],
            json!(rules::compile(&s).unwrap()).as_array().unwrap()
        );
        assert_eq!(current["dns"]["fake-ip-filter-mode"], "rule");
        assert_eq!(
            current["dns"]["nameserver-policy"]["rule-set:atlas-dns-0000000000"],
            current["dns"]["nameserver"]
        );
        assert_eq!(
            current["dns"]["nameserver-policy"]["rule-set:atlas-dns-0000000001"],
            json!(["system"])
        );
        assert_eq!(
            current["dns"]["fake-ip-filter"]
                .as_array()
                .unwrap()
                .last()
                .unwrap(),
            "MATCH,fake-ip"
        );
        let mut disabled = s.clone();
        for group in &mut disabled.groups {
            if group.route == Route::Direct {
                group.enabled = false;
            }
        }
        let original = render(&disabled);
        assert!(original["rule-providers"].is_null());
        for k in ["tun", "proxies", "proxy-groups", "ipv6", "mode"] {
            assert_eq!(current[k], original[k], "{k}");
        }
        for k in [
            "nameserver",
            "direct-nameserver",
            "proxy-server-nameserver",
            "fake-ip-range",
            "default-nameserver",
        ] {
            assert_eq!(current["dns"][k], original["dns"][k], "{k}");
        }
        for mode in [RoutingMode::Global, RoutingMode::Direct] {
            s.routing_mode = mode;
            assert!(render(&s)["rule-providers"].is_null());
        }
        s.routing_mode = RoutingMode::Rule;
        s.dns.fake_ip = false;
        assert!(render(&s)["rule-providers"].is_null());
    }
    #[test]
    fn preserve_legacy_and_protect_unknown_predicates() {
        let mut s =
            settings("rules: ['DOMAIN-SUFFIX,office.test,VPN','DOMAIN,one.office.test,DIRECT']");
        s.rules_semantics_version = 1;
        assert_eq!(
            render(&s)["rule-providers"]["atlas-dns-0000000000"]["payload"],
            json!(["DOMAIN,one.office.test"])
        );
        s.rules_semantics_version = 2;
        assert_eq!(
            render(&s)["rule-providers"]["atlas-dns-0000000000"]["payload"],
            json!(["DOMAIN-SUFFIX,office.test"])
        );
        for rule in ["IP-CIDR,10.1.2.0/24,VPN", "IP-CIDR,192.168.0.0/16,REJECT"] {
            let s = settings(&format!(
                "rules: ['{rule}','DOMAIN-SUFFIX,office.test,DIRECT']"
            ));
            assert!(render(&s)["rule-providers"].is_null());
        }
    }
}
