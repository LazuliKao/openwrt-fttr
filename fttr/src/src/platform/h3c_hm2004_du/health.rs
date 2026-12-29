//! Bounded OMCI GET diagnostic. The optional OMCC trial restores register settings on exit.
use super::omci::fmcs::{decode_envelope, PacketSocket};
use crate::controller::{
    health::{mark_watch_lost, record_liveness, resume_after_omci, OmciEvidence},
    health_policy as policy,
};
use crate::platform::{
    context::PlatformContext,
    openwrt::{onu_lock::lock_onu, wake::Wake},
};
use crate::pon_engine::omci::wire::BaselineFrame;
use std::sync::atomic::{AtomicBool, Ordering};
use std::{
    io,
    time::{Duration, Instant},
};
static STOP: AtomicBool = AtomicBool::new(false);
extern "C" fn stop(_: i32) {
    STOP.store(true, Ordering::Relaxed);
}

extern "C" {
    fn signal(number: i32, handler: usize) -> usize;
}
struct CarrierLease {
    id: u8,
    previous: bool,
}
impl Drop for CarrierLease {
    fn drop(&mut self) {
        let restore = || super::vport::set_port_up(self.id, self.previous);
        let result = if self.previous {
            crate::omci_auth::admit(self.id, restore)
        } else {
            restore()
        };
        if let Err(e) = result {
            eprintln!("carrier restore failed: {e}");
        }
    }
}
fn data_gem_rx(id: u8, bytes: &[u8], kind: u8, vlan: Option<u16>) -> bool {
    kind != 4
        && vlan == Some(0x100 + id as u16)
        && bytes.len() >= 14
        && bytes[6] & 1 == 0
        && bytes[6..12] != [0; 6]
        && bytes[6..12] != [0x55; 6]
        && bytes[6..12] != [0xaa; 6]
}
#[derive(Default)]
struct Options {
    id: u8,
    seconds: u64,
    watch: bool,
    stock_omcc: bool,
    stock_padding: bool,
    mapped_omcc: bool,
    arp: bool,
    ieee1905: bool,
    activate: bool,
}

impl Options {
    fn parse(args: &[String]) -> io::Result<Self> {
        let usage = || {
            io::Error::new(io::ErrorKind::InvalidInput, "usage: fttr-omci-probe ONU_ID SECONDS [--stock-omcc] [--stock-padding] [--mapped-omcc] [--arp] [--1905] [--activate-verified-link] [--watch]")
        };
        if args.len() < 3 {
            return Err(usage());
        }
        let mut options = Self {
            id: args[1].parse().map_err(|_| usage())?,
            seconds: args[2].parse().map_err(|_| usage())?,
            ..Self::default()
        };
        for arg in &args[3..] {
            match arg.as_str() {
                "--watch" => options.watch = true,
                "--stock-omcc" => options.stock_omcc = true,
                "--stock-padding" => options.stock_padding = true,
                "--mapped-omcc" => options.mapped_omcc = true,
                "--arp" => options.arp = true,
                "--1905" => options.ieee1905 = true,
                "--activate-verified-link" => options.activate = true,
                _ => return Err(usage()),
            }
        }
        Ok(options)
    }
}

