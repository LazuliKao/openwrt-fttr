//! UMZQ vendor dispatch, selected by the `umzq` OMCI adapter. Model-specific
//! behavior belongs in its model module.
pub mod unp720z;

use crate::platform::context::PlatformContext;
use std::sync::{atomic::AtomicBool, Arc};

pub(super) fn matches(vendor: &str, equipment: Option<&str>) -> bool {
    equipment.is_some_and(|e| unp720z::matches(vendor, e))
}

/// UNP720Z is a model rule: any unit reporting this ProductClass matches,
/// regardless of its CWMP serial or the optical SN configured for the slot.
pub(super) fn matches_cwmp(product_class: &str) -> bool {
    unp720z::matches_product_class(product_class)
}

pub(crate) fn specialization(
    optical_vendor: &str,
    product_class: &str,
) -> Option<&'static crate::cwmp::contract::Contract> {
    unp720z::matches(optical_vendor, product_class).then_some(&unp720z::cwmp::CONTRACT)
}

/// Optional read-only CWMP optical source for a provisioning adapter.
pub(crate) fn optical_source(provisioning_adapter: &str) -> Option<(&'static str, &'static str)> {
    (provisioning_adapter == "unp720z-cm")
        .then_some((unp720z::cwmp::OPTICAL_RX, unp720z::cwmp::OPTICAL_TX))
}

pub(super) fn configure(
    platform: PlatformContext,
    id: u8,
    cancellation: Option<Arc<AtomicBool>>,
) -> std::io::Result<()> {
    // UNP720Z ships ME 340 unlocked and unbound; every other bridge profile
    // keeps the G.988 default of a locked, unbound server.
    crate::devices::generic::service::configure_with_unlocked_management(platform, id, cancellation)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cwmp_dispatch_is_model_scoped_and_ignores_serials() {
        assert!(matches_cwmp("UNP720Z"));
        assert!(!matches_cwmp("UNP720"));
        assert!(!matches_cwmp("OTHER-DEVICE"));
    }

    #[test]
    fn contract_specialization_is_scoped_to_the_model() {
        assert_eq!(specialization("UMZQ", "UNP720Z").unwrap().id, "unp720z-cm");
        assert!(specialization("UMZQ", "UNP720Z-OTHER").is_none());
        assert!(specialization("H3CT", "UNP720Z").is_none());
        assert!(specialization("UMZQ", "").is_none());
    }
}
