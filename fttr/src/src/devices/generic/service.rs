//! Generic standard G.988 OMCI transparent bridge profile.
use super::inventory::BridgeInventory;
use crate::controller::business as me;
use crate::controller::business::{
    assign_tcont, create_or_reconcile, ensure_profile, verify, ProfileEnsure, ProfileProtection,
    ProvisionSession, ReconcilePolicy,
};
use crate::platform::context::PlatformContext;
use crate::pon_engine::omci::attributes::AttributeValue as V;
use crate::pon_engine::omci::error::{
    is_device_busy, is_instance_exists, is_omci_result, is_unknown_instance, omci_result,
    result_code,
};
use crate::pon_engine::omci::qos::{resolve_gem_queues, GemQueuePlan};
use crate::pon_engine::omci::OmciSession;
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
    configure_with_evto(platform, id, cancellation, None)
}

/// Bridge profile for an ONU that ships ME 340 unlocked and unbound. Same
/// bridge as the generic profile; only the accepted ME 340 start state differs.
pub(crate) fn configure_with_unlocked_management(
    platform: PlatformContext,
    id: u8,
    cancellation: Option<Arc<AtomicBool>>,
) -> io::Result<()> {
    configure_profile(
        platform,
        id,
        cancellation,
        None,
        None,
        crate::controller::management::StartState::UnlockedUnbound,
        None,
    )
}

/// Establish bridge/GAL profiles before old-chain retirement, returning the
/// bridge instance to use. Verify those same references again before commit.
pub(crate) struct ProfilePolicy {
    pub ensure: fn(&mut OmciSession, &crate::pon_engine::omci::mib::MibReport) -> io::Result<u16>,
    pub verify: fn(&mut OmciSession, u16) -> io::Result<()>,
}

pub(crate) fn configure_with_profiles(
    platform: PlatformContext,
    id: u8,
    cancellation: Option<Arc<AtomicBool>>,
    floors: Option<(u16, u16)>,
    profiles: ProfilePolicy,
) -> io::Result<()> {
    configure_profile(
        platform,
        id,
        cancellation,
        floors,
        None,
        crate::controller::management::StartState::Locked,
        Some(profiles),
    )
}

pub(crate) fn configure_with_evto(
    platform: PlatformContext,
    id: u8,
    cancellation: Option<Arc<AtomicBool>>,
    configure_evto: Option<fn(&mut OmciSession, u16) -> io::Result<()>>,
) -> io::Result<()> {
    configure_profile(
        platform,
        id,
        cancellation,
        None,
        configure_evto,
        crate::controller::management::StartState::Locked,
        None,
    )
}

