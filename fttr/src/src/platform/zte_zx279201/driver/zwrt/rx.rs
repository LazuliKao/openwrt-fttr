// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! AF_PACKET `mini-olt` receive dispatcher and baseline OMCI transport.
//!
//! The kernel NNP companion exposes 108-byte CPU frames on the `mini-olt`
//! interface. A single reader thread owns the packet socket; transports bind to
//! `(OMCC GEM, epoch)` routes and only see responses matching a transaction
//! they sent. Retired epochs are notified with `NotConnected` and cannot receive
//! late replies queued for their successor.

use super::frame::{encode_frame, parse_response_frame, DEFAULT_HOST_MAC, FRAME_LEN};
use crate::pon_engine::omci::{session::OmciTransport, wire::BaselineFrame};
use std::{
    collections::{hash_map::Entry, HashMap},
    ffi::CString,
    fs, io,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Condvar, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const MINI_OLT_IFACE: &str = "mini-olt";
const RX_POLL_INTERVAL: Duration = Duration::from_millis(200);
const READ_BUFFER_LEN: usize = 2048;

#[derive(Default)]
struct Route {
    epoch: u64,
    sessions: HashMap<u64, Session>,
}

#[derive(Default)]
struct Session {
    request: Option<BaselineFrame>,
    response: Option<BaselineFrame>,
}

impl Route {
    fn queue_response(&mut self, frame: BaselineFrame) -> bool {
        if let Some(session) = self.sessions.values_mut().find(|session| {
            session
                .request
                .as_ref()
                .is_some_and(|request| frame.answers(request))
        }) {
            session.request = None;
            session.response = Some(frame);
            true
        } else {
            false
        }
    }
}

#[derive(Default)]
struct RxState {
    alive: bool,
    error: Option<String>,
    routes: HashMap<u16, Route>,
}

fn parse_mac(text: &str) -> io::Result<[u8; 6]> {
    let mut mac = [0u8; 6];
    let mut parts = text.trim().split(':');
    for slot in mac.iter_mut() {
        let part = parts.next().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("truncated mini-olt MAC address: {text}"),
            )
        })?;
        if part.len() != 2 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid mini-olt MAC address: {text}"),
            ));
        }
        *slot = u8::from_str_radix(part, 16).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid mini-olt MAC address: {text}"),
            )
        })?;
    }
    if parts.next().is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid mini-olt MAC address: {text}"),
        ));
    }
    Ok(mac)
}

fn read_interface_mac(interface: &str) -> io::Result<[u8; 6]> {
    let path = format!("/sys/class/net/{interface}/address");
    let text = fs::read_to_string(&path).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("cannot read mini-olt MAC from {path}: {error}"),
        )
    })?;
    parse_mac(&text)
}

fn interface_index(interface: &str) -> io::Result<i32> {
    let name = CString::new(interface)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "interface name contains NUL"))?;
    // SAFETY: `name` is a valid NUL-terminated string for the duration of the call.
    let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
    if index == 0 {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "ZWRT interface `{interface}` is unavailable: {}",
                io::Error::last_os_error()
            ),
        ));
    }
    Ok(index as i32)
}

