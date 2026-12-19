//! SmartLink v2 XML RPC request builders, response correlation, and redacted response parsers.

use super::{
    crc32,
    framing::{xml_request_payload, Address, Frame, Header, Kind},
    xml::{
        extract_xml_attr, extract_xml_attrs, field_value, non_empty_field, numeric_counter,
        parse_bool_value, parse_u32_field, push_escaped_xml_tag, scan_xml_tags, unescape_xml_text,
        SimpleXmlResponse,
    },
};
use std::io;

pub const HG_SERVICE_ID: u32 = 1;
pub const AP_WIFI_SERVICE_ID: u32 = 3;
pub(super) const RPC_HEADER_LEN: usize = 28;
const WIFI_RPC_ID: u32 = 0x4760_350e;
pub(super) const GET_DEVICE_INFO_ACTION: &str = "GetDeviceInfo";
pub(super) const GET_ALL_WLAN_BASIC_CFG_ACTION: &str = "GetAllWlanBasicCfg";
pub(super) const GET_WLAN_CONFIGURATION_ACTION: &str = "GetWlanConfiguration";
pub(super) const START_ACTION: &str = "Start";
pub(super) const ROLLBACK_ACTION: &str = "Rollback";
pub(super) const COMMIT_ACTION: &str = "Commit";
pub(super) const SET_WLAN_BASE_CONFIGURATION_ACTION: &str = "SetWlanBaseConfiguration";
pub(super) const SET_WLAN_ADVANCED_CONFIGURATION_ACTION: &str = "SetWlanAdvancedConfiguration";
const GET_PROTOCOL_CAPABILITY_ACTION: &str = "GetProtocolCapability";
const GET_DEVICE_CAPABILITY_ACTION: &str = "GetDeviceCapability";
const GET_SLAVE_ETHERNET_CONFIG_INST_ACTION: &str = "GetSlaveEthernetConfigInst";
const GET_SLAVE_ETHERNET_CONFIG_ACTION: &str = "GetSlaveEthernetConfig";
const BBSP_GET_SLAVE_ETHERNET_CONFIG_RPC_ID: u32 = 0x4830_6831;
const BBSP_GET_SLAVE_ETHERNET_CONFIG_INST_RPC_ID: u32 = 0x4830_6833;
#[cfg(any(test, feature = "smartlink-diagnostics"))]
pub(super) const BBSP_SET_NATIVE_VLAN_RPC_ID: u32 = 0x4761_7047;
#[cfg(any(test, feature = "smartlink-diagnostics"))]
pub(super) const BBSP_SET_TEMPLATE_RPC_ID: u32 = 0x4830_7060;
pub(crate) const UDM_RPC_ID: u32 = 0x4720_1050;
#[cfg(test)]
const GET_DEVICE_INFO: u32 = 0x5179_ddb4;

/// Transport abstraction so SmartLink RPC callers and transactions can be
/// tested deterministically without live hardware.
pub trait SmartLinkRpc {
    fn call(&mut self, req: Frame, action_name: &str) -> io::Result<Frame>;
}

pub(super) fn word(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

/// Build a SmartLink v2 XML RPC request for an explicit RPC ID.
#[allow(clippy::too_many_arguments)]
pub fn rpc_xml_request(
    source: Address,
    destination: Address,
    sequence: u32,
    caller: u32,
    rpc_id: u32,
    mask: u32,
    action_name: &str,
    packed_len: u32,
    reply_capacity: u32,
    xml: &[u8],
) -> io::Result<Frame> {
    Ok(Frame {
        header: Header {
            format: 1,
            sequence,
            source,
            destination,
            kind: Kind::Request,
        },
        payload: xml_request_payload(
            mask,
            rpc_id,
            crc32(action_name.as_bytes()),
            caller,
            packed_len,
            reply_capacity,
            xml,
        )?,
    })
}

/// Build a V152-derived SmartLink v2 Wi-Fi XML RPC request.
#[allow(clippy::too_many_arguments)]
pub fn wifi_xml_request(
    source: Address,
    destination: Address,
    sequence: u32,
    caller: u32,
    mask: u32,
    action_name: &str,
    packed_len: u32,
    reply_capacity: u32,
    xml: &[u8],
) -> io::Result<Frame> {
    rpc_xml_request(
        source,
        destination,
        sequence,
        caller,
        WIFI_RPC_ID,
        mask,
        action_name,
        packed_len,
        reply_capacity,
        xml,
    )
}

/// Build the V152-derived read-only request. The caller must first authenticate
/// and uniquely associate the live peer, and supply its established RPC route.
pub fn get_device_info_request(
    source: Address,
    destination: Address,
    sequence: u32,
    caller: u32,
) -> io::Result<Frame> {
    wifi_xml_request(
        source,
        destination,
        sequence,
        caller,
        0,
        GET_DEVICE_INFO_ACTION,
        0,
        1303,
        b"<GetDeviceInfo/>",
    )
}

/// Build the V152-derived read-only WLAN basic instance listing request.
pub fn get_all_wlan_basic_cfg_request(
    source: Address,
    destination: Address,
    sequence: u32,
    caller: u32,
) -> io::Result<Frame> {
    wifi_xml_request(
        source,
        destination,
        sequence,
        caller,
        0,
        GET_ALL_WLAN_BASIC_CFG_ACTION,
        0,
        4096,
        b"<GetAllWlanBasicCfg/>",
    )
}

/// Build the V152-derived read-only single-instance `GetWlanConfiguration` request.
pub fn get_wlan_configuration_request(
    source: Address,
    destination: Address,
    sequence: u32,
    caller: u32,
    wlan_index: u32,
) -> io::Result<Frame> {
    let xml = format!(
        "<GetWlanConfiguration><NewWlanConfigurationIndex>{wlan_index}</NewWlanConfigurationIndex></GetWlanConfiguration>"
    );
    wifi_xml_request(
        source,
        destination,
        sequence,
        caller,
        1,
        GET_WLAN_CONFIGURATION_ACTION,
        4,
        548,
        xml.as_bytes(),
    )
}

/// Build the SmartLink Wi-Fi configuration transaction `Start` request.
pub fn start_transaction_request(
    source: Address,
    destination: Address,
    sequence: u32,
    caller: u32,
) -> io::Result<Frame> {
    wifi_xml_request(
        source,
        destination,
        sequence,
        caller,
        0,
        START_ACTION,
        0,
        332,
        b"<Start/>",
    )
}

/// Build the SmartLink Wi-Fi configuration transaction `Rollback` request.
pub fn rollback_transaction_request(
    source: Address,
    destination: Address,
    sequence: u32,
    caller: u32,
) -> io::Result<Frame> {
    wifi_xml_request(
        source,
        destination,
        sequence,
        caller,
        0,
        ROLLBACK_ACTION,
        0,
        332,
        b"<Rollback/>",
    )
}

/// Build the SmartLink Wi-Fi configuration transaction `Commit` request.
pub fn commit_transaction_request(
    source: Address,
    destination: Address,
    sequence: u32,
    caller: u32,
    network_sync_code: u32,
    ap_online: bool,
    source_code: u32,
) -> io::Result<Frame> {
    let xml = format!(
        "<Commit><NewNetworkSyncCode>{network_sync_code}</NewNetworkSyncCode><ApOnlineFlag>{}</ApOnlineFlag><Source>{source_code}</Source></Commit>",
        u8::from(ap_online)
    );
    wifi_xml_request(
        source,
        destination,
        sequence,
        caller,
        0x7,
        COMMIT_ACTION,
        12,
        332,
        xml.as_bytes(),
    )
}

/// Parameters for `SetWlanBaseConfiguration`; omits `Debug` so keys and SSIDs
/// are not accidentally printed into logs.
#[derive(Clone, Copy)]
pub struct WlanBaseConfigParams<'a> {
    pub wlan_index: u32,
    pub ssid: &'a str,
    pub enable: bool,
    pub used_for_cover: bool,
    pub standard: &'a str,
    pub beacon_type: &'a str,
    pub basic_encryption: &'a str,
    pub basic_auth: &'a str,
    pub wpa_encryption: &'a str,
    pub wpa_auth: &'a str,
    pub ieee11i_encryption: &'a str,
    pub ieee11i_auth: &'a str,
    pub mix_encryption: &'a str,
    pub mix_auth: &'a str,
    pub wep_level: &'a str,
    pub wep_key_index: u32,
    pub key: &'a str,
    pub up_ssid_inst: u32,
    pub pmf: u32,
    pub mng_ssid: u32,
    pub sync_time: i32,
    pub used_for_multilink: bool,
}

