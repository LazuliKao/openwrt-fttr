//! Shared K155 private PLOAM session lifecycle manager used by OLT runtimes.

use super::Session;
use crate::{controller::service::State as ServiceState, pon_engine::ploam::PloamFrame};
use std::{collections::BTreeMap, time::Instant};

/// Manages per-ONU K155 private PLOAM sessions parameterized by platform registration metadata `M`.
pub(crate) struct PrivatePloamManager<M = ()> {
    sessions: BTreeMap<u8, (M, Session)>,
}

impl<M> Default for PrivatePloamManager<M> {
    fn default() -> Self {
        Self {
            sessions: BTreeMap::new(),
        }
    }
}

impl<M> PrivatePloamManager<M> {
    /// Return true if an active private PLOAM session exists for `id`.
    pub(crate) fn contains_onu(&self, id: u8) -> bool {
        self.sessions.contains_key(&id)
    }

    /// Drop all active private PLOAM sessions and clear cached private telemetry.
    pub(crate) fn clear(&mut self, states: &mut BTreeMap<u8, ServiceState>) {
        self.sessions.clear();
        for state in states.values_mut() {
            state.private_info = None;
        }
    }

    /// Synchronize active sessions against currently online/authorized K155 registrations.
    pub(crate) fn sync_online<I>(
        &mut self,
        states: &mut BTreeMap<u8, ServiceState>,
        active: I,
        meta_matches: impl Fn(&M, &M) -> bool,
        now: Instant,
    ) where
        I: IntoIterator<Item = (u8, [u8; 8], u64, M)>,
    {
        let entries: Vec<(u8, [u8; 8], u64, M)> = active.into_iter().collect();
        self.sessions.retain(|id, (meta, session)| {
            entries.iter().any(|(active_id, _, _, active_meta)| {
                active_id == id && meta_matches(meta, active_meta)
            }) && states.get(id).is_some_and(|s| {
                s.generation == session.generation
                    && s.phase != crate::model::BusinessPhase::Offline
            })
        });
        for (id, serial, min_generation, meta) in entries {
            let Some(state) = states.get(&id) else {
                continue;
            };
            if state.generation < min_generation {
                self.sessions.remove(&id);
                continue;
            }
            let Some(identity) = state.identity.as_ref() else {
                self.sessions.remove(&id);
                continue;
            };
            let vendor = String::from_utf8_lossy(&serial[..4]);
            let optical_sn = format!(
                "{}{:02X}{:02X}{:02X}{:02X}",
                vendor, serial[4], serial[5], serial[6], serial[7]
            );
            let selected = crate::devices::select_with_serial(&vendor, identity, Some(&optical_sn));
            if state.phase != crate::model::BusinessPhase::Offline
                && crate::omci_auth::allowed(&optical_sn)
                && selected == crate::devices::Adapter::Hwtc(crate::devices::hwtc::Profile::K155)
            {
                self.sessions.entry(id).or_insert_with(|| {
                    (
                        meta,
                        Session::with_registration(id, state.generation, &serial, now),
                    )
                });
            } else {
                self.sessions.remove(&id);
            }
        }
        for (&id, state) in states.iter_mut() {
            if !self.sessions.contains_key(&id) {
                state.private_info = None;
            }
        }
    }

    /// Feed an upstream private PLOAM frame into the matching ONU session and update `private_info`.
    pub(crate) fn receive(
        &mut self,
        frame: &PloamFrame,
        states: &mut BTreeMap<u8, ServiceState>,
        now: Instant,
    ) {
        if let Some((_, session)) = self.sessions.get_mut(&frame.onu_id) {
            session.receive(frame, now);
            if let Some(state) = states.get_mut(&frame.onu_id).filter(|state| {
                state.generation == session.generation
                    && state.phase != crate::model::BusinessPhase::Offline
            }) {
                state.private_info = Some(session.info());
            }
        }
    }

    /// Collect the next pending downstream private PLOAM frame for each active session.
    pub(crate) fn drain_outgoing(&mut self, now: Instant) -> Vec<(u8, M, PloamFrame)>
    where
        M: Copy,
    {
        let mut outgoing = Vec::new();
        for (&id, (meta, session)) in &mut self.sessions {
            if let Some(frame) = session.next(now) {
                outgoing.push((id, *meta, frame));
            }
        }
        outgoing
    }

    /// Mark a session failed after a downstream PLOAM send error.
    pub(crate) fn mark_send_failed(&mut self, id: u8) {
        if let Some((_, session)) = self.sessions.get_mut(&id) {
            session.send_failed();
        }
    }

    #[cfg(all(feature = "diagnostics", feature = "platform-fiberhome-an4475-g2"))]
    pub(crate) fn sessions_mut(&mut self) -> &mut BTreeMap<u8, (M, Session)> {
        &mut self.sessions
    }
}