fn set_interface_up(interface: &str) -> io::Result<()> {
    // SAFETY: creating an ordinary AF_INET datagram socket.
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a fresh owned descriptor.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut ifr: libc::ifreq = unsafe { std::mem::zeroed() };
    let name = interface.as_bytes();
    if name.len() >= ifr.ifr_name.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("interface name `{interface}` is too long"),
        ));
    }
    for (slot, byte) in ifr.ifr_name.iter_mut().zip(name) {
        *slot = *byte as libc::c_char;
    }
    // SAFETY: `ifr` is a valid ifreq buffer for the request.
    if unsafe { libc::ioctl(fd.as_raw_fd(), libc::SIOCGIFFLAGS as libc::Ioctl, &mut ifr) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let flags = unsafe { ifr.ifr_ifru.ifru_flags };
    if flags & libc::IFF_UP as libc::c_short == 0 {
        ifr.ifr_ifru.ifru_flags = flags | libc::IFF_UP as libc::c_short;
        // SAFETY: `ifr` still holds the valid interface name and updated flags.
        if unsafe { libc::ioctl(fd.as_raw_fd(), libc::SIOCSIFFLAGS as libc::Ioctl, &ifr) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn open_packet_socket(ifindex: i32) -> io::Result<OwnedFd> {
    let protocol = (libc::ETH_P_ALL as u16).to_be() as i32;
    // SAFETY: plain packet socket syscall with valid constants.
    let fd = unsafe {
        libc::socket(
            libc::AF_PACKET,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC,
            protocol,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a fresh owned descriptor.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let addr = libc::sockaddr_ll {
        sll_family: libc::AF_PACKET as u16,
        sll_protocol: protocol as u16,
        sll_ifindex: ifindex,
        sll_hatype: 0,
        sll_pkttype: 0,
        sll_halen: 0,
        sll_addr: [0; 8],
    };
    // SAFETY: `addr` is a valid sockaddr_ll for the lifetime of the call.
    let rc = unsafe {
        libc::bind(
            fd.as_raw_fd(),
            &addr as *const libc::sockaddr_ll as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_ll>() as libc::socklen_t,
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fd)
}

/// Shared `mini-olt` packet socket dispatcher owned by `ZwrtHardware`.
pub(crate) struct ZwrtRxDispatcher {
    socket: OwnedFd,
    host_mac: [u8; 6],
    state: Arc<(Mutex<RxState>, Condvar)>,
    stopping: Arc<AtomicBool>,
    thread: Mutex<Option<JoinHandle<()>>>,
    next_token: AtomicU64,
}

impl ZwrtRxDispatcher {
    pub(crate) fn open() -> io::Result<Self> {
        let ifindex = interface_index(MINI_OLT_IFACE)?;
        // Bring `mini-olt` up before binding/polling the AF_PACKET socket;
        // polling a DOWN interface immediately reports POLLERR (0x8).
        set_interface_up(MINI_OLT_IFACE)?;
        let host_mac = read_interface_mac(MINI_OLT_IFACE).unwrap_or(DEFAULT_HOST_MAC);
        let socket = open_packet_socket(ifindex)?;
        let state = Arc::new((
            Mutex::new(RxState {
                alive: true,
                error: None,
                routes: HashMap::new(),
            }),
            Condvar::new(),
        ));
        let stopping = Arc::new(AtomicBool::new(false));
        let rx_fd = socket.as_raw_fd();
        let thread_state = Arc::clone(&state);
        let thread_stopping = Arc::clone(&stopping);
        let thread = thread::Builder::new()
            .name("fttr-zwrt-omci-rx".into())
            .spawn(move || receiver_loop(rx_fd, ifindex, thread_state, thread_stopping))
            .map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("cannot spawn ZWRT OMCI RX thread: {error}"),
                )
            })?;
        Ok(Self {
            socket,
            host_mac,
            state,
            stopping,
            thread: Mutex::new(Some(thread)),
            next_token: AtomicU64::new(1),
        })
    }

    pub(crate) fn host_mac(&self) -> [u8; 6] {
        self.host_mac
    }

    pub(crate) fn ensure_ready(&self) -> io::Result<()> {
        set_interface_up(MINI_OLT_IFACE)?;
        let (lock, _) = &*self.state;
        let guard = lock
            .lock()
            .map_err(|_| io::Error::other("ZWRT OMCI RX state lock poisoned"))?;
        if !guard.alive {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                guard
                    .error
                    .clone()
                    .unwrap_or_else(|| "ZWRT mini-olt receive path stopped".into()),
            ));
        }
        Ok(())
    }

    fn register(&self, gem: u16, epoch: u64) -> io::Result<u64> {
        let token = self.next_token.fetch_add(1, Ordering::Relaxed);
        let (lock, cv) = &*self.state;
        let mut guard = lock
            .lock()
            .map_err(|_| io::Error::other("ZWRT OMCI RX state lock poisoned"))?;
        if !guard.alive {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                guard
                    .error
                    .clone()
                    .unwrap_or_else(|| "ZWRT mini-olt receive path stopped".into()),
            ));
        }
        let route = match guard.routes.entry(gem) {
            Entry::Vacant(entry) => entry.insert(Route {
                epoch,
                ..Route::default()
            }),
            Entry::Occupied(entry) if entry.get().epoch == epoch => entry.into_mut(),
            Entry::Occupied(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "ZWRT OMCC GEM has another live epoch",
                ))
            }
        };
        route.sessions.insert(token, Session::default());
        cv.notify_all();
        Ok(token)
    }

    fn retire_if_token(&self, gem: u16, epoch: u64, token: u64) {
        let (lock, cv) = &*self.state;
        if let Ok(mut guard) = lock.lock() {
            if let Some(route) = guard
                .routes
                .get_mut(&gem)
                .filter(|route| route.epoch == epoch)
            {
                route.sessions.remove(&token);
                if route.sessions.is_empty() {
                    guard.routes.remove(&gem);
                }
                cv.notify_all();
            }
        }
    }

    pub(crate) fn retire_epoch(&self, gem: u16, epoch: u64) {
        let (lock, cv) = &*self.state;
        if let Ok(mut guard) = lock.lock() {
            let matches = guard
                .routes
                .get(&gem)
                .is_some_and(|route| route.epoch == epoch);
            if matches {
                guard.routes.remove(&gem);
                cv.notify_all();
            }
        }
    }

    fn send(&self, gem: u16, epoch: u64, token: u64, frame: &BaselineFrame) -> io::Result<()> {
        let (lock, _) = &*self.state;
        let mut guard = lock
            .lock()
            .map_err(|_| io::Error::other("ZWRT OMCI RX state lock poisoned"))?;
        if !guard.alive {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "ZWRT mini-olt receive path stopped",
            ));
        }
        let route = guard
            .routes
            .get_mut(&gem)
            .filter(|route| route.epoch == epoch)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotConnected, "ZWRT OMCC epoch retired")
            })?;
        if route.sessions.iter().any(|(&other, session)| {
            other != token
                && session
                    .request
                    .as_ref()
                    .is_some_and(|request| request.transaction_id == frame.transaction_id)
        }) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "ZWRT OMCC TCI already outstanding",
            ));
        }
        let session = route.sessions.get_mut(&token).ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotConnected, "ZWRT OMCC session retired")
        })?;
        *session = Session::default();
        let bytes = encode_frame(self.host_mac, gem, frame);
        // Keep the route locked through the nonblocking send. Retirement
        // cannot return while a request from its old epoch can still start TX.
        // SAFETY: `bytes` is a valid 108-byte buffer for the packet socket.
        let sent = unsafe {
            libc::send(
                self.socket.as_raw_fd(),
                bytes.as_ptr() as *const libc::c_void,
                bytes.len(),
                libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT,
            )
        };
        if sent < 0 {
            return Err(io::Error::last_os_error());
        }
        if sent as usize != FRAME_LEN {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                format!("short ZWRT mini-olt frame send: {sent}/{FRAME_LEN}"),
            ));
        }
        session.request = Some(*frame);
        Ok(())
    }

    fn receive(
        &self,
        gem: u16,
        epoch: u64,
        token: u64,
        deadline: Option<Instant>,
    ) -> io::Result<Option<BaselineFrame>> {
        let (lock, cv) = &*self.state;
        let mut guard = lock
            .lock()
            .map_err(|_| io::Error::other("ZWRT OMCI RX state lock poisoned"))?;
        loop {
            if !guard.alive {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    guard
                        .error
                        .clone()
                        .unwrap_or_else(|| "ZWRT mini-olt receive path stopped".into()),
                ));
            }
            let Some(route) = guard.routes.get_mut(&gem) else {
                return Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    format!("ZWRT OMCC GEM {gem:#06x} route was retired"),
                ));
            };
            let session = (route.epoch == epoch)
                .then(|| route.sessions.get_mut(&token))
                .flatten()
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::NotConnected, "ZWRT OMCC session retired")
                })?;
            if let Some(frame) = session.response.take() {
                return Ok(Some(frame));
            }
            let Some(deadline) = deadline else {
                // Match the shared Zx201 transport: `receive()` without an
                // explicit deadline is a non-blocking poll.
                return Ok(None);
            };
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            let (next, _) = cv
                .wait_timeout(guard, deadline.saturating_duration_since(now))
                .map_err(|_| io::Error::other("ZWRT OMCI RX wait lock poisoned"))?;
            guard = next;
        }
    }

    pub(crate) fn open_epoch(
        self: &Arc<Self>,
        gem: u16,
        epoch: u64,
    ) -> io::Result<ZwrtOmciTransport> {
        let token = self.register(gem, epoch)?;
        Ok(ZwrtOmciTransport {
            rx: Arc::clone(self),
            gem,
            epoch,
            token,
            deadline: None,
        })
    }
}

