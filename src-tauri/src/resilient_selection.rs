//! Service-owned recovery. Workers only propose; the command thread commits.
use crate::{core::ApiClient, model::Settings};
use crate::transfer_probe::{Outcome,Passive};
use crate::path_quality::DISPLAY_CONTROL;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::{HashMap, HashSet}, sync::mpsc, time::{Duration, Instant}};

const QUARANTINE: u64 = 30;
const PROBE_TIMEOUT: u64 = 1500;
const SEARCH_WORKERS: usize = 6;
const ACTIVE_CHECK_INTERVAL: Duration = Duration::from_secs(10);
const SLOW_CONFIRMATIONS: u8 = 3;
// Successful short requests can coexist with a stalled download.
const BODY_FRESH: Duration = Duration::from_secs(30);
fn automatic_selection(settings: &Settings) -> bool {
    matches!(settings.selected.as_str(), "AUTO" | "FAILOVER")
        && settings.routing_mode != crate::model::RoutingMode::Direct
}
fn probe_timeout(settings: &Settings) -> u64 {
    // A user's permitted latency must not exceed the probe's own deadline.
    PROBE_TIMEOUT.max(settings.auto_search_ping_ms.saturating_add(250)).min(10000)
}
fn transfer_renewal_due(confirmed: Option<Instant>, last_poll: Option<Instant>, now: Instant, timeout_ms: u64) -> bool {
    let Some(confirmed_at) = confirmed else { return false };
    // Reserve one short-probe budget for renewal. The displayed proof still
    // expires at its original deadline, even while the new request is pending.
    let lead = Duration::from_millis(timeout_ms).min(ACTIVE_CHECK_INTERVAL);
    let renew_at = confirmed_at + (BODY_FRESH - lead);
    now >= renew_at && last_poll.is_none_or(|started| started < renew_at)
}
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all="SCREAMING_SNAKE_CASE")]
enum Phase {
    #[default] Disconnected, TransferPending, ConnectedHealthy, Degraded, Scanning, Switching,
    Verifying, RefreshingSubscriptions, Rescanning, RecoveryFailed, WaitingRetry,
}
struct Verification { rx: mpsc::Receiver<Option<Outcome>>, generation: u64, candidate: String, previous: Option<String> }
fn remote_probe_failure(error: &str) -> bool {
    matches!(error,"Mihomo API: HTTP 503"|"Mihomo API: HTTP 504")
        || error.contains("Контрольный URL не подтвердил")
}
fn confirm_remote_failure<T>(first: Result<T, String>, confirmation: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    if first.as_ref().err().is_some_and(|error| remote_probe_failure(error)) {
        confirmation()
    } else { first }
}
fn confirmed_probe(client: &ApiClient, name: &str, timeout: u64, cancelled: Option<&std::sync::atomic::AtomicBool>) -> Result<Value, String> {
    confirmed_probe_at(client,name,timeout,cancelled,0)
}
fn confirmed_probe_at(client: &ApiClient, name: &str, timeout: u64, cancelled: Option<&std::sync::atomic::AtomicBool>, control: usize) -> Result<Value,String> {
    confirm_remote_failure(control_probe(client, name, timeout, cancelled, control), || {
        let result=control_probe(client, name, timeout, cancelled, 1-control);
        client.event(json!({"at":crate::model::now(),"kind":"active_node_confirmation",
            "name":name,"responded":result.is_ok(),"control":"https"}));
        result
    })
}
fn control_probe(client: &ApiClient, name: &str, timeout: u64, cancelled: Option<&std::sync::atomic::AtomicBool>, index: usize) -> Result<Value,String> {
    crate::latency::verified_probe_with(client, name, client.monitor_control(index), timeout, cancelled)
        .map(|mut result| { result["qualityControl"]=json!(index); result })
}
fn display_rtt(client: &ApiClient, name: &str, timeout: u64, cancelled: &std::sync::atomic::AtomicBool) -> Result<Value,String> {
    crate::latency::verified_probe_with(client, name, client.display_control(), timeout, Some(cancelled))
        .map(|mut result| { result["qualityControl"] = json!(DISPLAY_CONTROL); result })
}
fn confirm_display_timeout(client: &ApiClient, name: &str, timeout: u64,
    cancelled: &std::sync::Arc<std::sync::atomic::AtomicBool>, control: usize,
    slot: std::sync::Arc<std::sync::Mutex<()>>) -> Result<Value,String> {
    let (start, wait) = mpsc::channel();
    let (send, result) = mpsc::channel();
    let peer = name.to_owned();
    let secondary = client.clone();
    let generation = cancelled.clone();
    // Allow a normal, fast success to settle without querying the other URL.
    // An early remote failure starts corroboration immediately. A pending
    // primary starts it after one service tick, with the original timeout.
    let _ = std::thread::Builder::new().name("atlas-timeout-confirm".into()).spawn(move || {
        let Ok(_guard) = slot.try_lock() else {return};
        if matches!(wait.recv_timeout(Duration::from_millis(100)), Err(mpsc::RecvTimeoutError::Disconnected)) {return}
        let _ = send.send(control_probe(&secondary, &peer, timeout, Some(&generation), 1-control));
    });
    let primary = control_probe(client, name, timeout, Some(cancelled), control);
    confirm_remote_failure(primary, || {
        let _ = start.send(());
        // An outstanding corroboration or an unavailable worker falls back to
        // the ordinary sequential check. Never treat worker failure as node failure.
        let second = result.recv().unwrap_or_else(|_| control_probe(client, name, timeout, Some(cancelled), 1-control));
        client.event(json!({"at":crate::model::now(),"kind":"active_node_confirmation",
            "name":name,"responded":second.is_ok(),"control":"https"}));
        second
    })
}
pub(crate) fn node_key(node: &Value) -> String {
    format!("{:x}", Sha256::digest(crate::model::repository::runtime_node(node).to_string().as_bytes()))
}
fn endpoint(node: &Value) -> String {
    format!("{}:{}",node["server"].as_str().unwrap_or(""),node["port"].as_u64().unwrap_or(0))
}
fn ingress(node:&Value) -> Option<(String,String,String)> {
    let (host,port)=if node["type"]=="xray" {
        let profile=&node["xray"];
        let (index,_)=crate::probe_state::profile_outbound(profile)?;
        let outbound=&profile["outbounds"][index];
        if outbound["proxySettings"]["tag"].is_string() || outbound["streamSettings"]["sockopt"]["dialerProxy"].is_string() {return None;}
        let peer=["vnext","servers"].iter().find_map(|k|outbound["settings"][k][0].as_object())?;
        (peer.get("address")?.as_str()?,peer.get("port")?.as_u64()?)
    } else {
        if node["dialer-proxy"].is_string() {return None;}
        (node["server"].as_str()?,node["port"].as_u64()?)
    };
    let host=host.trim_matches(['[',']']).trim_end_matches('.').to_lowercase();
    let prefix=match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip))=>{let [a,b,c,_]=ip.octets();format!("{a}.{b}.{c}.0/24")},
        Ok(std::net::IpAddr::V6(ip))=>{let s=ip.segments();format!("{:x}:{:x}:{:x}::/48",s[0],s[1],s[2])},
        Err(_)=>String::new(),
    };
    Some((format!("{host}:{port}"),prefix,host))
}
fn failed_endpoint(line: &str) -> Option<String> {
    if line.starts_with("ATLAS_EVENT") || !line.contains("dial ATLAS") || !line.contains("connect error:") { return None; }
    let before = line.split(" connect error:").next()?;
    Some(before.rsplit("error: ").next()?.trim().to_owned())
}
pub(crate) fn candidates(settings: &Settings, proxies: &Value, blocked: &HashSet<String>, _now: u64) -> Vec<String> {
    ranked_candidates(settings,proxies,blocked,&HashMap::new())
}
fn ranked_candidates(settings: &Settings, proxies: &Value, blocked: &HashSet<String>, quality: &HashMap<String,crate::path_quality::History>) -> Vec<String> {
    let now=Instant::now();
    let mut nodes: Vec<_> = settings.servers().into_iter().filter(|n| !blocked.contains(&node_key(n))).collect();
    nodes.sort_by_cached_key(|n| {
        let p=&proxies["proxies"][n["name"].as_str().unwrap_or("")];
        (quality.get(&node_key(n)).map_or(0,|h|h.penalty(now,settings.auto_search_ping_ms)),p["alive"] != true,p["history"].as_array()
            .and_then(|h|h.last()).and_then(|v|v["delay"].as_u64()).unwrap_or(u64::MAX))
    });
    // Credentials/transport are part of identity; display aliases are not.
    let mut identities=HashSet::new();
    let nodes:Vec<_>=nodes.into_iter().filter(|n| { let mut config=(*n).clone();
        if let Some(object)=config.as_object_mut() { object.remove("name"); }
        identities.insert(node_key(&config))
    }).collect();
    // Round-robin source/transport families within each evidence tier. A large
    // subscription cannot fill all six workers with the same kind of path.
    // Subscription IDs identify configurations, not proven independent networks.
    let sources:HashMap<_,_>=settings.subscriptions.iter().flat_map(|s|s.servers.iter()
        .filter_map(move |n|n["name"].as_str().map(|name|(name,s.id.as_str())))).collect();
    let mut seen:HashMap<(u8,bool,String),usize>=HashMap::new();
    let mut network_counts=HashMap::new();
    let failed:HashSet<_>=settings.servers().iter().filter(|n|blocked.contains(&node_key(n))).filter_map(ingress).collect();
    let mut ordered:Vec<_>=nodes.into_iter().enumerate().map(|(index,n)| {
        let name=n["name"].as_str().unwrap_or("");
        let stream=&n["xray"]["outbounds"][0]["streamSettings"];
        let family=format!("{}|{}|{}|{}",sources.get(name).copied().unwrap_or(""),n["type"],stream["network"],stream["security"]);
        let penalty=quality.get(&node_key(&n)).map_or(0,|h|h.penalty(now,settings.auto_search_ping_ms));
        let unavailable=proxies["proxies"][name]["alive"]!=true;
        let network=ingress(&n);
        let related=network.as_ref().is_some_and(|(_,prefix,host)|failed.iter().any(|(_,p,h)|host==h || (!prefix.is_empty() && prefix==p)));
        let bucket=network.as_ref().map(|(_,p,h)|if p.is_empty(){h}else{p}).cloned().unwrap_or_default();
        let net_count=network_counts.entry((penalty,unavailable,bucket)).or_insert(0usize);
        let net_round=if network.is_some(){*net_count}else{0};*net_count+=1;
        let count=seen.entry((penalty,unavailable,family)).or_default();let round=*count;*count+=1;
        ((penalty,unavailable,related,net_round,round,index),name.to_owned())
    }).collect();
    ordered.sort_by_key(|(rank,_)|*rank);ordered.into_iter().map(|(_,name)|name).collect()
}

