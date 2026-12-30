//! Device-independent ITU-T G.988 OMCI entity writes, readback verification, and
//! shared bridge/EVTO builders.
//!
//! References:
//! - ITU-T G.988 (11/2022) + Amd.2 (05/2025)
//!   <https://www.itu.int/rec/T-REC-G.988-202505-I!Amd2/en>
//!   - §9.2.2 (ME 262 T-CONT)
//!   - §9.2.3 (ME 268 GEM port network CTP)
//!   - §9.2.4 (ME 266 GEM interworking termination point)
//!   - §9.2.7 (ME 272 GAL Ethernet profile)
//!   - §9.3.1 (ME 45 MAC bridge service profile)
//!   - §9.3.4 (ME 47 MAC bridge port configuration data)
//!   - §9.3.11 (ME 84 VLAN tagging filter data)
//!   - §9.3.13 (ME 171 Extended VLAN tagging operation configuration data)
//!   - Annex A.1 / §A.3.2 / §A.3.6 / §A.3.8: Result codes and attribute error masks

pub mod evto;
pub mod protection;
pub mod session;

pub use evto::{
    apply_transparent_evto_table, transparent_evto_rules, EvtoOutcome, EvtoTablePolicy,
};
pub use protection::{
    delete_and_confirm_absent, delete_if_present, ensure_bridge_profiles,
    ensure_bridge_profiles_verified, ensure_profile, verify_bridge_profiles, verify_profile,
    EntityProof, ProfileEnsure, ProfileProtection, ProofState,
};
pub use session::ProvisionSession;

use crate::pon_engine::omci::{
    attributes::{AttributeCodec, AttributeContext, AttributeValue},
    error::{
        is_absent, is_attribute_failed_or_unknown, is_instance_exists, is_unknown_entity,
        is_unknown_instance, omci_result, result_code,
    },
    schema::{MeDefinition, MeRegistry},
    OmciSession,
};
use std::io;

/// Ownership policy for [`create_or_reconcile`].
///
/// Existing factory-owned or foreign OMCI entities are never deleted on attribute
/// mismatch or CREATE `result=7` collisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconcilePolicy {
    /// Never DELETE an existing differing entity; a CREATE collision requires
    /// fresh matching readback before reuse.
    PreserveExisting,
    /// The instance belongs to a platform-owned GEM slot (`0x100 + ONU-ID`),
    /// so a differing entity is stale state from an earlier registration rather
    /// than ONU factory configuration. Attempt DELETE (best effort: some flashed
    /// ONU OMCI agents do not confirm absence via GET) and rebuild the standard
    /// bridge chain, requiring matching readback. Only the generic bridge uses
    /// this for its own slot; all other entities keep `PreserveExisting`.
    ReplaceOwned,
}

/// Explicit verification classification for G.988 OMCI entity creation/reconciliation.
///
/// Distinguishes fully readback-verified writes from partial/unverified acceptance
/// instead of collapsing all non-fatal paths into an undifferentiated `Ok(())`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteOutcome {
    /// Entity already existed and all requested attributes matched readback.
    ExistingVerified,
    /// Entity already existed and the ONU-supported subset of attributes matched readback
    /// (after G.988 `result=9` reported unsupported/failed attribute mask bits).
    ExistingPartiallyVerified { readable_mask: u16 },
    /// Entity was created (or replaced when owned) and all requested attributes verified.
    CreatedVerified,
    /// Entity was created and the ONU-supported subset of attributes verified.
    CreatedPartiallyVerified { readable_mask: u16 },
    /// CREATE succeeded (`result=0`), but the ONU refuses GET readback on all requested
    /// attributes (`result=4/5/9`). Explicitly distinct from verified readback.
    AcceptedWithoutReadback,
}

impl WriteOutcome {
    pub const fn is_fully_verified(self) -> bool {
        matches!(self, Self::ExistingVerified | Self::CreatedVerified)
    }

    /// Require a subset of the attributes requested by the caller.
    pub fn require_readback(self, class: u16, instance: u16, required: u16) -> io::Result<()> {
        let verified = match self {
            Self::ExistingVerified | Self::CreatedVerified => true,
            Self::ExistingPartiallyVerified { readable_mask }
            | Self::CreatedPartiallyVerified { readable_mask } => {
                readable_mask & required == required
            }
            Self::AcceptedWithoutReadback => false,
        };
        if verified {
            Ok(())
        } else {
            Err(io::Error::new(io::ErrorKind::InvalidData, format!(
                "required OMCI readback missing class={class} instance={instance:04x} mask={required:04x}: {self:?}"
            )))
        }
    }
}

pub fn matches(attributes: &[u8], expected: &[u8]) -> bool {
    attributes.get(..expected.len()) == Some(expected)
}

