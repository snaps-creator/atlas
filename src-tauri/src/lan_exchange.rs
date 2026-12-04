//! Bounded application requests carried in an authenticated presence exchange.
//! A write leaves the queue once and can only run on its addressed device.
use super::*;
use std::{collections::BTreeSet, sync::mpsc};

pub(super) struct Job {
    request: Value,
    deadline: Instant,
    reply: mpsc::SyncSender<Result<Value, String>>,
}

pub(super) fn targets(cfg: &Config) -> BTreeSet<IpAddr> {
    bootstrap_targets(cfg, option_env!("ATLAS_LAN_PRESENCE_SERVER"), option_env!("ATLAS_LAN_PRESENCE_PEERS"))
}

fn bootstrap_targets(cfg: &Config, primary: Option<&str>, alternatives: Option<&str>) -> BTreeSet<IpAddr> {
    if !cfg.enabled || cfg.key.is_none() || cfg.presence_server.as_deref() == Some("") { return BTreeSet::new(); }
    let seeds = primary.into_iter().chain(alternatives.into_iter().flat_map(|s| s.split(',')).take(8))
        .filter(|_| !cfg.presence_custom).filter_map(|s| address(s).ok().map(|a| a.ip()));
    cfg.presence_server.iter().chain(cfg.peers.iter().filter(|p|
        !cfg.presence_devices.iter().any(|d|d.id==p.id && d.via!=d.address)).map(|p| &p.address))
        .filter_map(|s| address(s).ok().map(|a| a.ip())).chain(cfg.known_hosts.iter().copied())
        .chain(cfg.presence_devices.iter().filter(|d|d.address==d.via).map(|d|d.via)).chain(seeds).collect()
}

// Share only addresses previously contacted or authenticated on this PC. Hints
// received from a third peer must first acquire their own proof before forwarding.
pub(super) fn observed_hosts(cfg: &Config, destination: IpAddr) -> Vec<IpAddr> {
    let saved = cfg.peers.iter().filter(|p| !cfg.presence_devices.iter()
        .any(|d| d.id == p.id && d.via != d.address))
        .filter_map(|p| address(&p.address).ok().map(|a| a.ip()));
    let direct = cfg.presence_devices.iter().filter(|d| d.address == d.via).map(|d| d.address);
    saved.chain(direct).filter(|ip| *ip != destination && (!ip.is_loopback() || destination.is_loopback()))
        .collect::<BTreeSet<_>>().into_iter().take(32).collect()
}

pub(super) fn new_hosts(cfg: &Config, hosts: &Value, source: IpAddr) -> Vec<IpAddr> {
    let mut found = Vec::new();
    if !cfg.enabled || cfg.presence_server.as_deref() == Some("") { return found; }
    for value in hosts.as_array().into_iter().flatten().take(32) {
        let Some(ip) = value.as_str().and_then(|v| address(v).ok()).map(|a| a.ip()) else { continue; };
        if ip != source && (!ip.is_loopback() || source.is_loopback())
            && cfg.known_hosts.len() + found.len() < 64 && !cfg.known_hosts.contains(&ip) && !found.contains(&ip) {
            found.push(ip);
        }
    }
    found
}

impl Lan {
    pub(super) fn presence_targets(&self) -> BTreeSet<IpAddr> {
        targets(&self.state.lock().unwrap().config)
    }

    pub(super) fn reply_to_presence(&self, stream: &mut TcpStream, packet: &Value, key: [u8;32]) -> Result<(),String> {
        let id = packet["deviceId"].as_str().ok_or("Нет ID компьютера")?;
        let (mut answer, job) = {
            let mut s = self.state.lock().unwrap();
            if !s.config.enabled || s.config.key != Some(key) { return Err("Доступ к диагностике изменился".into()); }
            let mut answer = json!({"id":packet["id"],"presenceAccepted":true});
            let job = if packet["reverse"] == true {
                let own_ip = stream.local_addr().map_err(|e|e.to_string())?.ip();
                let destination = stream.peer_addr().map_err(|e| e.to_string())?.ip();
                answer["hosts"] = json!(observed_hosts(&s.config, destination));
                answer["responder"] = json!({"deviceId":s.config.id,"name":s.config.name,"address":own_ip});
                let queue = s.presence.jobs.get_mut(id);
                queue.and_then(|q| { q.retain(|j| j.deadline > Instant::now()); q.pop_front() })
            } else { None };
            (answer, job)
        };
        if let Some(job) = &job { answer["request"] = job.request.clone(); }
        write_frame(stream,&seal(&key,&answer,RESPONSE_AAD)?)?;
        if let Some(job) = job {
            let timeout = if job.request["action"]=="manage" {300} else {10};
            let result = read_frame_for(stream,LIMIT+28,Duration::from_secs(timeout))
                .and_then(|bytes|open(&key,&bytes,RESPONSE_AAD))
                .and_then(|reply| if reply["id"]==job.request["id"] { Ok(reply) } else {Err("Устаревший ответ".into())});
            let _ = job.reply.send(result);
        }
        Ok(())
    }