#[path="standby.rs"]
mod standby;
use standby::Standby;
struct Pending {
    rx: mpsc::Receiver<Value>, generation: u64, repair_only: bool,
    optimizing: bool, cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
}
impl Drop for Pending {
    fn drop(&mut self) { self.cancelled.store(true, std::sync::atomic::Ordering::Release); }
}
struct Quarantine { probe_after: Instant, failures: u32 }
struct NodeSample { checked_at: Instant, primary_delay: Option<(u64,Instant)>, alive: bool }
struct Scheduled {
    rx: mpsc::Receiver<Vec<(String, Option<u64>, bool, usize, Option<Outcome>)>>,
    generation: u64,
}
#[derive(Default)]
pub(crate) struct Recovery {
    confirmed: Option<(String,Instant)>,
    established_node: Option<String>,
    manual_switch: Option<String>,
    last_transfer: Option<(String,Instant,Outcome)>,
    passive: std::sync::Arc<std::sync::Mutex<Passive>>,
    search_round: usize,
    standby: Standby,
    // At most one optional corroborating network request can outlive a fast
    // primary answer, including across route changes and recovery generations.
    timeout_confirmation_slot: std::sync::Arc<std::sync::Mutex<()>>,
    nodes:Option<std::sync::Arc<Vec<Value>>>,
    ingress_count:Option<usize>,
    runtime_settings: Option<std::sync::Arc<Settings>>,
    phase: Phase,
    operation: Option<String>,
    started: Option<Instant>,
    verification: Option<Verification>,
    refreshed: bool,
    refresh_success: bool,
    refresh_after: Option<Instant>,
    refresh_deadline: Option<Instant>,
    refresh_ticket: Option<String>,
    failures: u32,
    notified: bool,
    last_switch: Option<Instant>,
    attempted: HashSet<String>,
    generation: u64,
    route_revision: u64,
    last_line: Option<String>,
    last_environment_check: Option<Instant>,
    blocked: HashMap<String,Quarantine>,
    pending: Option<Pending>,
    retry_at: Option<Instant>,
    needed: bool,
    samples: HashMap<String,NodeSample>,
    quality: HashMap<String,crate::path_quality::History>,
    monitor_sequence: usize,
    last_active: Option<Instant>,
    last_display_error: Option<(String, u64)>,
    urgent_check: bool,
    active: Option<Scheduled>,
    slow_samples: u8,
    observed_current: Option<String>,
    current_since: Option<Instant>,
    improvement: Option<(String,u8)>,
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
}
impl Recovery {
    pub(crate) fn status(&self) -> Value { json!({"phase":self.phase,"operationId":self.operation,
        "configurationVersion":self.generation,"subscriptionsUpdated":self.refresh_success,
        "failureExhausted":self.notified,"transfer":self.last_transfer.as_ref().map(|(_,_,v)|v),
        "knownIngressHosts":self.ingress_count,
        "confirmedNode":self.confirmed.as_ref().filter(|(_, at)| at.elapsed() < BODY_FRESH).map(|(name, _)|name),
        "establishedNode":self.established_node,
        "switchedTo":self.verification.as_ref().filter(|job| job.previous.as_ref().is_some_and(|old| old != &job.candidate)).map(|job| &job.candidate).or(self.manual_switch.as_ref()),
        "standby":self.standby.ready.as_ref().filter(|(_, at)| at.elapsed()<Duration::from_secs(150)).map(|(name,_)|name),
        "refreshTicket":self.refresh_ticket,
        "active":self.observed_current.as_ref().and_then(|name|self.samples.get(name)).map(|s|
            json!({"name":self.observed_current,"delay":s.primary_delay.filter(|(_,at)|at.elapsed()<BODY_FRESH).map(|(ms,_)|ms),"alive":s.alive,"ageMs":s.checked_at.elapsed().as_millis(),"slowSamples":self.slow_samples,"requiredSlowSamples":SLOW_CONFIRMATIONS,"measurement":"http_via_node_ms"}))}) }
    fn transition(&mut self, client: &ApiClient, phase: Phase, kind: &str) {
        self.phase=phase;
        client.event(json!({"at":crate::model::now(),"kind":kind,"phase":phase,
            "operationId":self.operation,"configurationVersion":self.generation,
            "elapsedMs":self.started.map(|at|at.elapsed().as_millis())}));
    }
    pub(crate) fn refresh_finished(&mut self, id: &str, success: bool, client: &ApiClient) -> bool {
        if self.refresh_ticket.as_deref()!=Some(id) { return false; }
        self.refresh_ticket=None;
        self.refresh_success=success; self.refresh_deadline=None;
        if self.pending.is_some() || self.verification.is_some() {
            client.event(json!({"at":crate::model::now(),"kind":"SubscriptionRefreshCompleted","operationId":self.operation}));
            return true;
        }
        self.needed=true; self.retry_at=None;
        self.transition(client,Phase::Rescanning,"SubscriptionRefreshCompleted"); true
    }
    pub(crate) fn latency_policy_changed(&mut self, settings: &Settings) {
        if self.operation.is_some() || self.pending.is_some() || self.verification.is_some() {
            self.configuration_changed();
            return;
        }
        self.runtime_settings = None;
        self.last_active = None;
        let Some(name) = self.observed_current.as_deref() else { return; };
        let Some(sample) = self.samples.get(name) else { return; };
        if !sample.alive { return; } // An emergency takes precedence over a latency preference.
        let now = Instant::now();
        self.slow_samples = settings.servers().iter().find(|node| node["name"] == name)
            .and_then(|node| self.quality.get(&node_key(node)))
            .map_or(0, |history| history.slow_streak(now, settings.auto_search_ping_ms));
        self.needed = automatic_selection(settings) && self.slow_samples >= SLOW_CONFIRMATIONS;
        self.retry_at = None;
        self.last_switch = None;
    }
    /// Subscription commit invalidates samples but preserves the owning incident.
    pub(crate) fn configuration_changed(&mut self) {
        if self.refresh_ticket.is_none() { self.invalidate(); return; }
        self.cancelled.store(true,std::sync::atomic::Ordering::SeqCst);
        self.cancelled=Default::default(); self.generation+=1;
        self.runtime_settings=None;
        self.reset_transfer();
        self.pending=None; self.active=None; self.verification=None;
        self.samples.clear(); self.quality.clear(); self.monitor_sequence=0; self.blocked.clear(); self.last_active=None;
        self.attempted.clear();
    }
    fn exhausted(&mut self, client: &ApiClient, now: Instant, policy: &crate::model::RecoveryPolicy) {
        if self.refresh_ticket.is_some() {
            self.needed=true;
            self.retry_at=Some(now+ACTIVE_CHECK_INTERVAL);
            self.transition(client,Phase::RefreshingSubscriptions,"CachedPoolRetryScheduled");
            return;
        }
        if !self.refreshed && self.refresh_after.is_none_or(|at|now>=at) {
            self.refreshed=true; self.refresh_success=false;
            self.refresh_ticket=Some(uuid::Uuid::new_v4().to_string());
            self.refresh_after=Some(now+Duration::from_secs(policy.refresh_interval_seconds));
            self.refresh_deadline=Some(now+Duration::from_secs(180));
            self.needed=true;
            self.retry_at=Some(now+ACTIVE_CHECK_INTERVAL);
            self.transition(client,Phase::RefreshingSubscriptions,"SubscriptionRefreshStarted");
        } else {
            self.transition(client,Phase::RecoveryFailed,"RecoveryFailed");
            if !self.notified {
                client.event(json!({"at":crate::model::now(),"kind":"RecoveryNotification",
                    "operationId":self.operation,"subscriptionsUpdated":self.refresh_success}));
                self.notified=true;
            }
            self.failures=self.failures.saturating_add(1);
            self.retry_at=Some(now+Duration::from_secs(policy.retry_delay(self.failures)));
            self.needed=true;
            self.transition(client,Phase::WaitingRetry,"RecoveryRetryScheduled");
        }
    }
    pub(crate) fn path_epoch(&self) -> (u64,u64) { (self.generation,self.route_revision) }
    pub(crate) fn network_changed(&mut self) {
        self.blocked.clear();
        self.invalidate();
    }
    pub(crate) fn selection_committed(&mut self, before: Option<String>, after: Option<String>) {
        let same=after.is_some() && before==after;
        let established=self.established_node.take().filter(|name|same && Some(name)==after.as_ref());
        let sample=established.as_ref().and_then(|name|self.samples.remove(name));
        self.invalidate();
        if let Some(name)=after {
            self.observed_current=Some(name.clone());
            self.phase=Phase::TransferPending;
            if !same && before.is_some() { self.manual_switch=Some(name.clone()); }
            self.established_node=established;
            if let Some(sample)=sample { self.samples.insert(name,sample); }
        }
    }
    #[cfg(test)]
    pub(crate) fn propose_for_test(&mut self, value: Value) {
        let (tx,rx)=mpsc::channel();tx.send(value).unwrap();
        self.pending=Some(Pending{rx,generation:self.generation,repair_only:false,optimizing:false,cancelled:Default::default()});
    }
    #[cfg(test)]
    pub(crate) fn quarantined_count(&self) -> usize { self.blocked.len() }
    pub fn invalidate(&mut self) {
        self.reset_transfer();
        self.runtime_settings=None;
        self.cancelled.store(true,std::sync::atomic::Ordering::SeqCst);
        self.cancelled=Default::default();
        self.generation += 1; self.pending = None; self.needed = false; self.retry_at = None;
        self.samples.clear(); self.quality.clear(); self.monitor_sequence=0; self.last_active = None;
        self.observed_current = None;
        self.current_since = None; self.improvement = None; self.active = None; self.slow_samples = 0;
        self.verification=None; self.operation=None; self.phase=Phase::Disconnected;
        self.attempted.clear();
        self.refreshed=false; self.refresh_deadline=None; self.failures=0; self.notified=false;
        self.refresh_ticket=None;
    }
    fn poll_active(&mut self, client: &ApiClient, settings: &Settings, now: Instant) {
        let Some(job) = &self.active else { return; };
        let result = job.rx.try_recv();
        if matches!(result, Err(mpsc::TryRecvError::Empty)) { return; }
        let job = self.active.take().unwrap();
        if job.generation != self.generation { return; }
        self.manual_switch=None;
        let Ok(results) = result else { return; };
        for (name, delay, alive, control, evidence) in results {
            if self.observed_current.as_ref() != Some(&name) {
                self.observed_current = Some(name.clone()); self.current_since = Some(now);
                self.slow_samples = 0; self.improvement = None;
                self.confirmed=None;
                self.established_node=None;
            }
            if let Some(outcome)=evidence {
                self.last_transfer=Some((name.clone(),now,outcome));
                match outcome {
                    Outcome::Complete => {
                        self.confirmed = Some((name.clone(), now));
                        self.established_node = Some(name.clone());
                    }
                    Outcome::Stalled | Outcome::Incomplete | Outcome::NoBody | Outcome::Slow => self.confirmed = None,
                    // An inconclusive renewal neither revokes nor extends the
                    // last proof. status() still expires it at its original time.
                    _ => {}
                }
            }
            let node = settings.subscriptions.iter().flat_map(|source| &source.servers)
                .find(|n| n["name"] == name);
            let key = node.map(node_key).unwrap_or_else(|| name.clone());
            let history=self.quality.entry(key).or_default();history.record(now,control,delay,alive);
            self.slow_samples=if alive {history.slow_streak(now,settings.auto_search_ping_ms)} else {0};
            let quality=history.summary(now);
            if evidence == Some(Outcome::Complete) && alive && self.slow_samples < SLOW_CONFIRMATIONS && self.operation.is_none()
                && self.samples.get(&name).is_some_and(|previous| previous.alive) {
                self.needed = false;
            }
            if self.slow_samples == 0 {
                self.improvement = None;
            }
            if evidence == Some(Outcome::Complete) && self.operation.is_some()
                && matches!(self.phase, Phase::WaitingRetry | Phase::RefreshingSubscriptions)
                && self.verification.is_none() && self.pending.is_none() {
                // An outage can end while subscription refresh or retry backoff
                // is still pending. Successful bytes on the selected route settle it.
                self.needed=false; self.retry_at=None; self.failures=0; self.notified=false;
                self.refreshed=false; self.refresh_ticket=None; self.refresh_deadline=None;
                self.attempted.clear();
                self.transition(client, Phase::ConnectedHealthy, "RecoverySucceeded");
                self.operation=None;
            }
            if !alive {
                self.confirmed = None;
                self.established_node = None;
                if self.pending.as_ref().is_some_and(|p| p.optimizing) {
                    self.pending = None;
                    self.retry_at = None;
                }
                if !automatic_selection(settings) { self.phase = Phase::Degraded; }
            }
            if automatic_selection(settings) && (!alive || self.slow_samples >= SLOW_CONFIRMATIONS) {
                // Search immediately; only a verified replacement may change the route.
                self.needed = true;
                if !alive && self.operation.is_none() { self.phase=Phase::Degraded; }
                if self.operation.is_none() || (!alive && self.samples.get(&name).is_some_and(|s|s.alive)) { self.retry_at = None; }
                // Do not wait for a second diagnosis of the failed node.
                if let Some(node) = node.filter(|_| evidence == Some(Outcome::Stalled)) {
                    self.blocked.entry(node_key(node)).or_insert(Quarantine {
                        probe_after: now + Duration::from_secs(60), failures: 0 });
                }
            }
            client.event(json!({"at":crate::model::now(),"kind":"active_node_sample",
                "name":name,"delay":delay,"responded":alive,"slowSamples":self.slow_samples,"quality":quality,"control":control,
                "event":if !alive && delay.is_some() {"TUNNEL_FAILURE"} else if !alive {"TIMEOUT"} else if self.slow_samples>0 {"HIGH_LATENCY"} else {"HEALTHY"},
                "measurement":"http_via_node_ms","configurationVersion":self.generation,"operationId":self.operation}));
            let primary_delay=if !alive {None} else if control==DISPLAY_CONTROL {
                delay.map(|ms|(ms,now))
            } else {self.samples.get(&name).and_then(|s|s.primary_delay)};
            self.samples.insert(name, NodeSample {checked_at:now,primary_delay,alive});
            if alive && self.operation.is_none() && !self.needed {
                self.phase=if self.confirmed.as_ref().is_some_and(|(_,at)|now.saturating_duration_since(*at)<BODY_FRESH) {
                    Phase::ConnectedHealthy
                } else {Phase::TransferPending};
            }
        }
    }
    fn monitor(&mut self, client: ApiClient, settings: &Settings, now: Instant) {
        if settings.routing_mode == crate::model::RoutingMode::Direct {return;}
        if self.active.is_some() { return; }
        let timeout = probe_timeout(settings);
        let renew = transfer_renewal_due(self.confirmed.as_ref().map(|(_, at)| *at), self.last_active, now, timeout);
        if !renew && self.last_active.is_some_and(|at|now.duration_since(at)<ACTIVE_CHECK_INTERVAL) { return; }
        self.last_active = Some(now);
        let control=self.monitor_sequence%2;self.monitor_sequence=self.monitor_sequence.wrapping_add(1);
        let measure_display=control==0 || self.slow_samples>0;
        let (tx,rx)=mpsc::channel();
        self.active=Some(Scheduled{rx,generation:self.generation});
        let selected = settings.selected.clone();
        let cancelled=self.cancelled.clone();
        let generation=self.generation;
        let operation=self.operation.clone();
        let urgent = std::mem::take(&mut self.urgent_check);
        let sample_ingress=self.monitor_sequence%6==0;
        let confirmed=self.confirmed.clone();
        let previous=self.last_transfer.clone();
        let passive=self.passive.clone();
        let timeout_confirmation_slot=self.timeout_confirmation_slot.clone();
        std::thread::spawn(move || {
            let automatic = matches!(selected.as_str(),"AUTO"|"FAILOVER");
            let name = if automatic {
                match client.api("GET",&format!("/proxies/{selected}"),None) {
                    Ok(v) => v["now"].as_str().map(str::to_owned),
                    Err(e) => { client.event(json!({"at":crate::model::now(),"kind":"active_monitor_error","error":e})); None }
                }
            } else { Some(selected) };
            let results = name.into_iter().filter_map(|name| {
                let reported_timeout=|| client.display_timeout_age(&name).is_some_and(|age|
                    confirmed.as_ref().is_none_or(|(node,at)|node!=&name || age < at.elapsed()));
                let probe=if automatic && reported_timeout() {
                    confirm_display_timeout(&client,&name,timeout,&cancelled,control,timeout_confirmation_slot.clone())
                } else if measure_display && !urgent {
                    // Apply the preference to the same HTTP 204 measurement as the card.
                    // A failed display endpoint is independently checked over HTTPS.
                    confirm_remote_failure(display_rtt(&client,&name,timeout,&cancelled), ||
                        confirmed_probe_at(&client,&name,timeout,Some(&cancelled),1))
                } else {
                    confirmed_probe_at(&client,&name,timeout,Some(&cancelled),control)
                };
                let local_probe_error = probe.as_ref().err().is_some_and(|e| !remote_probe_failure(e));
                if let Err(error)=&probe {
                    if error.starts_with("CANCELLED:") { return None; }
                    if local_probe_error {
                        client.event(json!({"at":crate::model::now(),"kind":"active_monitor_error","event":"TRANSPORT_FAILURE",
                            "configurationVersion":generation,"operationId":operation,"error":error}));
                    }
                }
                let delay=probe.as_ref().ok().and_then(|v|v["delay"].as_u64());
                let mut fresh=confirmed.as_ref().is_some_and(|(node,at)|node==&name && now.saturating_duration_since(*at)<BODY_FRESH);
                // A new timeout on the displayed node challenges its cached body proof.
                // A later completed transfer settles that particular observation.
                let display_failure=reported_timeout();
                if display_failure || urgent || renew { fresh=false; }
                let retry_due=renew || urgent || display_failure || previous.as_ref().is_none_or(|(node,at,outcome)|
                    node!=&name || matches!(outcome, Outcome::Budget | Outcome::LocalError) || now.duration_since(*at)>=BODY_FRESH);
                // The display timeout and failures at both authenticated endpoints
                // agree. Start looking for a working replacement without spending
                // another two body timeouts on the broken member.
                if automatic && display_failure && probe.as_ref().is_err_and(|e|remote_probe_failure(e)) {
                    return Some((name, None, false, control, None));
                }
                let mut evidence=None;
                if !fresh || probe.is_err() || sample_ingress {
                    if let Some((epoch,_,true))=client.transfer_target(&name) {
                        let snapshot=client.controller_api("GET","/connections?atlas_sample=1",None,Some(&cancelled)).unwrap_or(Value::Null);
                        let (complete,changed)=passive.lock().unwrap().observe(epoch,&name,&snapshot);
                        if complete && probe.is_ok() && !urgent && !display_failure {evidence=Some(Outcome::Complete);}
                        if changed {fresh=false;}
                    }
                    if evidence.is_none() && (!fresh || probe.is_err()) && retry_due {
                        evidence=Some(client.transfer.check(&client,&name,&cancelled,control));
                    }
                }
                if cancelled.load(std::sync::atomic::Ordering::Acquire) {return None;}
                // A local diagnostic error is not evidence against the node.
                // A pinned body can still establish a real failure or success.
                if local_probe_error && !matches!(evidence, Some(Outcome::Complete | Outcome::Slow | Outcome::Stalled | Outcome::Incomplete)) {
                    return None;
                }
                let traffic=match evidence {
                    Some(Outcome::Stalled|Outcome::Incomplete)=>false,
                    Some(Outcome::Complete|Outcome::Slow)=>true,
                    _=>probe.is_ok(),
                };
                let measured_control=probe.as_ref().ok().and_then(|v|v["qualityControl"].as_u64()).unwrap_or(control as u64) as usize;
                Some((name,delay,traffic,measured_control,evidence))
            }).collect();
            let _=tx.send(results);
        });
    }
    pub fn tick(&mut self, client: ApiClient, settings: &Settings) {
        // Expand once per configuration generation, never on the packet path.
        let runtime=self.runtime_settings.get_or_insert_with(||
            std::sync::Arc::new(crate::transport_guard::runtime_settings(settings))).clone();
        let settings=runtime.as_ref();
        let now = Instant::now();
        // HealthState owns the debounced asynchronous network observer.
        // A second synchronous Windows query here would block pipe admission
        // and invalidate evidence before that observer confirms an epoch.
        let servers = self.nodes.get_or_insert_with(|| {
            let nodes = settings.servers();
            if !self.blocked.is_empty() {
                let current: HashSet<_> = nodes.iter().map(node_key).collect();
                self.blocked.retain(|key, _| current.contains(key));
            }
            std::sync::Arc::new(nodes)
        }).clone();
        self.ingress_count.get_or_insert_with(||servers.iter().filter_map(ingress).map(|(_,_,h)|h).collect::<HashSet<_>>().len());
        if self.last_environment_check.is_none_or(|at|now.duration_since(at)>=Duration::from_secs(1)) {
        self.last_environment_check=Some(now);
        let (lines,cursor)=client.recovery_log_delta(self.last_line.as_deref()).unwrap_or_default();
        self.last_line=cursor;
        for line in &lines {
            if let Some(peer) = failed_endpoint(line) {
                let matching: Vec<_> = servers.iter().filter(|n|endpoint(n) == peer || ingress(n).is_some_and(|(addr, _, _)| addr == peer)).collect();
                if !matching.is_empty() {
                    if let Some(name)=self.observed_current.as_deref().filter(|name|matching.iter().any(|n|n["name"]==*name)) {
                        client.connection_failed(name,if line.contains("[UDP]") {"udp"} else if line.contains("[TCP]") {"tcp"} else {"unknown"});
                        // Coalesce repeated dial errors; a heavy check already in flight
                        // or a recent unsuccessful recheck need not be duplicated.
                        if self.confirmed.take().is_some() { self.request_path_check(); }
                    }
                    // A single application connection error is not a failed
                    // health check, nor evidence against every node at this IP.
                    // The active monitor confirms failure before replacement.
                    client.event(json!({"at":crate::model::now(),"kind":"endpoint_connection_error",
                        "endpoint":peer,"matchingNodes":matching.len()}));
                }
            }
        }
        let watched=self.observed_current.as_deref().filter(|_|automatic_selection(settings));
        if client.active_flow_stalled(watched,now) { self.request_path_check(); }
        }
        if self.refresh_deadline.is_some_and(|at|now>=at) {
            let id=self.refresh_ticket.clone().unwrap_or_default();
            self.refresh_finished(&id,false,&client);
        }
        if let Some(job)=&self.verification {
            let result=job.rx.try_recv();
            if matches!(result,Err(mpsc::TryRecvError::Empty)) { return; }
            let job=self.verification.take().unwrap();
            if job.generation!=self.generation { return; }
            if let Ok(Some(proof)) = result {
                self.needed=false; self.retry_at=None; self.failures=0; self.notified=false;
                self.samples.remove(&job.candidate);
                self.observed_current=Some(job.candidate); self.last_switch=Some(now);
                self.confirmed=self.observed_current.clone().filter(|_| proof == Outcome::Complete).map(|n|(n,now));
                self.established_node=self.confirmed.as_ref().map(|(name,_)|name.clone());
                self.last_transfer=self.observed_current.clone().map(|n|(n,now,proof));
                self.current_since=Some(now); self.last_active=None; self.active=None;
                self.slow_samples=0; self.refreshed=false;
                self.refresh_ticket=None; self.refresh_deadline=None;
                match proof {
                    Outcome::Complete => {
                        self.transition(&client, Phase::ConnectedHealthy, "SwitchSucceeded");
                        self.transition(&client, Phase::ConnectedHealthy, "RecoverySucceeded");
                        self.attempted.clear();
                        self.operation = None;
                    }
                    Outcome::Stalled | Outcome::Incomplete => {
                        self.needed = true;
                        self.transition(&client, Phase::Degraded, "StandbyTransferFailed");
                    }
                    _ => {
                        self.operation = None;
                        self.transition(&client, Phase::TransferPending, "StandbyTransferUnconfirmed");
                    }
                }
            } else {
                if let Some(node)=settings.servers().iter().find(|n|n["name"]==job.candidate) {
                    self.blocked.insert(node_key(node),Quarantine{probe_after:now+Duration::from_secs(60),failures:1});
                }
                // Restore the previous selector only; health stays degraded until measured.
                if let Some(previous)=job.previous {
                    self.route_revision=self.route_revision.wrapping_add(1);
                    let _=client.api("PUT",&format!("/proxies/{}",settings.selected),Some(json!({"name":previous})));
                }
                self.needed=true; self.retry_at=None;
                self.transition(&client,Phase::Degraded,"SwitchFailed");
            }
        }
        self.poll_active(&client,settings,now);
        if let Some(name) = self.observed_current.as_ref() {
            if let Some(stamp) = client.display_error_at(name) {
                if self.last_display_error.as_ref().is_none_or(|(node, at)| node != name || *at != stamp) {
                    self.last_display_error = Some((name.clone(), stamp));
                    self.request_path_check();
                }
            }
        }
        self.update_standby(&client, settings, now);
        // All selection decisions now pass through the recovery operation.
        let optimizing = self.pending.as_ref().is_some_and(|p| p.optimizing);
        let waiting_for_retry = matches!(self.phase, Phase::WaitingRetry | Phase::RefreshingSubscriptions);
        if self.verification.is_none() && (optimizing || (self.pending.is_none() && (waiting_for_retry ||
            (self.operation.is_none() && (!self.needed || self.slow_samples >= SLOW_CONFIRMATIONS))))) {
            self.monitor(client.clone(),settings,now);
        }
        let automatic = automatic_selection(settings);
        if !automatic { self.needed = false; }
        if self.needed && self.pending.as_ref().is_some_and(|p|p.repair_only) {
            // A quarantine diagnosis must never delay restoring the active path.
            self.pending = None;
        }
        if let Some(p) = &self.pending {
            match p.rx.try_recv() {
                Ok(report) => {
                    let generation = p.generation;
                    let repair_only = p.repair_only;
                    self.pending = None;
                    if generation != self.generation { return; }
                    for test in report["results"].as_array().into_iter().flatten() {
                        if let Some(node)=servers.iter().find(|n|n["name"] == test["name"]) {
                            let key = node_key(node);
                            if test["localError"]!=true {
                                for evidence in test["controls"].as_array().into_iter().flatten() {
                                    if let (Some(control),Some(delay))=(evidence["qualityControl"].as_u64(),evidence["delay"].as_u64()) {
                                        self.quality.entry(key.clone()).or_default().record(now,control as usize,Some(delay),true);
                                    }
                                }
                            }
                            if test["passed"] == true {
                                self.blocked.remove(&key);
                            } else if test["passed"] == false {
                                let failure = self.blocked.entry(key).or_insert(Quarantine {
                                    probe_after: now, failures: 0 });
                                failure.failures = failure.failures.saturating_add(1);
                                let wait = (QUARANTINE.saturating_mul(1u64 << failure.failures.min(2))).min(120);
                                failure.probe_after = now + Duration::from_secs(wait);
                            }
                        }
                    }
                    if repair_only {
                        client.event(json!({"at":crate::model::now(),"kind":"quarantine_recheck","evidence":report}));
                        return;
                    }
                    if !automatic { return; }
                    if report["optimization"]==true && report["candidate"].is_null() {
                        self.needed=false;self.operation=None;
                        self.retry_at=Some(now+Duration::from_secs(settings.recovery_policy.switch_cooldown_seconds));
                        self.last_switch=Some(now);
                        self.phase=if self.confirmed.is_some(){Phase::ConnectedHealthy}else{Phase::TransferPending};
                        return;
                    }
                    if report["candidate"].is_null() && report["results"].as_array().is_some_and(|items|
                        items.iter().any(|v|matches!(v["transfer"].as_str(),Some("control_unavailable"|"incomplete"|"slow"|"budget"|"local_error")))
                        && !items.iter().any(|v|v["passed"]==false)) {
                        self.failures=self.failures.saturating_add(1);
                        self.needed=true;self.retry_at=Some(now+Duration::from_secs(settings.recovery_policy.retry_delay(self.failures)));
                        self.transition(&client,Phase::WaitingRetry,"TransferUnconfirmed");
                        return;
                    }
                    if report["error"].is_string() {
                        self.needed=true;self.retry_at=Some(now+Duration::from_secs(5));
                        self.transition(&client,Phase::WaitingRetry,"ProbeCoordinatorUnavailable");
                        return;
                    }
                    let selected = report["candidate"].as_str().filter(|name| settings.servers().iter().any(|n|
                        n["name"] == *name && self.blocked.get(&node_key(n)).is_none_or(|q| q.probe_after <= now)));
                    let group = settings.selected.as_str();
                    if selected.is_some() { self.route_revision=self.route_revision.wrapping_add(1); }
                    if selected.is_some() { self.active=None; self.last_active=None; }
                    if selected.is_some() { self.transition(&client,Phase::Switching,"CandidateSelected"); }
                    let result = selected.map(|name|client.api("PUT",&format!("/proxies/{group}"),Some(json!({"name":name}))).and_then(|_| {
                        let state=client.api("GET","/proxies",None)?;
                        if state["proxies"][group]["now"] != name { return Err("Ядро не подтвердило выбранную альтернативу".into()); }
                        Ok(json!({"confirmedSelection":name}))
                    }));
                    if result.as_ref().is_some_and(|r|r.is_ok()) {
                        let candidate=selected.unwrap().to_owned();
                        self.attempted.insert(candidate.clone());
                        let (tx,rx)=mpsc::channel();
                        self.verification=Some(Verification{rx,generation:self.generation,candidate:candidate.clone(),previous:self.observed_current.clone()});
                        self.transition(&client,Phase::Verifying,"SwitchStarted");
                        let (client,cancelled)=(client.clone(),self.cancelled.clone());
                        let group=settings.selected.clone();
                        let cached_standby = report["warmStandby"] == true;
                        std::thread::spawn(move || {
                            let selected = || client.api_cancellable("GET",&format!("/proxies/{group}"),None,Some(&cancelled))
                                .is_ok_and(|v|v["now"]==candidate);
                            // A cached standby can share the failure of the old path. User
                            // traffic can use the new selector while the worker checks it.
                            let proof = if !selected() { None } else if cached_standby {
                                let outcome = client.transfer.check(&client, &candidate, &cancelled, 0);
                                selected().then_some(outcome)
                            } else {
                                Some(Outcome::Complete)
                            };
                            let _ = tx.send(proof);
                        });
                    } else if let Some(name) = selected {
                        // One selector rejection does not exhaust the other verified routes.
                        self.attempted.insert(name.to_owned());
                        self.needed = true;
                        self.retry_at = None;
                        self.transition(&client, Phase::Degraded, "SwitchFailed");
                    } else { self.exhausted(&client,now,&settings.recovery_policy); }
                    client.event(json!({"at":crate::model::now(),"kind":"recovery_result","evidence":report,
                        "operationId":self.operation,"configurationVersion":self.generation,
                        "selectorResult":result.map(|r|r.unwrap_or_else(|e|json!({"error":e}))),
                        "scope":"Replacement answered the control URL; old-node diagnosis is deferred"}));
                }
                Err(mpsc::TryRecvError::Disconnected) => { self.pending = None; self.needed = true; self.retry_at = Some(now + Duration::from_secs(30)); }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if self.pending.is_some() || self.verification.is_some() { return; }
        // The application-owned minute refresh covers every node, including
        // quarantined nodes. Recovery only adds work when the active path needs it.
        if !self.needed { return; }
        if self.retry_at.is_some_and(|t|t>now) { return; }
        // Cooldown suppresses ping oscillation, never a confirmed dead path.
        if self.slow_samples>0 && self.last_switch.is_some_and(|at|now.duration_since(at)<Duration::from_secs(settings.recovery_policy.switch_cooldown_seconds)) { return; }
        if self.operation.is_none() {
            self.refresh_success=false;
            self.operation=Some(uuid::Uuid::new_v4().to_string()); self.started=Some(now);
            self.transition(&client,Phase::Degraded,"ActiveConnectionDegraded");
        }
        if self.phase==Phase::WaitingRetry { self.refreshed=false; }
        if matches!(self.phase, Phase::WaitingRetry | Phase::RefreshingSubscriptions) { self.attempted.clear(); }
        self.transition(&client,Phase::Scanning,"RecoveryStarted");
        self.needed = false;
        self.retry_at = Some(now + Duration::from_secs(30));
        let (tx,rx) = mpsc::channel();
        let mut blocked: HashSet<_> = self.blocked.iter().filter(|(_,b)|b.probe_after > now).map(|(key,_)|key.clone()).collect();
        blocked.extend(servers.iter().filter(|n|n["name"].as_str().is_some_and(|name|self.attempted.contains(name))).map(|n|node_key(n)));
        if let Some(node)=servers.iter().find(|n|n["name"].as_str()==self.observed_current.as_deref()) {
            blocked.insert(node_key(node));
        }
        let settings = settings.clone();
        client.event(json!({"at":crate::model::now(),"kind":"recovery_started","quarantinedNodes":self.blocked.len()}));
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let previous=self.observed_current.clone().filter(|name|!self.attempted.contains(name));
        let quality=self.quality.clone();
        let optimizing=self.slow_samples>=SLOW_CONFIRMATIONS && self.samples.get(self.observed_current.as_deref().unwrap_or("")).is_some_and(|s|s.alive);
        self.pending = Some(Pending{rx,generation:self.generation,repair_only:false,optimizing,cancelled:cancelled.clone()});
        let round=self.search_round;
        self.search_round=self.search_round.wrapping_add(1);
        std::thread::spawn(move || {
            let mut report=verify_replacement_with_quality(&client,&settings,&blocked,previous.as_deref(),cancelled,&quality,optimizing,round);
            report["optimization"]=json!(optimizing);
            let _=tx.send(report);
        });
    }
    fn reset_transfer(&mut self) {
        self.standby=Standby::default();
        self.last_display_error=None; self.urgent_check=false; self.confirmed=None; self.established_node=None; self.manual_switch=None; self.last_transfer=None; self.search_round=0; self.passive=Default::default();
        self.nodes=None; self.ingress_count=None;
    }
    pub(crate) fn request_path_check(&mut self) {
        self.urgent_check=true; self.last_active=None;
    }
}

// Return the first freshly verified replacement, without waiting for a slow
// peer or diagnosing the old node. The shared admission gate caps network work.
#[cfg(test)]
fn verify_replacement(client: &ApiClient, settings: &Settings, blocked: &HashSet<String>, previous: Option<&str>, cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>) -> Value {
    verify_replacement_with_quality(client,settings,blocked,previous,cancelled,&HashMap::new(),true,0)
}
fn verify_replacement_with_quality(client: &ApiClient, settings: &Settings, blocked: &HashSet<String>, previous: Option<&str>, cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>, quality: &HashMap<String,crate::path_quality::History>, optimizing:bool, round:usize) -> Value {
    use std::sync::atomic::Ordering;
    let proxies = match client.api("GET","/proxies",None) { Ok(v)=>v,Err(e)=>return json!({"error":e}) };
    let variants: HashSet<_>=settings.servers().iter().filter(|n|crate::transport_guard::is_variant(n))
        .filter_map(|n|n["name"].as_str().map(str::to_owned)).collect();
    let (protected,ordinary): (Vec<_>,Vec<_>)=ranked_candidates(settings,&proxies,blocked,quality)
        .into_iter().partition(|name|variants.contains(name));
    let mut results=Vec::new();
    // Recovery from a dead path accepts a working link. For latency-driven
    // selection the configured value is the inclusive ceiling on each check.
    let threshold = if optimizing { settings.auto_search_ping_ms } else { u64::MAX };
    let mut remaining=3;
    for (mut names,fragmented) in [(ordinary,false),(protected,true)] {
        if cancelled.load(Ordering::SeqCst) {return json!({"error":"CANCELLED","results":results});}
        if names.is_empty() {continue;}
        let offset=round.wrapping_mul(3)%names.len();
        names.rotate_left(offset);
        names.truncate(12);
        if fragmented {client.event(json!({"kind":"TransportFallbackStarted","at":crate::model::now(),
            "strategy":"tlshello_fragment","candidates":names.len(),"reason":"ordinary candidates did not pass"}));}
        let report=search_replacements(client,settings,names,cancelled.clone(),threshold,&mut remaining);
        results.extend(report["results"].as_array().into_iter().flatten().cloned());
        if report["error"].is_string() || report["candidate"].is_string() {
            let mut report=report;report["results"]=json!(results);report["transportFallback"]=json!(fragmented);return report;
        }
    }
    // Only after exhausting replacements, recheck the old path. A recovered
    // original node must not leave the client searching forever.
    if !optimizing && remaining>0 && !cancelled.load(Ordering::SeqCst) {
        if let Some(name)=previous {
            let outcome=client.transfer.check(client,name,&cancelled,round);
            let passed=match outcome {Outcome::Complete=>Some(true),Outcome::Stalled=>Some(false),_=>None};
            results.push(json!({"name":name,"passed":passed,"transfer":outcome}));
            if outcome==Outcome::Complete {return json!({"candidate":name,"results":results});}
        }
    }
    json!({"candidate":null,"results":results})
}

fn search_replacements(client: &ApiClient, settings: &Settings, names: Vec<String>, cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>, threshold:u64, remaining:&mut usize) -> Value {
    use std::sync::{Arc, atomic::{AtomicBool, AtomicUsize, Ordering}};
    let names=Arc::new(names);
    let next=Arc::new(AtomicUsize::new(0));
    let stop=Arc::new(AtomicBool::new(false));
    let (tx,rx)=mpsc::sync_channel(SEARCH_WORKERS);
    let timeout=if threshold==u64::MAX {probe_timeout(settings).max(5000)} else {probe_timeout(settings)};
    let deadline=Instant::now()+Duration::from_millis((names.len().div_ceil(SEARCH_WORKERS) as u64*(2*(timeout+500))).max(4000));
    for _ in 0..names.len().min(SEARCH_WORKERS) {
        let (names,next,stop,tx,client,cancelled)=(names.clone(),next.clone(),stop.clone(),tx.clone(),client.clone(),cancelled.clone());
        std::thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) && !cancelled.load(Ordering::SeqCst) && Instant::now()<deadline {
                let Some(name)=names.get(next.fetch_add(1,Ordering::SeqCst)) else { break; };
                let optimizing = threshold != u64::MAX;
                let mut result=if optimizing {display_rtt(&client,name,timeout,&cancelled)}
                    else {confirmed_probe(&client,name,timeout,Some(&cancelled))};
                let mut controls=Vec::new();if let Ok(v)=&result {controls.push(v.clone());}
                let within_limit=result.as_ref().is_ok_and(|v|v["delay"].as_u64().is_some_and(|d|d<=threshold));
                // The independent HTTPS control confirms reachability; the
                // displayed primary RTT alone is compared with the preference.
                if optimizing && within_limit {
                    if stop.load(Ordering::SeqCst) || cancelled.load(Ordering::SeqCst) {break;}
                    result=confirmed_probe_at(&client,name,timeout,Some(&cancelled),1);
                    if let Ok(v)=&result {controls.push(v.clone());}
                }
                if cancelled.load(Ordering::SeqCst) {break;}
                let passed=within_limit && result.is_ok();
                let remote_failure=result.as_ref().err().is_some_and(|e|remote_probe_failure(e));
                let local_error=result.is_err() && !remote_failure;
                if tx.send(json!({"name":name,"localError":local_error,"controls":controls,"eligible":passed || (remote_failure && threshold==u64::MAX),"result":result.unwrap_or_else(|e|json!({"error":e}))})).is_err() { break; }
                if local_error { break; }
            }
        });
    }
    drop(tx);
    let mut results=Vec::new();
    while let Ok(mut result)=rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        let candidate=result["name"].clone();
        if result["eligible"]==true && *remaining>0 && !cancelled.load(Ordering::Acquire) {
            *remaining-=1;
            let outcome=client.transfer.check(client,candidate.as_str().unwrap_or(""),&cancelled,*remaining);
            result["transfer"]=json!(outcome);
            result["passed"]=match outcome {Outcome::Complete=>json!(true), Outcome::Stalled=>json!(false), _=>Value::Null};
        }
        let passed=result["passed"]==true;
        results.push(result);
        if passed {stop.store(true,Ordering::Release); return json!({"candidate":candidate,"results":results});}
        if *remaining==0 {break;}
    }
    stop.store(true,Ordering::SeqCst);
    if (*remaining>0 && results.len()<names.len()) || results.iter().any(|r|r["localError"]==true) {
        return json!({"error":"Проверка кандидатов не завершена из-за ошибки контроллера","results":results});
    }
    json!({"candidate":null,"results":results})
}

