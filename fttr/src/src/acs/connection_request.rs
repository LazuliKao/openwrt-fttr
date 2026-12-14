use super::connection_request_http::{self, Outcome};
use super::{connection_request_proof as proof, endpoint, init, now, Server, State, TaskState};
use crate::provisioning::model::ConnectionRequest;
use fttr_api::{AcsWakeState, AcsWakeStatus};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{atomic::AtomicBool, atomic::Ordering, Arc, Once};
use std::time::{Duration, Instant};

const INFORM_WAIT: Duration = Duration::from_secs(10);
const COOLDOWN: Duration = Duration::from_secs(30);
const MAX_BACKOFF: Duration = Duration::from_secs(300);
const SESSION_IDLE: Duration = Duration::from_secs(10);
const MIN_SPACING: Duration = Duration::from_secs(2);
const MAX_INFLIGHT: usize = 8;
static START: Once = Once::new();
static WAKE: tokio::sync::Notify = tokio::sync::Notify::const_new();

pub(super) fn wake() {
    WAKE.notify_one();
}

#[derive(Clone, Serialize)]
pub(super) struct Status {
    attempted_at: u64,
    finished_at: Option<u64>,
    inform_at: Option<u64>,
    event6_observed: bool,
    task_id: u64,
    #[serde(flatten)]
    outcome: Outcome,
    #[serde(skip)]
    started: Instant,
    #[serde(skip)]
    retry_at: Instant,
    #[serde(skip)]
    misses: u32,
    #[serde(skip)]
    callback_deadline: Option<Instant>,
    #[serde(skip)]
    authorization: Arc<AtomicBool>,
    #[serde(skip)]
    endpoint_id: String,
}

impl Status {
    fn new(
        at: Instant,
        task_id: u64,
        misses: u32,
        config: &ConnectionRequest,
        endpoint_id: &str,
    ) -> Self {
        Self {
            attempted_at: now(),
            finished_at: None,
            inform_at: None,
            event6_observed: false,
            task_id,
            outcome: Outcome::Requesting,
            started: at,
            retry_at: at,
            misses,
            callback_deadline: None,
            authorization: config.authorization.clone(),
            endpoint_id: endpoint_id.into(),
        }
    }

    fn finish(&mut self, outcome: Outcome, at: Instant) {
        self.finished_at = Some(now());
        self.callback_deadline =
            matches!(outcome, Outcome::Accepted { .. }).then_some(at + INFORM_WAIT);
        self.outcome = outcome;
        if self.inform_at.is_some() {
            self.retry_at = self.started + MIN_SPACING;
        } else {
            let base = if matches!(self.outcome, Outcome::Accepted { .. }) {
                INFORM_WAIT
            } else {
                COOLDOWN
            };
            self.retry_at = at + (base * (1 << self.misses.min(5))).min(MAX_BACKOFF);
        }
    }

    pub(super) fn view(&self, endpoint_id: &str, at: Instant) -> Option<AcsWakeStatus> {
        if self.endpoint_id != endpoint_id || !self.authorization.load(Ordering::Acquire) {
            return None;
        }
        use AcsWakeState as Phase;
        let (state, http_status) = match self.outcome {
            Outcome::Accepted { http_status } => (
                if self.event6_observed {
                    Phase::CallbackObserved
                } else if self.callback_deadline.is_some_and(|deadline| at < deadline) {
                    Phase::WaitingCallback
                } else {
                    Phase::CallbackNotObserved
                },
                Some(http_status),
            ),
            Outcome::AuthenticationRejected { http_status } => {
                (Phase::AuthenticationRejected, Some(http_status))
            }
            Outcome::DigestChallengeUnavailable { http_status } => {
                (Phase::DigestChallengeUnavailable, Some(http_status))
            }
            Outcome::Rejected { http_status } => (Phase::HttpRejected, Some(http_status)),
            Outcome::InvalidUrl => (Phase::InvalidUrl, None),
            Outcome::AddressUnresolved => (Phase::AddressUnresolved, None),
            Outcome::TransportError => (Phase::TransportError, None),
            Outcome::ResponseTooLarge => (Phase::ResponseTooLarge, None),
            Outcome::Requesting => (Phase::Requesting, None),
            Outcome::Unauthenticated => (Phase::Unauthenticated, None),
            Outcome::MissingCredentials | Outcome::Superseded => return None,
        };
        Some(AcsWakeStatus { state, http_status })
    }
}

