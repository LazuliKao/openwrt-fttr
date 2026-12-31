//! Shared reader for the destructive `/dev/zx279201` RX FIFO.

use super::abi::{self as zx279201, Zx279201};
use std::{
    collections::{BTreeMap, VecDeque},
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

const QUEUE_LIMIT: usize = 64;
const POLL_BUDGET: usize = 16;
const SUBSCRIBE_BUDGET: usize = 128;
const WAIT_SLICE: Duration = Duration::from_millis(25);
const FALLBACK_POLL_SLEEP: Duration = Duration::from_millis(5);
type Key = (u16, u16);
type RawFrame = (u16, u16, Vec<u8>);

struct RouteEntry {
    id: u64,
    epoch: Option<u64>,
    refs: usize,
    active: Arc<AtomicBool>,
    queue: VecDeque<Vec<u8>>,
}

#[derive(Default)]
struct Routes {
    next_id: u64,
    map: BTreeMap<Key, RouteEntry>,
}

impl Routes {
    fn route(&mut self, (tpid, tag, data): RawFrame) -> bool {
        if let Some(entry) = self.map.get_mut(&(tpid, tag)) {
            if entry.queue.len() < QUEUE_LIMIT {
                entry.queue.push_back(data);
                return true;
            }
        }
        false
    }

    #[cfg(test)]
    fn subscribe(
        &mut self,
        key: Key,
        read: impl FnMut() -> io::Result<Option<RawFrame>>,
    ) -> io::Result<()> {
        let _ = self.subscribe_with_epoch(key, None, read)?;
        Ok(())
    }

    fn subscribe_with_epoch(
        &mut self,
        key: Key,
        epoch: Option<u64>,
        mut read: impl FnMut() -> io::Result<Option<RawFrame>>,
    ) -> io::Result<(u64, Arc<AtomicBool>, bool)> {
        if let Some(entry) = self.map.get_mut(&key) {
            if epoch.is_some() && entry.epoch == epoch && entry.active.load(Ordering::Acquire) {
                entry.refs += 1;
                return Ok((entry.id, Arc::clone(&entry.active), false));
            }
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "RX route is in use",
            ));
        }
        // Deliver backlog to existing subscribers, never to the new registration.
        let mut routed = false;
        for _ in 0..SUBSCRIBE_BUDGET {
            match read()? {
                Some(frame) => {
                    routed |= self.route(frame);
                }
                None => {
                    let id = self.next_id;
                    self.next_id = self.next_id.wrapping_add(1);
                    let active = Arc::new(AtomicBool::new(true));
                    self.map.insert(
                        key,
                        RouteEntry {
                            id,
                            epoch,
                            refs: 1,
                            active: Arc::clone(&active),
                            queue: VecDeque::new(),
                        },
                    );
                    return Ok((id, active, routed));
                }
            }
        }
        Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "cannot establish a new RX queue boundary",
        ))
    }

    fn unsubscribe(&mut self, key: Key, route_id: u64) {
        let should_remove = if let Some(entry) = self.map.get_mut(&key) {
            if entry.id != route_id {
                return;
            }
            entry.refs = entry.refs.saturating_sub(1);
            entry.refs == 0
        } else {
            return;
        };
        if should_remove {
            if let Some(entry) = self.map.remove(&key) {
                entry.active.store(false, Ordering::Release);
            }
        }
    }

    fn retire(&mut self, key: Key, expected_epoch: Option<u64>) {
        let matches = self
            .map
            .get(&key)
            .is_some_and(|entry| expected_epoch.is_none_or(|e| entry.epoch == Some(e)));
        if matches {
            if let Some(entry) = self.map.remove(&key) {
                entry.active.store(false, Ordering::Release);
            }
        }
    }

    fn retain(
        &mut self,
        key: Key,
        route_id: u64,
        mut keep: impl FnMut(&[u8]) -> bool,
    ) -> io::Result<()> {
        let Some(entry) = self.map.get_mut(&key).filter(|entry| entry.id == route_id) else {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "RX route retired",
            ));
        };
        entry.queue.retain(|frame| keep(frame));
        Ok(())
    }

    #[cfg(test)]
    fn poll(
        &mut self,
        key: Key,
        route_id: u64,
        deadline: Option<Instant>,
        read: impl FnMut() -> io::Result<Option<RawFrame>>,
    ) -> io::Result<Option<Vec<u8>>> {
        self.poll_matching(key, route_id, deadline, |_| true, read)
    }

    #[cfg(test)]
    fn poll_matching(
        &mut self,
        key: Key,
        route_id: u64,
        deadline: Option<Instant>,
        mut matches: impl FnMut(&[u8]) -> bool,
        mut read: impl FnMut() -> io::Result<Option<RawFrame>>,
    ) -> io::Result<Option<Vec<u8>>> {
        let (frame, _, _) =
            self.poll_matching_detailed(key, route_id, deadline, &mut matches, &mut read)?;
        Ok(frame)
    }

    fn poll_matching_detailed(
        &mut self,
        key: Key,
        route_id: u64,
        deadline: Option<Instant>,
        matches: &mut impl FnMut(&[u8]) -> bool,
        read: &mut impl FnMut() -> io::Result<Option<RawFrame>>,
    ) -> io::Result<(Option<Vec<u8>>, usize, bool)> {
        if self.map.get(&key).is_none_or(|entry| entry.id != route_id) {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "RX route retired",
            ));
        }
        let mut drained = 0usize;
        let mut routed = false;
        for _ in 0..POLL_BUDGET {
            if deadline.is_some_and(|end| Instant::now() >= end) {
                break;
            }
            if let Some(frame) = self
                .map
                .get_mut(&key)
                .filter(|entry| entry.id == route_id)
                .and_then(|entry| {
                    let index = entry.queue.iter().position(|queued| matches(queued))?;
                    entry.queue.remove(index)
                })
            {
                return Ok((Some(frame), drained, routed));
            }
            match read()? {
                Some((tpid, tag, data)) if (tpid, tag) == key && matches(&data) => {
                    drained += 1;
                    return Ok((Some(data), drained, routed));
                }
                Some(frame) => {
                    drained += 1;
                    routed |= self.route(frame);
                }
                None => break,
            }
        }
        Ok((None, drained, routed))
    }
}