/// Build the full-mask (`0x3fffff`, `packed_len=545`) `SetWlanBaseConfiguration` request.
pub fn set_wlan_base_configuration_request(
    source: Address,
    destination: Address,
    sequence: u32,
    caller: u32,
    params: &WlanBaseConfigParams<'_>,
) -> io::Result<Frame> {
    let mut xml = String::from("<SetWlanBaseConfiguration>");
    xml.push_str(&format!(
        "<NewWlanConfigurationIndex>{}</NewWlanConfigurationIndex>",
        params.wlan_index
    ));
    push_escaped_xml_tag(&mut xml, "NewSSID", params.ssid, 32)?;
    xml.push_str(&format!(
        "<NewEnable>{}</NewEnable><NewUsedForCover>{}</NewUsedForCover>",
        u8::from(params.enable),
        u8::from(params.used_for_cover)
    ));
    push_escaped_xml_tag(&mut xml, "NewStandard", params.standard, 16)?;
    push_escaped_xml_tag(&mut xml, "NewBeaconType", params.beacon_type, 32)?;
    push_escaped_xml_tag(
        &mut xml,
        "NewBasicEncryptionModes",
        params.basic_encryption,
        32,
    )?;
    push_escaped_xml_tag(
        &mut xml,
        "NewBasicAuthenticationMode",
        params.basic_auth,
        32,
    )?;
    push_escaped_xml_tag(&mut xml, "NewWPAEncryptionModes", params.wpa_encryption, 32)?;
    push_escaped_xml_tag(&mut xml, "NewWPAAuthenticationMode", params.wpa_auth, 32)?;
    push_escaped_xml_tag(
        &mut xml,
        "NewIEEE11iEncryptionModes",
        params.ieee11i_encryption,
        32,
    )?;
    push_escaped_xml_tag(
        &mut xml,
        "NewIEEE11iAuthenticationMode",
        params.ieee11i_auth,
        32,
    )?;
    push_escaped_xml_tag(&mut xml, "NewMixEncryptionModes", params.mix_encryption, 32)?;
    push_escaped_xml_tag(&mut xml, "NewMixAuthenticationMode", params.mix_auth, 32)?;
    push_escaped_xml_tag(&mut xml, "NewWEPEncryptionLevel", params.wep_level, 32)?;
    xml.push_str(&format!(
        "<NewWEPKeyIndex>{}</NewWEPKeyIndex>",
        params.wep_key_index
    ));
    push_escaped_xml_tag(&mut xml, "NewKey", params.key, 128)?;
    xml.push_str(&format!(
        "<NewUpSsidInst>{}</NewUpSsidInst><NewPmf>{}</NewPmf><NewMngSsid>{}</NewMngSsid><NewSyncTime>{}</NewSyncTime><NewUsedForMultilink>{}</NewUsedForMultilink></SetWlanBaseConfiguration>",
        params.up_ssid_inst,
        params.pmf,
        params.mng_ssid,
        params.sync_time,
        u8::from(params.used_for_multilink)
    ));
    wifi_xml_request(
        source,
        destination,
        sequence,
        caller,
        0x003f_ffff,
        SET_WLAN_BASE_CONFIGURATION_ACTION,
        545,
        332,
        xml.as_bytes(),
    )
}

/// Build a masked `SetWlanAdvancedConfiguration` request updating only
/// `NewWlanConfigurationIndex` (bit 0) and `NewSSIDAdvertisementEnabled` (bit 5).
pub fn set_wlan_advanced_configuration_request(
    source: Address,
    destination: Address,
    sequence: u32,
    caller: u32,
    wlan_index: u32,
    ssid_advertised: bool,
) -> io::Result<Frame> {
    let xml = format!(
        "<SetWlanAdvancedConfiguration><NewWlanConfigurationIndex>{wlan_index}</NewWlanConfigurationIndex><NewSSIDAdvertisementEnabled>{}</NewSSIDAdvertisementEnabled></SetWlanAdvancedConfiguration>",
        u8::from(ssid_advertised)
    );
    wifi_xml_request(
        source,
        destination,
        sequence,
        caller,
        0x0000_0021,
        SET_WLAN_ADVANCED_CONFIGURATION_ACTION,
        91,
        332,
        xml.as_bytes(),
    )
}

/// Build a read-only `GetProtocolCapability` (UDM app) request.
pub fn get_protocol_capability_request(
    source: Address,
    destination: Address,
    sequence: u32,
    caller: u32,
) -> io::Result<Frame> {
    rpc_xml_request(
        source,
        destination,
        sequence,
        caller,
        UDM_RPC_ID,
        0,
        GET_PROTOCOL_CAPABILITY_ACTION,
        0,
        5130,
        b"<GetProtocolCapability></GetProtocolCapability>",
    )
}

/// Build a read-only `GetDeviceCapability` request.
pub fn get_device_capability_request(
    source: Address,
    destination: Address,
    sequence: u32,
    caller: u32,
) -> io::Result<Frame> {
    wifi_xml_request(
        source,
        destination,
        sequence,
        caller,
        0,
        GET_DEVICE_CAPABILITY_ACTION,
        0,
        4096,
        b"<GetDeviceCapability></GetDeviceCapability>",
    )
}

/// Build a read-only `GetSlaveEthernetConfigInst` (BBSP app) request.
pub fn get_slave_ethernet_config_inst_request(
    source: Address,
    destination: Address,
    sequence: u32,
    caller: u32,
) -> io::Result<Frame> {
    rpc_xml_request(
        source,
        destination,
        sequence,
        caller,
        BBSP_GET_SLAVE_ETHERNET_CONFIG_INST_RPC_ID,
        0,
        GET_SLAVE_ETHERNET_CONFIG_INST_ACTION,
        0,
        512,
        b"<GetSlaveEthernetConfigInst></GetSlaveEthernetConfigInst>",
    )
}

/// Build a read-only `GetSlaveEthernetConfig` (BBSP app) request for one port.
pub fn get_slave_ethernet_config_request(
    source: Address,
    destination: Address,
    sequence: u32,
    caller: u32,
    port_id: u32,
) -> io::Result<Frame> {
    let xml =
        format!("<GetSlaveEthernetConfig><PortId>{port_id}</PortId></GetSlaveEthernetConfig>");
    rpc_xml_request(
        source,
        destination,
        sequence,
        caller,
        BBSP_GET_SLAVE_ETHERNET_CONFIG_RPC_ID,
        0,
        GET_SLAVE_ETHERNET_CONFIG_ACTION,
        0,
        4096,
        xml.as_bytes(),
    )
}

