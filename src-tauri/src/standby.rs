use super::*;

// One extra body per refresh, within the same transfer budget as recovery.
const REFRESH: Duration = Duration::from_secs(90);
const VALID: Duration = Duration::from_secs(150);

#[derive(Default)]
pub(super) struct Standby {
    pub(super) ready: Option<(String, Instant)>,
    checking: Option<mpsc::Receiver<Option<(String, Instant)>>>,
    started: Option<Instant>,
    round: usize,
}

impl Recovery {
    pub(super) fn update_standby(&mut self, client: &ApiClient, settings: &Settings, now: Instant) {
        if !matches!(settings.selected.as_str(), "AUTO" | "FAILOVER")
            || settings.routing_mode == crate::model::RoutingMode::Direct { return; }
        if let Some(job) = &self.standby.checking {
            match job.try_recv() {
                Ok(result) => { self.standby.ready = result; self.standby.checking = None; }
                Err(mpsc::TryRecvError::Disconnected) => { self.standby.checking = None; }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        let Some(active) = self.observed_current.as_deref() else { return; };
        if self.verification.is_some() { return; }
        if let Some((name, checked)) = self.standby.ready.as_ref() {
            let expired = now.saturating_duration_since(*checked) >= VALID;
            let reserve_failed = client.display_timeout_age(name).is_some_and(|age| age < checked.elapsed());
            if expired || name == active || reserve_failed {
                self.standby.ready = None;
            } else {
                if self.samples.get(active).is_some_and(|sample| !sample.alive) {
                    if let Some(node) = self.nodes.iter().flat_map(|nodes| nodes.iter()).find(|n| n["name"] == active) {
                        self.blocked.insert(node_key(node), Quarantine { probe_after: now + Duration::from_secs(60), failures:1 });
                    }
                    let (name, _) = self.standby.ready.take().unwrap();
                    let (tx, rx) = mpsc::channel();
                    let _ = tx.send(json!({"candidate":name,"results":[],"warmStandby":true}));
                    self.pending = Some(Pending { rx, generation:self.generation, repair_only:false, optimizing:false, cancelled:Default::default() });
                    self.retry_at = None;
                    self.slow_samples = 0;
                    if self.operation.is_none() {
                        self.operation = Some(uuid::Uuid::new_v4().to_string());
                        self.started = Some(now);
                        self.transition(client, Phase::Degraded, "ActiveConnectionDegraded");
                    }
                    return;
                }
            }
        }
        if self.urgent_check || self.active.is_some() || self.needed || self.operation.is_some() || self.pending.is_some() || self.standby.checking.is_some()
            || self.confirmed.as_ref().is_none_or(|(name, at)| name != active || now.saturating_duration_since(*at) >= BODY_FRESH) { return; }
        let interval = if self.standby.ready.is_some() { REFRESH } else { Duration::from_secs(30) };
        if self.standby.started.is_some_and(|at| now.duration_since(at) < interval) { return; }
        let Some(nodes) = self.nodes.as_ref().filter(|n| n.len() >= 2) else { return; };
        let mut blocked: HashSet<_> = self.blocked.iter().filter(|(_, q)| q.probe_after > now)
            .map(|(key, _)| key.clone()).collect();
        if let Some(node) = nodes.iter().find(|n| n["name"] == active) { blocked.insert(node_key(node)); }
        let round = self.standby.round;
        self.standby.round = round.wrapping_add(1);
        self.standby.started = Some(now);
        let (tx, rx) = mpsc::channel();
        self.standby.checking = Some(rx);
        let client = client.clone();
        let settings = self.runtime_settings.as_ref().unwrap().clone();
        let cancelled = self.cancelled.clone();
        let preferred = self.standby.ready.as_ref().map(|(name, _)| name.clone());
        std::thread::spawn(move || {
            let candidate = (|| {
                let proxies = client.api_cancellable("GET", "/proxies", None, Some(&cancelled)).ok()?;
                let ranked = candidates(&settings, &proxies, &blocked, crate::model::now());
                let name = preferred.as_ref().filter(|name| ranked.contains(name))
                    .or_else(|| ranked.get(round % ranked.len().max(1)))?;
                if client.transfer.check(&client, name, &cancelled, round) != Outcome::Complete { return None; }
                Some((name.clone(), Instant::now()))
            })();
            let _ = tx.send(candidate);
        });
    }
}
