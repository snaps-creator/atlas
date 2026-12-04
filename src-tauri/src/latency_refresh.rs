//! Application-owned display measurements. One bounded batch, shared by timer,
//! navigation and manual requests. No window/React lifetime owns network work.
use crate::{latency, published_state::{ReadSnapshot, ReadState}};
use serde_json::{json, Value};
use std::{collections::BTreeMap, sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}}, time::{Duration, Instant}};
use tauri::Emitter;
#[cfg(test)]
#[path="latency_refresh_pass_tests.rs"]
mod pass_tests;

pub const FRESH_FOR: Duration = Duration::from_millis(crate::probe_state::FRESH_MS);
const REFRESH_AFTER: Duration = Duration::from_secs(60);
const RETRY_AFTER: Duration = REFRESH_AFTER;

#[derive(Clone)]
struct Entry {
    identity: String,
    attempt: u64,
    pending: bool,
    requested: bool,
    due: Instant,
    completed: Option<Instant>,
    result: Value,
    needs_full: bool,
    retry_full_offline: bool,
}
#[derive(Default)]
struct Catalog {
    entries: BTreeMap<String, Entry>,
    context: String,
    generation: u64,
    sequence: u64,
    batch_running: bool,
    revision: Option<u64>,
    live: Option<(Instant, Value)>,
    priority: std::collections::HashSet<String>,
    visible: Option<(Instant,std::collections::HashSet<String>)>,
}
#[derive(Clone)]
struct Ticket { name: String, identity: String, generation: u64, attempt: u64, quick: bool, retry_full_offline: bool }

impl Catalog {
    fn invalidate(&mut self, now: Instant) {
        self.generation += 1;
        self.live = None;
        for entry in self.entries.values_mut() {
            entry.result = Value::Null;
            entry.completed = None;
            entry.pending = false;
            entry.requested = false;
            entry.needs_full = false;
            entry.retry_full_offline = false;
            entry.due = now;
        }
    }
    fn reconcile(&mut self, identities: BTreeMap<String, String>, context: String, now: Instant) {
        if self.context != context {
            self.context = context;
            self.invalidate(now);
        }
        self.entries.retain(|name, entry| identities.get(name) == Some(&entry.identity));
        for (name, identity) in identities {
            self.entries.entry(name).or_insert(Entry {identity, attempt:0, pending:false, requested:false,
                due:now, completed:None, result:Value::Null, needs_full:false, retry_full_offline:false});
        }
    }
    fn request(&mut self, name: Option<&str>, force: bool, now: Instant) {
        if !force { return; }
        for (key, entry) in &mut self.entries {
            if name.is_some_and(|name|name != key) {continue;}
            // Retire this ticket, including in-flight work. The existing worker
            // exits before the scheduler starts the replacement; clicks never
            // create another batch or allow its old replies to satisfy a restart.
            entry.pending = false;
            entry.requested = true;
            entry.needs_full = false;
            entry.due = now;
            mark_pending(&mut entry.result);
        }
    }
    fn take(&mut self, now: Instant) -> Vec<Ticket> {
        self.take_pass(now,usize::MAX,false)
    }
    fn take_pass(&mut self, now:Instant, limit:usize, phased:bool)->Vec<Ticket> {
        if self.batch_running {return vec![];}
        let mut due: Vec<_> = self.entries.iter().filter(|(_,e)|!e.pending && now >= e.due)
            .map(|(name,e)| {
                let rank=if e.requested {0}else if self.priority.contains(name) {1}
                    else if self.visible.as_ref().is_some_and(|(at,names)|now.saturating_duration_since(*at)<Duration::from_secs(5) && names.contains(name)){2}
                    else if e.result["status"]=="ok" {3}
                    else if !e.needs_full && e.completed.is_none() {4}
                    else if e.needs_full {5}else{6};
                (rank,e.due,name.clone(),phased && !e.needs_full)
            }).collect();
        due.sort();
        let quick=due.first().is_some_and(|d|d.3);
        let tickets = due.into_iter().filter(|d|d.3==quick).take(limit).map(|(_,_,name,_)| {
            let entry = self.entries.get_mut(&name).unwrap();
            self.sequence += 1;
            entry.attempt = self.sequence;
            entry.pending = true;
            entry.requested = false;
            // One disposable core serves the whole offline sweep. Keep its next
            // dispatch together even when individual nodes finish far apart.
            if !phased { entry.due = now + REFRESH_AFTER; }
            mark_pending(&mut entry.result);
            Ticket {name,identity:entry.identity.clone(),generation:self.generation,attempt:entry.attempt,quick,
                    retry_full_offline:!phased && entry.retry_full_offline}
        }).collect::<Vec<_>>();
        self.batch_running = !tickets.is_empty();
        tickets
    }
    fn current(&self, ticket: &Ticket) -> bool {
        ticket.generation == self.generation && self.entries.get(&ticket.name).is_some_and(|e|
            e.identity == ticket.identity && e.attempt == ticket.attempt && e.pending)
    }
    fn accept(&mut self, ticket: &Ticket, result: &Value, now: Instant, wall_ms: u64) -> bool {
        if !self.current(ticket) {return false;}
        let entry = self.entries.get_mut(&ticket.name).unwrap();
        if ticket.quick && result["retryFull"]==true {
            entry.needs_full=true;entry.pending=false;entry.due=now;
            return true;
        }
        if result["status"] == "testing" {
            // Starting work does not erase still-fresh evidence or renew its age.
            mark_pending(&mut entry.result);
            entry.result["lastAttemptAt"] = json!(wall_ms);
            return true;
        }
        let mut value = result.clone();
        let used_full=value.as_object_mut().and_then(|o|o.remove("offlineFullAttempt")).is_some_and(|v|v==true);
        entry.retry_full_offline=used_full && value["status"]!="ok";
        value["lastAttemptAt"] = entry.result.get("lastAttemptAt").cloned().unwrap_or(json!(wall_ms));
        if value.get("measuredAt").is_none() {value["measuredAt"] = json!(wall_ms);}
        value["pending"] = json!(false);
        value["lastSuccessAt"] = if value["status"] == "ok" {value["measuredAt"].clone()} else {entry.result["lastSuccessAt"].clone()};
        value["lastDelay"] = if value["status"] == "ok" {value["delay"].clone()} else {entry.result["lastDelay"].clone()};
        value["attemptId"] = json!(ticket.attempt);
        value["networkGeneration"] = json!(ticket.generation);
        value["measurement"] = json!("http_via_node_ms");
        if entry.due <= now {
            entry.due = now + if value["status"] == "ok" {REFRESH_AFTER} else {RETRY_AFTER};
        }
        entry.completed = Some(now);
        entry.pending = false;
        entry.needs_full = false;
        entry.result = value;
        true
    }
    fn view(&self, now: Instant) -> Value {
        let results: BTreeMap<_,_> = self.entries.iter().map(|(name,e)| {
            let mut value = e.result.clone();
            if value["status"] == "ok" && e.completed.is_some_and(|at| now.saturating_duration_since(at) >= FRESH_FOR) {
                value["status"] = json!("stale"); value["delay"] = Value::Null;
            }
            (name.clone(), value)
        }).collect();
        json!({"results":results,"identities":self.entries.iter().map(|(n,e)|(n.clone(),e.identity.clone())).collect::<BTreeMap<_,_>>(),
            "pending":self.entries.iter().filter(|(_,e)|e.pending || e.requested || e.needs_full).map(|(n,_)|n.clone()).collect::<Vec<_>>(),"generation":self.generation})
    }
}

