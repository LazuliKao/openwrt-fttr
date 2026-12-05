//! Cane 2.5G FPGA Mode 0x13 (64-byte EtherType 0x8888) OMCI transport directly
//! over native Linux `fttr0` via `AF_PACKET` (zero custom `molt_omci` netdev).
use super::fpga::{self, FpgaGeneration};
use crate::{
    platform::openwrt::packet::PacketSocket,
    pon_engine::omci::{session::OmciTransport, wire::BaselineFrame},
};
use std::{
    collections::{BTreeMap, VecDeque},
    ffi::CString,
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

pub const OLT_OMCI_MAC: [u8; 6] = [0x54, 0x08, 0xd3, 0x5a, 0x13, 0x10];
pub const ONU_OMCI_MAC: [u8; 6] = [0x00, 0x11, 0x11, 0x11, 0x11, 0x11];
pub const OMCI_ETHERTYPE: u16 = 0x8888;
pub const MODE13_FRAME_LEN: usize = 64;
const MAX_QUEUED_FRAMES_PER_ONU: usize = 64;

/// Encodes a 48-byte ITU-T G.988 baseline OMCI frame (including trailer + CRC-32)
/// into the Cane FPGA Mode 0x13 64-byte Ethernet frame format using the wire `hw_onu_id`.
pub fn encode_mode13_frame_for_hw(hw_onu_id: u16, frame: &BaselineFrame) -> [u8; MODE13_FRAME_LEN] {
    let mut raw = [0u8; MODE13_FRAME_LEN];
    raw[0..6].copy_from_slice(&ONU_OMCI_MAC);
    raw[6..12].copy_from_slice(&OLT_OMCI_MAC);
    raw[12..14].copy_from_slice(&OMCI_ETHERTYPE.to_be_bytes());
    raw[14..16].copy_from_slice(&hw_onu_id.to_be_bytes());
    raw[16..64].copy_from_slice(&frame.to_bytes());
    raw
}

/// Encodes a 48-byte ITU-T G.988 baseline OMCI frame (including trailer + CRC-32)
/// into the Cane FPGA Mode 0x13 64-byte Ethernet frame format.
pub fn encode_mode13_frame(onu_id: u8, frame: &BaselineFrame) -> [u8; MODE13_FRAME_LEN] {
    encode_mode13_frame_for_hw(u16::from(onu_id), frame)
}

/// Decodes a Cane FPGA Mode 0x13 upstream OMCI Ethernet frame received on `fttr0`,
/// mapping the wire hardware ONU-ID back to logical slot `0..15` for `generation`.
pub fn decode_mode13_frame_for_generation(
    bytes: &[u8],
    generation: FpgaGeneration,
) -> Option<(u8, BaselineFrame)> {
    if bytes.len() < MODE13_FRAME_LEN {
        return None;
    }
    if bytes[12..14] != OMCI_ETHERTYPE.to_be_bytes() {
        return None;
    }
    // Reject our own downstream frames even if the kernel echoed them.
    if bytes[6..12] == OLT_OMCI_MAC {
        return None;
    }
    let hw_onu_id = u16::from_be_bytes([bytes[14], bytes[15]]);
    let logical_slot = u8::try_from(hw_onu_id)
        .ok()
        .and_then(|hw| fpga::logical_slot_for(generation, hw))?;
    let frame = BaselineFrame::from_bytes(&bytes[16..64]).ok()?;
    Some((logical_slot, frame))
}

/// Decodes a Cane Gen2 FPGA Mode 0x13 upstream OMCI Ethernet frame received on `fttr0`.
pub fn decode_mode13_frame(bytes: &[u8]) -> Option<(u8, BaselineFrame)> {
    decode_mode13_frame_for_generation(bytes, FpgaGeneration::CaneGen2)
}

#[repr(C)]
struct SockFilter {
    code: u16,
    jt: u8,
    jf: u8,
    k: u32,
}

#[repr(C)]
struct SockFprog {
    len: u16,
    filter: *const SockFilter,
}

fn attach_omci_filter_and_promisc(fd: i32, iface: &str) -> io::Result<()> {
    // Classic BPF: accept only EtherType 0x8888 (offset 12, halfword).
    let filter = [
        SockFilter {
            code: 0x28, // BPF_LD | BPF_H | BPF_ABS
            jt: 0,
            jf: 0,
            k: 12,
        },
        SockFilter {
            code: 0x15, // BPF_JMP | BPF_JEQ | BPF_K
            jt: 0,
            jf: 1,
            k: u32::from(OMCI_ETHERTYPE),
        },
        SockFilter {
            code: 0x06, // BPF_RET | BPF_K
            jt: 0,
            jf: 0,
            k: 0x0000_0100,
        },
        SockFilter {
            code: 0x06, // BPF_RET | BPF_K
            jt: 0,
            jf: 0,
            k: 0,
        },
    ];
    let prog = SockFprog {
        len: filter.len() as u16,
        filter: filter.as_ptr(),
    };
    let ret = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_ATTACH_FILTER,
            (&prog as *const SockFprog).cast(),
            std::mem::size_of::<SockFprog>() as libc::socklen_t,
        )
    };
    if ret < 0 {
        return Err(io::Error::last_os_error());
    }

    // Enable promiscuous membership on fttr0 so dst=OLT_OMCI_MAC frames arrive
    // without modifying the Linux netdev hardware MAC address.
    let c_iface = CString::new(iface).map_err(io::Error::other)?;
    let ifindex = unsafe { libc::if_nametoindex(c_iface.as_ptr()) } as i32;
    if ifindex == 0 {
        return Err(io::Error::last_os_error());
    }
    let mreq = libc::packet_mreq {
        mr_ifindex: ifindex,
        mr_type: libc::PACKET_MR_PROMISC as u16,
        mr_alen: 0,
        mr_address: [0; 8],
    };
    let ret = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_PACKET,
            libc::PACKET_ADD_MEMBERSHIP,
            (&mreq as *const libc::packet_mreq).cast(),
            std::mem::size_of::<libc::packet_mreq>() as libc::socklen_t,
        )
    };
    if ret < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(crate) type OmciQueues = Arc<Mutex<BTreeMap<u8, VecDeque<BaselineFrame>>>>;