/// Execute `GetDeviceInfo`, parse its non-identifying summary, and require `return_code == 0`.
pub fn call_get_device_info<R: SmartLinkRpc>(
    rpc: &mut R,
    src: Address,
    dst: Address,
    seq: &mut u32,
    caller: u32,
) -> Result<DeviceInfoSummary, String> {
    let req = get_device_info_request(src, dst, *seq, caller).map_err(|e| e.to_string())?;
    *seq += 1;
    let resp = rpc
        .call(req, GET_DEVICE_INFO_ACTION)
        .map_err(|e| format!("GetDeviceInfo failed: {e}"))?;
    let info = parse_device_info_response(&resp)
        .map_err(|e| format!("invalid GetDeviceInfo response: {e}"))?;
    if info.return_code != 0 {
        return Err(format!("GetDeviceInfo returned error {}", info.return_code));
    }
    Ok(info)
}

/// Execute `GetAllWlanBasicCfg`, parse its non-identifying summary, and require `return_code == 0`.
pub fn call_get_all_wlan_basic_cfg<R: SmartLinkRpc>(
    rpc: &mut R,
    src: Address,
    dst: Address,
    seq: &mut u32,
    caller: u32,
) -> Result<WlanBasicSummary, String> {
    let req = get_all_wlan_basic_cfg_request(src, dst, *seq, caller).map_err(|e| e.to_string())?;
    *seq += 1;
    let resp = rpc
        .call(req, GET_ALL_WLAN_BASIC_CFG_ACTION)
        .map_err(|e| format!("GetAllWlanBasicCfg failed: {e}"))?;
    let basic = parse_all_wlan_basic_cfg_response(&resp)
        .map_err(|e| format!("invalid GetAllWlanBasicCfg response: {e}"))?;
    if basic.return_code != 0 {
        return Err(format!(
            "GetAllWlanBasicCfg returned error {}",
            basic.return_code
        ));
    }
    Ok(basic)
}

/// Correlate an RPC response envelope against its originating request.
/// When `request.header.destination.service == 3` (the SmartLink v2 AP wildcard),
/// the AP resolves the target service to its handler `ProcID`, so `response.header.source.service`
/// may differ from `3` while `source.device` and `destination` still match.
pub fn is_action_response(request: &Frame, response: &Frame, action_hash: u32) -> bool {
    let service_matches = response.header.source.service != 0
        && (request.header.destination.service == AP_WIFI_SERVICE_ID
            || response.header.source.service == request.header.destination.service);
    let req_rpc_id = if request.payload.len() >= RPC_HEADER_LEN {
        word(&request.payload, 8)
    } else {
        0
    };
    #[cfg(any(test, feature = "smartlink-diagnostics"))]
    let diag_rpc_id = matches!(
        req_rpc_id,
        BBSP_SET_NATIVE_VLAN_RPC_ID | BBSP_SET_TEMPLATE_RPC_ID
    );
    #[cfg(not(any(test, feature = "smartlink-diagnostics")))]
    let diag_rpc_id = false;
    let known_rpc_id = matches!(
        req_rpc_id,
        WIFI_RPC_ID
            | UDM_RPC_ID
            | BBSP_GET_SLAVE_ETHERNET_CONFIG_RPC_ID
            | BBSP_GET_SLAVE_ETHERNET_CONFIG_INST_RPC_ID
    ) || diag_rpc_id;
    matches!(request.header.kind, Kind::Request)
        && request.header.format == 1
        && request.payload.len() >= RPC_HEADER_LEN
        && known_rpc_id
        && word(&request.payload, 12) == action_hash
        && matches!(response.header.kind, Kind::Response)
        && request.header.sequence == response.header.sequence
        && request.header.source == response.header.destination
        && request.header.destination.device == response.header.source.device
        && service_matches
        && response.header.format == request.header.format
        && response.payload.len() >= RPC_HEADER_LEN
        && word(&response.payload, 12) == action_hash
}

/// Correlate a named Wi-Fi RPC response envelope against its request.
pub fn is_wifi_action_response(request: &Frame, response: &Frame, action_name: &str) -> bool {
    is_action_response(request, response, crc32(action_name.as_bytes()))
}

/// Non-identifying device capability and sync-state summary parsed from `GetDeviceInfo`.
pub struct DeviceInfoSummary {
    pub return_code: i32,
    pub reply_size: u32,
    pub root_tag: String,
    pub leaf_tags: Vec<String>,
    pub sync_code: Option<u32>,
    pub non_wifi_sync_code: Option<u32>,
    pub protocol_version: Option<u32>,
    pub uptime: Option<u32>,
    pub update_cert_cap: Option<u32>,
    pub wifi_bands: Option<String>,
    pub standard_capability: Option<String>,
    pub has_serial_number: bool,
    pub has_lan_mac: bool,
}

/// Non-identifying per-instance summary parsed from `GetAllWlanBasicCfg`.
pub struct WlanBasicEntrySummary {
    pub wl_inst: Option<u32>,
    pub status: Option<String>,
    pub ssid_len: Option<usize>,
    pub has_bssid: bool,
}

/// Non-identifying WLAN configuration list summary parsed from `GetAllWlanBasicCfg`.
pub struct WlanBasicSummary {
    pub return_code: i32,
    pub reply_size: u32,
    pub root_tag: String,
    pub declared_instances: Option<u32>,
    pub tag_paths: Vec<String>,
    pub entries: Vec<WlanBasicEntrySummary>,
}

/// Standard `NewErrorCode` / `NewErrorDescription` summary for control actions
/// (`Start`, `SetWlanBaseConfiguration`, `Commit`, `Rollback`).
pub struct ActionStatusResponse {
    pub return_code: i32,
    pub reply_size: u32,
    pub root_tag: String,
    pub error_code: Option<u32>,
    pub error_description: Option<String>,
    pub tag_names: Vec<String>,
}

impl ActionStatusResponse {
    /// Strict check: requires `return_code == 0`, an explicit `Some(0)` error
    /// code (never defaulting missing error codes to success), and an expected root tag.
    pub fn is_success(&self, expected_action: &str) -> bool {
        self.return_code == 0
            && self.error_code == Some(0)
            && (self.root_tag == expected_action
                || self.root_tag == format!("{expected_action}Response"))
    }
}

/// Non-identifying single-instance configuration summary parsed from `GetWlanConfiguration`.
/// Redacts `NewSSID`, `NewBSSID`, and all key/password values.
pub struct WlanConfigurationSummary {
    pub return_code: i32,
    pub reply_size: u32,
    pub root_tag: String,
    pub ssid_len: Option<usize>,
    pub has_bssid: bool,
    pub has_key: bool,
    pub can_used_for_cover: Option<bool>,
    pub used_for_cover: Option<bool>,
    pub enable: Option<bool>,
    pub standard: Option<String>,
    pub beacon_type: Option<String>,
    pub basic_encryption: Option<String>,
    pub basic_auth: Option<String>,
    pub wpa_encryption: Option<String>,
    pub wpa_auth: Option<String>,
    pub ieee11i_encryption: Option<String>,
    pub ieee11i_auth: Option<String>,
    pub mix_encryption: Option<String>,
    pub mix_auth: Option<String>,
    pub auto_channel: Option<bool>,
    pub channel: Option<u32>,
    pub ssid_advertised: Option<bool>,
    pub regulatory_domain: Option<String>,
    pub max_assoc: Option<u32>,
    pub pmf: Option<u32>,
    pub up_ssid_inst: Option<u32>,
    pub mng_ssid: Option<u32>,
    pub tag_names: Vec<String>,
}