#[derive(Default)]
struct RxShared {
    routes: Routes,
    polling_fd: bool,
}

/// Share one instance across all OMCI/GEM consumers of the device.
pub struct RxDispatcher {
    dev: Zx279201,
    shared: Mutex<RxShared>,
    wake: Condvar,
}

struct PollingGuard<'a>(&'a RxDispatcher);

impl Drop for PollingGuard<'_> {
    fn drop(&mut self) {
        let mut shared = self.0.shared.lock().unwrap_or_else(|e| e.into_inner());
        shared.polling_fd = false;
        drop(shared);
        self.0.wake.notify_all();
    }
}

impl RxDispatcher {
    pub fn open() -> io::Result<Arc<Self>> {
        Ok(Arc::new(Self {
            dev: Zx279201::open()?,
            shared: Mutex::default(),
            wake: Condvar::new(),
        }))
    }

    fn subscribe_inner(
        self: &Arc<Self>,
        tpid: u16,
        tag: u16,
        epoch: Option<u64>,
    ) -> io::Result<RxSubscription> {
        if !matches!(
            tpid,
            zx279201::TPID_OMCI | zx279201::TPID_ETH | zx279201::TPID_LB
        ) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unsupported RX TPID",
            ));
        }
        let key = (tpid, tag);
        let (route_id, active, routed) = {
            let mut shared = self
                .shared
                .lock()
                .map_err(|_| io::Error::other("RX dispatcher lock poisoned"))?;
            shared
                .routes
                .subscribe_with_epoch(key, epoch, || self.dev.rx_frame())?
        };
        if routed {
            self.wake.notify_all();
        }
        Ok(RxSubscription {
            rx: Arc::clone(self),
            key,
            route_id,
            active,
        })
    }

    /// Each subscription owns one registration's queue. Drop it before reusing
    /// a tag; the caller must first quiesce the old hardware endpoint because
    /// the wire carries no registration generation.
    pub fn subscribe(self: &Arc<Self>, tpid: u16, tag: u16) -> io::Result<RxSubscription> {
        self.subscribe_inner(tpid, tag, None)
    }

    /// Share one RX route queue across multiple sequential or paused handles
    /// belonging to the exact same registration `epoch`.
    pub fn subscribe_epoch(
        self: &Arc<Self>,
        tpid: u16,
        tag: u16,
        epoch: u64,
    ) -> io::Result<RxSubscription> {
        self.subscribe_inner(tpid, tag, Some(epoch))
    }

    /// Retire and discard any queued frames for a retired ONU registration.
    pub fn retire(&self, tpid: u16, tag: u16, expected_epoch: Option<u64>) {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .routes
            .retire((tpid, tag), expected_epoch);
        self.wake.notify_all();
    }

    /// Use for register access and TX; reads from the RX FIFO go through subscriptions.
    pub fn device(&self) -> &Zx279201 {
        &self.dev
    }
}

