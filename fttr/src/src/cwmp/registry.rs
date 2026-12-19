//! Explicit contract identifiers; an unavailable profile never silently falls back.
use super::{contract::Contract, vendor};
pub const VERSION: u32 = 5;
pub fn available() -> Vec<&'static Contract> {
    let specialized: &[&Contract] = &[
        #[cfg(feature = "device-hl202")]
        &crate::devices::hl202::cwmp::CONTRACT,
        #[cfg(feature = "device-hwtc")]
        &crate::devices::hwtc::cwmp::CONTRACT,
        #[cfg(feature = "device-hwtc")]
        &crate::devices::hwtc::cwmp::V152_CONTRACT,
        #[cfg(feature = "device-hwtc")]
        &crate::devices::hwtc::cwmp::K155_CONTRACT,
        #[cfg(feature = "device-zte")]
        &crate::devices::zte::g1612::cwmp::CONTRACT,
        #[cfg(feature = "device-zte")]
        &crate::devices::zte::g7615av5::cwmp::CONTRACT,
        #[cfg(feature = "device-umzq")]
        &crate::devices::umzq::unp720z::cwmp::CONTRACT,
        #[cfg(feature = "device-cmiot")]
        &crate::devices::cmiot::CONTRACT,
    ];
    vendor::candidates()
        .into_iter()
        .chain(specialized.iter().copied())
        .collect()
}
pub fn lookup(id: &str) -> Result<&'static Contract, String> {
    available()
        .into_iter()
        .find(|c| c.id == id)
        .ok_or_else(|| format!("CWMP contract unavailable: {id}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cmiot_contract_is_feature_gated_and_requires_explicit_wan_apply() {
        let candidate = lookup("cmiot-p2ng-cin");
        if cfg!(feature = "device-cmiot") {
            let candidate = candidate.unwrap();
            assert!(!candidate.writes_verified);
            assert!(candidate.requirements.explicit_owned_wan);
            assert_eq!(
                candidate.capability_groups.wan,
                super::super::contract::Support::Supported
            );
            assert_eq!(
                candidate.capability_groups.wlan,
                super::super::contract::Support::Unsupported
            );
            assert_eq!(
                candidate.capability_groups.binding,
                super::super::contract::Support::Unverified
            );
        } else {
            assert!(candidate.is_err());
        }
    }

    #[test]
    fn shared_identifiers_match_runtime_registry_in_order() {
        assert_eq!(
            available()
                .iter()
                .map(|contract| contract.id)
                .collect::<Vec<_>>(),
            fttr_core::cwmp_ids::available()
        );
        assert_eq!(
            serde_json::to_value(crate::adapters::provisioning::capabilities()).unwrap(),
            serde_json::to_value(fttr_core::adapters::provisioning()).unwrap()
        );
    }

    /// UNP720Z is the only contract whose Wi-Fi switch names differ; every
    /// pre-existing contract keeps the names it was verified with.
    #[test]
    fn only_the_unp720z_contract_renames_wifi_switches() {
        let all = available();
        for (index, contract) in all.iter().enumerate() {
            assert!(
                !all[..index].iter().any(|c| c.id == contract.id),
                "duplicate contract id {}",
                contract.id
            );
            let expected = if contract.id == "unp720z-cm" {
                ("Enable", "SSIDAdvertisementEnabled")
            } else {
                ("RadioEnabled", "BeaconAdvertisementEnabled")
            };
            assert_eq!(
                (contract.wlan.radio_enabled, contract.wlan.advertisement),
                expected,
                "{}",
                contract.id
            );
        }
        #[cfg(feature = "device-umzq")]
        assert!(all.iter().any(|c| c.id == "unp720z-cm"));
        #[cfg(not(feature = "device-umzq"))]
        assert!(!all.iter().any(|c| c.id == "unp720z-cm"));
    }
}