pub(super) fn response_xml_body(response: &Frame) -> io::Result<(i32, u32, &[u8])> {
    if !matches!(response.header.kind, Kind::Response) || response.payload.len() < RPC_HEADER_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid RPC response frame",
        ));
    }
    let return_code = word(&response.payload, 20) as i32;
    let reply_size = word(&response.payload, 24);
    let raw = &response.payload[RPC_HEADER_LEN..];
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    Ok((return_code, reply_size, &raw[..end]))
}

/// Extract strictly non-identifying metadata from a `GetDeviceInfo` response.
pub fn parse_device_info_response(response: &Frame) -> io::Result<DeviceInfoSummary> {
    let (return_code, reply_size, xml) = response_xml_body(response)?;
    let mut summary = DeviceInfoSummary {
        return_code,
        reply_size,
        root_tag: String::new(),
        leaf_tags: Vec::new(),
        sync_code: None,
        non_wifi_sync_code: None,
        protocol_version: None,
        uptime: None,
        update_cert_cap: None,
        wifi_bands: None,
        standard_capability: None,
        has_serial_number: false,
        has_lan_mac: false,
    };
    if xml.is_empty() {
        return Ok(summary);
    }
    summary.root_tag = scan_xml_tags(
        xml,
        |_, _, _| {},
        |parents, tag, value| {
            if parents.len() != 1 {
                return;
            }
            summary.leaf_tags.push(tag.to_string());
            let value = value.trim();
            match tag {
                "NewNetworkSyncCode" => summary.sync_code = value.parse().ok(),
                "GetNonWifiSyncCode" => summary.non_wifi_sync_code = value.parse().ok(),
                "NewProtocolVersion" => summary.protocol_version = value.parse().ok(),
                "NewUpTime" => summary.uptime = value.parse().ok(),
                "NewUpdateCertCap" => summary.update_cert_cap = value.parse().ok(),
                "NewWiFiBands" if !value.is_empty() => summary.wifi_bands = Some(value.to_string()),
                "NewStandardCapability" if !value.is_empty() => {
                    summary.standard_capability = Some(value.to_string())
                }
                "NewSerialNumber" => summary.has_serial_number = !value.is_empty(),
                "NewLanMac" => summary.has_lan_mac = !value.is_empty(),
                _ => {}
            }
        },
    )?;
    Ok(summary)
}

/// Extract non-identifying WLAN instance metadata (instance IDs, status, SSID length)
/// from `GetAllWlanBasicCfg` without storing or logging SSID strings or BSSIDs.
pub fn parse_all_wlan_basic_cfg_response(response: &Frame) -> io::Result<WlanBasicSummary> {
    let (return_code, reply_size, xml) = response_xml_body(response)?;
    let mut summary = WlanBasicSummary {
        return_code,
        reply_size,
        root_tag: String::new(),
        declared_instances: None,
        tag_paths: Vec::new(),
        entries: Vec::new(),
    };
    if xml.is_empty() {
        return Ok(summary);
    }
    let mut attr_instances: Option<u32> = None;
    let mut attr_entries: Vec<WlanBasicEntrySummary> = Vec::new();
    let mut current_group: Option<String> = None;
    let mut current_entry: Option<WlanBasicEntrySummary> = None;
    let mut paths: Vec<String> = Vec::new();
    summary.root_tag = scan_xml_tags(
        xml,
        |parents, tag, raw_tag| {
            if (parents.len() == 1 && tag == "AllWlanBasicPara") || parents.is_empty() {
                if let Some(n) = extract_xml_attr(raw_tag, "NumberOfInstances") {
                    attr_instances = n.parse().ok();
                }
            }
            if parents.len() == 2 && tag.contains("Instance") {
                let wl_inst = extract_xml_attr(raw_tag, "WlInst").and_then(|v| v.parse().ok());
                let status = extract_xml_attr(raw_tag, "Status")
                    .filter(|v| !v.is_empty())
                    .map(str::to_string);
                let ssid_len = extract_xml_attr(raw_tag, "Ssid").map(|v| {
                    use zeroize::Zeroize;
                    let mut decoded = unescape_xml_text(v);
                    let len = decoded.len();
                    decoded.zeroize();
                    len
                });
                let has_bssid = extract_xml_attr(raw_tag, "Bssid").is_some_and(|v| !v.is_empty());
                if wl_inst.is_some() || status.is_some() || ssid_len.is_some() || has_bssid {
                    attr_entries.push(WlanBasicEntrySummary {
                        wl_inst,
                        status,
                        ssid_len,
                        has_bssid,
                    });
                }
            }
        },
        |parents, tag, value| {
            if paths.len() < 32 {
                let path = if parents.is_empty() {
                    tag.to_string()
                } else {
                    format!("{}/{tag}", parents.join("/"))
                };
                if !paths.contains(&path) {
                    paths.push(path);
                }
            }
            if parents.len() == 1 && tag == "NumberOfInstances" {
                summary.declared_instances = value.trim().parse().ok();
                return;
            }
            if let Some(&group) = parents.get(2) {
                if current_group.as_deref() != Some(group) {
                    if let Some(prev) = current_entry.take() {
                        summary.entries.push(prev);
                    }
                    current_group = Some(group.to_string());
                    current_entry = Some(WlanBasicEntrySummary {
                        wl_inst: None,
                        status: None,
                        ssid_len: None,
                        has_bssid: false,
                    });
                }
                if let Some(entry) = current_entry.as_mut() {
                    let trimmed = value.trim();
                    match tag {
                        "WlInst" => entry.wl_inst = trimmed.parse().ok(),
                        "Status" if !trimmed.is_empty() => entry.status = Some(trimmed.to_string()),
                        "Ssid" => {
                            use zeroize::Zeroize;
                            let mut decoded = unescape_xml_text(value);
                            entry.ssid_len = Some(decoded.len());
                            decoded.zeroize();
                        }
                        "Bssid" => entry.has_bssid = !trimmed.is_empty(),
                        _ => {}
                    }
                }
            }
        },
    )?;
    if let Some(last) = current_entry.take() {
        summary.entries.push(last);
    }
    if summary.entries.is_empty() && !attr_entries.is_empty() {
        summary.entries = attr_entries;
    }
    summary.tag_paths = paths;
    if let Some(n) = attr_instances {
        summary.declared_instances = Some(n);
    }
    Ok(summary)
}

/// Extract `NewErrorCode` / `NewErrorDescription` from SmartLink control responses
/// (`Start`, `SetWlanBaseConfiguration`, `Commit`, `Rollback`).
pub fn parse_action_status_response(response: &Frame) -> io::Result<ActionStatusResponse> {
    let (return_code, reply_size, xml) = response_xml_body(response)?;
    let mut summary = ActionStatusResponse {
        return_code,
        reply_size,
        root_tag: String::new(),
        error_code: None,
        error_description: None,
        tag_names: Vec::new(),
    };
    if xml.is_empty() {
        return Ok(summary);
    }
    summary.root_tag = scan_xml_tags(
        xml,
        |_, _, _| {},
        |parents, tag, value| {
            if parents.len() != 1 {
                return;
            }
            summary.tag_names.push(tag.to_string());
            let value = value.trim();
            match tag {
                "NewErrorCode" | "ErrorCode" => summary.error_code = value.parse().ok(),
                "NewErrorDescription" | "ErrorDescription" if !value.is_empty() => {
                    summary.error_description = Some(value.to_string())
                }
                _ => {}
            }
        },
    )?;
    Ok(summary)
}

