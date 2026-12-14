use super::{
    now,
    periodic_task::{self, Interval, Request, Root},
    Server, TaskState,
};
use crate::provisioning::model::ConnectionRequest;
use serde::Serialize;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Reading,
    AwaitingProof,
    Capability,
    Setting,
    Readback,
    Verified,
    ManualRequired,
    MissingCredentials,
    Unsupported,
    Unreachable,
    Unknown,
}

#[derive(Clone, Serialize)]
pub(super) struct Policy {
    state: Phase,
    connection_request_enabled: bool,
    expected_interval: Option<u32>,
    observed_enable: Option<bool>,
    observed_interval: Option<u32>,
    verified_at: Option<u64>,
    reason: &'static str,
    #[serde(skip)]
    config: ConnectionRequest,
    #[serde(skip)]
    root: Root,
    #[serde(skip)]
    pending: Option<u64>,
    #[serde(skip)]
    last_inform: u64,
    #[serde(skip)]
    endpoint: String,
    #[serde(skip)]
    next_proof: Option<Instant>,
    proof_attempts: u8,
}

impl Policy {
    pub(super) fn checking_interval_write(&self, id: u64) -> bool {
        self.state == Phase::Setting && self.pending == Some(id) || self.state == Phase::Readback
    }

    fn new(config: &ConnectionRequest, root: Root, device: &super::Device) -> Self {
        Self {
            state: Phase::Reading,
            connection_request_enabled: config.enabled,
            expected_interval: config.enabled.then_some(43200),
            observed_enable: None,
            observed_interval: None,
            verified_at: None,
            reason: "current GPV evidence required",
            config: config.clone(),
            root,
            pending: None,
            last_inform: device.last_inform,
            endpoint: device.endpoint_id.clone(),
            next_proof: None,
            proof_attempts: 0,
        }
    }

    fn stop(&mut self, phase: Phase, reason: &'static str) {
        self.state = phase;
        self.reason = reason;
        self.verified_at = None;
    }

    fn verify(&mut self) {
        self.state = Phase::Verified;
        self.reason = "independent GPV confirms enabled periodic Inform and policy interval";
        self.verified_at = Some(now());
    }

    fn read(&mut self, data: &crate::cwmp::response::Data) -> bool {
        let parameters = data.rows();
        let value = |leaf| {
            parameters
                .into_iter()
                .flatten()
                .find(|p| p["name"] == self.root.path(leaf))
                .and_then(|p| p["value"].as_str())
        };
        let enabled = match value("PeriodicInformEnable") {
            Some("true" | "1") => Some(true),
            Some("false" | "0") => Some(false),
            _ => None,
        };
        let interval = value("PeriodicInformInterval").and_then(|v| v.parse::<u32>().ok());
        self.observed_enable = enabled;
        self.observed_interval = interval;
        enabled.is_some() && interval.is_some_and(|value| value > 0)
    }

    fn advance(&mut self, result: &crate::cwmp::response::Data) {
        match self.state {
            Phase::Reading | Phase::Readback | Phase::AwaitingProof => {
                let readback = self.state == Phase::Readback;
                if !self.read(result) {
                    self.stop(
                        Phase::Unsupported,
                        "GPV did not provide valid periodic Inform parameters",
                    );
                } else if !self.config.enabled {
                    if self.observed_enable == Some(true)
                        && self.observed_interval.is_some_and(|v| v <= 180)
                    {
                        self.verify();
                    } else {
                        self.stop(Phase::ManualRequired,"CR off: manually enable PeriodicInformEnable and set interval 1..180; no automatic writes");
                    }
                } else if !self.config.credentials_available() {
                    self.stop(
                        Phase::MissingCredentials,
                        "Connection Request credentials are missing or invalid",
                    );
                } else if self.observed_enable != Some(true) {
                    self.stop(Phase::ManualRequired,"manually enable PeriodicInformEnable; interval-only authorization cannot enable it");
                } else if readback {
                    if self.observed_interval == Some(43200) {
                        self.verify();
                    } else {
                        self.stop(
                            Phase::Unknown,
                            "SPV accepted but independent GPV did not confirm 43200 seconds",
                        );
                    }
                } else {
                    self.state = Phase::AwaitingProof;
                    self.reason =
                        "authenticated CR, ensuing event 6 session and completed GPV required";
                }
            }
            Phase::Capability => {
                let writable = result.rows().into_iter().flatten().any(|p| {
                    p["name"] == self.root.path("PeriodicInformInterval")
                        && matches!(p["writable"].as_str(), Some("true" | "1"))
                });
                if !writable {
                    self.stop(
                        Phase::Unsupported,
                        "GPN does not prove the exact interval parameter is supported and writable",
                    );
                } else if self.observed_interval == Some(43200) {
                    self.verify();
                } else {
                    self.state = Phase::Setting;
                }
            }
            Phase::Setting => {
                self.state = Phase::Readback;
                self.reason = "SPV acceptance is not verification; independent GPV required";
            }
            Phase::Verified
            | Phase::ManualRequired
            | Phase::MissingCredentials
            | Phase::Unsupported
            | Phase::Unreachable
            | Phase::Unknown => {}
        }
    }

