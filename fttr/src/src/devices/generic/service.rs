//! Generic standard G.988 OMCI transparent bridge profile.
use super::inventory::BridgeInventory;
use crate::controller::business as me;
use crate::controller::business::{assign_tcont, create_verified_lenient, verify};
use crate::platform::{context::PlatformContext, openwrt::onu_lock::lock_onu};
use crate::pon_engine::omci::attributes::AttributeValue as V;
use crate::pon_engine::omci::error::is_omci_result;
use crate::pon_engine::omci::OmciSession;
use crate::pon_engine::ploam::PloamFrame;
use std::{
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

const OMCI_BUSY_RETRY_PAUSE: Duration = Duration::from_secs(2);
const TCONT_TIMEOUT_RETRIES: usize = 3;
const PROFILE_TIMEOUT_RETRIES: usize = 2;

pub fn configure(
    platform: PlatformContext,
    id: u8,
    cancellation: Option<Arc<AtomicBool>>,
) -> io::Result<()> {
    configure_with_options(platform, id, cancellation, None, None)
}

/// Explicit platform policy supplied by an opt-in adapter, under the same lock
/// and reversible lease as discovery and provisioning. Tuple is (management, business).
pub(crate) fn configure_with_grant_floors(
    platform: PlatformContext,
    id: u8,
    cancellation: Option<Arc<AtomicBool>>,
    floors: Option<(u16, u16)>,
) -> io::Result<()> {
    configure_with_options(platform, id, cancellation, floors, None)
}

pub(crate) fn configure_with_evto(
    platform: PlatformContext,
    id: u8,
    cancellation: Option<Arc<AtomicBool>>,
    configure_evto: Option<fn(&mut OmciSession, u16) -> io::Result<()>>,
) -> io::Result<()> {
    configure_with_options(platform, id, cancellation, None, configure_evto)
}

fn configure_with_options(
    platform: PlatformContext,
    id: u8,
    cancellation: Option<Arc<AtomicBool>>,
    floors: Option<(u16, u16)>,
    configure_evto: Option<fn(&mut OmciSession, u16) -> io::Result<()>>,
) -> io::Result<()> {
    let resources = platform.resources().onu(id)?;
    let _lock = lock_onu(id)?;
    let mut session = OmciSession::new(platform.transport(id)?);
    session.guard_registration(move || crate::controller::service::operation_confirmed(id));
    if let Some(token) = cancellation.clone() {
        session.cancel_when(token);
    }
    let still_active = || {
        !cancellation
            .as_ref()
            .is_some_and(|token| token.load(Ordering::Acquire))
            && crate::controller::service::operation_confirmed(id)
    };
    let mut lease = platform.management_lease(id)?;
    let _channel = platform.channel(id, 0)?;
    if let Some((management, business)) = floors {
        lease.set_management_grant_floor(management)?;
        lease.set_business_grant_floor(business)?;
    }

    let port = resources.gem_id;

    // Discover before writes: entity IDs are device-owned, not template constants.
    let mib = session.upload_mib()?;
    let owned_allocs: Vec<_> = platform
        .all_allocations()
        .iter()
        .map(|entry| entry.alloc_id)
        .collect();
    let inventory = BridgeInventory::from_mib(&mib, resources.alloc_id, &owned_allocs)?;
    let tcont_inst = inventory.tcont;
    println!(
        "GENERIC_BRIDGE_INVENTORY id={id} tcont={tcont_inst:04x} endpoints={:?} factory_ports={} factory_evtos={} used_port_nums={:?}",
        inventory.endpoints,
        inventory.ports.len(),
        inventory.evtos.len(),
        inventory.used_port_numbers
    );

    // The ONT keeps its MIB across daemon restarts and ONU-ID changes. Retire an
    // ANI binding that points at another slot's GEM port before creating ours;
    // otherwise this slot's GEM/ANI entities collide with the leftover ones.
    for &(instance, gem, _) in &inventory.gem_side {
        if gem == port
            || !platform
                .all_allocations()
                .iter()
                .any(|entry| entry.gem_id == gem)
        {
            continue;
        }
        println!(
            "GENERIC_STALE_ANI_RETIRED bridge_port={instance:04x} gem={gem:04x} this_slot={port:04x}"
        );
        let _ = session.delete(47, instance);
        let _ = session.delete(266, gem);
        let _ = session.delete(268, gem);
        let _ = session.delete(84, gem);
    }

    // Restore the initial, protocol-defined allocation before business setup.
    for _ in 0..3 {
        let _ = platform.send_ploam(&PloamFrame::assign_alloc_id(id));
    }
    std::thread::sleep(std::time::Duration::from_millis(100));

    // Read ONU-G vendor ID
    let vendor_frame = session.get(256, 0, 0x8000)?;
    let vendor_bytes = vendor_frame.payload.get(3..7).unwrap_or(b"UNKN").to_vec();
    println!(
        "GENERIC_BRIDGE_START id={id} vendor={:?}",
        String::from_utf8_lossy(&vendor_bytes)
    );

    // Set ONU-G credential status=1 if supported; ignore explicit OMCI rejections
    // in SN mode, but do not swallow transport timeouts or disconnects.
    if let Err(error) = retry_on_timeout(
        &mut session,
        1,
        OMCI_BUSY_RETRY_PAUSE,
        &still_active,
        |retry, err| {
            println!("GENERIC_CREDENTIAL_STATUS_RETRY id={id} retry={retry}/1: {err}");
        },
        |session| session.set_attributes(256, 0, &[(12, V::number(1))]),
    ) {
        if !is_omci_result(&error) {
            return Err(error);
        }
    }

    // T-CONT allocation. Some ONUs (e.g. Lantiq/SPGMAC) actively reject OMCI
    // writes to Alloc-ID (result=3) because PLOAM Assign_Alloc-ID owns it; only
    // an explicit OMCI rejection is non-fatal. Cold-boot / fiber-replug OMCI
    // pauses (TimedOut) must be retried and, if persistent, fail provisioning so
    // the ONU is never marked Verified with an unassigned T-CONT (Alloc-ID=255).
    let tcont_assigned = assign_tcont_or_skip(
        &mut session,
        tcont_inst,
        resources.alloc_id,
        TCONT_TIMEOUT_RETRIES,
        OMCI_BUSY_RETRY_PAUSE,
        &still_active,
    )?;

    // GAL Ethernet profile (ME 272): reuse a factory profile only when the ONU
    // actively rejects creation/replacement with an OMCI result code.
    create_profile_or_reuse(
        &mut session,
        272,
        1,
        &me::gal(),
        &[1],
        PROFILE_TIMEOUT_RETRIES,
        OMCI_BUSY_RETRY_PAUSE,
        &still_active,
        "GENERIC_GAL_REUSED",
    )?;

    // MAC Bridge Service Profile (ME 45)
    let bridge_inst =
        probe_bridge_instance(&mut session, PROFILE_TIMEOUT_RETRIES, OMCI_BUSY_RETRY_PAUSE, &still_active)?;
    create_profile_or_reuse(
        &mut session,
        45,
        bridge_inst,
        &me::bridge_profile(),
        &[1, 2, 3],
        PROFILE_TIMEOUT_RETRIES,
        OMCI_BUSY_RETRY_PAUSE,
        &still_active,
        "GENERIC_BRIDGE_PROFILE_REUSED",
    )?;

    // GEM Port Network CTP (ME 268) & GEM IW TP (ME 266)
    create_gem_port(&mut session, port, port, tcont_inst, bridge_inst, 1)?;

    // Uplink ANI Bridge Port (ME 47, tp=5 GEM IW TP); never reuse a taken PortNum.
    // Reuse the PortNum this slot's ANI port already has, otherwise the
    // readback comparison changes between runs and the profile never settles.
    let ani_port_num = match inventory
        .gem_side
        .iter()
        .find(|(_, gem, _)| *gem == port)
        .map(|(_, _, number)| *number)
    {
        Some(number) if number != 0 => number,
        _ => [6u8, 7, 8, 9, 10, 11, 12, 13, 14, 15]
            .into_iter()
            .find(|number| !inventory.used_port_numbers.contains(number))
            .unwrap_or(6),
    };
    create_verified_lenient(
        &mut session,
        47,
        port,
        &me::bridge_port(bridge_inst, ani_port_num, 5, port),
        &[1, 2, 3, 4],
    )?;

    // Optional VLAN Tagging Filter Data (ME 84)
    if let Err(error) = create_verified_lenient(&mut session, 84, port, &me::vlan_filter(), &[1, 2])
    {
        if !is_omci_result(&error) {
            return Err(error);
        }
    }

    let mut used_port_numbers = inventory.used_port_numbers.clone();
    used_port_numbers.push(ani_port_num);
    for &(endpoint, is_veip) in &inventory.endpoints {
        // Reuse the ONT's own bridge port when it is already bound to our bridge:
        // a second port for the same UNI both collides on PortNum and replaces
        // the vendor VLAN/EVTO plan that carries the ONT's management address.
        let bp_inst = match inventory
            .ports
            .get(&endpoint)
            .copied()
            .filter(|existing| existing.bridge == bridge_inst)
        {
            Some(existing) => {
                used_port_numbers.push(existing.port_num);
                println!(
                    "GENERIC_ENDPOINT_PORT_REUSED endpoint={endpoint:04x} instance={:04x} port_num={}",
                    existing.instance, existing.port_num
                );
                existing.instance
            }
            None => {
                let port_num = [1u8, 2, 3, 4, 5, 7, 8, 9, 10, 11, 12, 13, 14, 15]
                    .into_iter()
                    .find(|number| !used_port_numbers.contains(number))
                    .ok_or_else(|| {
                        io::Error::new(io::ErrorKind::AlreadyExists, "no free bridge port number")
                    })?;
                let instance = 0x200u16 + u16::from(port_num);
                create_verified_lenient(
                    &mut session,
                    47,
                    instance,
                    &me::bridge_port(
                        bridge_inst,
                        port_num,
                        if is_veip { 11 } else { 1 },
                        endpoint,
                    ),
                    &[1, 2, 3, 4],
                )?;
                used_port_numbers.push(port_num);
                instance
            }
        };

        // Reuse the EVTO already associated with this endpoint instead of adding
        // a second one for the same UNI.
        let evto_inst = match inventory.evtos.get(&endpoint).copied() {
            Some(instance) => {
                println!(
                    "GENERIC_ENDPOINT_EVTO_REUSED endpoint={endpoint:04x} instance={instance:04x}"
                );
                instance
            }
            None => {
                create_verified_lenient(
                    &mut session,
                    171,
                    bp_inst,
                    &me::evto(if is_veip { 10 } else { 2 }, endpoint),
                    &[1, 7],
                )?;
                bp_inst
            }
        };
        match session.set_attributes(171, evto_inst, &[(5, V::number(1))]) {
            Ok(()) => {
                let _ = verify(&mut session, 171, evto_inst, 0x0800, &[1]);
            }
            Err(error) if is_omci_result(&error) => {
                println!("GENERIC_EVTO_DOWNSTREAM_MODE_SKIPPED instance={evto_inst:04x}: {error}")
            }
            Err(error) => return Err(error),
        }
        if let Some(configure_evto) = configure_evto {
            session.with_timeout(std::time::Duration::from_secs(30), |session| {
                configure_evto(session, evto_inst)
            })?;
        } else if let Err(error) = session
            .with_timeout(std::time::Duration::from_secs(30), |session| {
                apply_transparent_evto_table(session, evto_inst)
            })
        {
            if matches!(
                error.kind(),
                io::ErrorKind::NotConnected | io::ErrorKind::Interrupted
            ) {
                return Err(error);
            }
            println!("GENERIC_EVTO_TABLE_SKIPPED instance={evto_inst:04x}: {error}");
        }
        if is_veip {
            crate::controller::management::bootstrap(&mut session, id, endpoint);
        }
    }

    if tcont_assigned {
        session.verify_attributes(
            262,
            tcont_inst,
            &[(1, V::number(resources.alloc_id.into()))],
        )?;
    }
    verify(&mut session, 256, 0, 0x8000, &vendor_bytes)?;
    println!(
        "GENERIC_BRIDGE_SERVICE_READBACK_OK gem={port:04x} endpoints={:?}; data evidence still required",
        inventory.endpoints
    );
    lease.disarm()?;
    println!("GENERIC_LEASE_PERSISTED id={id}");
    Ok(())
}

fn sleep_while_active(duration: Duration, still_active: impl Fn() -> bool) -> bool {
    if duration.is_zero() {
        return still_active();
    }
    let step = Duration::from_millis(100);
    let mut remaining = duration;
    while !remaining.is_zero() {
        if !still_active() {
            return false;
        }
        let chunk = remaining.min(step);
        std::thread::sleep(chunk);
        remaining = remaining.saturating_sub(chunk);
    }
    still_active()
}

fn retry_on_timeout<T>(
    session: &mut OmciSession,
    max_retries: usize,
    pause: Duration,
    still_active: impl Fn() -> bool,
    mut on_retry: impl FnMut(usize, &io::Error),
    mut op: impl FnMut(&mut OmciSession) -> io::Result<T>,
) -> io::Result<T> {
    let mut retry = 0;
    loop {
        match op(session) {
            Ok(value) => return Ok(value),
            Err(error) if error.kind() == io::ErrorKind::TimedOut && retry < max_retries => {
                retry += 1;
                on_retry(retry, &error);
                if !sleep_while_active(pause, &still_active) {
                    return Err(io::Error::new(
                        io::ErrorKind::NotConnected,
                        "ONU registration or worker cancelled during OMCI timeout retry",
                    ));
                }
            }
            Err(error) => return Err(error),
        }
    }
}

fn assign_tcont_or_skip(
    session: &mut OmciSession,
    tcont_inst: u16,
    alloc_id: u16,
    max_retries: usize,
    pause: Duration,
    still_active: impl Fn() -> bool,
) -> io::Result<bool> {
    match retry_on_timeout(
        session,
        max_retries,
        pause,
        still_active,
        |retry, err| {
            println!(
                "GENERIC_TCONT_ALLOC_RETRY instance={tcont_inst:04x} alloc={alloc_id:04x} retry={retry}/{max_retries}: {err}"
            );
        },
        |session| assign_tcont(session, tcont_inst, alloc_id),
    ) {
        Ok(()) => Ok(true),
        Err(error) if is_omci_result(&error) => {
            println!(
                "GENERIC_TCONT_ALLOC_SKIPPED instance={tcont_inst:04x} alloc={alloc_id:04x}: {error}"
            );
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

#[allow(clippy::too_many_arguments)]
fn create_profile_or_reuse(
    session: &mut OmciSession,
    class: u16,
    instance: u16,
    attributes: &[(u8, V)],
    read_indices: &[u8],
    max_retries: usize,
    pause: Duration,
    still_active: impl Fn() -> bool,
    reused_tag: &str,
) -> io::Result<()> {
    match retry_on_timeout(
        session,
        max_retries,
        pause,
        still_active,
        |retry, err| {
            println!(
                "GENERIC_PROFILE_RETRY class={class} instance={instance:04x} retry={retry}/{max_retries}: {err}"
            );
        },
        |session| create_verified_lenient(session, class, instance, attributes, read_indices),
    ) {
        Ok(()) => Ok(()),
        Err(error) if is_omci_result(&error) => {
            println!("{reused_tag} instance={instance:04x}: {error}");
            Ok(())
        }
        Err(error) => Err(error),
    }
}

fn probe_bridge_instance(
    session: &mut OmciSession,
    max_retries: usize,
    pause: Duration,
    still_active: impl Fn() -> bool,
) -> io::Result<u16> {
    match retry_on_timeout(
        session,
        max_retries,
        pause,
        &still_active,
        |retry, err| {
            println!("GENERIC_BRIDGE_PROBE_RETRY instance=0001 retry={retry}/{max_retries}: {err}");
        },
        |session| session.get(45, 1, 0x8000),
    ) {
        Ok(_) => return Ok(1),
        Err(error) if is_omci_result(&error) => {}
        Err(error) => return Err(error),
    }
    match retry_on_timeout(
        session,
        max_retries,
        pause,
        &still_active,
        |retry, err| {
            println!("GENERIC_BRIDGE_PROBE_RETRY instance=0200 retry={retry}/{max_retries}: {err}");
        },
        |session| session.get(45, 0x200, 0x8000),
    ) {
        Ok(_) => Ok(0x200),
        Err(error) if is_omci_result(&error) => Ok(1),
        Err(error) => Err(error),
    }
}

/// ME 268 for a third-party ONU. The upstream traffic-management pointer
/// (attribute 4) must reference the T-CONT that carries the GEM port: a zero
/// pointer is rejected with result 3 (parameter error, attribute mask 0x1000)
/// by ITU-T conformant OMCI implementations, e.g. Lantiq/Huawei based ONTs
/// ("SBC validation error (mask 0x1000)" in the ONU daemon log). With the
/// T-CONT pointer the ONU treats the upstream attribute as redundant and
/// accepts the CREATE.
fn create_gem_port(
    session: &mut OmciSession,
    instance: u16,
    port: u16,
    tcont: u16,
    bridge: u16,
    gal: u16,
) -> io::Result<()> {
    create_verified_lenient(
        session,
        268,
        instance,
        &me::gem_ctp(port, tcont, tcont),
        &[1, 2, 3],
    )?;
    // Earlier firmware created this GEM port with TM pointer 0. Repair it when
    // the ONU lets us read the attribute; ignore ONUs that reject the mask.
    match session.get(268, instance, 0x1000) {
        Ok(frame) if frame.payload[3..5] != tcont.to_be_bytes() => {
            session.set_attributes(268, instance, &[(4, V::number(tcont.into()))])?;
            println!("GEM_UPSTREAM_TM_REPAIRED instance={instance:04x} tcont={tcont:04x}");
        }
        Ok(_) => {}
        Err(_) => {}
    }
    create_verified_lenient(
        session,
        266,
        instance,
        &me::gem_iw(instance, bridge, gal),
        &[1, 2, 3, 4, 7],
    )
}

fn apply_transparent_evto_table(session: &mut OmciSession, instance: u16) -> io::Result<()> {
    let before = session.get_table(171, instance, 0x0400)?;
    if before.is_empty() {
        let mut expected = Vec::new();
        for (outer, inner) in [
            (0xf8000000u32, 0xf8000000u32),
            (0xf8000000, 0xe8000000),
            (0xe8000000, 0xe8000000),
        ] {
            let row: Vec<u8> = [outer, inner, 0x000f0000, 0x000f0000]
                .into_iter()
                .flat_map(u32::to_be_bytes)
                .collect();
            session.set_attributes(171, instance, &[(6, V::octets(&row))])?;
            expected.extend(row);
        }
        if session.get_table(171, instance, 0x0400)? != expected {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "EVTO default table readback differs",
            ));
        }
        println!("GENERIC_EVTO_TRANSPARENT_OK instance={instance:04x}");
    } else {
        println!("GENERIC_EXISTING_EVTO_PRESERVED instance={instance:04x}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pon_engine::omci::{session::OmciTransport, wire::BaselineFrame};
    use std::collections::VecDeque;

    struct ScriptedTransport {
        /// For each TX frame: `Some(Ok(rsp))` replies with `rsp`, `Some(Err(e))` fails `send`,
        /// `None` drops the request so `OmciSession` hits `TimedOut`.
        plan: VecDeque<Option<io::Result<Box<dyn Fn(&BaselineFrame) -> BaselineFrame + Send>>>>,
        pending: VecDeque<BaselineFrame>,
        sent: usize,
    }

    impl ScriptedTransport {
        fn new() -> Self {
            Self {
                plan: VecDeque::new(),
                pending: VecDeque::new(),
                sent: 0,
            }
        }
        fn push_reply(
            &mut self,
            f: impl Fn(&BaselineFrame) -> BaselineFrame + Send + 'static,
        ) {
            self.plan.push_back(Some(Ok(Box::new(f))));
        }
        fn push_error(&mut self, kind: io::ErrorKind) {
            self.plan
                .push_back(Some(Err(io::Error::new(kind, "injected transport error"))));
        }
    }

    impl OmciTransport for ScriptedTransport {
        fn send(&mut self, frame: &BaselineFrame) -> io::Result<()> {
            self.sent += 1;
            match self.plan.pop_front() {
                Some(Some(Ok(build))) => {
                    self.pending.push_back(build(frame));
                    Ok(())
                }
                Some(Some(Err(err))) => Err(err),
                Some(None) | None => Err(io::Error::new(io::ErrorKind::TimedOut, "simulated timeout")),
            }
        }
        fn receive(&mut self) -> io::Result<Option<BaselineFrame>> {
            Ok(self.pending.pop_front())
        }
    }

    fn get_tcont_reply(req: &BaselineFrame, alloc: u16) -> BaselineFrame {
        let mut payload = [0u8; 32];
        payload[0] = 0; // result = OK
        payload[1..3].copy_from_slice(&0x8000u16.to_be_bytes());
        payload[3..5].copy_from_slice(&alloc.to_be_bytes());
        BaselineFrame::new(req.transaction_id, 0x29, 262, req.instance_id, payload)
    }

    fn set_reply(req: &BaselineFrame, result: u8) -> BaselineFrame {
        let mut payload = [0u8; 32];
        payload[0] = result;
        BaselineFrame::new(req.transaction_id, 0x28, req.class_id, req.instance_id, payload)
    }

    #[test]
    fn tcont_assign_retries_after_cold_start_timeout_and_succeeds() {
        let mut tr = ScriptedTransport::new();
        // Round 0: GET 262 sees unassigned 0x00ff, then SET 262 times out (cold-start busy).
        tr.push_reply(|req| get_tcont_reply(req, 0x00ff));
        tr.push_error(io::ErrorKind::TimedOut);
        // Round 1 (retry 1): ONU is ready -> GET 0x00ff -> SET OK -> VERIFY 0x013f.
        tr.push_reply(|req| get_tcont_reply(req, 0x00ff));
        tr.push_reply(|req| set_reply(req, 0));
        tr.push_reply(|req| get_tcont_reply(req, 0x013f));

        let mut session = OmciSession::new(tr);
        let assigned = assign_tcont_or_skip(
            &mut session,
            0x8000,
            0x013f,
            2,
            Duration::ZERO,
            || true,
        )
        .expect("transient timeout must retry and assign T-CONT");
        assert!(assigned);
    }

    #[test]
    fn tcont_assign_does_not_swallow_persistent_timeout() {
        let mut tr = ScriptedTransport::new();
        tr.push_error(io::ErrorKind::TimedOut);
        tr.push_error(io::ErrorKind::TimedOut);

        let mut session = OmciSession::new(tr);
        let err = assign_tcont_or_skip(
            &mut session,
            0x8000,
            0x013f,
            1,
            Duration::ZERO,
            || true,
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn tcont_assign_skips_immediately_on_explicit_omci_rejection() {
        let mut tr = ScriptedTransport::new();
        tr.push_reply(|req| get_tcont_reply(req, 0x00ff));
        // Lantiq/SPGMAC read-only T-CONT returns OMCI result=3 (parameter error).
        tr.push_reply(|req| set_reply(req, 3));

        let mut session = OmciSession::new(tr);
        let assigned = assign_tcont_or_skip(
            &mut session,
            0x8000,
            0x013f,
            3,
            Duration::ZERO,
            || true,
        )
        .expect("explicit OMCI result=3 must remain non-fatal");
        assert!(!assigned);
    }

    #[test]
    fn tcont_assign_aborts_retry_when_registration_drops() {
        let mut tr = ScriptedTransport::new();
        tr.push_error(io::ErrorKind::TimedOut);

        let mut session = OmciSession::new(tr);
        let err = assign_tcont_or_skip(
            &mut session,
            0x8000,
            0x013f,
            3,
            Duration::from_millis(10),
            || false,
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotConnected);
    }

    #[test]
    fn profile_creation_never_misclassifies_timeout_as_reused() {
        let mut tr = ScriptedTransport::new();
        tr.push_error(io::ErrorKind::TimedOut);
        let mut session = OmciSession::new(tr);
        let err = create_profile_or_reuse(
            &mut session,
            272,
            1,
            &me::gal(),
            &[1],
            0,
            Duration::ZERO,
            || true,
            "GENERIC_GAL_REUSED",
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);

        // Explicit OMCI rejection (e.g. result=3 on CREATE) is still treated as reused.
        let mut tr = ScriptedTransport::new();
        tr.push_reply(|req| {
            let mut payload = [0u8; 32];
            payload[0] = 5; // GET -> unknown instance
            BaselineFrame::new(req.transaction_id, 0x29, 272, 1, payload)
        });
        tr.push_reply(|req| {
            let mut payload = [0u8; 32];
            payload[0] = 3; // CREATE -> parameter error / rejected
            BaselineFrame::new(req.transaction_id, 0x24, 272, 1, payload)
        });
        let mut session = OmciSession::new(tr);
        create_profile_or_reuse(
            &mut session,
            272,
            1,
            &me::gal(),
            &[1],
            0,
            Duration::ZERO,
            || true,
            "GENERIC_GAL_REUSED",
        )
        .expect("explicit OMCI rejection should reuse factory GAL profile");
    }

    #[test]
    fn bridge_probe_propagates_timeout_instead_of_guessing_instance() {
        let mut tr = ScriptedTransport::new();
        tr.push_error(io::ErrorKind::TimedOut);
        let mut session = OmciSession::new(tr);
        let err = probe_bridge_instance(&mut session, 0, Duration::ZERO, || true).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }
}