pub fn verify(
    session: &mut OmciSession,
    class: u16,
    instance: u16,
    mask: u16,
    expected: &[u8],
) -> io::Result<()> {
    if let Some(def) = MeRegistry::get(class).filter(|d| d.layout_supported) {
        let block = AttributeCodec::decode(def, mask, expected, AttributeContext::GetResponse);
        if block.undecoded_mask != 0 || block.consumed != expected.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid readback expectation",
            ));
        }
        let values: Vec<_> = block
            .attributes
            .into_iter()
            .map(|a| {
                (
                    a.definition.index,
                    if matches!(a.value, AttributeValue::Text { .. }) {
                        AttributeValue::octets(
                            &crate::pon_engine::omci::wire::unhex(&a.raw_hex).unwrap(),
                        )
                    } else {
                        a.value
                    },
                )
            })
            .collect();
        session.verify_attributes(class, instance, &values)?;
    } else if !matches(&session.get(class, instance, mask)?.payload[3..], expected) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("readback mismatch class={class} instance={instance:04x}"),
        ));
    }
    println!("READBACK_OK class={class} instance={instance:04x} mask={mask:04x}");
    Ok(())
}

/// Strict G.988 CREATE: preserves existing matching entities, rejects any differing
/// existing entity, and requires complete readback of every requested attribute.
pub fn create_verified(
    session: &mut OmciSession,
    class: u16,
    instance: u16,
    attributes: &[(u8, AttributeValue)],
    read_indices: &[u8],
) -> io::Result<()> {
    let expected = validate_create(class, attributes, read_indices)?;
    match session.read_attributes(class, instance, read_indices) {
        Ok(response) => {
            if !block_matches(&response, &expected) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("existing entity differs class={class} instance={instance:04x}"),
                ));
            }
            println!("EXISTING_READBACK_OK class={class} instance={instance:04x}");
            return Ok(());
        }
        Err(error) if is_unknown_instance(&error) => {}
        Err(error) => return Err(error),
    }
    session.create_attributes(class, instance, attributes)?;
    session.verify_attributes(class, instance, &expected)
}

/// Returns the subset of `indices` whose attribute mask bit is NOT marked in
/// `problem_mask` (`unsupported_mask | failed_mask` from a G.988 §A.3.8 `result=9` reply).
fn filter_readable_indices(def: &MeDefinition, indices: &[u8], problem_mask: u16) -> Vec<u8> {
    if problem_mask == 0 {
        return Vec::new();
    }
    indices
        .iter()
        .copied()
        .filter(|&index| {
            def.attribute(index)
                .is_some_and(|attr| (attr.mask & problem_mask) == 0)
        })
        .collect()
}

fn preserve_existing_error(class: u16, instance: u16) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "existing entity differs class={class} instance={instance:04x}; refusing to delete"
        ),
    )
}