pub fn diagnostic(platform: PlatformContext) -> io::Result<()> {
    let args: Vec<_> = std::env::args().collect();
    let options = Options::parse(&args)?;
    unsafe {
        signal(2, stop as *const () as usize);
        signal(15, stop as *const () as usize);
    }
    let vendor = crate::ipc::send_ipc_command("STATUS")
        .ok()
        .and_then(|reply| serde_json::from_str::<crate::model::FttrSystemStatus>(&reply).ok())
        .and_then(|status| {
            status
                .sub_gateways
                .into_iter()
                .find(|onu| options.id == onu.onu_id)
        })
        .and_then(|onu| onu.vendor.as_bytes().try_into().ok())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotConnected,
                "live ONU vendor identity unavailable",
            )
        })?;
    run(platform, options, None, vendor, None, None, None)
}
pub(crate) fn watch(
    platform: PlatformContext,
    id: u8,
    cancellation: std::sync::Arc<AtomicBool>,
    vendor: [u8; 4],
    requests: &std::sync::mpsc::Receiver<super::inventory::WorkerRequest>,
    wake: std::sync::Arc<Wake>,
    evidence: &std::sync::Mutex<OmciEvidence>,
) -> io::Result<()> {
    run(
        platform,
        Options {
            id,
            seconds: 60,
            watch: true,
            stock_omcc: false,
            ieee1905: true,
            ..Options::default()
        },
        Some(cancellation),
        vendor,
        Some(requests),
        Some(wake),
        Some(evidence),
    )
}
fn run(
    platform: PlatformContext,
    options: Options,
    cancellation: Option<std::sync::Arc<AtomicBool>>,
    vendor: [u8; 4],
    requests: Option<&std::sync::mpsc::Receiver<super::inventory::WorkerRequest>>,
    wake: Option<std::sync::Arc<Wake>>,
    evidence: Option<&std::sync::Mutex<OmciEvidence>>,
) -> io::Result<()> {
    let Options {
        id, seconds, watch, ..
    } = options;
    platform.resources().onu(id)?;
    if seconds == 0 || seconds > 60 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "SECONDS 1..60"));
    }
    let mut observations = policy::Observations::new(watch);
    if watch && (options.mapped_omcc || options.stock_padding) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "watch requires ONU 0..15 and the driver OMCI transport",
        ));
    }
    let _operation_lock = lock_onu(id)?;
    if cancellation
        .as_ref()
        .is_some_and(|token| token.load(Ordering::Acquire))
    {
        return Ok(());
    }
    if watch && !super::service::operation_confirmed(id) {
        return Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "ONU registration not active",
        ));
    }
    // The watch owns readiness: begin closed and reopen only on fresh evidence.
    let _watch_carrier = if watch {
        super::vport::set_port_up(id, false)?;
        Some(CarrierLease {
            id,
            previous: false,
        })
    } else {
        None
    };
    let omci = if watch {
        PacketSocket::health_omci(id)?
    } else {
        PacketSocket::open("molt_omci")?
    };
    let physical = if watch {
        PacketSocket::health_gem(id)?
    } else {
        PacketSocket::open("fttr0")?
    };
    let discovery = options.arp || options.ieee1905;
    // Watch only consumes physical GEM evidence, not this diagnostic capture.
    let data = if discovery && !watch {
        Some(PacketSocket::open(
            platform
                .resources()
                .interface(id)
                .ok_or_else(|| io::Error::other("ONU has no Linux data interface"))?,
        )?)
    } else {
        None
    };
    let _omcc = if watch {
        Some(platform.omcc_session(id)?)
    } else {
        None
    };
    let _trial = if options.stock_omcc {
        Some(super::omci::leases::StockOmccLease::open(id)?)
    } else {
        None
    };
    // Restore the initial Alloc-ID before launching watch.
    // A previous diagnostic may have restored a stale host channel mapping.
    let _channel = if watch {
        Some(platform.channel(id, 0)?)
    } else {
        None
    };
    // Avoid reusing the same transaction ID across separate diagnostic runs.
    let mut tci = ((std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_millis() as u16)
        & 0x7fff)
        .max(1);
    let mut payload = [0; 32];
    payload[0] = 0x80; // ONU-G vendor ID, class 256, instance 0.
    let request = BaselineFrame::new(tci, 0x49, 256, 0, payload);
    println!(
        "GET ONU={id} TCI={tci:04x} class=256 instance=0 mask=8000 bytes={:02X?}",
        request.to_bytes()
    );
    let accepted = if options.stock_padding || options.mapped_omcc {
        // Pad the proprietary envelope to 68 bytes.
        // Keep the 48-byte OMCI message and its CRC intact.
        let mut wire = [0u8; 68];
        wire[..6].fill(0xaa);
        wire[6..12].fill(0x55);
        wire[12..14].copy_from_slice(&0x8100u16.to_be_bytes());
        let vid = if options.mapped_omcc {
            0x100 + id as u16
        } else {
            id as u16
        };
        wire[14..16].copy_from_slice(&(0x2000u16 | vid).to_be_bytes());
        wire[16..64].copy_from_slice(&request.to_bytes());
        physical.transmit(&wire)?;
        println!("STOCK_PADDING physical envelope length=68");
        true
    } else {
        observations.send(omci.send_fmcs(id, &request))?
    };
    if accepted {
        println!("TX accepted by socket; awaiting response (not proof of delivery)");
    }
    if discovery {
        let mac = std::fs::read_to_string(format!(
            "/sys/class/net/{}/address",
            platform.resources().interface(id).unwrap_or("unmapped")
        ))?;
        let mac: Vec<u8> = mac
            .trim()
            .split(':')
            .map(|v| u8::from_str_radix(v, 16).map_err(io::Error::other))
            .collect::<io::Result<_>>()?;
        if options.arp {
            let mut arp = [0u8; 60];
            arp[..6].fill(0xff);
            arp[6..12].copy_from_slice(&mac);
            arp[12..22].copy_from_slice(&[8, 6, 0, 1, 8, 0, 6, 4, 0, 1]);
            arp[22..28].copy_from_slice(&mac);
            arp[28..32].copy_from_slice(&[192, 168, 2, 254]);
            arp[38..42].copy_from_slice(&[192, 168, 2, 1]);
            // Diagnose the hardware path before marking the virtual port's carrier.
            let mut envelope = [0u8; 68];
            envelope[..12].copy_from_slice(&arp[..12]);
            envelope[12..14].copy_from_slice(&0x8100u16.to_be_bytes());
            envelope[14..16].copy_from_slice(&(0x100u16 + id as u16).to_be_bytes());
            envelope[16..64].copy_from_slice(&arp[12..]);
            physical.transmit(&envelope)?;
            println!("ARP diagnostic target=192.168.2.1 (stock default), sender=192.168.2.254; no IP/interface configuration changed");
            // The backup's WAN PVC uses VLAN 41. Compare tagged and untagged
            // reachability without treating that backup as the active IP profile.
            let mut tagged = Vec::with_capacity(72);
            tagged.extend_from_slice(&envelope[..16]);
            tagged.extend_from_slice(&[0x81, 0, 0, 41]);
            tagged.extend_from_slice(&envelope[16..]);
            physical.transmit(&tagged)?;
            println!("ARP diagnostic also sent with inner VLAN 41 (backup WAN profile)");
        }
        if options.ieee1905 {
            // IEEE 1905.1 topology discovery: AL MAC, interface MAC, end TLV.
            // This is discovery only; it does not provision Wi-Fi or a controller.
            let mut wire = [0u8; 68];
            wire[..6].copy_from_slice(&[1, 0x80, 0xc2, 0, 0, 0x13]);
            wire[6..12].copy_from_slice(&mac);
            wire[12..14].copy_from_slice(&0x8100u16.to_be_bytes());
            wire[14..16].copy_from_slice(&(0x100u16 + id as u16).to_be_bytes());
            wire[16..18].copy_from_slice(&0x893au16.to_be_bytes());
            wire[18..26].copy_from_slice(&[0, 0, 0, 0, (tci >> 8) as u8, tci as u8, 0, 0x80]);
            wire[26..29].copy_from_slice(&[1, 0, 6]);
            wire[29..35].copy_from_slice(&mac);
            wire[35..38].copy_from_slice(&[2, 0, 6]);
            wire[38..44].copy_from_slice(&mac);
            // Unlike periodic GETs, this one-shot probe has no in-watch retry.
            // Preserve supervisor retry if it could not be transmitted.
            physical.transmit(&wire)?;
            println!("IEEE1905 topology discovery transmitted; awaiting actual child traffic");
        }
    }
    let start = Instant::now();
    let mut received = 0;
    let mut matched = 0;
    // ONU-G VendorId is an OMCI value and need not equal the PLOAM vendor, e.g.
    // a "SPGA" ONU registered with the serial vendor "SPTC". Liveness is
    // credited to the vendor observed in the first validated response, which
    // the FMCS envelope's ONU-ID and our transaction ID already bind to this
    // session; comparing against the PLOAM vendor alone stalled the watchdog.
    let mut observed_vendor: Option<[u8; 4]> = None;
    let mut gem_received = 0;
    let mut carrier_lease = None;
    let activate = options.activate;
    let mut last_get = None;
    let mut last_data = None;
    let mut next_get = start + Duration::from_secs(5);
    let mut next_state = start;
    let optical_sn = if watch {
        super::service::onu_serial(id).ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotConnected, "ONU identity unavailable")
        })?
    } else {
        String::new()
    };
    let wake = match wake {
        Some(wake) => wake,
        None => std::sync::Arc::new(Wake::new()?),
    };
    let management =
        watch.then(|| crate::provisioning::health_watch::subscribe(&optical_sn, wake.clone()));
    let mut watchdog_start = start;
    let mut telemetry = cancellation
        .clone()
        .filter(|_| watch)
        .map(|token| super::telemetry::Collector::new(platform, id, token));
    let mut next_telemetry = start;
    while !STOP.load(Ordering::Relaxed) && (watch || start.elapsed() < Duration::from_secs(seconds))
    {
        wake.drain();
        if management.as_ref().is_some_and(|state| state.changed()) {
            return Err(io::Error::other("OMCI management configuration changed"));
        }
        if cancellation
            .as_ref()
            .is_some_and(|token| token.load(Ordering::Acquire))
        {
            return Ok(());
        }
        if let Some(request) = requests.and_then(|requests| requests.try_recv().ok()) {
            match request {
                super::inventory::WorkerRequest::Reboot(request) => {
                    let cancel = cancellation
                        .clone()
                        .unwrap_or_else(|| std::sync::Arc::new(AtomicBool::new(false)));
                    if crate::controller::onu_reboot::handle_worker(
                        platform,
                        request,
                        cancel,
                        || {
                            drop(carrier_lease.take());
                            resume_after_omci(&mut last_get, &mut watchdog_start, false, evidence);
                            super::vport::set_port_up(id, false)
                        },
                    )? {
                        return Ok(());
                    }
                    // A fresh GET is required after an uncertain send. Rejected
                    // or unsent requests don't close the port in handle_worker.
                    next_get = Instant::now();
                }
                super::inventory::WorkerRequest::OmciMailbox(request) => {
                    let cancel = cancellation
                        .clone()
                        .unwrap_or_else(|| std::sync::Arc::new(AtomicBool::new(false)));
                    let result =
                        crate::controller::omci_mailbox::execute(platform, &request, cancel);
                    let responsive = result.is_ok();
                    let _ = request.reply.send(result);
                    // A successful mailbox exchange is fresh OMCI liveness evidence
                    // (like a completed MIB upload). Resume health GETs immediately so
                    // the carrier lease is not dropped while V0 snapshot transfers run.
                    next_get =
                        resume_after_omci(&mut last_get, &mut watchdog_start, responsive, evidence);
                }
                super::inventory::WorkerRequest::Fec(request) => {
                    let result = super::fec::run(platform, &request, cancellation.clone());
                    let responsive = result.is_ok();
                    let _ = request.reply.send(result);
                    next_get =
                        resume_after_omci(&mut last_get, &mut watchdog_start, responsive, evidence);
                }
                super::inventory::WorkerRequest::Attribute(request) => {
                    let result =
                        super::attribute_probe::run(platform, &request, cancellation.clone());
                    let responsive = result.is_ok();
                    let _ = request.reply.send(result);
                    next_get =
                        resume_after_omci(&mut last_get, &mut watchdog_start, responsive, evidence);
                }
                super::inventory::WorkerRequest::Mib(request) => {
                    let result = if Instant::now() >= request.deadline {
                        Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "MIB request expired before monitor became ready",
                        ))
                    } else {
                        super::inventory::read_owned(
                            platform,
                            id,
                            request.tables,
                            cancellation.clone(),
                            request.deadline,
                            request.progress,
                            request.registration,
                        )
                    };
                    let complete = result.is_ok();
                    let _ = request.reply.send(result);
                    // The upload is serialized with health GETs under the same lock.
                    // Resume with fresh evidence, without rerunning business provisioning.
                    // A completed, validated upload is fresh OMCI liveness evidence.
                    next_get =
                        resume_after_omci(&mut last_get, &mut watchdog_start, complete, evidence);
                }
            }
        }
        // Establish the link using the bounded health GET before starting a
        // potentially slow full MIB upload. Otherwise an ONU needing DHCP can
        // remain closed for the entire inventory collection.
        if carrier_lease.is_some()
            && (Instant::now() >= next_telemetry
                || telemetry
                    .as_ref()
                    .is_some_and(|collector| collector.configuration_changed()))
        {
            if let Some(collector) = telemetry.as_mut() {
                let responsive = collector.refresh();
                next_get =
                    resume_after_omci(&mut last_get, &mut watchdog_start, responsive, evidence);
            }
            next_telemetry = Instant::now() + Duration::from_secs(60);
        }
        if watch && Instant::now() >= next_state {
            if !super::service::operation_confirmed(id) {
                return Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    "ONU registration lost; release OMCC and revalidate",
                ));
            }
            next_state = Instant::now() + Duration::from_secs(1);
        }
        if watch && Instant::now() >= next_get {
            let next_tci = (tci.wrapping_add(1) & 0x7fff).max(1);
            if observations
                .send(omci.send_fmcs(id, &BaselineFrame::new(next_tci, 0x49, 256, 0, payload)))?
            {
                tci = next_tci;
            }
            next_get = Instant::now() + Duration::from_secs(5);
        }
        let captures = [
            Some(("molt_omci", &omci)),
            (!watch || last_data.is_none()).then_some(("fttr0", &physical)),
            data.as_ref().map(|d| ("data", d)),
        ];
        let mut rx_buf = [0u8; 2048];
        for (name, capture) in captures.into_iter().flatten() {
            // Bound each drain pass even on a busy physical interface.
            for _ in 0..32 {
                let Some((bytes, kind, vlan)) =
                    observations.receive(capture.receive_into(&mut rx_buf))?
                else {
                    break;
                };
                if !watch {
                    println!(
                        "{}ms {name} packet_type={kind} vlan_tci={vlan:04X?} bytes={:02X?}",
                        start.elapsed().as_millis(),
                        bytes
                    );
                }
                if name == "molt_omci" && kind != 4 {
                    received += 1;
                    if bytes.len() == 56
                        && bytes[..4] == 3u32.to_be_bytes()
                        && bytes[4..8] == (id as u32).to_be_bytes()
                    {
                        match decode_envelope(&bytes, kind, id) {
                            Ok(Some(frame))
                                if frame.transaction_id == tci
                                    && frame.message_type == 0x29
                                    && frame.class_id == 256
                                    && frame.instance_id == 0 =>
                            {
                                let reported = [
                                    frame.payload[3],
                                    frame.payload[4],
                                    frame.payload[5],
                                    frame.payload[6],
                                ];
                                if frame.payload[0] == 0
                                    && frame.payload[1..3] == [0x80, 0]
                                    && (reported == vendor
                                        || *observed_vendor.get_or_insert(reported) == reported)
                                {
                                    matched += 1;
                                    let now = Instant::now();
                                    last_get = Some(now);
                                    record_liveness(evidence, last_get);
                                }
                                if !watch {
                                    println!(
                                        "MATCHED_GET_VALID result={} mask={:02X?} data={:02X?}",
                                        frame.payload[0],
                                        &frame.payload[1..3],
                                        &frame.payload[3..]
                                    );
                                }
                            }
                            Ok(_) => {}
                            Err(e) => println!("REJECTED_OMCI {e}"),
                        }
                    }
                }
                // Physical RX, not a socket echo: verified data GEM channel,
                // with a real Ethernet payload distinct from OMCI envelopes.
                if name == "fttr0" && data_gem_rx(id, &bytes, kind, vlan) {
                    gem_received += 1;
                    last_data = Some(Instant::now());
                    if watch && gem_received == 1 {
                        // GEM is session evidence, not a periodic liveness probe.
                        // Once proved, no subsequent business packet is needed.
                        physical.stop_capture()?;
                    }
                    if !watch || gem_received == 1 {
                        println!(
                            "DATA_GEM_RX_CONFIRMED source={:02X?} ethertype={:02X?}",
                            &bytes[6..12],
                            &bytes[12..14]
                        );
                    }
                }
                if (activate || watch)
                    && policy::carrier_ready(last_get, Instant::now())
                    && carrier_lease.is_none()
                {
                    let previous = !watch
                        && super::vport::is_port_up(
                            platform.resources().interface(id).unwrap_or("unmapped"),
                        )?;
                    crate::omci_auth::admit(id, || super::vport::set_port_up(id, true))?;
                    carrier_lease = Some(CarrierLease { id, previous });
                    println!("VERIFIED_LINK_ENABLED OMCI_GET=true GEM_RX={} watch={watch}; management/Wi-Fi requires separate verification", last_data.is_some());
                }
            }
        }
        if watch && carrier_lease.is_some() && !policy::carrier_ready(last_get, Instant::now()) {
            drop(carrier_lease.take());
            println!("VERIFIED_LINK_DISABLED stale OMCI evidence");
        }
        observations.report(id, Instant::now());
        if watch && last_get.unwrap_or(watchdog_start).elapsed() >= Duration::from_secs(30) {
            mark_watch_lost(evidence);
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "OMCI watch lost ONU; supervisor must revalidate service configuration",
            ));
        }
        let mut sockets = [omci.raw_fd(), -1, -1];
        let mut count = 1;
        if !watch || last_data.is_none() {
            sockets[count] = physical.raw_fd();
            count += 1;
        }
        if let Some(data) = &data {
            sockets[count] = data.raw_fd();
            count += 1;
        }
        let deadline = if watch {
            let expiry = last_get
                .map(|at| at + Duration::from_secs(15))
                .filter(|_| carrier_lease.is_some());
            [
                Some(next_get),
                Some(next_state),
                carrier_lease.as_ref().map(|_| next_telemetry),
                expiry,
                Some(last_get.unwrap_or(watchdog_start) + Duration::from_secs(30)),
            ]
            .into_iter()
            .flatten()
            .min()
            .unwrap()
        } else {
            (start + Duration::from_secs(seconds)).min(Instant::now() + Duration::from_secs(1))
        };
        wake.wait(&sockets[..count], deadline)?;
    }
    println!("RESULT OMCI incoming={received} CRC-valid matched GET responses={matched} data_GEM_received={gem_received}; no OMCI ME configuration was written");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::data_gem_rx;
    #[test]
    fn captured_child_topology_query_is_data_but_echo_and_omci_are_not() {
        let mut frame = [0u8; 60];
        frame[..14].copy_from_slice(&[
            2, 0xfe, 0x88, 0x75, 0x81, 1, 0x1c, 0x94, 0x68, 0x5d, 0xf9, 0x98, 0x89, 0x3a,
        ]);
        assert!(data_gem_rx(1, &frame, 3, Some(0x0101)));
        assert!(!data_gem_rx(1, &frame, 4, Some(0x0101)));
        for vlan in [None, Some(0x0102), Some(0x2101)] {
            assert!(!data_gem_rx(1, &frame, 3, vlan));
        }
        assert!(!data_gem_rx(1, &frame[..13], 3, Some(0x0101)));
        frame[6..12].fill(0x55);
        assert!(!data_gem_rx(1, &frame, 3, Some(0x0101)));
        frame[6..12].fill(0);
        assert!(!data_gem_rx(1, &frame, 3, Some(0x0101)));
    }
}