fn configure_profile(
    platform: PlatformContext,
    id: u8,
    cancellation: Option<Arc<AtomicBool>>,
    floors: Option<(u16, u16)>,
    configure_evto: Option<fn(&mut OmciSession, u16) -> io::Result<()>>,
    management_start: crate::controller::management::StartState,
    profiles: Option<ProfilePolicy>,
) -> io::Result<()> {
    let mut provision = ProvisionSession::open(platform, id, cancellation.clone())?;
    let resources = provision.resources;
    let still_active = || {
        !cancellation
            .as_ref()
            .is_some_and(|token| token.load(Ordering::Acquire))
            && crate::controller::service::operation_confirmed(id)
    };
    let alloc_prep = provision.prepare_business_alloc()?;
    println!(
        "GENERIC_BUSINESS_ALLOC_PREPARED id={id} alloc={:04x} mode={alloc_prep:?}",
        resources.alloc_id
    );
    if let Some((management, business)) = floors {
        let floor_effect = provision.configure_grant_floors(Some(management), Some(business))?;
        println!(
            "GENERIC_GRANT_FLOORS id={id} management={management} business={business} effect={floor_effect:?}"
        );
    }

    let port = resources.gem_id;
    let session = &mut provision.session;

    // Discover before writes: entity IDs are device-owned, not template constants.
    let mib = session.upload_mib()?;
    let owned_allocs: Vec<_> = platform
        .all_allocations()
        .iter()
        .map(|entry| entry.alloc_id)
        .collect();
    let inventory = BridgeInventory::from_mib(&mib, resources.alloc_id, &owned_allocs)?;
    let tcont_inst = inventory.tcont;
    // Resolve G.988 §9.1.1 / §9.2.3 / §9.2.10–§9.2.11 ME 268 upstream TM pointer
    // (ME 277 Priority Queue in modes 0/2; ME 262 T-CONT in mode 1) and downstream
    // queue pointer from the uploaded MIB (with targeted GET fallback when needed).
    let queue_plan = resolve_gem_queues(&mib, Some(session), tcont_inst, &inventory.endpoints)?;
    println!(
        "GENERIC_BRIDGE_INVENTORY id={id} tcont={tcont_inst:04x} tm_mode={:?} upstream_tm={:04x} ({:?}) downstream_pq={:04x} ({:?}) endpoints={:?} factory_ports={} factory_evtos={} used_port_nums={:?}",
        queue_plan.traffic_management_option,
        queue_plan.upstream_tm_pointer,
        queue_plan.upstream_resolution,
        queue_plan.downstream_queue_pointer,
        queue_plan.downstream_resolution,
        inventory.endpoints,
        inventory.ports.len(),
        inventory.evtos.len(),
        inventory.used_port_numbers
    );

    // SN registration does not acknowledge logical credentials; keep ONU-G
    // read-only so its identity survives provisioning.
    let vendor_bytes = provision.read_vendor_id()?;
    let session = &mut provision.session;
    println!(
        "GENERIC_BRIDGE_START id={id} vendor={:?}",
        String::from_utf8_lossy(&vendor_bytes)
    );

    // Set ONU-G credential status=1 if supported; ignore explicit OMCI rejections
    // in SN mode, but do not swallow transport timeouts or disconnects.
    if let Err(error) = retry_transient(
        session,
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

    let bridge_inst = match &profiles {
        Some(policy) => (policy.ensure)(session, &mib)?,
        None => ensure_standard_profiles(session, &still_active)?,
    };

    // Only retire a prior slot's complete, freshly verified chain. An ME 47
    // pointer from upload is a discovery hint, not permission to delete it.
    for old in platform.all_allocations() {
        let gem = old.gem_id;
        if gem != port
            && inventory
                .gem_side
                .iter()
                .any(|&(instance, pointer, _)| instance == gem && pointer == gem)
            && inventory
                .gem_side
                .iter()
                .filter(|&&(_, pointer, _)| pointer == gem)
                .count()
                == 1
            && me::retire_slot_bridge(session, gem, old.alloc_id, bridge_inst)?
        {
            println!("GENERIC_STALE_ANI_RETIRED gem={gem:04x} this_slot={port:04x}");
        }
    }

    // A read-only PLOAM-assigned T-CONT is usable only when its Alloc-ID matches.
    assign_tcont_with_retry(
        session,
        tcont_inst,
        resources.alloc_id,
        TCONT_TIMEOUT_RETRIES,
        OMCI_BUSY_RETRY_PAUSE,
        &still_active,
    )?;

    // GEM Port Network CTP (ME 268) & GEM IW TP (ME 266) using resolved G.988 pointers.
    create_gem_port(
        session,
        port,
        &queue_plan,
        bridge_inst,
        1,
        inventory.gem_ctps.contains_key(&port),
    )?;

    // Uplink ANI Bridge Port (ME 47, tp=5 GEM IW TP); never reuse a taken PortNum.
    // Reuse the PortNum this slot's ANI port already has, otherwise the
    // readback comparison changes between runs and the profile never settles.
    let ani_port_num = match inventory
        .gem_side
        .iter()
        .find(|(instance, gem, _)| *instance == port && *gem == port)
        .map(|(_, _, number)| *number)
    {
        Some(number) if number != 0 => number,
        _ => [6u8, 7, 8, 9, 10, 11, 12, 13, 14, 15]
            .into_iter()
            .find(|number| !inventory.used_port_numbers.contains(number))
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::AlreadyExists, "no free ANI port number")
            })?,
    };
    create_or_reconcile(
        session,
        47,
        port,
        &me::bridge_port(bridge_inst, ani_port_num, 5, port),
        &[1, 2, 3, 4],
        ReconcilePolicy::ReplaceOwned,
    )?
    .require_readback(47, port, 0xf000)?;

    // Optional VLAN Tagging Filter Data (ME 84), exclusively keyed to this slot's GEM ID.
    if let Err(error) = create_or_reconcile(
        session,
        84,
        port,
        &me::vlan_filter(),
        &[1, 2],
        ReconcilePolicy::ReplaceOwned,
    ) {
        if !is_omci_result(&error) && error.kind() != io::ErrorKind::InvalidData {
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
            .get(&(endpoint, is_veip, bridge_inst))
            .copied()
        {
            Some(existing) => {
                session.verify_attributes(
                    47,
                    existing.instance,
                    &[
                        (1, V::number(bridge_inst.into())),
                        (3, V::number(if is_veip { 11 } else { 1 })),
                        (4, V::number(endpoint.into())),
                    ],
                )?;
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
                create_or_reconcile(
                    session,
                    47,
                    instance,
                    &me::bridge_port(
                        bridge_inst,
                        port_num,
                        if is_veip { 11 } else { 1 },
                        endpoint,
                    ),
                    &[1, 2, 3, 4],
                    ReconcilePolicy::ReplaceOwned,
                )?
                .require_readback(47, instance, 0xf000)?;
                used_port_numbers.push(port_num);
                instance
            }
        };

        // Reuse the EVTO already associated with this endpoint instead of adding
        // a second one for the same UNI.
        let evto_inst = match inventory.evtos.get(&(endpoint, is_veip)).copied() {
            Some(instance) => {
                session.verify_attributes(
                    171,
                    instance,
                    &me::evto(if is_veip { 10 } else { 2 }, endpoint)[..2],
                )?;
                println!(
                    "GENERIC_ENDPOINT_EVTO_REUSED endpoint={endpoint:04x} instance={instance:04x}"
                );
                instance
            }
            None => {
                create_or_reconcile(
                    session,
                    171,
                    bp_inst,
                    &me::evto(if is_veip { 10 } else { 2 }, endpoint),
                    &[1, 7],
                    ReconcilePolicy::ReplaceOwned,
                )?
                .require_readback(171, bp_inst, 0x8200)?;
                bp_inst
            }
        };
        if let Some(configure_evto) = configure_evto {
            match session.set_attributes(171, evto_inst, &[(5, V::number(1))]) {
                Ok(()) => {
                    let _ = verify(session, 171, evto_inst, 0x0800, &[1]);
                }
                Err(error) if is_omci_result(&error) => {
                    println!(
                        "GENERIC_EVTO_DOWNSTREAM_MODE_SKIPPED instance={evto_inst:04x}: {error}"
                    )
                }
                Err(error) => return Err(error),
            }
            session.with_timeout(std::time::Duration::from_secs(30), |session| {
                configure_evto(session, evto_inst)
            })?;
        } else if let Err(error) =
            session.with_timeout(std::time::Duration::from_secs(30), |session| {
                match me::evto::configure_transparent_evto_if_empty(session, evto_inst)? {
                    me::EvtoOutcome::AppliedTransparent { .. }
                    | me::EvtoOutcome::MergedTransparent { .. } => {
                        println!("GENERIC_EVTO_TRANSPARENT_OK instance={evto_inst:04x}");
                    }
                    me::EvtoOutcome::PreservedExisting { .. } => {
                        println!("GENERIC_EXISTING_EVTO_PRESERVED instance={evto_inst:04x}");
                    }
                }
                Ok(())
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
            crate::controller::management::bootstrap_with_start(
                session,
                id,
                endpoint,
                management_start,
            );
        }
    }

    session.verify_attributes(
        262,
        tcont_inst,
        &[(1, V::number(resources.alloc_id.into()))],
    )?;
    if let Some(policy) = profiles {
        (policy.verify)(session, bridge_inst)?;
    }
    provision.verify_vendor_id(&vendor_bytes)?;
    println!(
        "GENERIC_BRIDGE_SERVICE_READBACK_OK gem={port:04x} endpoints={:?}; data evidence still required",
        inventory.endpoints
    );
    provision.commit()?;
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

fn retry_transient<T>(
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
            Err(error)
                if (error.kind() == io::ErrorKind::TimedOut || is_device_busy(&error))
                    && retry < max_retries =>
            {
                retry += 1;
                on_retry(retry, &error);
                if !sleep_while_active(pause, &still_active) {
                    return Err(io::Error::new(
                        io::ErrorKind::NotConnected,
                        "ONU registration or worker cancelled during OMCI retry",
                    ));
                }
            }
            Err(error) => return Err(error),
        }
    }
}