pub fn parse_simple_xml_response(response: &Frame) -> io::Result<SimpleXmlResponse> {
    let (return_code, reply_size, xml) = response_xml_body(response)?;
    let mut parsed = SimpleXmlResponse {
        return_code,
        reply_size,
        root_tag: String::new(),
        fields: Vec::new(),
    };
    if xml.is_empty() {
        return Ok(parsed);
    }
    let mut attrs = Vec::new();
    let mut leaves = Vec::new();
    parsed.root_tag = scan_xml_tags(
        xml,
        |parents, _, raw_tag| {
            if parents.is_empty() || attrs.len() < 128 {
                extract_xml_attrs(raw_tag, &mut attrs);
            }
        },
        |_, tag, raw_value| {
            let value = unescape_xml_text(raw_value);
            let trimmed = value.trim();
            if !trimmed.is_empty() && leaves.len() < 128 {
                leaves.push(super::xml::XmlFieldEntry {
                    name: tag.to_string(),
                    value: trimmed.to_string(),
                });
            }
        },
    )?;
    attrs.extend(leaves);
    attrs.truncate(128);
    parsed.fields = attrs;
    Ok(parsed)
}

/// Capability summary parsed from `GetProtocolCapability`.
pub struct ProtocolCapabilitySummary {
    pub return_code: i32,
    pub reply_size: u32,
    pub root_tag: String,
    pub supported_actions: Vec<String>,
    pub supported_events: Vec<String>,
}

fn split_capability_list(raw: &str) -> Vec<String> {
    let mut items = Vec::new();
    for token in raw.split(|c: char| matches!(c, ',' | ';' | '|') || c.is_whitespace()) {
        let token = token.trim();
        if !token.is_empty() && items.len() < 128 && !items.iter().any(|item| item == token) {
            items.push(token.to_string());
        }
    }
    items
}

pub fn parse_protocol_capability_response(
    response: &Frame,
) -> io::Result<ProtocolCapabilitySummary> {
    let simple = parse_simple_xml_response(response)?;
    let supported_actions = field_value(&simple.fields, &["SupportedActions"])
        .map(split_capability_list)
        .unwrap_or_default();
    let supported_events = field_value(&simple.fields, &["SupportedEvents"])
        .map(split_capability_list)
        .unwrap_or_default();
    Ok(ProtocolCapabilitySummary {
        return_code: simple.return_code,
        reply_size: simple.reply_size,
        root_tag: simple.root_tag,
        supported_actions,
        supported_events,
    })
}

/// Ethernet port instance list parsed from `GetSlaveEthernetConfigInst`.
pub struct SlaveEthernetInstancesSummary {
    pub return_code: i32,
    pub root_tag: String,
    pub instances: Vec<u32>,
}

pub fn parse_slave_ethernet_config_inst_response(
    response: &Frame,
) -> io::Result<SlaveEthernetInstancesSummary> {
    let simple = parse_simple_xml_response(response)?;
    let declared = field_value(&simple.fields, &["InstNum", "NewInstNum"])
        .and_then(|value| value.parse::<u32>().ok());
    let mut indexed: Vec<(u32, u32)> = Vec::new();
    for field in &simple.fields {
        let lower = field.name.to_ascii_lowercase();
        let Some(suffix) = lower.strip_prefix("instid") else {
            continue;
        };
        if let (Ok(index), Ok(value)) = (suffix.parse::<u32>(), field.value.trim().parse::<u32>()) {
            indexed.push((index, value));
        }
    }
    indexed.sort_by_key(|(index, _)| *index);
    indexed.dedup_by_key(|(index, _)| *index);
    let limit = declared.map(|n| n as usize).unwrap_or(indexed.len()).min(8);
    let mut instances = Vec::new();
    for (_, value) in indexed.into_iter().take(limit) {
        if !instances.contains(&value) {
            instances.push(value);
        }
    }
    Ok(SlaveEthernetInstancesSummary {
        return_code: simple.return_code,
        root_tag: simple.root_tag,
        instances,
    })
}