struct WakeFd(i32);

impl WakeFd {
    fn new() -> io::Result<Self> {
        let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(fd))
    }

    fn raw(&self) -> i32 {
        self.0
    }

    fn signal(&self) {
        let one: u64 = 1;
        let _ = unsafe {
            libc::write(
                self.0,
                (&one as *const u64).cast(),
                std::mem::size_of::<u64>(),
            )
        };
    }
}

impl Drop for WakeFd {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.0);
        }
    }
}

/// Shared `fttr0` AF_PACKET OMCI socket + background RX demultiplexer.
pub(crate) struct OmciHub {
    socket: Arc<PacketSocket>,
    queues: OmciQueues,
    generation: FpgaGeneration,
    stop: Arc<AtomicBool>,
    wake: Arc<WakeFd>,
    rx_thread: Option<JoinHandle<()>>,
}

impl OmciHub {
    pub(crate) fn start(
        iface: &str,
        queues: OmciQueues,
        generation: FpgaGeneration,
    ) -> io::Result<Self> {
        let iface_name = iface.to_owned();
        // Bind EtherType 0x8888 directly (matching stock libponrelay.so) so
        // non-OMCI data frames on fttr0 never enter ptype_all / packet_rcv().
        let socket = Arc::new(PacketSocket::open_protocol(
            iface,
            OMCI_ETHERTYPE,
            true,
            |fd| attach_omci_filter_and_promisc(fd, &iface_name),
        )?);
        let stop = Arc::new(AtomicBool::new(false));
        let wake = Arc::new(WakeFd::new()?);
        let rx_sock = socket.clone();
        let rx_queues = queues.clone();
        let rx_stop = stop.clone();
        let rx_wake = wake.clone();

        let rx_thread = thread::Builder::new()
            .name("tyfza1-omci-rx".into())
            .spawn(move || {
                let mut buf = [0u8; 256];
                while !rx_stop.load(Ordering::Acquire) {
                    let mut pfds = [
                        libc::pollfd {
                            fd: rx_sock.raw_fd(),
                            events: libc::POLLIN,
                            revents: 0,
                        },
                        libc::pollfd {
                            fd: rx_wake.raw(),
                            events: libc::POLLIN,
                            revents: 0,
                        },
                    ];
                    let ready = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, -1) };
                    if ready <= 0 || rx_stop.load(Ordering::Acquire) {
                        continue;
                    }
                    if (pfds[0].revents & libc::POLLIN) == 0 {
                        continue;
                    }
                    loop {
                        match rx_sock.receive_into(&mut buf) {
                            Ok(Some((bytes, _kind, _vlan))) => {
                                if let Some((onu_id, frame)) =
                                    decode_mode13_frame_for_generation(bytes, generation)
                                {
                                    if let Ok(mut map) = rx_queues.lock() {
                                        let q = map.entry(onu_id).or_default();
                                        while q.len() >= MAX_QUEUED_FRAMES_PER_ONU {
                                            q.pop_front();
                                        }
                                        q.push_back(frame);
                                    }
                                }
                            }
                            Ok(None) => break,
                            Err(error) => {
                                if !rx_stop.load(Ordering::Acquire) {
                                    eprintln!("[-] TYFZA1 OMCI RX error: {error}");
                                    thread::sleep(Duration::from_millis(50));
                                }
                                break;
                            }
                        }
                    }
                }
            })?;

        Ok(Self {
            socket,
            queues,
            generation,
            stop,
            wake,
            rx_thread: Some(rx_thread),
        })
    }

    pub(crate) fn send(&self, onu_id: u8, frame: &BaselineFrame) -> io::Result<()> {
        let hw_onu_id = fpga::hw_slot_for(self.generation, onu_id);
        let raw = encode_mode13_frame_for_hw(u16::from(hw_onu_id), frame);
        self.socket.transmit(&raw)
    }

    pub(crate) fn pop_rx(&self, onu_id: u8) -> Option<BaselineFrame> {
        self.queues
            .lock()
            .ok()
            .and_then(|mut map| map.get_mut(&onu_id).and_then(VecDeque::pop_front))
    }

    pub(crate) fn clear_slot(&self, onu_id: u8) {
        if let Ok(mut map) = self.queues.lock() {
            map.remove(&onu_id);
        }
    }

    pub(crate) fn clear_all(&self) {
        if let Ok(mut map) = self.queues.lock() {
            map.clear();
        }
    }
}