fn is_failure(value: &Value) -> bool {
    matches!(value["status"].as_str(), Some("timeout"|"unreachable"|"error"))
}
fn mark_pending(value: &mut Value) {
    let fresh=value["status"]=="ok" && value["measuredAt"].as_u64().is_some_and(|at|
        crate::probe_state::now_ms().saturating_sub(at)<crate::probe_state::FRESH_MS);
    if !is_failure(value) && !fresh { *value=json!({"status":"testing","delay":null,"attempts":0,
        "lastSuccessAt":value["lastSuccessAt"],"lastDelay":value["lastDelay"]}); }
    value["pending"]=json!(true);
    if !fresh {value["delay"]=Value::Null;}
}
fn overlay_live(view: &mut Value, proxies: &Value) {
    let mut results=view["results"].take();
    let pending:std::collections::HashSet<&str>=view["pending"].as_array().into_iter().flatten()
        .filter_map(Value::as_str).collect();
    let identities=&view["identities"];
    for (name,value) in results.as_object_mut().unwrap() {
        if value["probeId"].is_string() && value["probeId"]!=identities[name] {*value=Value::Null;}
        let record=&proxies["proxies"][name]["atlasHealth"];
        // A controller snapshot may have started before this batch completed.
        // Never let its missing/older record erase a certified streamed result.
        let age = |v: &Value| (v["startedAt"].as_u64().or_else(||v["measuredAt"].as_u64()).unwrap_or(0),
            v["operationId"].as_u64().unwrap_or(0));
        if record.is_object() && record["probeId"]==identities[name]
            && (!value.is_object() || age(record)>=age(value)) { *value=record.clone(); }
        if pending.contains(name.as_str()) {mark_pending(value);}
    }
    let routes = &proxies["proxies"];
    let mut selected = "ATLAS";
    let mut seen=std::collections::HashSet::new();
    view["selected"] = loop {
        if !seen.insert(selected) { break Value::Null; }
        let Some(route) = routes.get(selected) else { break Value::Null; };
        if let Some(next) = route["now"].as_str() {
            selected = next;
            continue;
        }
        // AUTO also contains session-only transport variants. Preserve their
        // exact outbound name when comparing the selector with service evidence.
        let in_pool = || routes["AUTO"]["all"].as_array()
            .is_some_and(|members| members.iter().any(|name| name.as_str() == Some(selected)));
        break if identities.get(selected).is_some() || in_pool() { json!(selected) } else { Value::Null };
    };
    view["results"]=results;
}