/// Ethernet port status and traffic counters parsed from `GetSlaveEthernetConfig`.
#[derive(Debug, Default)]
pub struct SlaveEthernetConfigSummary {
    pub return_code: i32,
    pub reply_size: u32,
    pub root_tag: String,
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

pub fn parse_slave_ethernet_config_response(
    response: &Frame,
) -> io::Result<SlaveEthernetConfigSummary> {
    let simple = parse_simple_xml_response(response)?;
    Ok(SlaveEthernetConfigSummary {
        return_code: simple.return_code,
        reply_size: simple.reply_size,
        root_tag: simple.root_tag,
        enabled: field_value(&simple.fields, &["Enable", "NewEnable"]).and_then(parse_bool_value),
        status: non_empty_field(&simple.fields, &["Status", "NewStatus"]),
        mac: non_empty_field(&simple.fields, &["Mac", "NewMac"]),
        if_name: non_empty_field(&simple.fields, &["IfName", "NewIfName"]),
        max_bit_rate: parse_u32_field(&simple.fields, &["MaxBitRate", "NewMaxBitRate"]),
        bit_rate: parse_u32_field(&simple.fields, &["BitRate", "NewBitRate"]),
        duplex_mode: non_empty_field(&simple.fields, &["DuplexMode", "NewDuplexMode"]),
        bytes_sent: numeric_counter(&simple.fields, &["ByteSent", "NewByteSent"]),
        bytes_received: numeric_counter(&simple.fields, &["ByteRecv", "NewByteRecv"]),
        packets_sent: numeric_counter(&simple.fields, &["PktSent", "NewPktSent"]),
        packets_received: numeric_counter(&simple.fields, &["PktRecv", "NewPktRecv"]),
    })
}

/// `GetWlanConfiguration` readback paired with irreversible in-memory digests
/// of readback `NewSSID` and `NewKey` (no plaintext stored or returned).
pub struct WlanConfigurationDigestReadback {
    pub summary: WlanConfigurationSummary,
    pub ssid_digest: Option<String>,
    pub key_digest: Option<String>,
}

/// Ephemeral in-memory credentials read from `GetWlanConfiguration` strictly for
/// preserving existing attributes during `wifi_cleanup=disable`. Omits `Debug`
/// and zeroizes on drop; never persisted or logged.
pub struct EphemeralWlanCredentials {
    pub ssid: zeroize::Zeroizing<String>,
    pub key: Option<zeroize::Zeroizing<String>>,
}

/// Extract non-identifying per-instance configuration metadata from `GetWlanConfiguration`.
/// Redacts SSID, BSSID, and key/passphrase material.
pub fn parse_wlan_configuration_response(response: &Frame) -> io::Result<WlanConfigurationSummary> {
    parse_wlan_configuration_inner(response, None, None).map(|r| r.summary)
}

/// Extract `GetWlanConfiguration` metadata together with caller-computed digests
/// of the decoded `NewSSID` and `NewKey` values without retaining plaintext.
pub fn parse_wlan_configuration_with_digests(
    response: &Frame,
    mut digest_ssid: impl FnMut(&str) -> String,
    mut digest_key: impl FnMut(&str) -> String,
) -> io::Result<WlanConfigurationDigestReadback> {
    parse_wlan_configuration_inner(response, Some(&mut digest_ssid), Some(&mut digest_key))
}

fn parse_wlan_configuration_inner(
    response: &Frame,
    mut digest_ssid: Option<&mut dyn FnMut(&str) -> String>,
    mut digest_key: Option<&mut dyn FnMut(&str) -> String>,
) -> io::Result<WlanConfigurationDigestReadback> {
    use zeroize::Zeroize;
    let (return_code, reply_size, xml) = response_xml_body(response)?;
    let mut summary = WlanConfigurationSummary {
        return_code,
        reply_size,
        root_tag: String::new(),
        ssid_len: None,
        has_bssid: false,
        has_key: false,
        can_used_for_cover: None,
        used_for_cover: None,
        enable: None,
        standard: None,
        beacon_type: None,
        basic_encryption: None,
        basic_auth: None,
        wpa_encryption: None,
        wpa_auth: None,
        ieee11i_encryption: None,
        ieee11i_auth: None,
        mix_encryption: None,
        mix_auth: None,
        auto_channel: None,
        channel: None,
        ssid_advertised: None,
        regulatory_domain: None,
        max_assoc: None,
        pmf: None,
        up_ssid_inst: None,
        mng_ssid: None,
        tag_names: Vec::new(),
    };
    let mut ssid_digest = None;
    let mut key_digest = None;
    if xml.is_empty() {
        return Ok(WlanConfigurationDigestReadback {
            summary,
            ssid_digest,
            key_digest,
        });
    }
    summary.root_tag = scan_xml_tags(
        xml,
        |_, _, _| {},
        |parents, tag, raw| {
            if parents.len() != 1 {
                return;
            }
            summary.tag_names.push(tag.to_string());
            if tag == "NewSSID" {
                let mut decoded = unescape_xml_text(raw);
                summary.ssid_len = Some(decoded.len());
                if let Some(cb) = digest_ssid.as_deref_mut() {
                    ssid_digest = Some(cb(&decoded));
                }
                decoded.zeroize();
                return;
            }
            if matches!(tag, "NewKey" | "NewPreSharedKey") {
                let mut decoded = unescape_xml_text(raw);
                if !decoded.is_empty() {
                    summary.has_key = true;
                    if let Some(cb) = digest_key.as_deref_mut() {
                        if tag == "NewKey" || key_digest.is_none() {
                            key_digest = Some(cb(&decoded));
                        }
                    }
                }
                decoded.zeroize();
                return;
            }
            let value = raw.trim();
            match tag {
                "NewBSSID" => summary.has_bssid = !value.is_empty(),
                "NewCanUsedForCover" => summary.can_used_for_cover = parse_bool_value(value),
                "NewUsedForCover" => summary.used_for_cover = parse_bool_value(value),
                "NewEnable" => summary.enable = parse_bool_value(value),
                "NewStandard" if !value.is_empty() => summary.standard = Some(value.to_string()),
                "NewBeaconType" if !value.is_empty() => {
                    summary.beacon_type = Some(value.to_string())
                }
                "NewBasicEncryptionModes" if !value.is_empty() => {
                    summary.basic_encryption = Some(value.to_string())
                }
                "NewBasicAuthenticationMode" if !value.is_empty() => {
                    summary.basic_auth = Some(value.to_string())
                }
                "NewWPAEncryptionModes" if !value.is_empty() => {
                    summary.wpa_encryption = Some(value.to_string())
                }
                "NewWPAAuthenticationMode" if !value.is_empty() => {
                    summary.wpa_auth = Some(value.to_string())
                }
                "NewIEEE11iEncryptionModes" if !value.is_empty() => {
                    summary.ieee11i_encryption = Some(value.to_string())
                }
                "NewIEEE11iAuthenticationMode" if !value.is_empty() => {
                    summary.ieee11i_auth = Some(value.to_string())
                }
                "NewMixEncryptionModes" if !value.is_empty() => {
                    summary.mix_encryption = Some(value.to_string())
                }
                "NewMixAuthenticationMode" if !value.is_empty() => {
                    summary.mix_auth = Some(value.to_string())
                }
                "NewAutoChannelEnable" => summary.auto_channel = parse_bool_value(value),
                "NewChannel" => summary.channel = value.parse().ok(),
                "NewSSIDAdvertisementEnabled" => summary.ssid_advertised = parse_bool_value(value),
                "NewRegulatoryDomain" if !value.is_empty() => {
                    summary.regulatory_domain = Some(value.to_string())
                }
                "NewMaxAssociateNum" => summary.max_assoc = value.parse().ok(),
                "NewPmf" => summary.pmf = value.parse().ok(),
                "NewUpSsidInst" => summary.up_ssid_inst = value.parse().ok(),
                "NewMngSsid" => summary.mng_ssid = value.parse().ok(),
                _ => {}
            }
        },
    )?;
    Ok(WlanConfigurationDigestReadback {
        summary,
        ssid_digest,
        key_digest,
    })
}

/// Extract `NewSSID` and optional `NewKey`/`NewPreSharedKey` strictly into
/// zeroizing memory containers for `wifi_cleanup=disable`.
pub fn extract_ephemeral_wlan_credentials(
    response: &Frame,
) -> io::Result<EphemeralWlanCredentials> {
    use zeroize::Zeroizing;
    let (_, _, xml) = response_xml_body(response)?;
    let mut ssid = None;
    let mut key = None;
    if !xml.is_empty() {
        scan_xml_tags(
            xml,
            |_, _, _| {},
            |parents, tag, raw| {
                if parents.len() != 1 {
                    return;
                }
                if tag == "NewSSID" {
                    ssid = Some(Zeroizing::new(unescape_xml_text(raw)));
                } else if matches!(tag, "NewKey" | "NewPreSharedKey") {
                    let decoded = Zeroizing::new(unescape_xml_text(raw));
                    if !decoded.is_empty() && (tag == "NewKey" || key.is_none()) {
                        key = Some(decoded);
                    }
                }
            },
        )?;
    }
    Ok(EphemeralWlanCredentials {
        ssid: ssid.unwrap_or_else(|| Zeroizing::new(String::new())),
        key,
    })
}

#[cfg(test)]
pub(crate) fn test_xml_response_frame_for_action(
    seq: u32,
    action: &str,
    return_code: i32,
    xml: &str,
) -> Frame {
    build_test_xml_response_frame(
        seq,
        crc32(action.as_bytes()),
        Address {
            device: 7,
            service: 17,
        },
        Address {
            device: 1,
            service: HG_SERVICE_ID,
        },
        return_code,
        xml,
    )
}

#[cfg(test)]
pub(crate) fn test_xml_response_frame(request: &Frame, return_code: i32, xml: &str) -> Frame {
    let hash = if request.payload.len() >= 16 {
        word(&request.payload, 12)
    } else {
        0
    };
    build_test_xml_response_frame(
        request.header.sequence,
        hash,
        Address {
            device: request.header.destination.device,
            service: 17,
        },
        request.header.source,
        return_code,
        xml,
    )
}

#[cfg(test)]
fn build_test_xml_response_frame(
    seq: u32,
    action_hash: u32,
    source: Address,
    destination: Address,
    return_code: i32,
    xml: &str,
) -> Frame {
    let mut payload = vec![0; RPC_HEADER_LEN];
    payload[12..16].copy_from_slice(&action_hash.to_le_bytes());
    payload[20..24].copy_from_slice(&(return_code as u32).to_le_bytes());
    payload[24..28].copy_from_slice(&(xml.len() as u32).to_le_bytes());
    payload.extend_from_slice(xml.as_bytes());
    payload.push(0);
    Frame {
        header: Header {
            format: 1,
            sequence: seq,
            source,
            destination,
            kind: Kind::Response,
        },
        payload,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_info_request_and_response_require_matching_route_and_action() {
        let source = Address {
            device: 1,
            service: 2,
        };
        let destination = Address {
            device: 7,
            service: 3,
        };
        let request = get_device_info_request(source, destination, 42, 5).unwrap();
        assert_eq!(word(&request.payload, 4), 0);
        assert_eq!(word(&request.payload, 8), WIFI_RPC_ID);
        assert_eq!(word(&request.payload, 12), GET_DEVICE_INFO);
        assert_eq!(word(&request.payload, 16), 5);
        assert_eq!(word(&request.payload, 20), 0);
        assert_eq!(word(&request.payload, 24), 1303);
        assert_eq!(&request.payload[28..], b"<GetDeviceInfo/>\0");
        let mut response = Frame {
            header: Header {
                format: 1,
                sequence: 42,
                source: destination,
                destination: source,
                kind: Kind::Response,
            },
            payload: vec![0; RPC_HEADER_LEN],
        };
        response.payload[12..16].copy_from_slice(&GET_DEVICE_INFO.to_le_bytes());
        assert!(is_wifi_action_response(
            &request,
            &response,
            GET_DEVICE_INFO_ACTION
        ));
        response.header.sequence += 1;
        assert!(!is_wifi_action_response(
            &request,
            &response,
            GET_DEVICE_INFO_ACTION
        ));
        response.header.sequence -= 1;
        // AP wildcard service 3 translates to handler ProcID in response source.service.
        response.header.source.service = 0x408d_63c4;
        assert!(is_wifi_action_response(
            &request,
            &response,
            GET_DEVICE_INFO_ACTION
        ));
        response.header.source.service = 0;
        assert!(!is_wifi_action_response(
            &request,
            &response,
            GET_DEVICE_INFO_ACTION
        ));
        response.header.source = destination;
        response.payload[12] ^= 1;
        assert!(!is_wifi_action_response(
            &request,
            &response,
            GET_DEVICE_INFO_ACTION
        ));
    }

    #[test]
    fn parses_redacted_device_info_and_wlan_basic_cfg_responses() {
        let mut dev_payload = vec![0; RPC_HEADER_LEN];
        dev_payload[12..16].copy_from_slice(&GET_DEVICE_INFO.to_le_bytes());
        dev_payload[24..28].copy_from_slice(&1303u32.to_le_bytes());
        dev_payload.extend_from_slice(
            b"<GetDeviceInfo><NewNetworkSyncCode>7</NewNetworkSyncCode><NewSerialNumber>SECRET_SN</NewSerialNumber><NewLanMac>02:00:00:00:00:01</NewLanMac><NewWiFiBands>2.4G,5G</NewWiFiBands></GetDeviceInfo>\0",
        );
        let dev_resp = Frame {
            header: Header {
                format: 1,
                sequence: 1,
                source: Address {
                    device: 7,
                    service: 0x408d_63c4,
                },
                destination: Address {
                    device: 1,
                    service: 1,
                },
                kind: Kind::Response,
            },
            payload: dev_payload,
        };
        let dev_summary = parse_device_info_response(&dev_resp).unwrap();
        assert_eq!(dev_summary.return_code, 0);
        assert_eq!(dev_summary.root_tag, "GetDeviceInfo");
        assert_eq!(dev_summary.sync_code, Some(7));
        assert_eq!(dev_summary.wifi_bands.as_deref(), Some("2.4G,5G"));
        assert!(dev_summary.has_serial_number);
        assert!(dev_summary.has_lan_mac);

        let wlan_req = get_all_wlan_basic_cfg_request(
            Address {
                device: 1,
                service: 1,
            },
            Address {
                device: 7,
                service: 3,
            },
            9,
            1,
        )
        .unwrap();
        assert_eq!(
            word(&wlan_req.payload, 12),
            crc32(GET_ALL_WLAN_BASIC_CFG_ACTION.as_bytes())
        );
        let mut wlan_payload = vec![0; RPC_HEADER_LEN];
        wlan_payload[12..16]
            .copy_from_slice(&crc32(GET_ALL_WLAN_BASIC_CFG_ACTION.as_bytes()).to_le_bytes());
        wlan_payload[24..28].copy_from_slice(&256u32.to_le_bytes());
        wlan_payload.extend_from_slice(
            b"<GetAllWlanBasicCfg><AllWlanBasicPara NumberOfInstances=\"2\"><AllWlanBasicParaInstance1 Ssid=\"TestNet\" Bssid=\"02:00:00:00:00:02\" Status=\"Up\" WlInst=\"1\"/><AllWlanBasicParaInstance2 Ssid=\"TestNet5G\" Bssid=\"02:00:00:00:00:03\" Status=\"Up\" WlInst=\"5\"/></AllWlanBasicPara></GetAllWlanBasicCfg>\0",
        );
        let wlan_resp = Frame {
            header: Header {
                format: 1,
                sequence: 9,
                source: Address {
                    device: 7,
                    service: 0x408d_63c4,
                },
                destination: Address {
                    device: 1,
                    service: 1,
                },
                kind: Kind::Response,
            },
            payload: wlan_payload,
        };
        assert!(is_wifi_action_response(
            &wlan_req,
            &wlan_resp,
            GET_ALL_WLAN_BASIC_CFG_ACTION
        ));
        let wlan_summary = parse_all_wlan_basic_cfg_response(&wlan_resp).unwrap();
        assert_eq!(wlan_summary.declared_instances, Some(2));
        assert_eq!(wlan_summary.entries.len(), 2);
        assert_eq!(wlan_summary.entries[0].wl_inst, Some(1));
        assert_eq!(wlan_summary.entries[0].status.as_deref(), Some("Up"));
        assert_eq!(wlan_summary.entries[0].ssid_len, Some(7));
        assert!(wlan_summary.entries[0].has_bssid);
        assert_eq!(wlan_summary.entries[1].wl_inst, Some(5));
    }

    #[test]
    fn encodes_and_parses_wlan_transaction_and_config_readback() {
        let src = Address {
            device: 1,
            service: 1,
        };
        let dst = Address {
            device: 7,
            service: 3,
        };
        let get_cfg = get_wlan_configuration_request(src, dst, 10, 1, 4).unwrap();
        assert_eq!(word(&get_cfg.payload, 4), 1);
        assert_eq!(word(&get_cfg.payload, 20), 4);
        assert_eq!(word(&get_cfg.payload, 24), 548);
        assert_eq!(
            &get_cfg.payload[28..],
            b"<GetWlanConfiguration><NewWlanConfigurationIndex>4</NewWlanConfigurationIndex></GetWlanConfiguration>\0"
        );

        let start = start_transaction_request(src, dst, 11, 1).unwrap();
        assert_eq!(word(&start.payload, 12), crc32(b"Start"));
        assert_eq!(&start.payload[28..], b"<Start/>\0");

        let rollback = rollback_transaction_request(src, dst, 12, 1).unwrap();
        assert_eq!(word(&rollback.payload, 12), crc32(b"Rollback"));
        assert_eq!(&rollback.payload[28..], b"<Rollback/>\0");

        let commit = commit_transaction_request(src, dst, 13, 1, 99, true, 758).unwrap();
        assert_eq!(word(&commit.payload, 4), 7);
        assert_eq!(word(&commit.payload, 20), 12);
        assert_eq!(
            &commit.payload[28..],
            b"<Commit><NewNetworkSyncCode>99</NewNetworkSyncCode><ApOnlineFlag>1</ApOnlineFlag><Source>758</Source></Commit>\0"
        );

        let set_req = set_wlan_base_configuration_request(
            src,
            dst,
            14,
            1,
            &WlanBaseConfigParams {
                wlan_index: 4,
                ssid: "Test&SSID<1>",
                enable: true,
                used_for_cover: true,
                standard: "11ax",
                beacon_type: "11i",
                basic_encryption: "None",
                basic_auth: "None",
                wpa_encryption: "AESEncryption",
                wpa_auth: "PSKAuthentication",
                ieee11i_encryption: "AESEncryption",
                ieee11i_auth: "PSKAuthentication",
                mix_encryption: "TKIPandAESEncryption",
                mix_auth: "PSKAuthentication",
                wep_level: "Disabled",
                wep_key_index: 1,
                key: "Secret&Key",
                up_ssid_inst: 1,
                pmf: 0,
                mng_ssid: 0,
                sync_time: 12345,
                used_for_multilink: false,
            },
        )
        .unwrap();
        assert_eq!(word(&set_req.payload, 4), 0x003f_ffff);
        assert_eq!(word(&set_req.payload, 20), 545);
        assert_eq!(word(&set_req.payload, 24), 332);
        let xml_str = std::str::from_utf8(&set_req.payload[28..set_req.payload.len() - 1]).unwrap();
        assert!(xml_str.contains("<NewSSID>Test&amp;SSID&lt;1&gt;</NewSSID>"));
        assert!(xml_str.contains("<NewKey>Secret&amp;Key</NewKey>"));

        let mut status_payload = vec![0; RPC_HEADER_LEN];
        status_payload[12..16].copy_from_slice(&crc32(b"Commit").to_le_bytes());
        status_payload[24..28].copy_from_slice(&332u32.to_le_bytes());
        status_payload.extend_from_slice(
            b"<Commit><NewErrorCode>0</NewErrorCode><NewErrorDescription>Success</NewErrorDescription></Commit>\0",
        );
        let status_resp = Frame {
            header: Header {
                format: 1,
                sequence: 13,
                source: Address {
                    device: 7,
                    service: 0x408d_63c4,
                },
                destination: src,
                kind: Kind::Response,
            },
            payload: status_payload,
        };
        assert!(is_wifi_action_response(&commit, &status_resp, "Commit"));
        let status = parse_action_status_response(&status_resp).unwrap();
        assert_eq!(status.return_code, 0);
        assert_eq!(status.error_code, Some(0));
        assert_eq!(status.error_description.as_deref(), Some("Success"));

        let mut cfg_payload = vec![0; RPC_HEADER_LEN];
        cfg_payload[12..16].copy_from_slice(&crc32(b"GetWlanConfiguration").to_le_bytes());
        cfg_payload[24..28].copy_from_slice(&548u32.to_le_bytes());
        cfg_payload.extend_from_slice(
            b"<GetWlanConfiguration><NewSSID>MyTest</NewSSID><NewEnable>1</NewEnable><NewCanUsedForCover>1</NewCanUsedForCover><NewUsedForCover>1</NewUsedForCover><NewStandard>11ax</NewStandard><NewBeaconType>11i</NewBeaconType><NewIEEE11iEncryptionModes>AESEncryption</NewIEEE11iEncryptionModes><NewIEEE11iAuthenticationMode>PSKAuthentication</NewIEEE11iAuthenticationMode><NewBSSID>02:00:00:00:00:04</NewBSSID><NewKey>PASS1234</NewKey></GetWlanConfiguration>\0",
        );
        let cfg_resp = Frame {
            header: Header {
                format: 1,
                sequence: 10,
                source: Address {
                    device: 7,
                    service: 0x408d_63c4,
                },
                destination: src,
                kind: Kind::Response,
            },
            payload: cfg_payload,
        };
        assert!(is_wifi_action_response(
            &get_cfg,
            &cfg_resp,
            "GetWlanConfiguration"
        ));
        let parsed_cfg = parse_wlan_configuration_response(&cfg_resp).unwrap();
        assert_eq!(parsed_cfg.ssid_len, Some(6));
        assert!(parsed_cfg.has_bssid);
        assert!(parsed_cfg.has_key);
        assert_eq!(parsed_cfg.enable, Some(true));
        assert_eq!(parsed_cfg.standard.as_deref(), Some("11ax"));
        assert_eq!(parsed_cfg.beacon_type.as_deref(), Some("11i"));
    }

    #[test]
    fn action_status_rejects_missing_empty_or_mismatched_error_code() {
        let empty = test_xml_response_frame_for_action(1, "Commit", 0, "");
        assert!(!parse_action_status_response(&empty)
            .unwrap()
            .is_success("Commit"));

        let missing_code = test_xml_response_frame_for_action(
            1,
            "Commit",
            0,
            "<Commit><NewErrorDescription>Success</NewErrorDescription></Commit>",
        );
        assert!(!parse_action_status_response(&missing_code)
            .unwrap()
            .is_success("Commit"));

        let wrong_root = test_xml_response_frame_for_action(
            1,
            "Commit",
            0,
            "<Start><NewErrorCode>0</NewErrorCode></Start>",
        );
        assert!(!parse_action_status_response(&wrong_root)
            .unwrap()
            .is_success("Commit"));

        let nonzero = test_xml_response_frame_for_action(
            1,
            "Commit",
            0,
            "<Commit><NewErrorCode>104</NewErrorCode></Commit>",
        );
        assert!(!parse_action_status_response(&nonzero)
            .unwrap()
            .is_success("Commit"));

        let valid = test_xml_response_frame_for_action(
            1,
            "Commit",
            0,
            "<Commit><NewErrorCode>0</NewErrorCode></Commit>",
        );
        assert!(parse_action_status_response(&valid)
            .unwrap()
            .is_success("Commit"));
    }

    #[test]
    fn wlan_cfg_digests_preserve_whitespace_unescape_entities_and_validate_service3_procid() {
        let src = Address {
            device: 0x1111_2222,
            service: HG_SERVICE_ID,
        };
        let dst = Address {
            device: 0x3333_4444,
            service: AP_WIFI_SERVICE_ID,
        };
        let req = get_wlan_configuration_request(src, dst, 9, 1, 1).unwrap();
        assert_eq!(req.header.destination.service, AP_WIFI_SERVICE_ID);

        // AP resolves wildcard service=3 to handler ProcID (e.g. 17) in response.header.source.service.
        let xml = "<GetWlanConfiguration><NewEnable>1</NewEnable><NewSSID>  Lab&amp;Guest  </NewSSID><NewKey>p@ss&lt;&gt;word</NewKey><NewStandard>11ax</NewStandard><NewBeaconType>11i</NewBeaconType></GetWlanConfiguration>";
        let resp = test_xml_response_frame(&req, 0, xml);
        assert!(is_wifi_action_response(
            &req,
            &resp,
            GET_WLAN_CONFIGURATION_ACTION
        ));

        let digest_read = parse_wlan_configuration_with_digests(
            &resp,
            |ssid| format!("ssid:{ssid}"),
            |key| format!("key:{key}"),
        )
        .unwrap();
        assert_eq!(digest_read.summary.ssid_len, Some("  Lab&Guest  ".len()));
        assert_eq!(
            digest_read.ssid_digest.as_deref(),
            Some("ssid:  Lab&Guest  ")
        );
        assert_eq!(digest_read.key_digest.as_deref(), Some("key:p@ss<>word"));

        let eph = extract_ephemeral_wlan_credentials(&resp).unwrap();
        assert_eq!(eph.ssid.as_str(), "  Lab&Guest  ");
        assert_eq!(eph.key.as_ref().map(|k| k.as_str()), Some("p@ss<>word"));
    }
}