fn assign_tcont_with_retry(
    session: &mut OmciSession,
    tcont_inst: u16,
    alloc_id: u16,
    max_retries: usize,
    pause: Duration,
    still_active: impl Fn() -> bool,
) -> io::Result<()> {
    retry_transient(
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
    )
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
    match retry_transient(
        session,
        max_retries,
        pause,
        &still_active,
        |retry, err| {
            println!(
                "GENERIC_PROFILE_RETRY class={class} instance={instance:04x} retry={retry}/{max_retries}: {err}"
            );
        },
        // Factory/probed profiles (ME 45, ME 272) must NEVER be deleted on mismatch.
        |session| {
            ensure_profile(
                session,
                class,
                instance,
                attributes,
                read_indices,
                ProfileProtection::PreserveFactory,
            )
        },
    ) {
        Ok(ProfileEnsure::Outcome(outcome)) => {
            if !outcome.is_fully_verified() {
                println!(
                    "GENERIC_PROFILE_OUTCOME class={class} instance={instance:04x} outcome={outcome:?}"
                );
            }
            Ok(())
        }
        Ok(ProfileEnsure::FactoryPreserved(error)) => {
            println!("{reused_tag} instance={instance:04x}: {error}");
            Ok(())
        }
        Err(error) => Err(error),
    }
}