impl State {
    pub(super) fn wakeup_due(&self, device: &str, at: Instant) -> bool {
        !self
            .live_sessions
            .get(device)
            .is_some_and(|last| at.saturating_duration_since(*last) < SESSION_IDLE)
            && self
                .connection_requests
                .get(device)
                .is_none_or(|s| at >= s.retry_at && s.finished_at.is_some())
    }

    pub(super) fn note_cwmp_activity(&mut self, device: &str, inform: bool) {
        self.live_sessions.insert(device.into(), Instant::now());
        if inform {
            if let Some(status) = self.connection_requests.get_mut(device) {
                status.inform_at = Some(now());
                status.retry_at = status.started + MIN_SPACING;
            }
            if let Some(status) = self.pre_inform_requests.get_mut(device) {
                status.inform_at = Some(now());
                status.retry_at = status.started + MIN_SPACING;
            }
        }
    }

    pub(super) fn close_cwmp_activity(&mut self, device: &str) {
        self.cancel_followup(device);
        self.live_sessions.remove(device);
        wake();
    }

    pub(super) fn note_connection_request_event(&mut self, device: &str, attempt: Instant) {
        if let Some(status) = self
            .connection_requests
            .get_mut(device)
            .filter(|status| status.started == attempt)
        {
            status.event6_observed = true;
        }
    }
}

#[derive(Default)]
pub(super) struct Worker {
    inflight: BTreeSet<String>,
    jobs: tokio::task::JoinSet<String>,
}

impl Worker {
    #[cfg(test)]
    pub(super) fn poll(
        &mut self,
        server: &Arc<Server>,
        configs: &BTreeMap<String, ConnectionRequest>,
        at: Instant,
    ) {
        self.poll_with_demands(server, configs, &BTreeSet::new(), at);
    }

    #[cfg(test)]
    pub(super) fn poll_with_demands(
        &mut self,
        server: &Arc<Server>,
        configs: &BTreeMap<String, ConnectionRequest>,
        demands: &BTreeSet<String>,
        at: Instant,
    ) {
        crate::runtime::block_on(async {
            self.poll_async(server, configs, demands, at).await;
            while let Some(result) = self.jobs.join_next().await {
                if let Ok(id) = result {
                    self.inflight.remove(&id);
                }
            }
        });
    }