/// G.988-aligned CREATE/reconcile with explicit ownership enforcement.
///
/// Key ITU-T G.988 Annex A.1 / §A.3.2 / §A.3.8 invariants enforced here:
/// - `result=4` (`UnknownEntity`) on CREATE or GET is an unsupported ME class, NEVER
///   an "already exists" collision, and never triggers DELETE.
/// - `result=9` (`AttributeFailedOrUnknown`) on GET inspects `unsupported_mask | failed_mask`
///   and retries reading the supported attribute subset instead of blindly deleting an
///   entity whose ownership was never established.
/// - DELETE on mismatch requires explicit ownership. CREATE `result=7` triggers
///   a fresh read: reuse a matching entity without deleting it; never use the
///   collision itself as proof that it is safe to delete.
/// - Post-CREATE readback returns [`WriteOutcome`] so callers always see full vs
///   partial vs unverified acceptance.
pub fn create_or_reconcile(
    session: &mut OmciSession,
    class: u16,
    instance: u16,
    attributes: &[(u8, AttributeValue)],
    read_indices: &[u8],
    policy: ReconcilePolicy,
) -> io::Result<WriteOutcome> {
    let replace_owned = matches!(policy, ReconcilePolicy::ReplaceOwned);
    let (def, expected) = validate_create_with_def(class, attributes, read_indices)?;
    match session.read_attributes(class, instance, read_indices) {
        Ok(response) => {
            if block_matches(&response, &expected) {
                println!("EXISTING_READBACK_OK class={class} instance={instance:04x}");
                return Ok(WriteOutcome::ExistingVerified);
            }
            if !replace_owned {
                return Err(preserve_existing_error(class, instance));
            }
            // The platform assigned this GEM instance, so differing content is a
            // stale registration, not ONU factory state. Some flashed ONU OMCI
            // agents do not report the entity absent on GET after DELETE, so the
            // delete is best effort: correctness is enforced by the subsequent
            // CREATE and full readback verification, not by a GET-absent proof.
            let _ = session.delete(class, instance);
            println!("OWNED_ENTITY_REPLACED class={class} instance={instance:04x}");
        }
        Err(error) if is_unknown_instance(&error) => {}
        Err(error) if is_unknown_entity(&error) => {
            // G.988 Annex A.1 result=4: the ONU does not implement this ME class.
            return Err(error);
        }
        Err(error) if is_attribute_failed_or_unknown(&error) => {
            // G.988 §A.3.8 result=9: entity exists, but some requested attribute(s) are
            // unsupported or failed. Narrow to the supported subset before taking action;
            // never blindly DELETE an entity whose ownership attributes could not be read.
            let problem_mask = omci_result(&error).map_or(0, |r| r.problem_mask());
            let readable = filter_readable_indices(def, read_indices, problem_mask);
            if readable.is_empty() {
                return Err(error);
            }
            let readable_expected = read_expectations(attributes, &readable)?;
            let response = session.read_attributes(class, instance, &readable)?;
            if block_matches(&response, &readable_expected) {
                let readable_mask = AttributeCodec::read_mask(def, &readable)?;
                println!(
                    "EXISTING_PARTIAL_READBACK_OK class={class} instance={instance:04x} mask={readable_mask:04x}"
                );
                return Ok(WriteOutcome::ExistingPartiallyVerified { readable_mask });
            }
            // Do not issue another GET for attributes already reported unreadable by result=9:
            // ownership MUST be proven by the readable subset.
            return Err(preserve_existing_error(class, instance));
        }
        Err(error) => return Err(error),
    }

    match session.create_attributes(class, instance, attributes) {
        Ok(()) => {}
        Err(error) if is_instance_exists(&error) && replace_owned => {
            // The ONU kept the old instance despite DELETE: retry once, then let
            // readback decide whether the replacement actually took effect.
            let _ = session.delete(class, instance);
            session.create_attributes(class, instance, attributes)?;
        }
        Err(error) if is_instance_exists(&error) => {
            return match session.verify_attributes(class, instance, &expected) {
                Ok(()) => Ok(WriteOutcome::ExistingVerified),
                Err(error) if is_attribute_failed_or_unknown(&error) => {
                    let problem = omci_result(&error).map_or(0, |r| r.problem_mask());
                    let readable = filter_readable_indices(def, read_indices, problem);
                    if readable.is_empty() {
                        return Err(error);
                    }
                    session.verify_attributes(
                        class,
                        instance,
                        &read_expectations(attributes, &readable)?,
                    )?;
                    Ok(WriteOutcome::ExistingPartiallyVerified {
                        readable_mask: AttributeCodec::read_mask(def, &readable)?,
                    })
                }
                Err(error) => Err(error),
            };
        }
        Err(error) => return Err(error),
    }

    match session.verify_attributes(class, instance, &expected) {
        Ok(()) => Ok(WriteOutcome::CreatedVerified),
        Err(error) if is_attribute_failed_or_unknown(&error) => {
            let problem_mask = omci_result(&error).map_or(0, |r| r.problem_mask());
            let readable = filter_readable_indices(def, read_indices, problem_mask);
            if readable.is_empty() {
                println!("CREATE_ACCEPTED_WITHOUT_READBACK class={class} instance={instance:04x}");
                return Ok(WriteOutcome::AcceptedWithoutReadback);
            }
            let readable_expected = read_expectations(attributes, &readable)?;
            session.verify_attributes(class, instance, &readable_expected)?;
            let readable_mask = AttributeCodec::read_mask(def, &readable)?;
            println!(
                "CREATE_PARTIAL_READBACK_OK class={class} instance={instance:04x} mask={readable_mask:04x}"
            );
            Ok(WriteOutcome::CreatedPartiallyVerified { readable_mask })
        }
        Err(error) if is_absent(&error) => {
            println!("CREATE_ACCEPTED_WITHOUT_READBACK class={class} instance={instance:04x}");
            Ok(WriteOutcome::AcceptedWithoutReadback)
        }
        Err(error) => Err(error),
    }
}

fn validate_create_with_def(
    class: u16,
    values: &[(u8, AttributeValue)],
    indices: &[u8],
) -> io::Result<(&'static MeDefinition, Vec<(u8, AttributeValue)>)> {
    let def = MeRegistry::get(class)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no complete ME layout"))?;
    // Validate the entire request before any probe or replacement can touch the ONU.
    AttributeCodec::encode(def, values, AttributeContext::CreateRequest)?;
    AttributeCodec::read_mask(def, indices)?;
    Ok((def, read_expectations(values, indices)?))
}

fn validate_create(
    class: u16,
    values: &[(u8, AttributeValue)],
    indices: &[u8],
) -> io::Result<Vec<(u8, AttributeValue)>> {
    validate_create_with_def(class, values, indices).map(|(_, expected)| expected)
}

fn read_expectations(
    values: &[(u8, AttributeValue)],
    indices: &[u8],
) -> io::Result<Vec<(u8, AttributeValue)>> {
    indices
        .iter()
        .map(|index| {
            values
                .iter()
                .find(|(i, _)| i == index)
                .cloned()
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "missing readback value")
                })
        })
        .collect()
}

fn block_matches(
    block: &crate::pon_engine::omci::attributes::AttributeBlock,
    expected: &[(u8, AttributeValue)],
) -> bool {
    expected.iter().all(|(index, value)| {
        block
            .attributes
            .iter()
            .any(|a| a.definition.index == *index && a.value == *value)
    })
}

