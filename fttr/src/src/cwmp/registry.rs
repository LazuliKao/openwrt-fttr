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
        #[cfg(feature = "device-umzq")]
        &crate::devices::umzq::unp720z::cwmp::CONTRACT,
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
        assert!(all.iter().any(|c| c.id == "unp720z-cm"));
    }
}