#[derive(Clone, Default)]
pub(crate) struct Refresh(Arc<Mutex<Catalog>>);
fn identities(snapshot: &ReadSnapshot) -> BTreeMap<String,String> {
    snapshot.settings.subscriptions.iter().flat_map(|s| &s.servers).filter_map(|node|node["name"].as_str()
        .map(|name|(name.to_owned(),latency::node_identity(node)))).collect()
}
impl Refresh {
    pub fn invalidate(&self) {self.0.lock().unwrap_or_else(|e|e.into_inner()).invalidate(Instant::now());}
    pub fn reconcile(&self, snapshot: &ReadSnapshot) {
        let context=format!("{}:{}:{}:{}",snapshot.status,snapshot.client.context_id(),
            serde_json::to_string(&snapshot.settings.dns).unwrap_or_default(),snapshot.settings.mode);
        let mut state=self.0.lock().unwrap_or_else(|e|e.into_inner());
        // ReadState is republished for status polling too. Hash network profiles
        // only on a configuration revision, not once per result or UI read.
        if state.revision==Some(snapshot.revision) && state.context==context {return;}
        state.reconcile(identities(snapshot),context,Instant::now());
        state.priority=snapshot.settings.subscriptions.iter().flat_map(|s| &s.servers).filter(|node|
            node["name"]==snapshot.settings.selected || crate::model::repository::node_id(node).is_some_and(|id|snapshot.settings.favorites.iter().any(|favorite|favorite==id))
        ).filter_map(|node|node["name"].as_str().map(str::to_owned)).collect();
        state.revision=Some(snapshot.revision);
    }
    pub fn view(&self, snapshot: &ReadSnapshot, name: Option<&str>, force: bool) -> Value {
        self.view_with_priority(snapshot,name,force,None)
    }
    pub fn view_with_priority(&self,snapshot:&ReadSnapshot,name:Option<&str>,force:bool,visible:Option<Vec<String>>)->Value {
        self.reconcile(snapshot);
        let mut state = self.0.lock().unwrap_or_else(|e|e.into_inner());
        if let Some(names)=visible {state.visible=Some((Instant::now(),names.into_iter().take(32).filter(|name|state.entries.contains_key(name)).collect()));}
        state.request(name,force,Instant::now());
        let now=Instant::now();
        let mut view = state.view(now);
        if snapshot.status == "Connected" {
            // UI reads never wait for controller I/O. Missing or old evidence
            // remains unknown, never a stale green result.
            if let Some((_,proxies))=state.live.as_ref().filter(|(at,_)|now.saturating_duration_since(*at)<Duration::from_secs(3)) {
                overlay_live(&mut view,proxies);
            } else {
                // Batch replies already carry service-certified evidence and
                // expire in Catalog::view. A slow status read is not a new
                // network generation and must not blank all measured nodes.
                view["selected"]=Value::Null;
            }
        }
        view
    }
    pub fn start(&self, reads: ReadState, stop: Arc<AtomicBool>, app: tauri::AppHandle) {
        self.spawn(reads,stop,Arc::new(move || {let _=app.emit("latency-updated",());}));
    }
    fn spawn(&self, reads: ReadState, stop: Arc<AtomicBool>, notify: Arc<dyn Fn()+Send+Sync>) -> std::thread::JoinHandle<()> {
        // One observer refreshes authoritative evidence independently of UI
        // wakeups and measurements. Catalog is never locked across network I/O.
        let (observer,observer_reads,observer_stop,observer_notify)=(self.clone(),reads.clone(),stop.clone(),notify.clone());
        let observer_worker=std::thread::spawn(move || {
            while !observer_stop.load(Ordering::SeqCst) {
                if let Ok(snapshot)=observer_reads.get() {
                    observer.reconcile(&snapshot);
                    if snapshot.status=="Connected" {
                        let generation=observer.0.lock().unwrap_or_else(|e|e.into_inner()).generation;
                        let result=snapshot.client.api("GET","/proxies",None);
                        if let Ok(latest)=observer_reads.get() {observer.reconcile(&latest);}
                        let mut state=observer.0.lock().unwrap_or_else(|e|e.into_inner());
                        if state.generation==generation {state.live=result.ok().map(|v|(Instant::now(),v));}
                        drop(state);observer_notify();
                    }
                }
                for _ in 0..10 {if observer_stop.load(Ordering::SeqCst) {break;} std::thread::sleep(Duration::from_millis(100));}
            }
        });
        let refresh = self.clone();
        std::thread::spawn(move || {
            let mut last_tick = std::time::SystemTime::now();
            let mut worker: Option<std::thread::JoinHandle<()>> = None;
            while !stop.load(Ordering::SeqCst) {
                let wall = std::time::SystemTime::now();
                if wall.duration_since(last_tick).map_or(true, |d|d > Duration::from_secs(5)) {refresh.invalidate();}
                last_tick = wall;
                if let Ok(snapshot) = reads.get() {
                    refresh.reconcile(&snapshot);
                    if worker.as_ref().is_some_and(|w|w.is_finished()) {
                        let _ = worker.take().unwrap().join();
                        refresh.0.lock().unwrap_or_else(|e|e.into_inner()).batch_running = false;
                    }
                    if worker.is_none() && !crate::update_health::pending()
                        && matches!(snapshot.status.as_str(), "Connected"|"Disconnected"|"ProtectedPause"|"Error") {
                        let connected=snapshot.status=="Connected";
                        let tickets = refresh.0.lock().unwrap_or_else(|e|e.into_inner()).take_pass(Instant::now(),if connected {latency::DISPLAY_WORKERS}else{usize::MAX},connected);
                        if !tickets.is_empty() {
                            let (refresh,reads,stop,notify)=(refresh.clone(),reads.clone(),stop.clone(),notify.clone());
                            worker = Some(std::thread::spawn(move || {
                                let names = tickets.iter().map(|t|t.name.clone()).collect::<Vec<_>>();
                                let by_name: BTreeMap<_,_> = tickets.iter().map(|t|(t.name.clone(),t)).collect();
                                let progress = |name: &str, result: &Value| {
                                    if stop.load(Ordering::SeqCst) {return;}
                                    if let Ok(current) = reads.get() {refresh.reconcile(&current);} else {return;}
                                    let Some(ticket) = by_name.get(name) else {return;};
                                    let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
                                    let accepted = refresh.0.lock().unwrap_or_else(|e|e.into_inner()).accept(ticket,result,Instant::now(),at);
                                    if accepted {notify();}
                                };
                                let current = |name: &str| {
                                    if let Ok(latest)=reads.get() {refresh.reconcile(&latest);} else {return false;}
                                    !stop.load(Ordering::SeqCst) && by_name.get(name).is_some_and(|ticket|
                                        refresh.0.lock().unwrap_or_else(|e|e.into_inner()).current(ticket))
                                };
                                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    if snapshot.status == "Connected" {
                                        latency::batch_pass(snapshot.client.clone(),&names,tickets[0].quick,&progress,&current)
                                    } else {
                                        let full=tickets.iter().filter(|t|t.retry_full_offline).map(|t|t.name.as_str()).collect();
                                        latency::offline_batch_stream_cancel(snapshot.settings.clone(),snapshot.binary.clone(),snapshot.directory.clone(),&names,&full,&progress,&current)
                                    }
                                })).unwrap_or_else(|_|Err("Фоновая проверка прервана; будет повторена".into()));
                                if let Err(error) = outcome {
                                    for name in &names {progress(name,&json!({"status":"error","delay":null,"attempts":0,"error":error}));}
                                }
                            }));
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(250));
            }
            refresh.invalidate();
            // Native requests have bounded deadlines; their core/process RAII is
            // allowed to finish before this owner releases its worker.
            if let Some(worker) = worker {let _ = worker.join();}
            let _=observer_worker.join();
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn completed_batch_survives_a_stalled_observer_and_an_older_snapshot() {
        let mut settings=crate::model::Settings::default();
        settings.subscriptions.push(crate::model::Subscription {source:Default::default(),options:Default::default(),
            id:"fixture".into(),name:"fixture".into(),masked_url:String::new(),updated_at:0,error:None,
            servers:vec![json!({"name":"a","type":"socks5","server":"127.0.0.1","port":1234})]});
        let snapshot=ReadSnapshot {revision:0,settings,status:"Connected".into(),
            client:crate::core::ApiClient::loopback_fixture(1),binary:Default::default(),directory:Default::default()};
        let refresh=Refresh::default();refresh.reconcile(&snapshot);
        let now=Instant::now();let wall=crate::probe_state::now_ms();
        let mut catalog=refresh.0.lock().unwrap();let ticket=catalog.take(now).remove(0);
        let record=json!({"status":"ok","delay":42,"probeId":ticket.identity,"startedAt":wall,"measuredAt":wall});
        catalog.accept(&ticket,&record,now,wall);catalog.batch_running=false;drop(catalog);
        assert_eq!(refresh.view(&snapshot,None,false)["results"]["a"]["delay"],42);
        let mut view=refresh.view(&snapshot,None,false);
        overlay_live(&mut view,&json!({"proxies":{"a":{"atlasHealth":{"probeId":ticket.identity,
            "status":"unreachable","startedAt":wall-1000,"measuredAt":wall-500}}}}));
        assert_eq!(view["results"]["a"]["delay"],42);
        overlay_live(&mut view,&json!({"proxies":{"a":{"atlasHealth":{"probeId":ticket.identity,
            "status":"unreachable","delay":null,"startedAt":wall+1000,"measuredAt":wall+1100}}}}));
        assert_eq!(view["results"]["a"]["status"],"unreachable");
        let mut catalog=refresh.0.lock().unwrap();
        catalog.entries.get_mut("a").unwrap().completed=Some(now-FRESH_FOR);
        drop(catalog);assert!(refresh.view(&snapshot,None,false)["results"]["a"]["delay"].is_null());
        refresh.invalidate();assert!(refresh.view(&snapshot,None,false)["results"]["a"]["delay"].is_null());
    }
    #[test]
    fn ui_reads_never_contact_controller_and_expire_cached_evidence() {
        let listener=std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut settings=crate::model::Settings::default();
        settings.subscriptions.push(crate::model::Subscription {source:crate::model::SubscriptionSource::Url,
            id:"fixture".into(),name:"fixture".into(),masked_url:String::new(),options:Default::default(),updated_at:0,error:None,
            servers:vec![json!({"name":"a","server":"127.0.0.1","type":"socks5","port":12345})]});
        let snapshot=ReadSnapshot {revision:0,settings,status:"Connected".into(),
            client:crate::core::ApiClient::loopback_fixture(listener.local_addr().unwrap().port()),
            binary:Default::default(),directory:Default::default()};
        let refresh=Refresh::default();refresh.reconcile(&snapshot);
        let identity=identities(&snapshot)["a"].clone();
        let proxies=json!({"proxies":{"ATLAS":{"now":"a"},"a":{"atlasHealth":{"probeId":identity,"status":"ok","delay":42}}}});
        refresh.0.lock().unwrap().live=Some((Instant::now(),proxies.clone()));
        let start=Instant::now();
        for _ in 0..100 {assert_eq!(refresh.view(&snapshot,None,false)["results"]["a"]["delay"],42);}
        assert!(start.elapsed()<Duration::from_secs(1));
        assert!(listener.accept().is_err(),"UI read opened a controller connection");
        refresh.0.lock().unwrap().live=Some((Instant::now()-Duration::from_secs(4),proxies));
        assert!(refresh.view(&snapshot,None,false)["results"]["a"].is_null());
        refresh.invalidate();assert!(refresh.0.lock().unwrap().live.is_none());
    }
    #[test]
    #[ignore = "75-second real-network scheduler acceptance; encrypted input opened read-only, isolated core only"]
    fn real_network_cycles() {
        let db=rusqlite::Connection::open_with_flags(std::env::var("ATLAS_BATCH_DATABASE").unwrap(),rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let encrypted:Vec<u8>=db.query_row("SELECT payload FROM state WHERE id=1",[],|r|r.get(0)).unwrap();
        let settings:crate::model::Settings=serde_json::from_slice(&crate::storage::crypt(&encrypted,false).unwrap()).unwrap();
        let count=settings.servers().len();assert!(count>0);
        let directory=std::env::temp_dir().join(format!("atlas-refresh-acceptance-{}",uuid::Uuid::new_v4()));std::fs::create_dir(&directory).unwrap();
        let binary=std::path::PathBuf::from(std::env::var_os("ATLAS_BATCH_CORE").unwrap());
        let core=crate::core::Core::new(binary.clone(),directory.clone());
        let reads=ReadState::default();reads.set(ReadSnapshot {revision:0,settings,status:"Disconnected".into(),client:core.client(),binary,directory:directory.clone()});
        let stop=Arc::new(AtomicBool::new(false));let refresh=Refresh::default();
        let worker=refresh.spawn(reads.clone(),stop.clone(),Arc::new(||{}));
        let begin=Instant::now();let mut attempts=BTreeMap::<String,std::collections::BTreeSet<u64>>::new();
        let mut first=None;let mut first_sweep=None;let mut second_sweep=None;
        let cutoff=Duration::from_secs(75);
        let observe_tail=std::env::var_os("ATLAS_SCHEDULER_OBSERVE_TAIL").is_some();
        let end=cutoff+if observe_tail {Duration::from_secs(20)} else {Duration::ZERO};
        let mut twice_at_cutoff=0;
        let mut max_age=0;let mut max_pending=0;let mut max_observed_age=0;let mut stale_samples=0;let mut latest=Value::Null;
        while begin.elapsed()<end {
            latest=refresh.view(&reads.get().unwrap(),None,false);
            max_pending=max_pending.max(latest["pending"].as_array().unwrap().len());
            for (name,result) in latest["results"].as_object().unwrap() {
                if let Some(id)=result["attemptId"].as_u64() {attempts.entry(name.clone()).or_default().insert(id);first.get_or_insert(begin.elapsed().as_millis());}
                if let Some(at)=result["measuredAt"].as_u64() {
                    let wall=std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
                    max_observed_age=max_observed_age.max(wall.saturating_sub(at));
                    if result["status"]=="stale" {stale_samples+=1;}
                }
                if result["status"]=="ok" {
                    let wall=std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
                    max_age=max_age.max(wall.saturating_sub(result["measuredAt"].as_u64().unwrap()));
                }
            }
            let twice=attempts.values().filter(|ids|ids.len()>=2).count();
            if begin.elapsed()<=cutoff {twice_at_cutoff=twice;}
            if attempts.len()==count {
                first_sweep.get_or_insert(begin.elapsed().as_millis());
                if twice==count { second_sweep.get_or_insert(begin.elapsed().as_millis()); }
            }
            if observe_tail && begin.elapsed()>=cutoff && second_sweep.is_some() {break;}
            std::thread::sleep(Duration::from_millis(200));
        }
        stop.store(true,Ordering::SeqCst);worker.join().unwrap();
        let mut statuses=BTreeMap::<String,usize>::new();for result in latest["results"].as_object().unwrap().values() {*statuses.entry(result["status"].as_str().unwrap_or("missing").into()).or_default()+=1;}
        let min_attempts=attempts.values().map(|v|v.len()).min().unwrap_or(0);
        let remaining=std::fs::read_dir(&directory).unwrap().count();
        println!("REAL_AUTO {}",json!({"nodes":count,"covered":attempts.len(),"minCompletedAttempts":min_attempts,"firstMs":first,
            "durationMs":begin.elapsed().as_millis(),"firstSweepMs":first_sweep,"secondSweepMs":second_sweep,
            "nodesCompletedTwice":attempts.values().filter(|ids|ids.len()>=2).count(),"nodesCompletedTwiceAt75s":twice_at_cutoff,
            "maxFreshAgeMs":max_age,"maxObservedAgeMs":max_observed_age,"staleSamples":stale_samples,"maxPending":max_pending,"finalStatuses":statuses,"remainingProbeDirectories":remaining}));
        assert_eq!(remaining,0);std::fs::remove_dir(directory).unwrap();
        assert_eq!(attempts.len(),count);assert_eq!(twice_at_cutoff,count,"two complete measurements within 75 s");assert!(min_attempts>=2);
    }
    fn catalog(now: Instant) -> Catalog {
        let mut c=Catalog::default();c.reconcile(BTreeMap::from([("a".into(),"config-a".into()),("b".into(),"config-b".into())]),"network".into(),now);c
    }
    #[test]
    fn every_node_retries_once_a_minute_regardless_of_previous_health() {
        let now=Instant::now();let mut c=Catalog::default();
        c.reconcile((0..126).map(|i|(format!("node-{i}"),format!("identity-{i}"))).collect(),"network".into(),now);
        let jobs=c.take(now);assert_eq!(jobs.len(),126);
        for (i,job) in jobs.iter().enumerate() {
            let result=if i%2==0 {json!({"status":"ok","delay":43})} else {json!({"status":"timeout","delay":null})};
            c.accept(job,&result,now,1000);
        }
        c.batch_running=false;
        for second in 1..60 {
            c.request(None,false,now+Duration::from_secs(second));
            assert!(c.take(now+Duration::from_secs(second)).is_empty());
        }
        assert_eq!(c.take(now+Duration::from_secs(60)).len(),126);
        assert!(c.take(now+Duration::from_secs(120)).is_empty());
    }
    #[test]
    fn offline_long_retry_is_reused_only_after_an_unsuccessful_full_check() {
        let start=Instant::now();
        let mut c=catalog(start);
        let first=c.take(start);
        assert!(first.iter().all(|ticket|!ticket.retry_full_offline));
        for ticket in &first {
            c.accept(ticket,&json!({"status":"timeout","offlineFullAttempt":true}),start,0);
            assert!(c.entries[&ticket.name].result.get("offlineFullAttempt").is_none());
        }
        c.batch_running=false;
        let second=c.take(start+REFRESH_AFTER);
        assert_eq!(second.len(),2);
        for ticket in &second {
            assert!(ticket.retry_full_offline);
            c.accept(ticket,&json!({"status":"ok","delay":42,"offlineFullAttempt":true}),start+REFRESH_AFTER,60000);
        }
        c.batch_running=false;
        let third=c.take(start+2*REFRESH_AFTER);
        assert_eq!(third.len(),2);
        assert!(third.iter().all(|ticket|!ticket.retry_full_offline));
    }
    #[test]
    fn offline_sweep_uses_one_due_time_for_fast_and_slow_nodes() {
        let start=Instant::now();
        let mut c=catalog(start);
        let work=c.take(start);
        c.accept(&work[0],&json!({"status":"ok","delay":42}),start+Duration::from_secs(2),2000);
        c.accept(&work[1],&json!({"status":"timeout"}),start+Duration::from_secs(18),18000);
        c.batch_running=false;
        assert!(c.take(start+Duration::from_secs(59)).is_empty());
        let next=c.take(start+REFRESH_AFTER);
        assert_eq!(next.len(),2);
        // A sweep that already exceeded its interval cannot immediately catch up.
        let late=start+REFRESH_AFTER*3;
        for job in &next {c.accept(job,&json!({"status":"timeout"}),late,180000);}
        c.batch_running=false;
        assert!(c.take(late).is_empty());
        assert_eq!(c.take(late+REFRESH_AFTER).len(),2);
    }
    #[test]
    fn manual_restart_retires_old_results_and_coalesces_clicks_into_one_fresh_batch() {
        let now=Instant::now();let mut c=catalog(now);let work=c.take(now);assert_eq!(work.len(),2);
        for i in 0..1000 {c.request(None,true,now+Duration::from_secs(i));assert!(c.take(now+Duration::from_secs(i)).is_empty());}
        assert_eq!(c.entries.len(),2);
        assert!(!c.current(&work[0]));
        assert!(!c.accept(&work[0],&json!({"status":"ok","delay":1501}),now,100));
        assert_eq!(c.view(now)["pending"].as_array().unwrap().len(),2);
        c.batch_running=false;
        let fresh=c.take(now+Duration::from_secs(1000));assert_eq!(fresh.len(),2);
        assert_ne!(fresh[0].attempt,work[0].attempt);
        assert!(!c.accept(&work[0],&json!({"status":"ok","delay":1}),now,101));
        for job in &fresh {assert!(c.accept(job,&json!({"status":"ok","delay":42}),now,102));}
        assert_eq!(c.view(now)["pending"].as_array().unwrap().len(),0);
    }
    #[test]
    fn restarting_one_node_keeps_other_tickets_and_clears_stale_success() {
        let now=Instant::now();let mut c=catalog(now);let first=c.take(now);
        c.accept(&first[0],&json!({"status":"ok","delay":25}),now,100);
        c.request(Some("a"),true,now);
        assert!(c.view(now)["results"]["a"]["delay"].is_null());
        assert!(c.current(&first[1]));
        assert!(c.accept(&first[1],&json!({"status":"ok","delay":35}),now,101));
        c.batch_running=false;let fresh=c.take(now);
        assert_eq!(fresh.len(),1);assert_eq!(fresh[0].name,"a");
        c.request(Some("a"),true,now);
        assert!(!c.accept(&fresh[0],&json!({"status":"ok","delay":40}),now,102));
    }
    #[test]
    fn successive_cycles_failure_retry_and_expiry_use_controlled_time() {
        let now=Instant::now();let mut c=catalog(now);
        for cycle in 0..5 {
            let at=now+REFRESH_AFTER*cycle;let jobs=c.take(at);assert_eq!(jobs.len(),2);
            for job in &jobs {c.accept(job,&json!({"status":"ok","delay":43}),at,1000+cycle as u64*20000);}
            c.batch_running=false;assert!(c.take(at+REFRESH_AFTER-Duration::from_secs(1)).is_empty());
        }
        let at=now+REFRESH_AFTER*5;let jobs=c.take(at);
        c.accept(&jobs[0],&json!({"status":"timeout","delay":null}),at,101000);
        assert!(c.view(at)["results"]["a"]["delay"].is_null());
        assert_eq!(c.view(at)["results"]["a"]["lastSuccessAt"],81000);
        assert!(c.view(at+FRESH_FOR)["results"]["b"]["delay"].is_null());
    }
    #[test]
    fn profile_replacement_deletion_network_resume_reject_late_results() {
        let now=Instant::now();let mut c=catalog(now);let jobs=c.take(now);
        c.reconcile(BTreeMap::from([("a".into(),"new-config".into())]),"network".into(),now);
        for job in &jobs {assert!(!c.accept(job,&json!({"status":"ok","delay":5}),now,1));}
        c.batch_running=false;let jobs=c.take(now);c.invalidate(now);
        assert!(!c.accept(&jobs[0],&json!({"status":"ok","delay":5}),now,1));
        c.batch_running=false;assert_eq!(c.take(now).len(),1);
    }
    #[test]
    fn starting_or_reading_never_renews_a_success_and_failure_overrules_it() {
        let now=Instant::now();let mut c=catalog(now);let jobs=c.take(now);
        c.accept(&jobs[0],&json!({"status":"ok","delay":42}),now,1000);c.batch_running=false;
        let next=c.take(now+REFRESH_AFTER);
        c.accept(&next[0],&json!({"status":"testing"}),now+REFRESH_AFTER,21000);
        assert!(c.view(now+REFRESH_AFTER)["results"]["a"]["measuredAt"].is_null());
        assert!(c.view(now+REFRESH_AFTER)["results"]["a"]["delay"].is_null());
        assert!(c.view(now+FRESH_FOR)["results"]["a"]["delay"].is_null());
        c.accept(&next[0],&json!({"status":"error","delay":null}),now+REFRESH_AFTER,22000);
        assert!(c.view(now+REFRESH_AFTER)["results"]["a"]["delay"].is_null());
    }
    #[test]
    #[ignore = "65-second wall-clock lifecycle test with a loopback controller; no user data or VPN changes"]
    fn real_timer_cycles_without_a_page() {
        use std::io::{Read,Write};
        let listener=std::net::TcpListener::bind("127.0.0.1:0").unwrap();listener.set_nonblocking(true).unwrap();
        let port=listener.local_addr().unwrap().port();let stop=Arc::new(AtomicBool::new(false));let stopped=stop.clone();
        let calls=Arc::new(std::sync::atomic::AtomicUsize::new(0));let count=calls.clone();
        let server=std::thread::spawn(move || {
            while !stopped.load(Ordering::SeqCst) {
                if let Ok((mut stream,_))=listener.accept() {
                    // Windows inherits the listener's nonblocking mode. A
                    // partial request must wait for its remaining headers;
                    // otherwise the fixture closes a healthy connection.
                    stream.set_nonblocking(false).unwrap();
                    stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                    let mut bytes=Vec::new();let mut chunk=[0;1024];
                    while !bytes.windows(4).any(|w|w==b"\r\n\r\n") && bytes.len()<8192 {
                        let n=stream.read(&mut chunk).unwrap_or(0);if n==0 {break;}bytes.extend_from_slice(&chunk[..n]);
                    }
                    let request=String::from_utf8_lossy(&bytes);
                    let path=request.lines().next().and_then(|line|line.split_whitespace().nth(1)).unwrap_or("");
                    let proxy=json!({"name":"a","type":"Socks5","extra":{format!("{}?atlas_probe=1",latency::DISPLAY_URL):{"alive":true}}});
                    let body=if path.starts_with("/proxies/a/delay?") {
                        count.fetch_add(1,Ordering::SeqCst);
                        json!({"delay":43})
                    } else if path=="/proxies/a" {
                        proxy
                    } else if path=="/proxies" {
                        json!({"proxies":{"a":proxy}})
                    } else {
                        let _=write!(stream,"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                        continue;
                    }.to_string();
                    let _=write!(stream,"HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body);
                } else {std::thread::sleep(Duration::from_millis(1));}
            }
        });
        let mut settings=crate::model::Settings::default();
        settings.subscriptions.push(crate::model::Subscription {source:crate::model::SubscriptionSource::Url,
            id:"fixture".into(),name:"fixture".into(),masked_url:String::new(),options:Default::default(),updated_at:0,error:None,
            servers:vec![json!({"name":"a","server":"127.0.0.1","type":"socks5","port":12345})]});
        let client=crate::core::ApiClient::loopback_fixture(port).with_probe_settings(&settings);
        let reads=ReadState::default();reads.set(ReadSnapshot {revision:0,settings,status:"Connected".into(),
            client,binary:Default::default(),directory:Default::default()});
        let refresh=Refresh::default();let notified=Arc::new(std::sync::atomic::AtomicUsize::new(0));let events=notified.clone();
        let worker=refresh.spawn(reads.clone(),stop.clone(),Arc::new(move || {events.fetch_add(1,Ordering::SeqCst);}));
        let begin=Instant::now();let mut first=None;let mut max_age=0;
        while begin.elapsed()<Duration::from_secs(65) {
            let view=refresh.view(&reads.get().unwrap(),None,false);
            if let Some(at)=view["results"]["a"]["measuredAt"].as_u64().filter(|_|view["results"]["a"]["status"]=="ok") {
                first.get_or_insert(begin.elapsed().as_millis());
                let wall=std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
                max_age=max_age.max(wall.saturating_sub(at));
                assert_eq!(view["results"]["a"]["delay"],43,"{view}");
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        stop.store(true,Ordering::SeqCst);worker.join().unwrap();server.join().unwrap();
        assert_eq!(calls.load(Ordering::SeqCst),2);
        assert!(max_age>=59000 && max_age<FRESH_FOR.as_millis() as u64);
        println!("AUTO_CYCLES {}",json!({"durationMs":begin.elapsed().as_millis(),"firstMs":first,"requests":calls.load(Ordering::SeqCst),"maxAgeMs":max_age,"events":notified.load(Ordering::SeqCst)}));
    }
    #[test]
    fn pending_keeps_failure_and_old_completion_cannot_renew_evidence() {
        let now=Instant::now();let mut c=catalog(now);let first=c.take(now);
        c.accept(&first[0],&json!({"status":"unreachable","errorKind":"timeout","delay":null,"measuredAt":100}),now,200);
        c.batch_running=false;
        let retry=c.take(now+RETRY_AFTER);
        let view=c.view(now+Duration::from_secs(60));
        assert_eq!(view["results"]["a"]["status"],"unreachable");
        assert_eq!(view["results"]["a"]["pending"],true);
        assert_eq!(view["results"]["a"]["measuredAt"],100);
        assert!(!c.accept(&first[0],&json!({"status":"ok","delay":56}),now,500));
        c.accept(&retry[0],&json!({"status":"ok","delay":81,"measuredAt":300}),now,500);
        assert_eq!(c.view(now)["results"]["a"]["measuredAt"],300);
        assert_eq!(c.view(now)["results"]["a"]["pending"],false);
    }
    #[test]
    fn connected_view_uses_latest_core_failure_and_rejects_replaced_profile() {
        let mut view=json!({"results":{"a":{"status":"ok","delay":56}},"identities":{"a":"id"},"pending":["a"]});
        let proxies=json!({"proxies":{"ATLAS":{"now":"AUTO"},"AUTO":{"now":"a"},"a":{"atlasHealth":{
            "probeId":"id","status":"unreachable","errorKind":"timeout","delay":null,"measuredAt":100}}}});
        overlay_live(&mut view,&proxies);
        assert_eq!(view["selected"],"a");assert_eq!(view["results"]["a"]["status"],"unreachable");
        assert_eq!(view["results"]["a"]["pending"],true);
        view["pending"]=json!([]);view["identities"]["a"]=json!("replaced");overlay_live(&mut view,&proxies);
        assert!(view["results"]["a"].is_null());
    }

    #[test]
    fn selected_runtime_variant_is_visible_without_copying_its_parent_latency() {
        let mut view = json!({"results":{"a":null},"identities":{"a":"id"},"pending":[]});
        let mut routes = json!({"proxies":{
            "ATLAS":{"now":"AUTO"},"AUTO":{"now":"a · защита","all":["a","a · защита"]},
            "a":{"atlasHealth":{"probeId":"id","status":"ok","delay":48}},"a · защита":{}
        }});
        overlay_live(&mut view, &routes);
        assert_eq!(view["selected"], "a · защита");
        assert!(view["results"].get("a · защита").is_none());
        routes["proxies"]["AUTO"]["now"] = json!("missing");
        overlay_live(&mut view, &routes);
        assert!(view["selected"].is_null());
        routes["proxies"]["AUTO"]["now"] = json!("ATLAS");
        overlay_live(&mut view, &routes);
        assert!(view["selected"].is_null());
    }
}