impl Drop for Recovery {
    fn drop(&mut self) { self.cancelled.store(true,std::sync::atomic::Ordering::SeqCst); }
}
#[cfg(test)]
#[path="recovery_tests.rs"]
mod scenarios;

#[cfg(test)]
fn fixture_proxy_response(request: &str, catalog: Value) -> Value {
    let path = request.split_ascii_whitespace().nth(1);
    if let Some(name) = path.and_then(|path| path.strip_prefix("/proxies/")) {
        if let Some(mut node) = catalog["proxies"].get(name).cloned() {
            node["name"] = json!(name);
            return node;
        }
        return Value::Null;
    }
    catalog
}

pub(crate) fn verify(client: &ApiClient, settings: &Settings, blocked: &HashSet<String>, controls: &[&str]) -> Value {
    verify_progressive(client,settings,blocked,controls,None)
}
fn startup_identity(name: &str) -> String {format!("{:x}",Sha256::digest(name.as_bytes()))}
fn unseen_startup_window(names: &[String], attempted: &mut HashSet<String>, limit: usize) -> Vec<String> {
    if names.iter().all(|name|attempted.contains(&startup_identity(name))) {attempted.clear();}
    names.iter().filter(|name|!attempted.contains(&startup_identity(name))).take(limit).cloned().collect()
}
pub(crate) fn verify_progressive(client: &ApiClient, settings: &Settings, blocked: &HashSet<String>, controls: &[&str], cursor: Option<&std::path::Path>) -> Value {
    let proxies = match client.api("GET","/proxies",None) { Ok(p)=>p,Err(e)=>return json!({"error":e}) };
    let variants: HashSet<_>=settings.servers().iter().filter(|n|crate::transport_guard::is_variant(n))
        .filter_map(|n|n["name"].as_str().map(str::to_owned)).collect();
    let (protected,ordinary): (Vec<_>,Vec<_>)=candidates(settings,&proxies,blocked,crate::model::now())
        .into_iter().partition(|n|variants.contains(n));
    let mut inventory:Vec<_>=settings.servers().iter().map(|n|node_key(n)).collect();inventory.sort();
    let fingerprint=format!("{:x}",Sha256::digest(inventory.join("|").as_bytes()));
    let saved=cursor.and_then(|p|std::fs::read_to_string(p).ok()).and_then(|s|serde_json::from_str::<Value>(&s).ok()).unwrap_or(Value::Null);
    let load_attempted=|field:&str| -> HashSet<String> {
        if saved["inventory"]!=fingerprint {return HashSet::new();}
        saved[field].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect()
    };
    let mut attempted=load_attempted("attempted");let mut variant_attempted=load_attempted("variantAttempted");
    let names=unseen_startup_window(&ordinary,&mut attempted,8);
    let offset=attempted.len();
    let mut report=verify_names(client,&names,controls);
    let tested=report["results"].as_array().map_or(0,Vec::len);
    for name in names.iter().take(tested) {attempted.insert(startup_identity(name));}
    if !report["candidate"].is_string() && !protected.is_empty() {
        let variants=unseen_startup_window(&protected,&mut variant_attempted,4);
        let mut fallback=verify_names(client,&variants,controls);
        for name in variants.iter().take(fallback["results"].as_array().map_or(0,Vec::len)) {variant_attempted.insert(startup_identity(name));}
        report["results"].as_array_mut().unwrap().append(fallback["results"].as_array_mut().unwrap());
        report["candidate"]=fallback["candidate"].clone();report["transportFallback"]=json!(true);
    }
    if report["candidate"].is_string() {attempted.clear();variant_attempted.clear();}
    let next=attempted.len();
    report["search"]=json!({"ordinaryTotal":ordinary.len(),"offset":offset,"ordinaryTested":tested,"nextOffset":next,
        "meaning":"Bounded startup search continues on the next connection attempt; a failed window does not condemn the entire catalog."});
    if let Some(path)=cursor {
        if let Err(error)=std::fs::write(path,json!({"inventory":fingerprint,"offset":next,"attempted":attempted,"variantAttempted":variant_attempted}).to_string()) {report["cursorSaveError"]=json!(error.to_string());}
    }
    client.event(json!({"kind":"startup_candidate_search","at":crate::model::now(),"report":report}));
    report
}