    pub(super) fn accept_presence_reply(&self, socket:&mut TcpStream, reply:&Value, key:[u8;32], server:IpAddr) -> Result<(),String> {
        {
            let mut state = self.state.lock().unwrap();
            if !state.config.enabled || state.config.key != Some(key) || !targets(&state.config).contains(&server) {
                return Err("Разрешение на обмен изменилось".into());
            }
            let discovered = new_hosts(&state.config, &reply["hosts"], server);
            if !discovered.is_empty() {
                let mut next = state.config.clone();
                next.known_hosts.extend(discovered);
                self.persist(&next)?;
                state.config = next;
            }
        }
        if reply["responder"].is_object() {
            let mut device=reply["responder"].clone();
            device["address"]=json!(server);
            self.record_presence(&device,key,server,crate::model::now(),false)?;
        }
        if let Some(request) = reply.get("request") {
            if request["expectedId"].as_str() != Some(&self.state.lock().unwrap().config.id) {
                return Err("Запрос предназначен для другого устройства".into());
            }
            let response=self.local_response(request,key).unwrap_or_else(|e|json!({"id":request["id"],"error":e}));
            write_frame(socket,&seal(&key,&response,RESPONSE_AAD)?)?;
        }
        Ok(())
    }

    fn reverse_call(&self, id:&str, request:&Value, key:[u8;32], timeout:Duration) -> Option<Result<Value,String>> {
        let (tx,rx)=mpsc::sync_channel(1);
        let pickup=Duration::from_secs(35);
        {
            let mut s=self.state.lock().unwrap();
            if !s.config.enabled || s.config.key!=Some(key) || !s.presence.can_call(id) {return None;}
            let queue=s.presence.jobs.entry(id.into()).or_default();
            queue.retain(|j| j.deadline>Instant::now());
            if queue.len()>=4 {return Some(Err("На этом ПК уже выполняются сетевые запросы".into()));}
            queue.push_back(Job {request:request.clone(),deadline:Instant::now()+pickup,reply:tx});
        }
        let result=rx.recv_timeout(pickup+timeout).map_err(|_|"Ответ не получен. Перед повтором изменения обновите список.".to_string()).and_then(|r|r);
        Some(result)
    }

    pub(super) fn exchange_with_peer(&self, addr:SocketAddr, request:&Value, key:[u8;32], timeout:Duration) -> Result<Value,String> {
        let id=request["expectedId"].as_str().unwrap_or("");
        let behind_nat=self.state.lock().unwrap().config.presence_devices.iter().any(|d|d.id==id && d.address!=d.via);
        if behind_nat {
            if let Some(result)=self.reverse_call(id,request,key,timeout) { return result; }
        }
        let mut stream=match TcpStream::connect_timeout(&addr,Duration::from_secs(3)) {
            Ok(stream)=>stream,
            Err(error)=>{
                if let Some(result)=self.reverse_call(id,request,key,timeout) {return result;}
                return Err(format!("Компьютер не ответил по адресу {addr}: {error}"));
            }
        };
        let mut packet = request.clone();
        if matches!(request["action"].as_str(), Some("report" | "status" | "capture")) {
            let state = self.state.lock().unwrap();
            let cfg = &state.config;
            if cfg.enabled && cfg.key == Some(key) && cfg.presence_server.as_deref() != Some("") {
                let local_ip = stream.local_addr().map_err(|e| e.to_string())?.ip();
                packet["sender"] = json!({"deviceId":cfg.id,"name":cfg.name,"address":local_ip});
            }
        }
        write_frame(&mut stream, &seal(&key, &packet, REQUEST_AAD)?)?;
        let bytes=read_frame_for(&mut stream,LIMIT+28,timeout).map_err(|e|format!("Ответ не получен: {e}. Перед повтором изменения обновите список."))?;
        open(&key,&bytes,RESPONSE_AAD)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fresh_install_can_use_multiple_configured_peers_and_respects_local_override() {
        let primary=Some("192.168.41.97");
        let extra=Some("192.168.41.60,192.168.41.56");
        let mut config=Config{enabled:true,key:Some([7;32]),presence_server:primary.map(String::from),..Config::default()};
        let targets=bootstrap_targets(&config,primary,extra);
        assert_eq!(targets.len(),3);
        assert!(targets.contains(&"192.168.41.60".parse().unwrap()));
        config.presence_server=Some("192.168.41.97".into());
        assert!(bootstrap_targets(&config,Some("192.168.41.109"),extra).contains(&"192.168.41.109".parse().unwrap()));
        config.presence_custom=true;
        config.presence_server=Some("192.168.3.1".into());
        assert_eq!(bootstrap_targets(&config,primary,extra).len(),1);
        config.presence_server=Some(String::new());
        assert!(bootstrap_targets(&config,primary,extra).is_empty());
    }
}
