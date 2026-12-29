//! C: transport plus parameter contract. No implicit transport or vendor fallback.
use crate::cwmp::{contract::Contract, registry};
use fttr_api::AdapterCapability;

pub use fttr_core::adapters::{
    is_openwrt_omci, is_raisecom_msg2200c, HWTC_SMARTLINK, OPENWRT_OMCI, RAISECOM_MSG2200C,
    RAISECOM_MSG2200C_NAME,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    Disabled,
    Mqtt,
    Omci,
    SmartLink,
    Acs,
}

pub struct Adapter {
    pub id: &'static str,
    pub transport: Transport,
    pub contract: Option<&'static Contract>,
}

pub fn available() -> Vec<Adapter> {
    let mut entries = vec![Adapter {
        id: "none",
        transport: Transport::Disabled,
        contract: None,
    }];
    entries.push(Adapter {
        id: OPENWRT_OMCI,
        transport: Transport::Omci,
        contract: None,
    });
    entries.push(Adapter {
        id: RAISECOM_MSG2200C,
        transport: Transport::Omci,
        contract: None,
    });
    if cfg!(all(feature = "device-hl202", feature = "mqtt")) {
        entries.push(Adapter {
            id: fttr_core::adapters::HL202_MQTT,
            transport: Transport::Mqtt,
            contract: registry::lookup(fttr_core::cwmp_ids::HL202).ok(),
        });
    }
    if cfg!(all(feature = "device-hwtc", feature = "smartlink")) {
        entries.push(Adapter {
            id: HWTC_SMARTLINK,
            transport: Transport::SmartLink,
            contract: None,
        });
    }
    if cfg!(feature = "acs") {
        entries.extend(registry::available().into_iter().map(|contract| Adapter {
            id: contract.id,
            transport: Transport::Acs,
            contract: Some(contract),
        }));
    }
    entries
}

pub fn capabilities() -> Vec<AdapterCapability> {
    available()
        .into_iter()
        .map(|entry| AdapterCapability {
            id: entry.id,
            name: if entry.id == RAISECOM_MSG2200C {
                RAISECOM_MSG2200C_NAME
            } else {
                match entry.transport {
                    Transport::Disabled => "No business provisioning",
                    Transport::Mqtt => "HL202 MQTT direct",
                    Transport::Omci => "OpenWrt private OMCI",
                    Transport::SmartLink => "HWTC sub-gateway SmartLink (WLAN)",
                    Transport::Acs => fttr_core::cwmp_ids::display_name(entry.id),
                }
            },
        })
        .collect()
}

pub fn lookup(id: &str) -> Result<Adapter, String> {
    available()
        .into_iter()
        .find(|entry| entry.id == id)
        .ok_or_else(|| format!("provisioning adapter unavailable: {id}"))
}