    pub(super) async fn poll_async(
        &mut self,
        server: &Arc<Server>,
        configs: &BTreeMap<String, ConnectionRequest>,
        demands: &BTreeSet<String>,
        at: Instant,
    ) {
        while let Some(result) = self.jobs.try_join_next() {
            if let Ok(id) = result {
                self.inflight.remove(&id);
            }
        }
        if self.jobs.is_empty() {
            self.inflight.clear();
        }
        while self.jobs.len() < MAX_INFLIGHT {
            let job = {
                let mut state = server.state.lock().unwrap();
                if state.load_failure.is_some() {
                    return;
                }
                state.expire();
                state.expire_dispatch(at);
                state
                    .live_sessions
                    .retain(|_, last| at.saturating_duration_since(*last) < SESSION_IDLE);
                state
                    .connection_requests
                    .retain(|id, _| configs.get(id).is_some_and(|c| c.enabled));
                state.pre_inform_requests.retain(|id, _| {
                    configs
                        .get(id)
                        .is_some_and(|c| c.enabled && c.mac.is_some())
                });
                for (id, config) in configs.iter().filter(|(_, config)| {
                    config.enabled
                        && config.credentials_available()
                        && config
                            .authorization
                            .load(std::sync::atomic::Ordering::Acquire)
                }) {
                    if state.wakeup_due(id, at)
                        && state.devices.get(id).is_some_and(|device| {
                            endpoint::active_source(server, &device.endpoint_id).is_some()
                                && proof::target(device, config).is_ok()
                        })
                    {
                        super::recovery::schedule(&mut state, id, None);
                    }
                }
                let mut heads = BTreeMap::new();
                let mut sent = BTreeSet::new();
                for task in state.tasks.values() {
                    match task.state {
                        TaskState::Queued => {
                            heads.entry(task.device.as_str()).or_insert(task.id);
                        }
                        TaskState::Sent => {
                            sent.insert(task.device.as_str());
                        }
                        _ => {}
                    }
                }
                let mut candidates: Vec<_> = heads
                    .into_iter()
                    .filter_map(|(id, queued)| {
                        let config = configs.get(id)?;
                        let device = state.devices.get(id)?;
                        let previous = state.connection_requests.get(id);
                        if !config.enabled
                            || self.inflight.contains(id)
                            || sent.contains(id)
                            || state.live_sessions.contains_key(id)
                            || previous.is_some_and(|s| at < s.retry_at)
                        {
                            return None;
                        }
                        let source = endpoint::active_source(server, &device.endpoint_id)?;
                        Some((
                            previous.map(|s| s.started),
                            queued,
                            id.to_owned(),
                            config,
                            source,
                        ))
                    })
                    .collect();
                candidates.sort_unstable_by_key(|(last, queued, _, _, _)| (*last, *queued));
                let mut job = None;
                for (_, queued, id, config, source) in candidates {
                    if let Err(reason) = state.dispatch_allowed(&state.tasks[&queued]) {
                        state.fail_dispatch(queued, &reason);
                        continue;
                    }
                    let misses = state.connection_requests.get(&id).map_or(0, |s| {
                        if s.inform_at.is_some() {
                            0
                        } else {
                            s.misses.saturating_add(1)
                        }
                    });
                    let target = if !config.credentials_available()
                        || !config
                            .authorization
                            .load(std::sync::atomic::Ordering::Acquire)
                    {
                        Err(Outcome::MissingCredentials)
                    } else {
                        proof::target(&state.devices[&id], config)
                    };
                    let mut status = Status::new(at, queued, misses, config, &source.endpoint_id);
                    let target = match target {
                        Ok(target) => target,
                        Err(outcome) => {
                            status.finish(outcome, at);
                            state.connection_requests.insert(id, status);
                            continue;
                        }
                    };
                    if !state.schedule_device(&id) {
                        continue;
                    }
                    let proof = proof::Proof::new(&state.devices[&id], config, target.clone(), at);
                    state.connection_request_proofs.insert(id.clone(), proof);
                    state.connection_requests.insert(id.clone(), status);
                    job = Some((id, queued, config.clone(), target, source));
                    break;
                }
                job
            };
            if let Some((id, queued, credentials, target, source)) = job {
                self.inflight.insert(id.clone());
                let server = server.clone();
                self.jobs.spawn(async move {
                    let outcome = connection_request_http::request_async(
                        &target,
                        &credentials,
                        |sending_credentials| {
                            let mut state = server.state.lock().unwrap();
                            let needed = endpoint::active(&source)
                                && !state.live_sessions.contains_key(&id)
                                && state
                                    .connection_requests
                                    .get(&id)
                                    .is_some_and(|s| s.started == at && s.inform_at.is_none())
                                && state.tasks.get(&queued).is_some_and(|t| {
                                    t.state == TaskState::Queued
                                        && state.dispatch_allowed(t).is_ok()
                                })
                                && state.devices.get(&id).is_some_and(|device| {
                                    device.endpoint_id == source.endpoint_id
                                        && proof::target(device, &credentials).as_ref()
                                            == Ok(&target)
                                });
                            if needed && sending_credentials {
                                if let Some(proof) = state.connection_request_proofs.get_mut(&id) {
                                    proof.sending_credentials();
                                }
                            }
                            needed
                        },
                    )
                    .await;
                    let mut state = server.state.lock().unwrap();
                    let accepted = matches!(outcome, Outcome::Accepted { .. });
                    if let Some(proof) = state.connection_request_proofs.get_mut(&id) {
                        proof.authenticated(at, accepted);
                    }
                    if let Some(status) = state
                        .connection_requests
                        .get_mut(&id)
                        .filter(|s| s.started == at)
                    {
                        status.finish(outcome, Instant::now().max(at));
                        if !accepted && status.inform_at.is_none() {
                            state.withdraw_wakeup(&id, queued);
                        }
                    }
                    wake();
                    id
                });
                continue;
            }
            let pre_job = {
                let mut state = server.state.lock().unwrap();
                let mut pre_job = None;
                if endpoint::active(server) {
                    for id in demands {
                        if state.devices.contains_key(id)
                            || self.inflight.contains(id)
                            || state.live_sessions.contains_key(id)
                        {
                            continue;
                        }
                        let Some(config) = configs.get(id) else {
                            continue;
                        };
                        if !config.enabled || config.mac.is_none() {
                            continue;
                        }
                        let previous = state.pre_inform_requests.get(id);
                        if previous.is_some_and(|s| at < s.retry_at) {
                            continue;
                        }
                        let misses = previous.map_or(0, |s| {
                            if s.inform_at.is_some() {
                                0
                            } else {
                                s.misses.saturating_add(1)
                            }
                        });
                        let target = if !config.credentials_available()
                            || !config
                                .authorization
                                .load(std::sync::atomic::Ordering::Acquire)
                        {
                            Err(Outcome::MissingCredentials)
                        } else {
                            proof::static_target(config)
                        };
                        let mut status = Status::new(at, 0, misses, config, &server.endpoint_id);
                        match target {
                            Ok(target) => {
                                state.pre_inform_requests.insert(id.clone(), status);
                                pre_job = Some((id.clone(), config.clone(), target));
                                break;
                            }
                            Err(outcome) => {
                                status.finish(outcome, at);
                                state.pre_inform_requests.insert(id.clone(), status);
                            }
                        }
                    }
                }
                pre_job
            };
            let Some((id, credentials, target)) = pre_job else {
                return;
            };
            self.inflight.insert(id.clone());
            let server = server.clone();
            self.jobs.spawn(async move {
                let outcome =
                    connection_request_http::request_async(&target, &credentials, |_| true).await;
                let mut state = server.state.lock().unwrap();
                if let Some(status) = state
                    .pre_inform_requests
                    .get_mut(&id)
                    .filter(|s| s.started == at)
                {
                    status.finish(outcome, Instant::now().max(at));
                }
                wake();
                id
            });
        }
    }
}

pub(super) fn start() {
    START.call_once(|| {
        crate::runtime::spawn_service("ACS connection requests", async {
            let mut worker = Worker::default();
            while !crate::runtime::is_stopping() {
                let Ok((server, configs, demands)) = crate::runtime::spawn_blocking(|| {
                    let configs = crate::provisioning::connection_request_devices();
                    let demands = crate::provisioning::controller::pre_inform_wake_demands();
                    let server = init();
                    super::periodic_policy::poll(&server, &configs);
                    (server, configs, demands)
                })
                .await
                else {
                    break;
                };
                worker
                    .poll_async(&server, &configs, &demands, Instant::now())
                    .await;
                tokio::select! {
                    _ = WAKE.notified() => (),
                    _ = tokio::time::sleep(Duration::from_secs(1)) => (),
                    _ = crate::runtime::cancelled() => break,
                }
            }
        });
    });
}