impl Drop for ZwrtRxDispatcher {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Release);
        let (lock, cv) = &*self.state;
        if let Ok(mut guard) = lock.lock() {
            guard.alive = false;
            guard.routes.clear();
            cv.notify_all();
        }
        if let Ok(mut thread) = self.thread.lock() {
            if let Some(handle) = thread.take() {
                let _ = handle.join();
            }
        }
    }
}

fn receiver_loop(
    fd: i32,
    ifindex: i32,
    state: Arc<(Mutex<RxState>, Condvar)>,
    stopping: Arc<AtomicBool>,
) {
    let mut buffer = [0u8; READ_BUFFER_LEN];
    while !stopping.load(Ordering::Acquire) {
        let mut pollfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd for the timeout duration.
        let rc = unsafe { libc::poll(&mut pollfd, 1, RX_POLL_INTERVAL.as_millis() as i32) };
        if rc < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            fail_rx(&state, format!("ZWRT mini-olt poll failed: {error}"));
            return;
        }
        if rc == 0 {
            continue;
        }
        if pollfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            fail_rx(
                &state,
                format!(
                    "ZWRT mini-olt receive path closed (events={:#x})",
                    pollfd.revents
                ),
            );
            return;
        }
        if pollfd.revents & libc::POLLIN == 0 {
            continue;
        }
        let mut addr: libc::sockaddr_ll = unsafe { std::mem::zeroed() };
        let mut addr_len = std::mem::size_of::<libc::sockaddr_ll>() as libc::socklen_t;
        // SAFETY: buffer and sockaddr are valid for the duration of recvfrom.
        let len = unsafe {
            libc::recvfrom(
                fd,
                buffer.as_mut_ptr() as *mut libc::c_void,
                buffer.len(),
                0,
                &mut addr as *mut libc::sockaddr_ll as *mut libc::sockaddr,
                &mut addr_len,
            )
        };
        if len < 0 {
            let error = io::Error::last_os_error();
            if matches!(error.raw_os_error(), Some(libc::EINTR) | Some(libc::EAGAIN)) {
                continue;
            }
            fail_rx(&state, format!("ZWRT mini-olt recvfrom failed: {error}"));
            return;
        }
        if addr.sll_ifindex != ifindex {
            continue;
        }
        if addr.sll_pkttype == libc::PACKET_OUTGOING as u8 {
            continue;
        }
        let Ok((gem, frame)) = parse_response_frame(&buffer[..len as usize]) else {
            continue;
        };
        let (lock, cv) = &*state;
        let Ok(mut guard) = lock.lock() else {
            return;
        };
        let Some(route) = guard.routes.get_mut(&gem) else {
            continue;
        };
        if route.queue_response(frame) {
            cv.notify_all();
        }
    }
}