pub struct RxSubscription {
    rx: Arc<RxDispatcher>,
    key: Key,
    route_id: u64,
    active: Arc<AtomicBool>,
}

impl RxSubscription {
    /// Read a queued frame or dispatch a bounded batch from the device FIFO.
    pub fn poll(&self, deadline: Option<Instant>) -> io::Result<Option<Vec<u8>>> {
        self.poll_matching(deadline, |_| true)
    }

    /// Read a queued frame matching `matches`, leaving non-matching frames queued
    /// for sibling subscribers sharing the same `(tpid, tag, epoch)` route.
    pub fn poll_matching(
        &self,
        deadline: Option<Instant>,
        mut matches: impl FnMut(&[u8]) -> bool,
    ) -> io::Result<Option<Vec<u8>>> {
        if !self.active.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "RX route retired",
            ));
        }
        let (frame, _, routed) = {
            let mut shared = self
                .rx
                .shared
                .lock()
                .map_err(|_| io::Error::other("RX dispatcher lock poisoned"))?;
            shared.routes.poll_matching_detailed(
                self.key,
                self.route_id,
                deadline,
                &mut matches,
                &mut || self.rx.dev.rx_frame(),
            )?
        };
        if routed {
            self.rx.wake.notify_all();
        }
        Ok(frame)
    }

    /// Wait event-driven via `/dev/zx279201` `.poll` (with a single fd waiter
    /// waking sibling routes via `Condvar`) until a matching frame arrives or
    /// `deadline` expires.
    pub fn poll_matching_wait(
        &self,
        deadline: Option<Instant>,
        mut matches: impl FnMut(&[u8]) -> bool,
    ) -> io::Result<Option<Vec<u8>>> {
        let mut last_ready_fast = false;
        loop {
            if !self.active.load(Ordering::Acquire) {
                return Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    "RX route retired",
                ));
            }
            let mut shared = self
                .rx
                .shared
                .lock()
                .map_err(|_| io::Error::other("RX dispatcher lock poisoned"))?;
            let (frame, drained, routed) = shared.routes.poll_matching_detailed(
                self.key,
                self.route_id,
                deadline,
                &mut matches,
                &mut || self.rx.dev.rx_frame(),
            )?;
            if routed {
                self.rx.wake.notify_all();
            }
            if let Some(frame) = frame {
                return Ok(Some(frame));
            }
            let Some(end) = deadline else {
                return Ok(None);
            };
            let remaining = end.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(None);
            }
            if drained > 0 {
                last_ready_fast = false;
                continue;
            }
            if last_ready_fast {
                drop(shared);
                last_ready_fast = false;
                thread::sleep(remaining.min(FALLBACK_POLL_SLEEP));
                continue;
            }
            let slice = remaining.min(WAIT_SLICE);
            if !shared.polling_fd {
                shared.polling_fd = true;
                drop(shared);
                let _guard = PollingGuard(&self.rx);
                let poll_start = Instant::now();
                let ready = self.rx.dev.poll_rx_readable(slice)?;
                last_ready_fast = ready && poll_start.elapsed() < Duration::from_millis(1);
            } else {
                let _ = self.rx.wake.wait_timeout(shared, slice);
            }
        }
    }

    /// Drop stale queued frames on this route while keeping frames matching `keep`.
    pub fn retain_queued(&self, keep: impl FnMut(&[u8]) -> bool) -> io::Result<()> {
        if !self.active.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "RX route retired",
            ));
        }
        self.rx
            .shared
            .lock()
            .map_err(|_| io::Error::other("RX dispatcher lock poisoned"))?
            .routes
            .retain(self.key, self.route_id, keep)
    }
}