pub(crate) fn verify_names(client: &ApiClient, names: &[String], controls: &[&str]) -> Value {
    let mut results = Vec::new();
    // Recovery stays responsive without competing with a manual pool check.
    for pair in names.chunks(2) {
        results.extend(std::thread::scope(|scope| {
            let jobs: Vec<_> = pair.iter().map(|name|scope.spawn(move || {
                let mut checks = Vec::new();
                for round in 0..2 {
                    let series = std::thread::scope(|scope| {
                        let jobs: Vec<_> = controls.iter().enumerate().map(|(control,url)|scope.spawn(move || {
                            let at = crate::model::now();
                            let result = crate::latency::verified_probe(client,name,url).unwrap_or_else(|e|json!({"error":e}));
                            json!({"round":round,"control":control,"at":at,"result":result})
                        })).collect();
                        jobs.into_iter().map(|job|job.join().unwrap_or(json!({"error":"Probe worker failed"}))).collect::<Vec<_>>()
                    });
                    let passed = series.iter().any(|c|c["result"]["expectedStatusMatched"] == true);
                    checks.extend(series);
                    // One blocked control host does not condemn the VPN node.
                    if !passed { return json!({"name":name,"passed":false,"checks":checks}); }
                    if round == 0 { std::thread::sleep(Duration::from_millis(500)); }
                }
                json!({"name":name,"passed":true,"checks":checks})
            })).collect();
            jobs.into_iter().map(|j|j.join().unwrap_or(json!({"error":"Probe worker failed"}))).collect::<Vec<_>>()
        }));
        if results.iter().any(|r|r["passed"] == true) { break; }
    }
    let candidate = results.iter().find(|r|r["passed"]==true).map(|r|r["name"].clone());
    json!({"candidate":candidate,"results":results})
}