/// Preserve factory profile parameters, but prove the profile exists before
/// a model attaches a new bridge port or GEM IW TP to it.
pub(crate) fn ensure_bridge_profile(
    session: &mut OmciSession,
    class: u16,
    instance: u16,
    attributes: &[(u8, AttributeValue)],
    indices: &[u8],
) -> io::Result<()> {
    match ensure_profile(
        session,
        class,
        instance,
        attributes,
        indices,
        ProfileProtection::PreserveFactory,
    )? {
        ProfileEnsure::Outcome(WriteOutcome::AcceptedWithoutReadback)
        | ProfileEnsure::FactoryPreserved(_) => {
            println!("FACTORY_PROFILE_REUSED class={class} instance={instance:04x}");
        }
        ProfileEnsure::Outcome(_) => {}
    }
    Ok(())
}

/// Retire the exact standard bridge chain created by our slot templates. A
/// numerically matching ME instance alone is not evidence of ownership.
pub fn retire_slot_bridge(
    session: &mut OmciSession,
    gem: u16,
    alloc: u16,
    bridge: u16,
) -> io::Result<bool> {
    let n = AttributeValue::number;
    let ani = [(1, n(bridge.into())), (3, n(5)), (4, n(gem.into()))];
    let iw = [(1, n(gem.into())), (2, n(1)), (3, n(bridge.into()))];
    for (class, indices, expected) in [(47, &[1, 3, 4][..], &ani[..]), (266, &[1, 2, 3], &iw)] {
        match session.read_attributes(class, gem, indices) {
            Ok(block) if block_matches(&block, expected) => {}
            Ok(_) => return Ok(false),
            Err(error)
                if is_absent(&error)
                    || is_attribute_failed_or_unknown(&error)
                    || result_code(&error) == Some(2) =>
            {
                return Ok(false)
            }
            Err(error) => return Err(error),
        }
    }
    let ctp = match session.read_attributes(268, gem, &[1, 2, 3]) {
        Ok(block) if block_matches(&block, &[(1, n(gem.into())), (3, n(3))]) => block,
        Ok(_) => return Ok(false),
        Err(error)
            if is_absent(&error)
                || is_attribute_failed_or_unknown(&error)
                || result_code(&error) == Some(2) =>
        {
            return Ok(false)
        }
        Err(error) => return Err(error),
    };
    let Some(tcont) = ctp
        .attributes
        .iter()
        .find(|a| a.definition.index == 2)
        .and_then(|a| a.value.unsigned())
        .and_then(|n| u16::try_from(n).ok())
    else {
        return Ok(false);
    };
    match session.read_attributes(262, tcont, &[1]) {
        Ok(block) if block_matches(&block, &[(1, n(alloc.into()))]) => {}
        Ok(_) => return Ok(false),
        Err(error)
            if is_absent(&error)
                || is_attribute_failed_or_unknown(&error)
                || result_code(&error) == Some(2) =>
        {
            return Ok(false)
        }
        Err(error) => return Err(error),
    }
    // Keep the 24-byte filter list in its own baseline GET, so both reads fit
    // within conservative ONU response-size limits.
    let filter = vlan_filter();
    let has_filter = match session.read_attributes(84, gem, &[1]) {
        Ok(block) if block_matches(&block, &filter[..1]) => {
            match session.read_attributes(84, gem, &[2, 3]) {
                Ok(block) if block_matches(&block, &filter[1..]) => true,
                Ok(_) => return Ok(false),
                Err(error)
                    if is_absent(&error)
                        || is_attribute_failed_or_unknown(&error)
                        || result_code(&error) == Some(2) =>
                {
                    return Ok(false);
                }
                Err(error) => return Err(error),
            }
        }
        Ok(_) => return Ok(false), // Preserve a non-default VLAN policy and its bridge.
        Err(error) if is_absent(&error) => false,
        Err(error) if is_attribute_failed_or_unknown(&error) || result_code(&error) == Some(2) => {
            return Ok(false);
        }
        Err(error) => return Err(error),
    };
    for class in [84, 47, 266, 268] {
        if class == 84 && !has_filter {
            continue;
        }
        // An acknowledged DELETE is not sufficient to remove the next
        // dependency. Read an attribute that was readable in the preflight.
        delete_and_confirm_absent(session, class, gem, &[1])?;
    }
    Ok(true)
}

/// Standard ITU-T G.988 §9.2.2 ME 262 (`T-CONT`) Alloc-ID assignment with readback.
pub fn assign_tcont(session: &mut OmciSession, instance: u16, alloc: u16) -> io::Result<()> {
    let expected = [(1, AttributeValue::number(alloc.into()))];
    let before = session.read_attributes(262, instance, &[1])?;
    if block_matches(&before, &expected) {
        return Ok(());
    }
    match session.set_attributes(262, instance, &expected) {
        Ok(()) => {}
        // The PLOAM binding can settle between the first GET and this SET. Some
        // ONUs reject OMCI writes to Alloc-ID; only a fresh match proves binding.
        Err(error)
            if matches!(result_code(&error), Some(2 | 3))
                || omci_result(&error)
                    .is_some_and(|r| r.result == 9 && r.unsupported_mask == 0x8000) => {}
        Err(error) => return Err(error),
    }
    session.verify_attributes(262, instance, &expected)
}

