//! Sub-gateway management wire contracts shared by ubus and the LuCI SDK.
//!
//! Live SmartLink RPC data (`GetProtocolCapability`, `GetSlaveEthernetConfig`,
//! …) is returned from an on-demand job on every request; it is never cached in
//! process memory or persisted.
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "codegen", derive(ts_rs::TS))]
pub enum SubGatewayAdapter {
    #[serde(rename = "hl202-mqtt")]
    Hl202Mqtt,
    #[serde(rename = "hwtc-smartlink")]
    HwtcSmartlink,
}

#[cfg(test)]
mod tests {
    use super::SubGatewayAdapter;

    #[test]
    fn hwtc_smartlink_uses_generic_wire_identifier() {
        let value = serde_json::to_string(&SubGatewayAdapter::HwtcSmartlink).unwrap();
        assert_eq!(value, "\"hwtc-smartlink\"");
        assert_eq!(
            serde_json::from_str::<SubGatewayAdapter>(&value).unwrap(),
            SubGatewayAdapter::HwtcSmartlink
        );
        assert!(serde_json::from_str::<SubGatewayAdapter>("\"k155-smartlink\"").is_err());
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "codegen", derive(ts_rs::TS))]
pub struct SubGatewayDevice {
    pub optical_sn: String,
    pub onu_id: u16,
    pub model: String,
    pub name: Option<String>,
    pub adapter: SubGatewayAdapter,
    pub optical_online: bool,
    // HL202 MQTT management fields (false/null for non-HL202 adapters).
    pub can_execute: bool,
    pub mqtt: Option<crate::MqttSource>,
    #[cfg_attr(feature = "codegen", ts(type = "number | null"))]
    pub report_revision: Option<u64>,
    /// Persistent SmartLink reachability summary (omits MAC/IP/SN secrets).
    pub smartlink: Option<crate::DeviceSmartLinkStatus>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
#[cfg_attr(feature = "codegen", derive(ts_rs::TS))]
pub enum SubGatewayListReply {
    List {
        #[cfg_attr(feature = "codegen", ts(type = "1"))]
        #[serde(deserialize_with = "crate::results::version_one")]
        schema_version: u8,
        devices: Vec<SubGatewayDevice>,
        sources: Vec<crate::MqttSource>,
    },
    Error {
        schema_version: u8,
        error: crate::OpticalError,
    },
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "codegen", derive(ts_rs::TS))]
pub struct SubGatewaySmartLinkRequest {
    pub optical_sn: String,
}

/// Ephemeral, read-only SmartLink snapshot collected per request.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "codegen", derive(ts_rs::TS))]
pub struct SubGatewaySmartLinkSnapshot {
    #[cfg_attr(feature = "codegen", ts(type = "number"))]
    pub sampled_at: u64,
    pub optical_sn: String,
    #[cfg_attr(feature = "codegen", ts(type = "number | null"))]
    pub generation: Option<u64>,
    pub device_info: Option<SubGatewayDeviceInfo>,
    pub protocol_capability: Option<SubGatewayProtocolCapability>,
    pub device_capability: Vec<SubGatewayCapabilityField>,
    pub ethernet_ports: Vec<SubGatewayEthernetPort>,
    pub wlan_slots: Vec<SubGatewayWlanSlot>,
    pub errors: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "codegen", derive(ts_rs::TS))]
pub struct SubGatewayDeviceInfo {
    pub sync_code: Option<u32>,
    pub non_wifi_sync_code: Option<u32>,
    pub protocol_version: Option<u32>,
    pub uptime_seconds: Option<u32>,
    pub update_cert_cap: Option<u32>,
    pub wifi_bands: Option<String>,
    pub standard_capability: Option<String>,
    pub leaf_tags: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "codegen", derive(ts_rs::TS))]
pub struct SubGatewayProtocolCapability {
    pub supported_actions: Vec<String>,
    pub supported_events: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "codegen", derive(ts_rs::TS))]
pub struct SubGatewayCapabilityField {
    pub name: String,
    pub value: String,
}

/// Counters are carried as decimal strings to preserve 64-bit values exactly
/// beyond JavaScript's safe integer range.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "codegen", derive(ts_rs::TS))]
pub struct SubGatewayEthernetPort {
    pub port_id: u32,
    pub enabled: Option<bool>,
    pub status: Option<String>,
    pub mac: Option<String>,
    pub if_name: Option<String>,
    pub max_bit_rate: Option<u32>,
    pub bit_rate: Option<u32>,
    pub duplex_mode: Option<String>,
    pub bytes_sent: Option<String>,
    pub bytes_received: Option<String>,
    pub packets_sent: Option<String>,
    pub packets_received: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "codegen", derive(ts_rs::TS))]
pub struct SubGatewayWlanSlot {
    pub wl_inst: Option<u32>,
    pub status: Option<String>,
    #[cfg_attr(feature = "codegen", ts(type = "number | null"))]
    pub ssid_length: Option<usize>,
    pub has_bssid: bool,
}
