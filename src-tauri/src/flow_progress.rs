use serde_json::Value;
use std::{collections::HashMap, time::{Duration, Instant}};

#[derive(Default)]
pub(crate) struct Progress {
    node: Option<String>,
    epoch: u64,
    sample: Option<Instant>,
    flows: HashMap<String, Flow>,
    due: Option<Instant>,
    last_signal: Option<Instant>,
}
struct Flow {
    uploaded: u64,
    downloaded: u64,
    waiting: Option<Instant>,
    reported: bool,
}

impl Progress {
    pub(crate) fn select(&mut self, node: Option<&str>) {
        if self.node.as_deref() != node {
            *self = Self {node: node.map(str::to_owned), epoch: self.epoch.wrapping_add(1), ..Self::default()};
        }
    }
    pub(crate) fn ticket(&self) -> Option<u64> { self.node.as_ref().map(|_| self.epoch) }
    pub(crate) fn take_signal(&mut self, now: Instant) -> bool {
        self.due.take().is_some_and(|t| now.saturating_duration_since(t) < Duration::from_secs(10))
    }
    // Reuse snapshots requested by clients. Retain only the opaque flow ID and byte counters.
    pub(crate) fn observe(&mut self, ticket: u64, now: Instant, snapshot: &Value) {
        let Some(node) = self.node.as_deref() else { return };
        if ticket != self.epoch || self.sample.is_some_and(|t| now <= t || now.duration_since(t) < Duration::from_secs(1)) {return;}
        let Some(entries) = snapshot["connections"].as_array() else {return};
        if self.sample.is_some_and(|t| now.duration_since(t)>Duration::from_secs(10)) {self.flows.clear();}
        self.sample=Some(now);
        let mut next=HashMap::new();
        let mut stalled=false;
        for entry in entries.iter().take(128) {
            let Some(chain)=entry["chains"].as_array() else {continue};
            if !chain.iter().any(|v|v==node) || chain.iter().any(|v|v=="DIRECT" || v=="REJECT")
                || !chain.iter().any(|v|v=="ATLAS" || v=="AUTO" || v=="FAILOVER")
                || entry["metadata"]["network"]!="tcp"
                || entry["metadata"]["inboundName"].as_str().is_some_and(|n|n.starts_with("atlas-transfer-")) {continue}
            let (Some(id),Some(up),Some(down))=(entry["id"].as_str(),entry["upload"].as_u64(),entry["download"].as_u64()) else {continue};
            if id.len()>128 {continue}
            let mut f=self.flows.remove(id).unwrap_or(Flow{uploaded:up,downloaded:down,waiting:None,reported:false});
            if down!=f.downloaded || up<f.uploaded {f.waiting=None; f.reported=false;}
            else if up>f.uploaded && down>0 {f.waiting.get_or_insert(now);}
            if !f.reported && f.waiting.is_some_and(|t| now.duration_since(t)>=Duration::from_secs(4)) {
                stalled=true;
                f.reported=true;
            }
            f.uploaded=up; f.downloaded=down;
            next.insert(id.to_owned(),f);
        }
        self.flows=next;
        if stalled && self.last_signal.is_none_or(|t|now.duration_since(t)>=Duration::from_secs(30)) {
            self.due=Some(now); self.last_signal=Some(now);
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn only_recent_unanswered_demand_on_current_route_triggers_a_recheck() {
        let mut p=Progress::default(); p.select(Some("n")); let key=p.ticket().unwrap();
        let t=Instant::now();
        let snapshot=|up:u64,down:u64| json!({"connections":[{"id":"flow","chains":["n","AUTO"],"metadata":{"network":"tcp"},"upload":up,"download":down}]});
        for i in 0..7 {p.observe(key,t+Duration::from_secs(i),&snapshot(4,200));}
        assert!(!p.take_signal(t+Duration::from_secs(6)));
        for i in 7..12 {p.observe(key,t+Duration::from_secs(i),&snapshot(8,200));}
        assert!(p.take_signal(t+Duration::from_secs(11))); assert!(!p.take_signal(t+Duration::from_secs(11)));
        for i in 12..47 {p.observe(key,t+Duration::from_secs(i),&snapshot(8,200));}
        assert!(!p.take_signal(t+Duration::from_secs(46)));
        p.select(None); p.select(Some("n"));assert_ne!(key,p.ticket().unwrap());
        p.observe(key,t+Duration::from_secs(47),&snapshot(9,200));assert!(p.sample.is_none());
    }
}