fn fail_rx(state: &Arc<(Mutex<RxState>, Condvar)>, message: String) {
    let (lock, cv) = &**state;
    if let Ok(mut guard) = lock.lock() {
        guard.alive = false;
        guard.error = Some(message);
        guard.routes.clear();
        cv.notify_all();
    }
}

pub(crate) struct ZwrtOmciTransport {
    rx: Arc<ZwrtRxDispatcher>,
    gem: u16,
    epoch: u64,
    token: u64,
    deadline: Option<Instant>,
}

impl ZwrtOmciTransport {
    fn receive_until_deadline(
        &mut self,
        deadline: Option<Instant>,
    ) -> io::Result<Option<BaselineFrame>> {
        self.rx.receive(self.gem, self.epoch, self.token, deadline)
    }
}

impl OmciTransport for ZwrtOmciTransport {
    fn send(&mut self, frame: &BaselineFrame) -> io::Result<()> {
        self.rx.send(self.gem, self.epoch, self.token, frame)
    }

    fn receive(&mut self) -> io::Result<Option<BaselineFrame>> {
        let deadline = self.deadline;
        self.receive_until_deadline(deadline)
    }

    fn receive_until(&mut self, deadline: Instant) -> io::Result<Option<BaselineFrame>> {
        let effective = Some(self.deadline.map_or(deadline, |outer| outer.min(deadline)));
        self.receive_until_deadline(effective)
    }