    fn request(&self) -> Option<Request> {
        match self.state {
            Phase::Reading | Phase::Readback => Some(Request::Read(self.root)),
            Phase::Capability => Some(Request::Capability(self.root)),
            Phase::Setting => Interval::new(43200).map(|interval| Request::Set {
                root: self.root,
                interval,
                config: self.config.clone(),
            }),
            Phase::AwaitingProof
            | Phase::Verified
            | Phase::ManualRequired
            | Phase::MissingCredentials
            | Phase::Unsupported
            | Phase::Unreachable
            | Phase::Unknown => None,
        }
    }
}

pub(super) fn poll(server: &std::sync::Arc<Server>, configs: &BTreeMap<String, ConnectionRequest>) {
    let Ok(mut state) = server.state.lock() else {
        return;
    };
    if state.load_failure.is_some() {
        return;
    }
    state.expire();
    let tasks = &state.tasks;
    let retained = tasks
        .keys()
        .copied()
        .collect::<std::collections::BTreeSet<_>>();
    state
        .interval_authorizations
        .retain(|id, _| retained.contains(id));
    for (id, config) in configs {
        let Some(device) = state.devices.get(id) else {
            continue;
        };
        if super::endpoint::active_source(server, &device.endpoint_id).is_none() {
            continue;
        }
        let at = device.last_inform;
        let root = if device.inform["parameters"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|p| {
                p["name"]
                    .as_str()
                    .is_some_and(|name| name.starts_with("Device."))
            }) {
            Root::Device
        } else {
            Root::Igd
        };
        if state
            .connection_request_proofs
            .get(id)
            .is_some_and(|proof| !proof.current(device, config))
        {
            state.connection_request_proofs.remove(id);
        }
        if !config.manage_periodic_inform {
            if let Some(task) = state
                .periodic_inform
                .remove(id)
                .and_then(|policy| policy.pending)
                .and_then(|id| state.tasks.get_mut(&id))
                .filter(|task| task.state == TaskState::Queued)
            {
                task.state = TaskState::Expired;
                let task_id = task.id;
                state.interval_authorizations.remove(&task_id);
            }
            continue;
        }
        let mut policy = state
            .periodic_inform
            .remove(id)
            .unwrap_or_else(|| Policy::new(config, root, &state.devices[id]));
        if !policy.config.same_policy(config)
            || policy.endpoint != state.devices[id].endpoint_id
            || policy.root != root
        {
            if let Some(task) = policy.pending.and_then(|id| state.tasks.get_mut(&id)) {
                if task.state == TaskState::Queued {
                    task.state = TaskState::Expired;
                }
            }
            policy = Policy::new(config, root, &state.devices[id]);
        } else if policy.pending.is_none()
            && policy.last_inform != at
            && matches!(policy.state, Phase::Unreachable | Phase::Unknown)
        {
            policy.state = Phase::Reading;
            policy.reason = "fresh Inform received; current GPV evidence required";
        }
        policy.last_inform = at;
        if let Some(task_id) = policy.pending {
            match state.tasks.get(&task_id) {
                Some(task) => match task.state {
                    TaskState::Queued | TaskState::Sent => {}
                    TaskState::Completed | TaskState::AcceptedPendingApply => {
                        let result = task.result.as_ref().map(|r| r.get());
                        policy.pending = None;
                        match result {
                            Some(result) => policy.advance(&result),
                            None => policy.stop(Phase::Unknown, "task result unavailable"),
                        }
                    }
                    TaskState::Expired => {
                        policy.pending = None;
                        policy.stop(Phase::Unreachable, "no CPE session; policy not verified");
                    }
                    TaskState::Fault => {
                        policy.pending = None;
                        policy.stop(
                            Phase::Unsupported,
                            "periodic Inform RPC fault; policy not verified",
                        );
                    }
                    TaskState::Unknown => {
                        policy.pending = None;
                        policy.stop(
                            Phase::Unknown,
                            "RPC execution unknown; no automatic write replay",
                        );
                    }
                },
                None => {
                    policy.pending = None;
                    policy.stop(
                        Phase::Unknown,
                        "task history unavailable; new Inform required",
                    );
                }
            }
        }
        if policy.state == Phase::AwaitingProof
            && super::connection_request_proof::ready(&state, id, config)
        {
            policy.state = Phase::Capability;
        }
        if policy.pending.is_none() {
            let proof_read = policy.state == Phase::AwaitingProof
                && policy.proof_attempts < 4
                && policy.next_proof.is_none_or(|at| Instant::now() >= at)
                && state.wakeup_due(id, Instant::now())
                && !state
                    .tasks
                    .values()
                    .any(|t| t.device == *id && t.state.is_active())
                && super::policy::protect_unresolved(&state, id, "SetParameterValues").is_ok()
                && super::connection_request_proof::target(&state.devices[id], config).is_ok();
            if let Some(request) = policy
                .request()
                .or_else(|| proof_read.then_some(Request::Read(policy.root)))
            {
                policy.pending = periodic_task::enqueue(server, &mut state, (id, request));
                if proof_read && policy.pending.is_some() {
                    policy.next_proof =
                        Some(Instant::now() + Duration::from_secs(30 << policy.proof_attempts));
                    policy.proof_attempts += 1;
                }
            } else if policy.state == Phase::AwaitingProof && policy.proof_attempts >= 4 {
                policy.reason =
                    "active proof attempts exhausted; waiting for a task-driven proven session";
            }
        }
        state.periodic_inform.insert(id.clone(), policy);
    }
    state
        .periodic_inform
        .retain(|id, _| configs.contains_key(id));
}