/// Creates a standard bidirectional GEM Port Network CTP (ME 268) and MAC-bridged
/// GEM Interworking TP (ME 266) with strict readback verification.
pub fn create_gem(
    session: &mut OmciSession,
    instance: u16,
    port: u16,
    tcont: u16,
    bridge: u16,
    gal: u16,
) -> io::Result<()> {
    create_verified(session, 268, instance, &gem_ctp(port, tcont, 0), &[1, 2, 3])?;
    create_verified(
        session,
        266,
        instance,
        &gem_iw(instance, bridge, gal),
        &[1, 2, 3, 4, 7],
    )
}

// Configuration policy is explicit here; widths, masks and CREATE order belong to the schema.
fn numbers(values: &[(u8, u32)]) -> Vec<(u8, AttributeValue)> {
    values
        .iter()
        .map(|&(index, value)| (index, AttributeValue::number(value)))
        .collect()
}

/// ITU-T G.988 §9.2.7 ME 272 (`GAL Ethernet profile`): max GEM payload size = 48.
pub fn gal() -> Vec<(u8, AttributeValue)> {
    numbers(&[(1, 48)])
}

/// ITU-T G.988 §9.3.1 ME 45 (`MAC bridge service profile`).
pub fn bridge_profile() -> Vec<(u8, AttributeValue)> {
    // Keep the former zero-padded optional ageing time, rather than upstream's 300 default.
    numbers(&[
        (1, 0),
        (2, 1),
        (3, 0),
        (4, 0x8000),
        (5, 0x1400),
        (6, 0x0200),
        (7, 0x0f00),
        (8, 0),
        (9, 0),
        (10, 0),
    ])
}

/// ITU-T G.988 §9.3.4 ME 47 (`MAC bridge port configuration data`).
pub fn bridge_port(bridge: u16, number: u8, tp: u8, pointer: u16) -> Vec<(u8, AttributeValue)> {
    numbers(&[
        (1, bridge.into()),
        (2, number.into()),
        (3, tp.into()),
        (4, pointer.into()),
        (5, 0),
        (6, 1),
        (7, 0),
        (8, 0),
        (9, 0),
        (13, 0),
        (14, 0),
    ])
}

/// ITU-T G.988 §9.3.13 ME 171 (`Extended VLAN tagging operation configuration data`).
pub fn evto(association: u8, pointer: u16) -> Vec<(u8, AttributeValue)> {
    numbers(&[(1, association.into()), (7, pointer.into()), (9, 0)])
}

/// ITU-T G.988 §9.3.11 ME 84 (`VLAN tagging filter data`): transparent (0 entries, forward_op 0).
pub fn vlan_filter() -> Vec<(u8, AttributeValue)> {
    vec![
        (1, AttributeValue::octets(&[0; 24])),
        (2, AttributeValue::number(0)),
        (3, AttributeValue::number(0)),
    ]
}

/// ITU-T G.988 §9.2.3 ME 268 (`GEM port network CTP`) with explicit upstream TM pointer
/// (attr 4) and downstream priority queue pointer (attr 7).
pub fn gem_ctp_full(
    port: u16,
    tcont: u16,
    upstream_tm: u16,
    downstream_pq: u16,
) -> Vec<(u8, AttributeValue)> {
    numbers(&[
        (1, port.into()),
        (2, tcont.into()),
        (3, 3), // Bidirectional (G.988 §9.2.3)
        (4, upstream_tm.into()),
        (5, 0),
        (7, downstream_pq.into()),
        (9, 0),
        (10, 0),
    ])
}

/// ITU-T G.988 §9.2.3 ME 268 (`GEM port network CTP`) with null downstream queue pointer (`0x0000`).
pub fn gem_ctp(port: u16, tcont: u16, upstream_tm: u16) -> Vec<(u8, AttributeValue)> {
    gem_ctp_full(port, tcont, upstream_tm, 0)
}