    fn waits_internally(&self) -> bool {
        true
    }

    fn set_deadline(&mut self, deadline: Option<Instant>) {
        self.deadline = deadline;
    }
}

impl Drop for ZwrtOmciTransport {
    fn drop(&mut self) {
        self.rx.retire_if_token(self.gem, self.epoch, self.token);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixDatagram;

    #[test]
    fn shared_gem_routes_responses_to_each_session_and_retires_the_epoch() {
        let (tx, peer) = UnixDatagram::pair().unwrap();
        peer.set_nonblocking(true).unwrap();
        let rx = ZwrtRxDispatcher {
            socket: tx.into(),
            host_mac: DEFAULT_HOST_MAC,
            state: Arc::new((
                Mutex::new(RxState {
                    alive: true,
                    error: None,
                    routes: HashMap::new(),
                }),
                Condvar::new(),
            )),
            stopping: Arc::new(AtomicBool::new(false)),
            thread: Mutex::new(None),
            next_token: AtomicU64::new(1),
        };
        let (gem, epoch) = (2, 7);
        let first = rx.register(gem, epoch).unwrap();
        let second = rx.register(gem, epoch).unwrap();
        assert_eq!(
            rx.register(gem, epoch + 1).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        let request = |tci| BaselineFrame::new(tci, 0x49, 0x0101, 0, [0; 32]);
        let response = |tci| BaselineFrame::new(tci, 0x29, 0x0101, 0, [0; 32]);
        rx.send(gem, epoch, first, &request(0x8001)).unwrap();
        rx.send(gem, epoch, second, &request(0x8002)).unwrap();
        let mut wire = [0; FRAME_LEN];
        assert_eq!(peer.recv(&mut wire).unwrap(), FRAME_LEN);
        assert_eq!(peer.recv(&mut wire).unwrap(), FRAME_LEN);
        {
            let mut state = rx.state.0.lock().unwrap();
            let route = state.routes.get_mut(&gem).unwrap();
            assert!(route.queue_response(response(0x8002)));
            assert!(!route.queue_response(response(0x8002)));
            assert!(route.queue_response(response(0x8001)));
        }
        assert_eq!(
            rx.receive(gem, epoch, first, None)
                .unwrap()
                .unwrap()
                .transaction_id,
            0x8001
        );
        rx.retire_if_token(gem, epoch, first);
        assert_eq!(
            rx.receive(gem, epoch, second, None)
                .unwrap()
                .unwrap()
                .transaction_id,
            0x8002
        );
        rx.retire_epoch(gem, epoch);
        assert_eq!(
            rx.send(gem, epoch, second, &request(0x8003))
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotConnected
        );
        assert_eq!(
            peer.recv(&mut wire).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let replacement = rx.register(gem, epoch + 1).unwrap();
        rx.retire_if_token(gem, epoch, second);
        assert!(rx
            .receive(gem, epoch + 1, replacement, None)
            .unwrap()
            .is_none());
    }

    #[test]
    fn parses_mac_addresses_strictly() {
        assert_eq!(
            parse_mac("02:00:5a:54:45:00\n").unwrap(),
            [0x02, 0x00, 0x5a, 0x54, 0x45, 0x00]
        );
        assert!(parse_mac("02:00:5a:54:45").is_err());
        assert!(parse_mac("02:00:5a:54:45:00:01").is_err());
        assert!(parse_mac("zz:00:5a:54:45:00").is_err());
        assert!(parse_mac("2:00:5a:54:45:00").is_err());
    }
}