#[cfg(test)]
#[path="../../audit/atlas-security-reliability/active_result_cost.rs"]
mod active_result_cost;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn startup_search_reaches_ninth_node_after_a_fresh_service_client() {
        use std::{io::{Read,Write},net::TcpListener,sync::{Arc,atomic::{AtomicBool,Ordering}}};
        let listener=TcpListener::bind("127.0.0.1:0").unwrap();let port=listener.local_addr().unwrap().port();listener.set_nonblocking(true).unwrap();
        let stop=Arc::new(AtomicBool::new(false));let stopped=stop.clone();
        let worker=std::thread::spawn(move || {
            while !stopped.load(Ordering::SeqCst) {
                if let Ok((mut socket,_))=listener.accept() {
                    std::thread::spawn(move || {
                        // TCP may split the request line and headers across reads.
                        // Classify only a complete request, including under CI load.
                        // Windows inherits the listener's nonblocking mode.
                        socket.set_nonblocking(false).unwrap();
                        socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                        let mut request=Vec::new();let mut part=[0;1024];
                        while !request.ends_with(b"\r\n\r\n") {
                            let size=socket.read(&mut part).unwrap();
                            assert!(size>0,"Fixture received an incomplete HTTP request");
                            request.extend_from_slice(&part[..size]);
                            assert!(request.len()<=16*1024,"Fixture request exceeds its bound");
                        }
                        let request=String::from_utf8_lossy(&request);
                        let failed=request.contains("/delay?") && !request.contains("/node-08/delay?");
                        let body=if request.contains("/delay?") {json!({"delay":40})} else {
                            let proxies:serde_json::Map<_,_>=(0..12).map(|index| {
                                let mut node=json!({"type":"Socks5","alive":false,"extra":{}});
                                for endpoint in crate::latency::ENDPOINTS {node["extra"][format!("{endpoint}?atlas_probe=1")]=json!({"alive":true});}
                                (format!("node-{index:02}"),node)
                            }).collect();fixture_proxy_response(&request,json!({"proxies":proxies}))
                        }.to_string();
                        let status=if failed {504}else{200};let _=write!(socket,"HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body);
                    });
                } else {std::thread::sleep(Duration::from_millis(2));}
            }
        });
        let mut settings=Settings::default();settings.subscriptions.push(crate::model::Subscription{id:"fixture".into(),name:"fixture".into(),masked_url:String::new(),updated_at:0,error:None,source:Default::default(),options:Default::default(),
            servers:(0..12).map(|i|json!({"name":format!("node-{i:02}"),"type":"socks5","server":"127.0.0.1","port":i+1})).collect()});
        let directory=std::env::temp_dir().join(format!("atlas-startup-search-{}",uuid::Uuid::new_v4()));std::fs::create_dir_all(&directory).unwrap();let cursor=directory.join("cursor.json");
        let first=verify_progressive(&ApiClient::loopback_fixture(port).with_probe_settings(&settings),&settings,&HashSet::new(),&crate::latency::ENDPOINTS,Some(&cursor));
        // Recreate all in-memory health state, just as a stopped service does.
        let second=verify_progressive(&ApiClient::loopback_fixture(port).with_probe_settings(&settings),&settings,&HashSet::new(),&crate::latency::ENDPOINTS,Some(&cursor));
        stop.store(true,Ordering::SeqCst);worker.join().unwrap();std::fs::remove_dir_all(directory).unwrap();
        assert!(!first["candidate"].is_string());assert_eq!(first["search"]["ordinaryTested"],8);
        assert_eq!(second["candidate"],"node-08","first={first}; second={second}");assert_eq!(second["search"]["offset"],8);
    }
    #[test]
    fn startup_retries_reach_a_working_node_beyond_the_first_window() {
        let names:Vec<_>=(0..25).map(|n|format!("node-{n}")).collect();
        let mut visited=HashSet::new();let mut attempted=HashSet::new();
        for _ in 0..4 {let batch=unseen_startup_window(&names,&mut attempted,8);visited.extend(batch.clone());attempted.extend(batch.iter().map(|name|startup_identity(name)));}
        assert_eq!(visited.len(),25);
        assert_eq!(unseen_startup_window(&[],&mut HashSet::new(),8),Vec::<String>::new());
        assert_eq!(unseen_startup_window(&["one".into()],&mut HashSet::new(),8),vec!["one"]);
        let mut attempted=HashSet::new();let first=unseen_startup_window(&names,&mut attempted,8);
        attempted.extend(first.iter().map(|name|startup_identity(name)));
        let reordered=names.iter().rev().cloned().collect::<Vec<_>>();
        let next=unseen_startup_window(&reordered,&mut attempted,8);
        assert!(next.iter().all(|name|!first.contains(name)),"Changing health ranks must not skip untested nodes");
    }
    #[test]
    fn confirmed_observer_epoch_discards_quarantine_and_stale_jobs() {
        let now=Instant::now();
        let mut recovery=Recovery::default();
        recovery.blocked.insert("old-node".into(),Quarantine{probe_after:now,failures:1});
        recovery.samples.insert("old-node".into(),NodeSample{checked_at:now,primary_delay:None,alive:false});
        recovery.quality.entry("old-node".into()).or_default().record(now,0,None,false);
        recovery.propose_for_test(json!({"candidate":"old-node"}));
        let previous_epoch=recovery.path_epoch();
        let cancelled=recovery.cancelled.clone();
        recovery.network_changed();
        assert!(cancelled.load(std::sync::atomic::Ordering::SeqCst));
        assert!(recovery.blocked.is_empty() && recovery.samples.is_empty());
        assert!(recovery.quality.is_empty());
        assert!(recovery.pending.is_none() && recovery.active.is_none());
        assert_ne!(recovery.path_epoch(),previous_epoch);
        assert_eq!(recovery.route_revision,0);
    }
    #[test]
    fn manually_selected_server_stays_pinned_above_threshold() {
        let settings=Settings { selected: "active".into(), ..Settings::default() };
        let now=Instant::now();
        let mut recovery=Recovery::default();
        recovery.observed_current=Some("active".into());
        recovery.current_since=Some(now-Duration::from_secs(120));
        recovery.slow_samples=3;
        recovery.improvement=Some(("faster".into(),1));
        recovery.samples.insert("active".into(),NodeSample{checked_at:now,primary_delay:Some((500,now)),alive:true});
        let (tx,rx)=mpsc::channel();
        tx.send(vec![("active".into(),Some(500),true,0,Some(Outcome::Complete))]).unwrap();
        recovery.active=Some(Scheduled{rx,generation:0});
        let core=crate::core::Core::new(Default::default(),Default::default());
        recovery.poll_active(&core.client(),&settings,now);
        assert_eq!(recovery.observed_current.as_deref(),Some("active"));
        assert_eq!(recovery.route_revision,0);
        assert!(!recovery.needed);
    }
    #[test]
    fn http_failure_with_working_https_is_not_a_dead_node() {
        assert_eq!(confirm_remote_failure(Err("Mihomo API: HTTP 504".into()), || Ok(98)),Ok(98));
        assert_eq!(confirm_remote_failure(Err("Mihomo API: HTTP 504".into()), || Err::<u64,_>("Mihomo API: HTTP 504".into())),Err("Mihomo API: HTTP 504".into()));
        assert_eq!(confirm_remote_failure(Ok(60), || panic!("healthy path needs no retry")),Ok(60));
        assert_eq!(confirm_remote_failure(Err::<u64,_>("controller unavailable".into()), || panic!("local errors must not probe remote nodes")),Err("controller unavailable".into()));
    }
    #[test]
    fn replacement_is_returned_before_the_slow_candidate_finishes() {
        use std::{io::{Read,Write}, net::TcpListener, sync::{Arc,Mutex,atomic::{AtomicBool,Ordering}}};
        // Other HTTP tests can leave cancelled workers draining the shared
        // admission gate. Establish an idle gate before measuring this fixture;
        // queue time from a preceding test is not replacement-selection latency.
        let idle:Vec<_>=(0..8).map(|_|crate::query_admission::acquire(true).unwrap()).collect();
        drop(idle);
        let listener=TcpListener::bind("127.0.0.1:0").unwrap();
        let port=listener.local_addr().unwrap().port(); listener.set_nonblocking(true).unwrap();
        let stop=Arc::new(AtomicBool::new(false)); let stopped=stop.clone();
        let (release,wait)=mpsc::channel(); let wait=Arc::new(Mutex::new(wait));
        let slow_finished=Arc::new(AtomicBool::new(false));let observed_slow=slow_finished.clone();
        let server=std::thread::spawn(move || {
            while !stopped.load(Ordering::SeqCst) {
                if let Ok((mut socket,_))=listener.accept() {
                    let wait=wait.clone();
                    let slow_finished=slow_finished.clone();
                    std::thread::spawn(move || {
                        socket.set_nonblocking(false).unwrap();
                        socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                        let mut request=[0;4096]; let n=socket.read(&mut request).unwrap_or(0);
                        let request=String::from_utf8_lossy(&request[..n]);
                        if request.starts_with("GET http://fixture.invalid/") {
                            let size=crate::transfer_probe::BODY;
                            let status=if request.contains("/range?") {format!("206 Test\r\nContent-Range: bytes 0-{}/{size}",size-1)}else{"200 OK".into()};
                            let _=write!(socket,"HTTP/1.1 {status}\r\nContent-Length: {size}\r\nConnection: close\r\n\r\n");
                            let _=socket.write_all(&vec![4;size]);return;
                        }
                        if request.contains("/slow/delay?") { let _=wait.lock().unwrap().recv_timeout(Duration::from_secs(30));slow_finished.store(true,Ordering::SeqCst); }
                        let body=if request.contains("/atlas-test-transfer ") {json!({"now":"fast"})}
                        else if request.contains("/delay?") { json!({"delay":40}) } else {
                            let mut health=json!({"type":"Socks5","alive":true,"extra":{}});
                            for endpoint in crate::latency::ENDPOINTS.into_iter().chain([crate::latency::DISPLAY_URL]) {health["extra"][format!("{endpoint}?atlas_probe=1")]=json!({"alive":true});}
                            fixture_proxy_response(&request,json!({"proxies":{"slow":health.clone(),"fast":health}}))
                        }.to_string();
                        let _=write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body);
                    });
                } else { std::thread::sleep(Duration::from_millis(5)); }
            }
        });
        let mut settings=Settings::default();
        settings.subscriptions.push(crate::model::Subscription { source: Default::default(), options: Default::default(),id:"fixture".into(),name:"fixture".into(),masked_url:String::new(),updated_at:0,error:None,
            servers:vec![json!({"name":"slow","type":"socks5","server":"127.0.0.1","port":1}),json!({"name":"fast","type":"socks5","server":"127.0.0.1","port":2})]});
        let (tx,rx)=mpsc::channel();
        std::thread::spawn(move || { let _=tx.send(verify_replacement(&ApiClient::loopback_fixture(port).with_probe_settings(&settings),&settings,&HashSet::new(),None,Default::default())); });
        let result=rx.recv_timeout(Duration::from_secs(3));
        let returned_before_slow=!observed_slow.load(Ordering::SeqCst);
        let _=release.send(()); stop.store(true,Ordering::SeqCst); server.join().unwrap();
        assert_eq!(result.unwrap()["candidate"],"fast");
        assert!(returned_before_slow,"Replacement waited for the blocked candidate");
    }
    #[test]
    fn controller_errors_do_not_quarantine_remote_nodes() {
        assert!(!remote_probe_failure("Mihomo API недоступен: timeout"));
        assert!(!remote_probe_failure("Сетевая служба занята. Повторите операцию."));
        assert!(remote_probe_failure("Mihomo API: HTTP 504"));
    }
    fn sample(recovery: &mut Recovery, settings: &Settings, delay: Option<u64>) {
        let (tx,rx)=mpsc::channel();
        tx.send(vec![("fixture".into(),delay,delay.is_some(),DISPLAY_CONTROL,Some(if delay.is_some(){Outcome::Complete}else{Outcome::Stalled}))]).unwrap();
        recovery.active=Some(Scheduled{rx,generation:recovery.generation});
        let core=crate::core::Core::new(std::path::PathBuf::new(),std::path::PathBuf::new());
        recovery.poll_active(&core.client(),settings,Instant::now());
    }
    #[test]
    fn manual_switch_is_reported_only_for_an_acknowledged_change_of_concrete_node() {
        let mut recovery=Recovery::default();
        let settings=Settings::default();
        sample(&mut recovery,&settings,Some(50));
        recovery.selection_committed(Some("fixture".into()),Some("fixture".into()));
        assert_eq!(recovery.status()["establishedNode"],"fixture");
        assert!(recovery.status()["switchedTo"].is_null());
        recovery.selection_committed(Some("fixture".into()),Some("new".into()));
        assert_eq!(recovery.status()["switchedTo"],"new");
        assert!(recovery.status()["establishedNode"].is_null());
        assert!(recovery.status()["confirmedNode"].is_null());
        let (tx,rx)=mpsc::channel();
        tx.send(vec![("new".into(),Some(55),true,DISPLAY_CONTROL,Some(Outcome::Complete))]).unwrap();
        recovery.active=Some(Scheduled{rx,generation:recovery.generation});
        recovery.poll_active(&crate::core::Core::new(Default::default(),Default::default()).client(),&settings,Instant::now());
        assert!(recovery.status()["switchedTo"].is_null());
        assert_eq!(recovery.status()["confirmedNode"],"new");
        recovery.selection_committed(None,Some("new".into()));
        assert!(recovery.status()["switchedTo"].is_null());
    }
    #[test]
    fn inconclusive_monitor_keeps_the_link_without_extending_proof_or_triggering_recovery() {
        let settings=Settings::default();
        let client=crate::core::Core::new(Default::default(),Default::default()).client();
        let mut recovery=Recovery::default();
        let started=Instant::now()-BODY_FRESH-Duration::from_secs(1);
        let observe=|r: &mut Recovery, name: &str, outcome: Outcome, now: Instant| {
            let (tx,rx)=mpsc::channel();
            let alive=outcome!=Outcome::Stalled;
            tx.send(vec![(name.to_owned(),Some(45),alive,0,Some(outcome))]).unwrap();
            r.active=Some(Scheduled{rx,generation:r.generation});
            r.poll_active(&client,&settings,now);
        };
        observe(&mut recovery,"old",Outcome::Complete,started);
        for outcome in [Outcome::Budget,Outcome::LocalError,Outcome::ControlUnavailable] {
            observe(&mut recovery,"old",outcome,Instant::now());
            assert_eq!(recovery.confirmed.as_ref().unwrap().1,started);
            assert!(recovery.status()["confirmedNode"].is_null());
            assert_eq!(recovery.status()["establishedNode"],"old");
            assert!(!recovery.needed);
        }
        observe(&mut recovery,"new",Outcome::Budget,Instant::now());
        assert!(recovery.status()["establishedNode"].is_null());
        observe(&mut recovery,"new",Outcome::Complete,Instant::now());
        observe(&mut recovery,"new",Outcome::Stalled,Instant::now());
        assert!(recovery.status()["establishedNode"].is_null());
        assert!(recovery.needed);
    }
    #[test]
    fn active_monitor_requires_sustained_slow_samples() {
        let settings=Settings::default(); let mut recovery=Recovery::default();
        sample(&mut recovery,&settings,Some(151)); assert_eq!(recovery.slow_samples,1); assert!(!recovery.needed);
        sample(&mut recovery,&settings,Some(180)); assert_eq!(recovery.slow_samples,2); assert!(!recovery.needed);
        sample(&mut recovery,&settings,Some(160)); assert_eq!(recovery.slow_samples,3); assert!(recovery.needed);
        sample(&mut recovery,&settings,Some(150)); assert_eq!(recovery.slow_samples,0);
        assert!(!recovery.needed); // A fresh complete body at the inclusive threshold settles an unstarted optimization.
    }
    #[test]
    fn single_high_ping_is_tolerated_but_failure_triggers_recovery() {
        let settings=Settings::default();let mut recovery=Recovery::default();
        sample(&mut recovery,&settings,Some(500));assert!(!recovery.needed);
        sample(&mut recovery,&settings,None);assert!(recovery.needed);
    }
    #[test]
    fn custom_threshold_and_failure_are_independent() {
        let mut settings=Settings::default(); settings.auto_search_ping_ms=500;
        let mut recovery=Recovery::default();
        sample(&mut recovery,&settings,Some(450)); assert_eq!(recovery.slow_samples,0);
        recovery.retry_at=Some(Instant::now()+Duration::from_secs(60));
        sample(&mut recovery,&settings,None);
        assert!(recovery.needed); assert!(recovery.retry_at.is_none());
    }
    #[test]
    fn stale_monitor_result_cannot_override_new_session() {
        let mut recovery=Recovery::default(); let settings=Settings::default();
        let (tx,rx)=mpsc::channel(); tx.send(vec![("old".into(),None,false,0,Some(Outcome::Stalled))]).unwrap();
        recovery.active=Some(Scheduled{rx,generation:1});
        recovery.generation=2;
        let core=crate::core::Core::new(std::path::PathBuf::new(),std::path::PathBuf::new());
        recovery.poll_active(&core.client(),&settings,Instant::now());
        assert!(!recovery.needed); assert!(recovery.samples.is_empty());
    }
    #[test]
    fn quarantine_is_bound_to_node_configuration() {
        let mut s=Settings::default();
        s.subscriptions.push(crate::model::Subscription { source: Default::default(), options: Default::default(),id:"x".into(),name:"x".into(),masked_url:"".into(),updated_at:0,error:None,
            servers:vec![json!({"name":"Sweden","server":"1.2.3.4","port":443}),json!({"name":"Germany","server":"1.2.3.4","port":443}),json!({"name":"other","server":"5.6.7.8","port":443})]});
        let p=json!({"proxies":{"Sweden":{"alive":true},"Germany":{"alive":true},"other":{"alive":true}}});
        let first = node_key(&s.servers()[0]);
        assert_eq!(candidates(&s,&p,&HashSet::new(),0),vec!["Sweden","other"]);
        assert_eq!(candidates(&s,&p,&HashSet::from([first]),0),vec!["other","Germany"]);
        let both = s.servers()[..2].iter().map(node_key).collect();
        assert_eq!(candidates(&s,&p,&both,0),vec!["other"]);
        assert_eq!(failed_endpoint("[TCP] dial ATLAS error: 1.2.3.4:443 connect error: context deadline exceeded"),Some("1.2.3.4:443".into()));
        assert!(failed_endpoint("[TCP] dial DIRECT error: dns resolve failed").is_none());
        assert!(failed_endpoint("ATLAS_EVENT {\"trigger\":\"[TCP] dial ATLAS error: 1.2.3.4:443 connect error: timeout\"}").is_none());
    }
    #[test] fn candidates_interleave_existing_sources_and_transports_without_mutating_settings() {
        let mut s=Settings::default();
        let node=|name:&str,port:u16,network:&str|json!({"name":name,"type":"socks5","port":port,"xray":{"outbounds":[{"streamSettings":{"network":network}}]}});
        let sub=|id:&str,servers:Vec<Value>|crate::model::Subscription{source:Default::default(),options:Default::default(),id:id.into(),name:id.into(),masked_url:String::new(),updated_at:0,error:None,servers};
        s.subscriptions.push(sub("one",vec![node("a",1,"raw"),node("b",2,"raw"),node("c",3,"ws")]));
        s.subscriptions.push(sub("two",vec![node("d",4,"raw")]));
        let before=serde_json::to_value(&s).unwrap();
        assert_eq!(candidates(&s,&Value::Null,&HashSet::new(),0),vec!["a","c","d","b"]);
        let mut h=crate::path_quality::History::default();for _ in 0..3 {h.record(Instant::now(),0,Some(900),true);}
        let quality=HashMap::from([(node_key(&s.servers()[0]),h)]);
        assert_eq!(ranked_candidates(&s,&Value::Null,&HashSet::new(),&quality),vec!["b","c","d","a"]);
        assert_eq!(serde_json::to_value(&s).unwrap(),before);
    }
}