impl Drop for RxSubscription {
    fn drop(&mut self) {
        self.rx
            .shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .routes
            .unsubscribe(self.key, self.route_id);
        self.rx.wake.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_omci_and_gem_separately_and_retires_old_queue() {
        let mut routes = Routes::default();
        let omci = (zx279201::TPID_OMCI, 7);
        let gem = (zx279201::TPID_ETH, 7);
        let (omci_id, _, _) = routes
            .subscribe_with_epoch(omci, None, || Ok(None))
            .unwrap();
        let (gem_id, _, _) = routes.subscribe_with_epoch(gem, None, || Ok(None)).unwrap();
        let mut input = [(gem.0, gem.1, vec![1]), (omci.0, omci.1, vec![2])].into_iter();
        assert_eq!(
            routes
                .poll(omci, omci_id, None, || Ok(input.next()))
                .unwrap(),
            Some(vec![2])
        );
        assert_eq!(
            routes.poll(gem, gem_id, None, || unreachable!()).unwrap(),
            Some(vec![1])
        );
        assert!(routes.subscribe(omci, || unreachable!()).is_err());

        routes.retire(omci, None);
        let mut stale = [(omci.0, omci.1, vec![3]), (gem.0, gem.1, vec![4])].into_iter();
        let (omci_id2, _, routed) = routes
            .subscribe_with_epoch(omci, None, || Ok(stale.next()))
            .unwrap();
        assert!(routed);
        assert_eq!(
            routes.poll(omci, omci_id2, None, || Ok(None)).unwrap(),
            None
        );
        assert_eq!(
            routes.poll(gem, gem_id, None, || unreachable!()).unwrap(),
            Some(vec![4])
        );
    }

    #[test]
    fn shares_route_within_same_epoch_and_rejects_other_epochs() {
        let mut routes = Routes::default();
        let omci = (zx279201::TPID_OMCI, 1);
        let (id1, active1, _) = routes
            .subscribe_with_epoch(omci, Some(10), || Ok(None))
            .unwrap();
        let (id2, active2, _) = routes
            .subscribe_with_epoch(omci, Some(10), || unreachable!())
            .unwrap();
        assert_eq!(id1, id2);
        assert!(Arc::ptr_eq(&active1, &active2));
        assert!(routes
            .subscribe_with_epoch(omci, Some(11), || unreachable!())
            .is_err());
        assert!(routes.subscribe(omci, || unreachable!()).is_err());

        // Retire invalidates old epoch immediately and allows new epoch; dropping old handle is an ABA no-op.
        routes.retire(omci, Some(10));
        assert!(!active1.load(Ordering::Acquire));
        assert!(routes.poll(omci, id1, None, || unreachable!()).is_err());

        let (id3, active3, _) = routes
            .subscribe_with_epoch(omci, Some(11), || Ok(None))
            .unwrap();
        routes.unsubscribe(omci, id1);
        assert!(active3.load(Ordering::Acquire));
        assert_eq!(routes.poll(omci, id3, None, || Ok(None)).unwrap(), None);
        routes.unsubscribe(omci, id3);
        assert!(!active3.load(Ordering::Acquire));
    }

    #[test]
    fn bounds_polling_and_queues_during_continuous_other_traffic() {
        let mut routes = Routes::default();
        let omci = (zx279201::TPID_OMCI, 1);
        let gem = (zx279201::TPID_ETH, 2);
        let (omci_id, _, _) = routes
            .subscribe_with_epoch(omci, None, || Ok(None))
            .unwrap();
        routes.subscribe(gem, || Ok(None)).unwrap();
        let mut reads = 0;
        for _ in 0..QUEUE_LIMIT {
            assert_eq!(
                routes
                    .poll(omci, omci_id, None, || {
                        reads += 1;
                        Ok(Some((gem.0, gem.1, vec![0])))
                    })
                    .unwrap(),
                None
            );
        }
        assert_eq!(reads, QUEUE_LIMIT * POLL_BUDGET);
        assert_eq!(routes.map[&gem].queue.len(), QUEUE_LIMIT);
        assert_eq!(
            routes
                .poll(omci, omci_id, Some(Instant::now()), || unreachable!())
                .unwrap(),
            None
        );
    }

    #[test]
    fn poll_matching_preserves_other_session_frames_on_shared_route() {
        let mut routes = Routes::default();
        let omci = (zx279201::TPID_OMCI, 0);
        let (id_a, _, _) = routes
            .subscribe_with_epoch(omci, Some(1), || Ok(None))
            .unwrap();
        let (id_b, _, _) = routes
            .subscribe_with_epoch(omci, Some(1), || Ok(None))
            .unwrap();
        assert_eq!(id_a, id_b);
        let mut incoming = VecDeque::from(vec![
            (omci.0, omci.1, vec![0x10, 0x01]),
            (omci.0, omci.1, vec![0x20, 0x02]),
        ]);
        // Session B polls first and must not drop Session A's frame.
        let got_b = routes
            .poll_matching(
                omci,
                id_b,
                None,
                |frame| frame.starts_with(&[0x20]),
                || Ok(incoming.pop_front()),
            )
            .unwrap();
        assert_eq!(got_b, Some(vec![0x20, 0x02]));
        let got_a = routes
            .poll_matching(
                omci,
                id_a,
                None,
                |frame| frame.starts_with(&[0x10]),
                || Ok(incoming.pop_front()),
            )
            .unwrap();
        assert_eq!(got_a, Some(vec![0x10, 0x01]));
    }

    #[test]
    fn poll_matching_detailed_reports_routed_siblings_and_drain_count() {
        let mut routes = Routes::default();
        let omci_a = (zx279201::TPID_OMCI, 1);
        let omci_b = (zx279201::TPID_OMCI, 2);
        let (id_a, _, _) = routes
            .subscribe_with_epoch(omci_a, Some(10), || Ok(None))
            .unwrap();
        let (id_b, _, _) = routes
            .subscribe_with_epoch(omci_b, Some(11), || Ok(None))
            .unwrap();
        let mut incoming = VecDeque::from(vec![
            (zx279201::TPID_OMCI, 99, vec![0x00]), // unsubscribed
            (omci_b.0, omci_b.1, vec![0xbb]),
        ]);
        let (got_a, drained, routed) = routes
            .poll_matching_detailed(omci_a, id_a, None, &mut |_| true, &mut || {
                Ok(incoming.pop_front())
            })
            .unwrap();
        assert_eq!(got_a, None);
        assert_eq!(drained, 2);
        assert!(routed);

        let (got_b, drained_b, routed_b) = routes
            .poll_matching_detailed(omci_b, id_b, None, &mut |_| true, &mut || {
                unreachable!("queued sibling frame must be returned without ioctl")
            })
            .unwrap();
        assert_eq!(got_b, Some(vec![0xbb]));
        assert_eq!(drained_b, 0);
        assert!(!routed_b);
    }
}