fn ensure_standard_profiles(
    session: &mut OmciSession,
    still_active: &impl Fn() -> bool,
) -> io::Result<u16> {
    create_profile_or_reuse(
        session,
        272,
        1,
        &me::gal(),
        &[1],
        PROFILE_TIMEOUT_RETRIES,
        OMCI_BUSY_RETRY_PAUSE,
        still_active,
        "GENERIC_GAL_REUSED",
    )?;
    let bridge = probe_bridge_instance(
        session,
        PROFILE_TIMEOUT_RETRIES,
        OMCI_BUSY_RETRY_PAUSE,
        still_active,
    )?;
    create_profile_or_reuse(
        session,
        45,
        bridge,
        &me::bridge_profile(),
        &[1, 2, 3],
        PROFILE_TIMEOUT_RETRIES,
        OMCI_BUSY_RETRY_PAUSE,
        still_active,
        "GENERIC_BRIDGE_PROFILE_REUSED",
    )?;
    Ok(bridge)
}

fn probe_bridge_instance(
    session: &mut OmciSession,
    max_retries: usize,
    pause: Duration,
    still_active: impl Fn() -> bool,
) -> io::Result<u16> {
    match retry_transient(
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
        Err(error) if matches!(result_code(&error), Some(2 | 3 | 5 | 9)) => {}
        Err(error) => return Err(error),
    }
    match retry_transient(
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
        Err(error) if matches!(result_code(&error), Some(2 | 3 | 5 | 9)) => Ok(1),
        Err(error) => Err(error),
    }
}

/// ITU-T G.988 §9.2.3 ME 268 (`GEM port network CTP`) creation and in-place reconciliation.
///
/// Uses the G.988-resolved [`GemQueuePlan`]:
/// - Creates new CTPs with `plan.upstream_tm_pointer` (attr 4) and
///   `plan.downstream_queue_pointer` (attr 7).
/// - On existing CTPs, preserves already-compatible upstream/downstream queue pointers
///   belonging to the same T-CONT / UNI, repairs incompatible pointers in place, and
///   verifies attributes `[1, 2, 3, 4]` (+ attr 7 when readable).
fn ensure_gem_ctp(
    session: &mut OmciSession,
    port: u16,
    plan: &GemQueuePlan,
    uploaded: bool,
) -> io::Result<()> {
    let tcont = plan.tcont_id;
    let upstream_tm = plan.upstream_tm_pointer;
    let downstream_pq = plan.downstream_queue_pointer;
    let attributes = me::gem_ctp_full(port, tcont, upstream_tm, downstream_pq);
    let expected_core = &attributes[..3]; // attr 1 (PortId), 2 (TContPointer), 3 (Direction)
    let expected_with_tm = &attributes[..4]; // + attr 4 (TrafficManagementPointerForUpstream)

    let current = if uploaded {
        match session.read_attributes(268, port, &[1, 2, 3]) {
            Ok(block) => Some(block),
            Err(error) if is_unknown_instance(&error) => None,
            Err(error) => return Err(error),
        }
    } else {
        None
    };
    let current = if let Some(current) = current {
        current
    } else {
        // Some permissive ONUs instantiate a zero-filled CTP on GET. Deleting
        // it can disable hardware GEM 0, which may be the OMCC itself.
        match session.create_attributes_once(268, port, &attributes) {
            Ok(()) => {
                verify_gem_ctp_readback(session, port, expected_with_tm, expected_core)?;
                if let Some(current) = read_gem_queue(session, port, 7, 0x0200)? {
                    if plan.should_replace_downstream_queue(current) {
                        return Err(io::Error::new(io::ErrorKind::InvalidData,
                            format!("new GEM CTP {port:04x} reports a queue for a different endpoint: {current:04x}")));
                    }
                }
                return Ok(());
            }
            Err(error) if is_instance_exists(&error) => {
                session.read_attributes(268, port, &[1, 2, 3])?
            }
            Err(error) => return Err(error),
        }
    };

    let differs = |(index, value): &(u8, V)| {
        !current
            .attributes
            .iter()
            .any(|a| a.definition.index == *index && a.value == *value)
    };
    if differs(&expected_core[0]) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("GEM CTP {port:04x} has a different Port-ID; refusing to modify it"),
        ));
    }
    let mut changes: Vec<_> = expected_core[1..]
        .iter()
        .filter(|a| differs(a))
        .cloned()
        .collect();

    // Check attr 4 (TrafficManagementPointerForUpstream): preserve any already-valid
    // queue pointer belonging to this T-CONT; repair incompatible pointers to `upstream_tm`.
    let mut tm_readable = false;
    let mut expected_tm_after_set = upstream_tm;
    match read_gem_queue(session, port, 4, 0x1000)? {
        Some(current_tm) => {
            tm_readable = true;
            if plan.is_compatible_upstream_tm(current_tm) {
                expected_tm_after_set = current_tm;
            } else {
                changes.push((4, V::number(upstream_tm.into())));
                println!(
                    "GEM_UPSTREAM_TM_REPAIR_PENDING instance={port:04x} tcont={tcont:04x} upstream_tm={upstream_tm:04x}"
                );
            }
        }
        None => println!("GEM_UPSTREAM_TM_UNREADABLE instance={port:04x}"),
    }

    // Check attr 7 (PriorityQueuePointerForDownStream): preserve any compatible
    // downstream pointer; repair incompatible pointers to `downstream_pq`.
    let repair_ds = read_gem_queue(session, port, 7, 0x0200)?
        .is_some_and(|current| plan.should_replace_downstream_queue(current));
    if repair_ds {
        changes.push((7, V::number(downstream_pq.into())));
    }

    if !changes.is_empty() {
        session.set_attributes(268, port, &changes)?;
        let expected_with_effective_tm = [
            expected_core[0].clone(),
            expected_core[1].clone(),
            expected_core[2].clone(),
            (4, V::number(expected_tm_after_set.into())),
        ];
        if tm_readable {
            verify_gem_ctp_readback(session, port, &expected_with_effective_tm, expected_core)?;
        } else {
            session.verify_attributes(268, port, expected_core)?;
        }
        if repair_ds {
            session.verify_attributes(268, port, &[(7, V::number(downstream_pq.into()))])?;
        }
    }
    Ok(())
}