/// ITU-T G.988 §9.2.4 ME 266 (`GEM interworking termination point`), interworking option 1
/// (MAC bridged LAN).
pub fn gem_iw(instance: u16, bridge: u16, gal: u16) -> Vec<(u8, AttributeValue)> {
    numbers(&[
        (1, instance.into()),
        (2, 1),
        (3, bridge.into()),
        (4, 0),
        (7, gal.into()),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pon_engine::omci::{
        error::result_code, session::OmciTransport, wire::BaselineFrame,
    };
    use std::collections::VecDeque;

    struct NoTraffic;
    impl OmciTransport for NoTraffic {
        fn send(&mut self, _: &BaselineFrame) -> io::Result<()> {
            panic!("invalid request reached transport")
        }
        fn receive(&mut self) -> io::Result<Option<BaselineFrame>> {
            panic!("invalid request reached transport")
        }
    }

    struct Script {
        replies: VecDeque<(u8, u16, [u8; 32])>,
        pending: Option<BaselineFrame>,
    }

    impl Script {
        fn new(replies: Vec<(u8, u16, [u8; 32])>) -> Self {
            Self {
                replies: replies.into(),
                pending: None,
            }
        }
    }

    impl OmciTransport for Script {
        fn send(&mut self, req: &BaselineFrame) -> io::Result<()> {
            let (expected_action, expected_class, payload) = self
                .replies
                .pop_front()
                .expect("unexpected OMCI request in business test");
            assert_eq!(req.message_type, expected_action);
            assert_eq!(req.class_id, expected_class);
            self.pending = Some(BaselineFrame::new(
                req.transaction_id,
                (expected_action & !0x40) | 0x20,
                req.class_id,
                req.instance_id,
                payload,
            ));
            Ok(())
        }
        fn receive(&mut self) -> io::Result<Option<BaselineFrame>> {
            Ok(self.pending.take())
        }
    }

    fn get_reply(mask: u16, attrs: &[u8]) -> [u8; 32] {
        let mut payload = [0; 32];
        payload[1..3].copy_from_slice(&mask.to_be_bytes());
        payload[3..3 + attrs.len()].copy_from_slice(attrs);
        payload
    }

    #[test]
    fn stale_slot_retirement_checks_live_ownership_and_delete_readback() {
        let gem = 0x0100;
        let alloc = 0x0120;
        let mut absent = [0; 32];
        absent[0] = 5;
        let ani = get_reply(0xb000, &[0, 1, 5, 1, 0]);
        let iw = get_reply(0xe000, &[1, 0, 1, 0, 1]);
        let ctp = get_reply(0xe000, &[1, 0, 0x80, 0, 3]);
        let prefix = [(0x49, 47, ani), (0x49, 266, iw), (0x49, 268, ctp)];

        let mut foreign = prefix.to_vec();
        foreign.push((0x49, 262, get_reply(0x8000, &[1, 0x21])));
        let mut session = OmciSession::new(Script::new(foreign));
        assert!(!retire_slot_bridge(&mut session, gem, alloc, 1).unwrap());

        let mut owned = prefix.to_vec();
        owned.push((0x49, 262, get_reply(0x8000, &[1, 0x20])));
        let mut verified = owned.clone();
        verified.push((0x49, 84, absent));
        let mut not_deleted = verified.clone();
        not_deleted.extend([(0x46, 47, [0; 32]), (0x49, 47, get_reply(0x8000, &[0, 1]))]);
        let mut session = OmciSession::new(Script::new(not_deleted));
        assert!(retire_slot_bridge(&mut session, gem, alloc, 1)
            .unwrap_err()
            .to_string()
            .contains("DELETE not confirmed"));

        for class in [47, 266, 268] {
            verified.extend([(0x46, class, [0; 32]), (0x49, class, absent)]);
        }
        let mut session = OmciSession::new(Script::new(verified));
        assert!(retire_slot_bridge(&mut session, gem, alloc, 1).unwrap());

        // A present filter is removable only after both reads prove the
        // transparent template. A non-default control or disappearing filter
        // after the first read cannot authorize any DELETE.
        owned.push((0x49, 84, get_reply(0x8000, &[0; 24])));
        for reply in [get_reply(0x6000, &[0, 1]), absent] {
            let mut protected = owned.clone();
            protected.push((0x49, 84, reply));
            let mut session = OmciSession::new(Script::new(protected));
            assert!(!retire_slot_bridge(&mut session, gem, alloc, 1).unwrap());
        }
        owned.push((0x49, 84, get_reply(0x6000, &[0, 0])));
        for class in [84, 47, 266, 268] {
            owned.extend([(0x46, class, [0; 32]), (0x49, class, absent)]);
        }
        let mut session = OmciSession::new(Script::new(owned));
        assert!(retire_slot_bridge(&mut session, gem, alloc, 1).unwrap());
    }

    #[test]
    fn invalid_create_cannot_probe_or_delete_an_existing_entity() {
        let mut session = OmciSession::new(NoTraffic);
        assert!(create_or_reconcile(
            &mut session,
            272,
            1,
            &numbers(&[(1, 65536)]),
            &[1],
            ReconcilePolicy::PreserveExisting,
        )
        .is_err());
        assert!(create_or_reconcile(
            &mut session,
            272,
            1,
            &gal(),
            &[1, 1],
            ReconcilePolicy::PreserveExisting,
        )
        .is_err());
        assert!(create_verified(&mut session, 272, 1, &gal(), &[]).is_err());
        assert!(session
            .verify_attributes(272, 1, &numbers(&[(1, 65536)]))
            .is_err());
    }

    #[test]
    fn unknown_entity_result_4_never_triggers_delete_on_probe_or_create() {
        // GET returning result=4 (UnknownEntity) fails immediately without DELETE or CREATE.
        let mut get_4 = [0u8; 32];
        get_4[0] = 4;
        let mut session = OmciSession::new(Script::new(vec![(0x49, 84, get_4)]));
        let err = create_or_reconcile(
            &mut session,
            84,
            0x0100,
            &vlan_filter(),
            &[1, 2],
            ReconcilePolicy::PreserveExisting,
        )
        .unwrap_err();
        assert_eq!(result_code(&err), Some(4));

        // GET returning result=5 (UnknownInstance), followed by CREATE returning result=4
        // (UnknownEntity), must fail with 4 without issuing DELETE.
        let mut get_5 = [0u8; 32];
        get_5[0] = 5;
        let mut create_4 = [0u8; 32];
        create_4[0] = 4;
        let mut session =
            OmciSession::new(Script::new(vec![(0x49, 84, get_5), (0x44, 84, create_4)]));
        let err = create_or_reconcile(
            &mut session,
            84,
            0x0100,
            &vlan_filter(),
            &[1, 2],
            ReconcilePolicy::PreserveExisting,
        )
        .unwrap_err();
        assert_eq!(result_code(&err), Some(4));
    }

    #[test]
    fn preserve_existing_never_deletes_on_mismatch_or_create_collision() {
        // Factory ME 272 differs from template (attr 1 = 1518 instead of 48):
        // PreserveExisting must return InvalidData without issuing DELETE.
        let mut get_diff = [0u8; 32];
        get_diff[0] = 0;
        get_diff[1..3].copy_from_slice(&0x8000u16.to_be_bytes());
        get_diff[3..5].copy_from_slice(&1518u16.to_be_bytes());
        let mut session = OmciSession::new(Script::new(vec![(0x49, 272, get_diff)]));
        let err = create_or_reconcile(
            &mut session,
            272,
            1,
            &gal(),
            &[1],
            ReconcilePolicy::PreserveExisting,
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // GET returns 5, CREATE returns 7 (InstanceExists): PreserveExisting must NOT delete.
        let mut get_5 = [0u8; 32];
        get_5[0] = 5;
        let mut create_7 = [0u8; 32];
        create_7[0] = 7;
        let mut session = OmciSession::new(Script::new(vec![
            (0x49, 272, get_5),
            (0x44, 272, create_7),
            (0x49, 272, get_diff),
        ]));
        let err = create_or_reconcile(
            &mut session,
            272,
            1,
            &gal(),
            &[1],
            ReconcilePolicy::PreserveExisting,
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let mut get_match = get_diff;
        get_match[3..5].copy_from_slice(&48u16.to_be_bytes());
        let mut session = OmciSession::new(Script::new(vec![
            (0x49, 272, get_5),
            (0x44, 272, create_7),
            (0x49, 272, get_match),
        ]));
        assert_eq!(
            create_or_reconcile(
                &mut session,
                272,
                1,
                &gal(),
                &[1],
                ReconcilePolicy::PreserveExisting,
            )
            .unwrap(),
            WriteOutcome::ExistingVerified
        );
    }

    #[test]
    fn get_result_9_narrows_to_supported_attributes_instead_of_blindly_deleting() {
        // Initial GET of ME 84 attrs [1, 2, 3] returns result=9 with attr 3 (mask 0x2000)
        // unsupported. Re-reading supported attrs [1, 2] matches -> ExistingPartiallyVerified,
        // with ZERO DELETE/CREATE traffic.
        let mut get_9 = [0u8; 32];
        get_9[0] = 9;
        get_9[28..30].copy_from_slice(&0x2000u16.to_be_bytes());
        let mut get_12 = [0u8; 32];
        get_12[0] = 0;
        get_12[1..3].copy_from_slice(&0xC000u16.to_be_bytes());
        // 24 zero bytes + forward_op 0 already zeroed.
        let mut session =
            OmciSession::new(Script::new(vec![(0x49, 84, get_9), (0x49, 84, get_12)]));
        let outcome = create_or_reconcile(
            &mut session,
            84,
            0x0100,
            &vlan_filter(),
            &[1, 2, 3],
            ReconcilePolicy::PreserveExisting,
        )
        .unwrap();
        assert_eq!(
            outcome,
            WriteOutcome::ExistingPartiallyVerified {
                readable_mask: 0xC000
            }
        );

        // If result=9 reports ALL requested attributes unsupported, refuse to delete blindly.
        let mut get_9_all = [0u8; 32];
        get_9_all[0] = 9;
        get_9_all[28..30].copy_from_slice(&0xE000u16.to_be_bytes());
        let mut session = OmciSession::new(Script::new(vec![(0x49, 84, get_9_all)]));
        let err = create_or_reconcile(
            &mut session,
            84,
            0x0100,
            &vlan_filter(),
            &[1, 2, 3],
            ReconcilePolicy::PreserveExisting,
        )
        .unwrap_err();
        assert_eq!(result_code(&err), Some(9));
    }

    #[test]
    fn schema_create_payloads_preserve_legacy_zero_padded_wire() {
        // Independent pre-refactor payloads. Include the full 32-byte CREATE
        // area: optional upstream defaults must not change historical padding.
        for (class, values, legacy) in [
            (272, gal(), "0030"),
            (45, bridge_profile(), "0001008000140002000f0000"),
            (
                47,
                bridge_port(1, 6, 5, 0x106),
                "00010605010600000001000000",
            ),
            (171, evto(10, 0x401), "0a0401"),
            (
                84,
                vlan_filter(),
                "0000000000000000000000000000000000000000000000000000",
            ),
            (
                268,
                gem_ctp(0x106, 0x8000, 0),
                "010680000300000000000000000000",
            ),
            (
                268,
                gem_ctp(0x106, 0x8000, 0x8000),
                "010680000380000000000000000000",
            ),
            (
                268,
                gem_ctp_full(0x106, 0x8001, 0x8000, 0x0000),
                "010680010380000000000000000000",
            ),
            (266, gem_iw(0x106, 1, 1), "010601000100000001"),
        ] {
            let (_, mut actual) = AttributeCodec::encode(
                MeRegistry::get(class).unwrap(),
                &values,
                AttributeContext::CreateRequest,
            )
            .unwrap();
            let mut expected = crate::pon_engine::omci::wire::unhex(legacy).unwrap();
            actual.resize(32, 0);
            expected.resize(32, 0);
            assert_eq!(actual, expected, "class={class}");
        }
    }

    #[test]
    fn corrected_scheduler_and_uni_attributes_have_standard_masks_and_widths() {
        for (class, index, value, mask, bytes) in [
            (277, 7, 0x8000, 0x0200, vec![0x80, 0]),
            (11, 5, 0, 0x0800, vec![0]),
        ] {
            assert_eq!(
                AttributeCodec::encode(
                    MeRegistry::get(class).unwrap(),
                    &numbers(&[(index, value)]),
                    AttributeContext::SetRequest
                )
                .unwrap(),
                (mask, bytes)
            );
        }
    }

    #[test]
    fn rejects_short_and_different_readback_without_panicking() {
        assert!(!super::matches(&[1], &[1, 2]));
        assert!(!super::matches(&[1, 3], &[1, 2]));
        assert!(super::matches(&[1, 2, 0], &[1, 2]));
    }

    #[test]
    fn replace_owned_replaces_stale_me_266_on_platform_gem_slot() {
        // A platform-owned GEM slot carries a stale ME 266 from an earlier
        // registration (attr 2/3 differ from the template). PreserveExisting
        // would retry forever; ReplaceOwned must DELETE, rebuild and verify.
        let instance = 0x0103u16;
        let attributes = gem_iw(instance, 1, 1);
        let stale = get_reply(0xe000, &[0x01, 0x03, 0x02, 0x00, 0x02]);
        let matching = get_reply(0xe000, &[0x01, 0x03, 0x01, 0x00, 0x01]);
        let mut session = OmciSession::new(Script::new(vec![
            (0x49, 266, stale),
            (0x46, 266, [0; 32]),
            (0x44, 266, [0; 32]),
            (0x49, 266, matching),
        ]));
        assert_eq!(
            create_or_reconcile(
                &mut session,
                266,
                instance,
                &attributes,
                &[1, 2, 3],
                ReconcilePolicy::ReplaceOwned,
            )
            .unwrap(),
            WriteOutcome::CreatedVerified
        );

        // The same stale readback under the default policy stays protected.
        let mut session = OmciSession::new(Script::new(vec![(0x49, 266, stale)]));
        assert!(create_or_reconcile(
            &mut session,
            266,
            instance,
            &attributes,
            &[1, 2, 3],
            ReconcilePolicy::PreserveExisting,
        )
        .is_err());
    }

    #[test]
    fn replace_owned_tolerates_unconfirmed_delete_when_readback_matches() {
        // Flashed ONU OMCI agents may keep the instance across DELETE and answer
        // CREATE with result=7 (instance exists). A best-effort DELETE plus a
        // second CREATE must succeed when the final readback matches the template.
        let instance = 0x0104u16;
        let attributes = gem_iw(instance, 1, 1);
        let stale = get_reply(0xe000, &[0x01, 0x04, 0x02, 0x00, 0x02]);
        let matching = get_reply(0xe000, &[0x01, 0x04, 0x01, 0x00, 0x01]);
        let mut exists = [0u8; 32];
        exists[0] = 7;
        let mut session = OmciSession::new(Script::new(vec![
            (0x49, 266, stale),
            (0x46, 266, [0; 32]),
            (0x44, 266, exists),
            (0x46, 266, [0; 32]),
            (0x44, 266, [0; 32]),
            (0x49, 266, matching),
        ]));
        assert_eq!(
            create_or_reconcile(
                &mut session,
                266,
                instance,
                &attributes,
                &[1, 2, 3],
                ReconcilePolicy::ReplaceOwned,
            )
            .unwrap(),
            WriteOutcome::CreatedVerified
        );
    }
}