impl Drop for OmciHub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.wake.signal();
        if let Some(handle) = self.rx_thread.take() {
            let _ = handle.join();
        }
    }
}

pub(crate) struct CaneOmciTransport {
    onu_id: u8,
    epoch: Option<u64>,
}

impl CaneOmciTransport {
    pub(crate) fn new(onu_id: u8, epoch: Option<u64>) -> io::Result<Self> {
        if onu_id >= super::fpga::MAX_SLOTS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "TYFZA1 ONU-ID must be 0..15",
            ));
        }
        Ok(Self { onu_id, epoch })
    }
}

impl OmciTransport for CaneOmciTransport {
    fn send(&mut self, frame: &BaselineFrame) -> io::Result<()> {
        super::runtime::send_omci(self.onu_id, self.epoch, frame)
    }

    fn receive(&mut self) -> io::Result<Option<BaselineFrame>> {
        super::runtime::receive_omci(self.onu_id, self.epoch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode13_encode_decode_roundtrip_and_echo_rejection() {
        let req = BaselineFrame::new(0x1234, 0x49, 256, 0, [0x80; 32]);
        let tx = encode_mode13_frame(5, &req);
        assert_eq!(tx.len(), 64);
        assert_eq!(&tx[0..6], &ONU_OMCI_MAC);
        assert_eq!(&tx[6..12], &OLT_OMCI_MAC);
        assert_eq!(&tx[12..14], &[0x88, 0x88]);
        assert_eq!(&tx[14..16], &[0x00, 0x05]);
        // Downstream TX echo must be rejected by decoder.
        assert!(decode_mode13_frame(&tx).is_none());

        // Flip MACs to simulate an upstream ONU response.
        let mut rx = tx;
        rx[0..6].copy_from_slice(&OLT_OMCI_MAC);
        rx[6..12].copy_from_slice(&ONU_OMCI_MAC);
        let (onu_id, decoded) = decode_mode13_frame(&rx).expect("valid upstream OMCI");
        assert_eq!(onu_id, 5);
        assert_eq!(decoded.transaction_id, 0x1234);
        assert_eq!(decoded.message_type, 0x49);
        assert_eq!(decoded.class_id, 256);
        assert_eq!(decoded.payload, [0x80; 32]);

        // Corrupted CRC must fail decode.
        rx[63] ^= 0xff;
        assert!(decode_mode13_frame(&rx).is_none());

        // Pango P2GL Gen1 maps logical slot 0 <-> wire hw_onu_id 63 (0x003f).
        let pango_tx = encode_mode13_frame_for_hw(
            u16::from(fpga::hw_slot_for(FpgaGeneration::PangoGen1, 0)),
            &req,
        );
        assert_eq!(&pango_tx[14..16], &[0x00, 0x3f]);
        let mut pango_rx = pango_tx;
        pango_rx[0..6].copy_from_slice(&OLT_OMCI_MAC);
        pango_rx[6..12].copy_from_slice(&ONU_OMCI_MAC);
        let (logical_slot, decoded) =
            decode_mode13_frame_for_generation(&pango_rx, FpgaGeneration::PangoGen1)
                .expect("valid Pango Gen1 upstream OMCI");
        assert_eq!(logical_slot, 0);
        assert_eq!(decoded.transaction_id, 0x1234);
    }
}