fn read_gem_queue(
    session: &mut OmciSession,
    port: u16,
    index: u8,
    mask: u16,
) -> io::Result<Option<u16>> {
    match session.read_attributes(268, port, &[index]) {
        Ok(block) => block
            .attributes
            .first()
            .and_then(|a| a.value.unsigned())
            .and_then(|n| u16::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("missing GEM queue attr {index} in readback"),
                )
            }),
        Err(error) if gem_queue_unsupported(&error, mask) => Ok(None),
        Err(error) => Err(error),
    }
}

fn gem_queue_unsupported(error: &io::Error, mask: u16) -> bool {
    omci_result(error).is_some_and(|r| {
        r.result == 2 || (r.result == 9 && r.unsupported_mask == mask && r.failed_mask == 0)
    })
}

fn verify_gem_ctp_readback(
    session: &mut OmciSession,
    port: u16,
    expected_with_tm: &[(u8, V)],
    expected_core: &[(u8, V)],
) -> io::Result<()> {
    match session.verify_attributes(268, port, expected_with_tm) {
        Ok(()) => Ok(()),
        Err(error) if gem_queue_unsupported(&error, 0x1000) => {
            session.verify_attributes(268, port, expected_core)
        }
        Err(error) => Err(error),
    }
}

fn create_gem_port(
    session: &mut OmciSession,
    instance: u16,
    plan: &GemQueuePlan,
    bridge: u16,
    gal: u16,
    uploaded: bool,
) -> io::Result<()> {
    ensure_gem_ctp(session, instance, plan, uploaded)?;
    // `instance` is the platform-assigned GEM ID (0x100 + ONU-ID). The ME 266/47/84
    // chain on this slot is OLT-owned state, not ONU factory configuration:
    // retire_slot_bridge() only examines *other* slots and BridgeInventory does not
    // track ME 266, so without an owned replacement policy the generic bridge
    // retries forever on its own slot (266 first, then ANI-G 47).
    create_or_reconcile(
        session,
        266,
        instance,
        &me::gem_iw(instance, bridge, gal),
        &[1, 2, 3],
        ReconcilePolicy::ReplaceOwned,
    )?
    .require_readback(266, instance, 0xe000)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pon_engine::omci::{session::OmciTransport, wire::BaselineFrame};
    use std::{collections::VecDeque, sync::Mutex};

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
        fn push_reply(&mut self, f: impl Fn(&BaselineFrame) -> BaselineFrame + Send + 'static) {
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
                Some(None) | None => {
                    Err(io::Error::new(io::ErrorKind::TimedOut, "simulated timeout"))
                }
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
        BaselineFrame::new(
            req.transaction_id,
            0x28,
            req.class_id,
            req.instance_id,
            payload,
        )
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
        assign_tcont_with_retry(&mut session, 0x8000, 0x013f, 2, Duration::ZERO, || true)
            .expect("transient timeout must retry and assign T-CONT");
    }

    #[test]
    fn tcont_assign_does_not_swallow_persistent_timeout() {
        let mut tr = ScriptedTransport::new();
        tr.push_error(io::ErrorKind::TimedOut);
        tr.push_error(io::ErrorKind::TimedOut);

        let mut session = OmciSession::new(tr);
        let err = assign_tcont_with_retry(&mut session, 0x8000, 0x013f, 1, Duration::ZERO, || true)
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn tcont_set_rejection_requires_matching_fresh_readback() {
        for confirmed in [false, true] {
            let mut tr = ScriptedTransport::new();
            tr.push_reply(|req| get_tcont_reply(req, 0x00ff));
            tr.push_reply(|req| set_reply(req, 3));
            tr.push_reply(move |req| get_tcont_reply(req, if confirmed { 0x013f } else { 0x00ff }));
            let mut session = OmciSession::new(tr);
            let result =
                assign_tcont_with_retry(&mut session, 0x8000, 0x013f, 3, Duration::ZERO, || true);
            assert_eq!(result.is_ok(), confirmed);
        }
    }

    #[test]
    fn tcont_does_not_commit_busy_or_missing_bindings() {
        for max_retries in [0, 1] {
            let mut tr = ScriptedTransport::new();
            tr.push_reply(|req| get_tcont_reply(req, 0x00ff));
            tr.push_reply(|req| set_reply(req, 6));
            if max_retries == 1 {
                tr.push_reply(|req| get_tcont_reply(req, 0x013f));
            }
            let mut session = OmciSession::new(tr);
            let result = assign_tcont_with_retry(
                &mut session,
                0x8000,
                0x013f,
                max_retries,
                Duration::ZERO,
                || true,
            );
            if max_retries == 0 {
                assert_eq!(result_code(&result.unwrap_err()), Some(6));
            } else {
                result.unwrap();
            }
        }
    }

    #[test]
    fn tcont_assign_aborts_retry_when_registration_drops() {
        let mut tr = ScriptedTransport::new();
        tr.push_error(io::ErrorKind::TimedOut);

        let mut session = OmciSession::new(tr);
        let err = assign_tcont_with_retry(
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

        // A rejected CREATE is reusable only if the factory profile is actually readable.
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
        tr.push_reply(|req| {
            let mut payload = [0u8; 32];
            payload[1] = 0x80;
            payload[3..5].copy_from_slice(&1518u16.to_be_bytes());
            BaselineFrame::new(req.transaction_id, 0x29, 272, 1, payload)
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

    type Exchange = (u8, &'static [u8], &'static [u8]);

    struct Script {
        remaining: Arc<Mutex<VecDeque<Exchange>>>,
        response: Option<BaselineFrame>,
    }

    impl OmciTransport for Script {
        fn send(&mut self, frame: &BaselineFrame) -> io::Result<()> {
            let (action, request, response) = self
                .remaining
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected OMCI request");
            assert_eq!((frame.class_id, frame.instance_id), (268, 0x0100));
            assert_eq!(frame.message_type, action);
            assert!(frame.payload.starts_with(request));
            let mut payload = [0; 32];
            payload[..response.len()].copy_from_slice(response);
            self.response = Some(BaselineFrame::new(
                frame.transaction_id,
                action - 0x20,
                frame.class_id,
                frame.instance_id,
                payload,
            ));
            Ok(())
        }

        fn receive(&mut self) -> io::Result<Option<BaselineFrame>> {
            Ok(self.response.take())
        }
    }

    const CREATE: &[u8] = &[0x01, 0, 0x80, 0, 3, 0x80, 0];
    const GET_CORE: &[u8] = &[0xe0, 0];
    const GET_WITH_TM: &[u8] = &[0xf0, 0];
    const GET_TM_ONLY: &[u8] = &[0x10, 0];
    const GET_DS_ONLY: &[u8] = &[0x02, 0];
    const VALID_CORE: &[u8] = &[0, 0xe0, 0, 0x01, 0, 0x80, 0, 3];
    const VALID_WITH_TM: &[u8] = &[0, 0xf0, 0, 0x01, 0, 0x80, 0, 3, 0x80, 0];
    const VALID_TM_8000: &[u8] = &[0, 0x10, 0, 0x80, 0];
    const VALID_DS_ZERO: &[u8] = &[0, 0x02, 0, 0x00, 0];

    fn test_plan(
        tcont: u16,
        upstream_tm: u16,
        compatible_upstream: &[u16],
        downstream_pq: u16,
        compatible_downstream: &[u16],
    ) -> GemQueuePlan {
        use crate::pon_engine::omci::qos::{
            DownstreamQueueResolution, TrafficManagementOption, UpstreamTmResolution,
        };
        GemQueuePlan {
            traffic_management_option: TrafficManagementOption::RateControlled,
            tcont_id: tcont,
            upstream_tm_pointer: upstream_tm,
            compatible_upstream_tm_pointers: compatible_upstream.iter().copied().collect(),
            upstream_resolution: UpstreamTmResolution::RateControlledTcont(tcont),
            downstream_queue_pointer: downstream_pq,
            compatible_downstream_queue_pointers: compatible_downstream.iter().copied().collect(),
            other_uni_queue_pointers: Default::default(),
            downstream_resolution: DownstreamQueueResolution::NullBridged { reason: "test" },
        }
    }

    fn provision_with_plan(
        plan: &GemQueuePlan,
        uploaded: bool,
        exchanges: &[Exchange],
    ) -> io::Result<()> {
        let remaining = Arc::new(Mutex::new(exchanges.iter().copied().collect()));
        let mut session = OmciSession::new(Script {
            remaining: Arc::clone(&remaining),
            response: None,
        });
        let result = ensure_gem_ctp(&mut session, 0x0100, plan, uploaded);
        assert!(remaining.lock().unwrap().is_empty());
        result
    }

    fn provision_with_tm(
        tcont: u16,
        upstream_tm: u16,
        uploaded: bool,
        exchanges: &[Exchange],
    ) -> io::Result<()> {
        let plan = test_plan(tcont, upstream_tm, &[upstream_tm], 0, &[0]);
        provision_with_plan(&plan, uploaded, exchanges)
    }

    fn provision(uploaded: bool, exchanges: &[Exchange]) -> io::Result<()> {
        provision_with_tm(0x8000, 0x8000, uploaded, exchanges)
    }

    #[test]
    fn absent_ctp_is_created_before_any_get() {
        provision(
            false,
            &[
                (0x44, CREATE, &[0]),
                (0x49, GET_WITH_TM, VALID_WITH_TM),
                (0x49, GET_DS_ONLY, VALID_DS_ZERO),
            ],
        )
        .unwrap();
    }

    #[test]
    fn existing_ctp_is_reused_with_or_without_upload_entry() {
        provision(
            true,
            &[
                (0x49, GET_CORE, VALID_CORE),
                (0x49, GET_TM_ONLY, VALID_TM_8000),
                (0x49, GET_DS_ONLY, VALID_DS_ZERO),
            ],
        )
        .unwrap();
        provision(
            false,
            &[
                (0x44, CREATE, &[7]),
                (0x49, GET_CORE, VALID_CORE),
                (0x49, GET_TM_ONLY, VALID_TM_8000),
                (0x49, GET_DS_ONLY, VALID_DS_ZERO),
            ],
        )
        .unwrap();
    }

    #[test]
    fn valid_port_with_wrong_tcont_is_repaired_in_place() {
        provision(
            true,
            &[
                (0x49, GET_CORE, &[0, 0xe0, 0, 0x01, 0, 0x80, 1, 3]),
                (0x49, GET_TM_ONLY, VALID_TM_8000),
                (0x49, GET_DS_ONLY, VALID_DS_ZERO),
                (0x48, &[0x40, 0, 0x80, 0], &[0]),
                (0x49, GET_WITH_TM, VALID_WITH_TM),
            ],
        )
        .unwrap();
    }

    #[test]
    fn distinct_tcont_and_priority_queue_pointers_are_created_and_repaired_to_queue() {
        // SG631Z-C style: T-CONT 0x8001, resolved upstream priority queue 0x8000.
        // CREATE must write attr 2 = 0x8001 and attr 4 = 0x8000.
        provision_with_tm(
            0x8001,
            0x8000,
            false,
            &[
                (0x44, &[0x01, 0, 0x80, 1, 3, 0x80, 0], &[0]),
                (
                    0x49,
                    GET_WITH_TM,
                    &[0, 0xf0, 0, 0x01, 0, 0x80, 1, 3, 0x80, 0],
                ),
                (0x49, GET_DS_ONLY, VALID_DS_ZERO),
            ],
        )
        .unwrap();

        // If an existing CTP wrongly has attr 4 = 0x8001 (the T-CONT), repair writes 0x8000.
        provision_with_tm(
            0x8001,
            0x8000,
            true,
            &[
                (0x49, GET_CORE, &[0, 0xe0, 0, 0x01, 0, 0x80, 1, 3]),
                (0x49, GET_TM_ONLY, &[0, 0x10, 0, 0x80, 1]),
                (0x49, GET_DS_ONLY, VALID_DS_ZERO),
                (0x48, &[0x10, 0, 0x80, 0], &[0]),
                (
                    0x49,
                    GET_WITH_TM,
                    &[0, 0xf0, 0, 0x01, 0, 0x80, 1, 3, 0x80, 0],
                ),
            ],
        )
        .unwrap();
    }

    #[test]
    fn compatible_existing_upstream_and_downstream_queues_are_preserved_without_set() {
        let plan = test_plan(
            0x8001,
            0x8000,
            &[0x8000, 0x8002],
            0x0001,
            &[0, 0x0001, 0x0003],
        );
        provision_with_plan(
            &plan,
            true,
            &[
                (0x49, GET_CORE, &[0, 0xe0, 0, 0x01, 0, 0x80, 1, 3]),
                (0x49, GET_TM_ONLY, &[0, 0x10, 0, 0x80, 2]),
                (0x49, GET_DS_ONLY, &[0, 0x02, 0, 0x00, 3]),
            ],
        )
        .unwrap();
    }

    #[test]
    fn incompatible_downstream_queue_attr7_is_repaired_and_verified() {
        let mut plan = test_plan(0x8001, 0x8000, &[0x8000], 0x0001, &[0, 0x0001]);
        plan.other_uni_queue_pointers.insert(9);
        provision_with_plan(
            &plan,
            true,
            &[
                (0x49, GET_CORE, &[0, 0xe0, 0, 0x01, 0, 0x80, 1, 3]),
                (0x49, GET_TM_ONLY, VALID_TM_8000),
                (0x49, GET_DS_ONLY, &[0, 0x02, 0, 0x00, 9]),
                (0x48, &[0x02, 0, 0x00, 1], &[0]),
                (
                    0x49,
                    GET_WITH_TM,
                    &[0, 0xf0, 0, 0x01, 0, 0x80, 1, 3, 0x80, 0],
                ),
                (0x49, GET_DS_ONLY, &[0, 0x02, 0, 0x00, 1]),
            ],
        )
        .unwrap();
    }

    #[test]
    fn unknown_downstream_pointer_is_preserved_for_bridged_and_single_uni_gems() {
        for downstream in [0, 1] {
            let plan = test_plan(0x8000, 0x8000, &[0x8000], downstream, &[0, downstream]);
            provision_with_plan(
                &plan,
                true,
                &[
                    (0x49, GET_CORE, VALID_CORE),
                    (0x49, GET_TM_ONLY, VALID_TM_8000),
                    (0x49, GET_DS_ONLY, &[0, 0x02, 0, 0, 9]),
                ],
            )
            .unwrap();
        }
    }

    #[test]
    fn successful_create_does_not_hide_missing_core_readback() {
        let mut attr1_unsupported = [0u8; 32];
        attr1_unsupported[0] = 9;
        attr1_unsupported[28] = 0x80;
        for (reply, code) in [(&[5][..], 5), (&attr1_unsupported[..], 9)] {
            let mut session = ScriptedTransport::new();
            session.push_reply(|req| {
                BaselineFrame::new(req.transaction_id, 0x24, 268, 0x0100, [0; 32])
            });
            let mut payload = [0u8; 32];
            payload[..reply.len()].copy_from_slice(reply);
            session.push_reply(move |req| {
                BaselineFrame::new(req.transaction_id, 0x29, 268, 0x0100, payload)
            });
            let plan = test_plan(0x8000, 0x8000, &[0x8000], 0, &[0]);
            let err =
                ensure_gem_ctp(&mut OmciSession::new(session), 0x0100, &plan, false).unwrap_err();
            assert_eq!(result_code(&err), Some(code));
        }
    }

    #[test]
    fn transient_busy_on_attr4_is_propagated_instead_of_ignored() {
        static GET_6_BUSY: [u8; 32] = {
            let mut buf = [0u8; 32];
            buf[0] = 6; // DeviceBusy
            buf
        };
        let err = provision(
            true,
            &[
                (0x49, GET_CORE, VALID_CORE),
                (0x49, GET_TM_ONLY, &GET_6_BUSY),
            ],
        )
        .unwrap_err();
        assert_eq!(crate::pon_engine::omci::error::result_code(&err), Some(6));
    }

    #[test]
    fn unreadable_attr4_on_verify_falls_back_to_core_readback() {
        static GET_9_ATTR4: [u8; 32] = {
            let mut buf = [0u8; 32];
            buf[0] = 9;
            buf[28] = 0x10;
            buf[29] = 0x00;
            buf
        };
        provision(
            false,
            &[
                (0x44, CREATE, &[0]),
                (0x49, GET_WITH_TM, &GET_9_ATTR4),
                (0x49, GET_CORE, VALID_CORE),
                (0x49, GET_DS_ONLY, VALID_DS_ZERO),
            ],
        )
        .unwrap();
    }

    #[test]
    fn conflicting_port_id_is_not_written_or_deleted() {
        const CONFLICTS: &[&[u8]] = &[&[0, 0xe0, 0, 0, 0, 0, 0, 0], &[0, 0xe0, 0, 0, 2, 0, 0, 0]];
        for response in CONFLICTS {
            let error = provision(true, &[(0x49, GET_CORE, response)]).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        }
    }

    #[test]
    fn unknown_class_is_not_a_create_collision() {
        let error = provision(false, &[(0x44, CREATE, &[4])]).unwrap_err();
        assert_eq!(crate::pon_engine::omci::error::result_code(&error), Some(4));
    }
}
