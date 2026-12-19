//! On-demand, read-only SmartLink inspection for sub-gateway management.
//!
//! Every call issues fresh XML RPC requests against the active SmartLink
//! session and returns an ephemeral snapshot. Nothing is cached in process
//! memory or persisted.
use crate::smartlink::{
    framing::Address,
    rpc::{
        call_get_all_wlan_basic_cfg, call_get_device_info, get_device_capability_request,
        get_protocol_capability_request, get_slave_ethernet_config_inst_request,
        get_slave_ethernet_config_request, parse_protocol_capability_response,
        parse_simple_xml_response, parse_slave_ethernet_config_inst_response,
        parse_slave_ethernet_config_response, SmartLinkRpc,
    },
    service::{global_registry, now_secs, RegistryRpcClient},
};
use fttr_api::{
    SubGatewayCapabilityField, SubGatewayDeviceInfo, SubGatewayEthernetPort,
    SubGatewayProtocolCapability, SubGatewaySmartLinkSnapshot, SubGatewayWlanSlot,
};

const CALLER_ID: u32 = 1;
const MAX_ETHERNET_PORTS: usize = 8;
const MAX_CAPABILITY_FIELDS: usize = 64;
const MAX_LEAF_TAGS: usize = 64;

fn safe_capability_field(name: &str, value: &str) -> bool {
    if value.is_empty() || value.len() > 512 {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    if lower == "errorcode"
        || lower == "newerrorcode"
        || lower == "errordescription"
        || lower == "newerrordescription"
    {
        return false;
    }
    if lower.contains("serial")
        || lower.contains("password")
        || lower.contains("passphrase")
        || lower.contains("key")
        || lower.contains("mac")
    {
        return false;
    }
    if lower.contains("ssid") && !lower.contains("number") {
        return false;
    }
    true
}

/// Collect a fresh SmartLink snapshot for `optical_sn` from the currently
/// associated session. Any missing session or failing RPC is reported in
/// `errors`; partial results remain usable.
pub(crate) fn query_smartlink(optical_sn: &str) -> SubGatewaySmartLinkSnapshot {
    let sampled_at = now_secs();
    let mut snapshot = SubGatewaySmartLinkSnapshot {
        sampled_at,
        optical_sn: optical_sn.to_string(),
        generation: None,
        device_info: None,
        protocol_capability: None,
        device_capability: Vec::new(),
        ethernet_ports: Vec::new(),
        wlan_slots: Vec::new(),
        errors: Vec::new(),
    };
    let mut client =
        match RegistryRpcClient::bind_optical(global_registry().clone(), optical_sn, sampled_at) {
            Ok(client) => client,
            Err(error) => {
                snapshot
                    .errors
                    .push(format!("SmartLink session unavailable: {error}"));
                return snapshot;
            }
        };
    snapshot.generation = Some(client.generation());
    let src = client.src;
    let dst = client.dst;
    query_with_rpc(&mut client, src, dst, &mut snapshot);
    snapshot
}

pub(crate) fn query_with_rpc<R: SmartLinkRpc>(
    rpc: &mut R,
    src: Address,
    dst: Address,
    out: &mut SubGatewaySmartLinkSnapshot,
) {
    let mut seq = 1u32;

    match call_get_device_info(rpc, src, dst, &mut seq, CALLER_ID) {
        Ok(info) => {
            out.device_info = Some(SubGatewayDeviceInfo {
                sync_code: info.sync_code,
                non_wifi_sync_code: info.non_wifi_sync_code,
                protocol_version: info.protocol_version,
                uptime_seconds: info.uptime,
                update_cert_cap: info.update_cert_cap,
                wifi_bands: info.wifi_bands,
                standard_capability: info.standard_capability,
                leaf_tags: info.leaf_tags.into_iter().take(MAX_LEAF_TAGS).collect(),
            });
        }
        Err(error) => out.errors.push(error),
    }

    // GetProtocolCapability (UDM app).
    match get_protocol_capability_request(src, dst, seq, CALLER_ID)
        .and_then(|request| rpc.call(request, "GetProtocolCapability"))
    {
        Ok(response) => match parse_protocol_capability_response(&response) {
            Ok(capability) if capability.return_code == 0 => {
                out.protocol_capability = Some(SubGatewayProtocolCapability {
                    supported_actions: capability.supported_actions,
                    supported_events: capability.supported_events,
                });
            }
            Ok(capability) => out.errors.push(format!(
                "GetProtocolCapability returned error {}",
                capability.return_code
            )),
            Err(error) => out
                .errors
                .push(format!("invalid GetProtocolCapability response: {error}")),
        },
        Err(error) => out
            .errors
            .push(format!("GetProtocolCapability failed: {error}")),
    }
    seq += 1;

    // GetDeviceCapability (Wi-Fi app): generic non-identifying capability fields.
    match get_device_capability_request(src, dst, seq, CALLER_ID)
        .and_then(|request| rpc.call(request, "GetDeviceCapability"))
    {
        Ok(response) => match parse_simple_xml_response(&response) {
            Ok(parsed) if parsed.return_code == 0 => {
                out.device_capability = parsed
                    .fields
                    .into_iter()
                    .filter(|field| safe_capability_field(&field.name, &field.value))
                    .take(MAX_CAPABILITY_FIELDS)
                    .map(|field| SubGatewayCapabilityField {
                        name: field.name,
                        value: field.value,
                    })
                    .collect();
            }
            Ok(parsed) => out.errors.push(format!(
                "GetDeviceCapability returned error {}",
                parsed.return_code
            )),
            Err(error) => out
                .errors
                .push(format!("invalid GetDeviceCapability response: {error}")),
        },
        Err(error) => out
            .errors
            .push(format!("GetDeviceCapability failed: {error}")),
    }
    seq += 1;

    // GetSlaveEthernetConfigInst -> GetSlaveEthernetConfig per port.
    let mut port_error = false;
    match get_slave_ethernet_config_inst_request(src, dst, seq, CALLER_ID)
        .and_then(|request| rpc.call(request, "GetSlaveEthernetConfigInst"))
    {
        Ok(response) => match parse_slave_ethernet_config_inst_response(&response) {
            Ok(parsed) if parsed.return_code == 0 => {
                let instances: Vec<u32> = parsed
                    .instances
                    .into_iter()
                    .take(MAX_ETHERNET_PORTS)
                    .collect();
                for port_id in instances {
                    match get_slave_ethernet_config_request(src, dst, seq, CALLER_ID, port_id)
                        .and_then(|request| rpc.call(request, "GetSlaveEthernetConfig"))
                    {
                        Ok(response) => match parse_slave_ethernet_config_response(&response) {
                            Ok(port) if port.return_code == 0 => {
                                out.ethernet_ports.push(SubGatewayEthernetPort {
                                    port_id,
                                    enabled: port.enabled,
                                    status: port.status,
                                    mac: port.mac,
                                    if_name: port.if_name,
                                    max_bit_rate: port.max_bit_rate,
                                    bit_rate: port.bit_rate,
                                    duplex_mode: port.duplex_mode,
                                    bytes_sent: port.bytes_sent,
                                    bytes_received: port.bytes_received,
                                    packets_sent: port.packets_sent,
                                    packets_received: port.packets_received,
                                });
                            }
                            Ok(port) => {
                                port_error = true;
                                out.errors.push(format!(
                                    "GetSlaveEthernetConfig({port_id}) returned error {}",
                                    port.return_code
                                ));
                            }
                            Err(error) => {
                                port_error = true;
                                out.errors.push(format!(
                                    "invalid GetSlaveEthernetConfig({port_id}) response: {error}"
                                ));
                            }
                        },
                        Err(error) => {
                            port_error = true;
                            out.errors
                                .push(format!("GetSlaveEthernetConfig({port_id}) failed: {error}"));
                        }
                    }
                    seq += 1;
                }
                if out.ethernet_ports.is_empty() && !port_error {
                    out.errors
                        .push("GetSlaveEthernetConfigInst reported no ethernet ports".to_string());
                }
            }
            Ok(parsed) => out.errors.push(format!(
                "GetSlaveEthernetConfigInst returned error {}",
                parsed.return_code
            )),
            Err(error) => out.errors.push(format!(
                "invalid GetSlaveEthernetConfigInst response: {error}"
            )),
        },
        Err(error) => out
            .errors
            .push(format!("GetSlaveEthernetConfigInst failed: {error}")),
    }
    seq += 1;

    match call_get_all_wlan_basic_cfg(rpc, src, dst, &mut seq, CALLER_ID) {
        Ok(basic) => {
            out.wlan_slots = basic
                .entries
                .into_iter()
                .map(|entry| SubGatewayWlanSlot {
                    wl_inst: entry.wl_inst,
                    status: entry.status,
                    ssid_length: entry.ssid_len,
                    has_bssid: entry.has_bssid,
                })
                .collect();
        }
        Err(error) => out.errors.push(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::smartlink::{
        framing::Frame,
        rpc::{test_xml_response_frame, AP_WIFI_SERVICE_ID},
    };
    use std::io;

    struct FakeRpc {
        calls: Vec<String>,
        fail_action: Option<&'static str>,
    }

    impl SmartLinkRpc for FakeRpc {
        fn call(&mut self, req: Frame, action: &str) -> io::Result<Frame> {
            self.calls.push(action.to_string());
            if self.fail_action == Some(action) {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "injected timeout"));
            }
            let xml = match action {
                "GetDeviceInfo" => "<GetDeviceInfo><NewNetworkSyncCode>4</NewNetworkSyncCode><GetNonWifiSyncCode>7</GetNonWifiSyncCode><NewProtocolVersion>2</NewProtocolVersion><NewUpTime>3600</NewUpTime><NewUpdateCertCap>1</NewUpdateCertCap><NewWiFiBands>2.4G,5G</NewWiFiBands><NewStandardCapability>11ax</NewStandardCapability><NewSerialNumber>SECRET</NewSerialNumber><NewLanMac>02:00:00:00:00:01</NewLanMac></GetDeviceInfo>",
                "GetProtocolCapability" => "<GetProtocolCapability><SupportedActions>SetWifiLink, SetISPExtend</SupportedActions><SupportedEvents>DeviceUpdate</SupportedEvents></GetProtocolCapability>",
                "GetDeviceCapability" => "<GetDeviceCapability><NewSupportedRFBand>2.4G,5G</NewSupportedRFBand><NewSupportedSSIDNumber>8</NewSupportedSSIDNumber><NewSupportedProtocols>3</NewSupportedProtocols><NewLanMac>02:00:00:00:00:01</NewLanMac></GetDeviceCapability>",
                "GetSlaveEthernetConfigInst" => "<GetSlaveEthernetConfigInst><InstNum>2</InstNum><InstId1>1</InstId1><InstId2>2</InstId2></GetSlaveEthernetConfigInst>",
                "GetSlaveEthernetConfig" => {
                    let payload = String::from_utf8_lossy(&req.payload);
                    if payload.contains("<PortId>1</PortId>") {
                        "<GetSlaveEthernetConfig><Enable>1</Enable><Status>Up</Status><Mac>02:00:00:00:00:11</Mac><IfName>eth0:1</IfName><MaxBitRate>1000</MaxBitRate><BitRate>100</BitRate><DuplexMode>Full</DuplexMode><ByteSent>12345678901234567890</ByteSent><ByteRecv>2048</ByteRecv><PktSent>10</PktSent><PktRecv>20</PktRecv></GetSlaveEthernetConfig>"
                    } else {
                        "<GetSlaveEthernetConfig><Enable>0</Enable><Status>Down</Status><IfName>eth0:2</IfName><ByteSent>0</ByteSent><ByteRecv>0</ByteRecv><PktSent>0</PktSent><PktRecv>0</PktRecv></GetSlaveEthernetConfig>"
                    }
                }
                "GetAllWlanBasicCfg" => "<GetAllWlanBasicCfg><AllWlanBasicPara NumberOfInstances=\"2\"><AllWlanBasicParaInstance1 Ssid=\"A\" Bssid=\"02:00:00:00:00:04\" Status=\"Up\" WlInst=\"1\"/><AllWlanBasicParaInstance2 Status=\"Disabled\" WlInst=\"5\"/></AllWlanBasicPara></GetAllWlanBasicCfg>",
                other => panic!("unexpected action {other}"),
            };
            Ok(test_xml_response_frame(&req, 0, xml))
        }
    }

    fn snapshot_stub() -> SubGatewaySmartLinkSnapshot {
        SubGatewaySmartLinkSnapshot {
            sampled_at: 1,
            optical_sn: "TEST00000000".into(),
            generation: Some(1),
            device_info: None,
            protocol_capability: None,
            device_capability: Vec::new(),
            ethernet_ports: Vec::new(),
            wlan_slots: Vec::new(),
            errors: Vec::new(),
        }
    }

    #[test]
    fn on_demand_snapshot_collects_capabilities_traffic_and_wlan_without_secrets() {
        let src = Address {
            device: 1,
            service: 1,
        };
        let dst = Address {
            device: 2,
            service: AP_WIFI_SERVICE_ID,
        };
        let mut rpc = FakeRpc {
            calls: Vec::new(),
            fail_action: None,
        };
        let mut out = snapshot_stub();
        query_with_rpc(&mut rpc, src, dst, &mut out);
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        assert_eq!(
            rpc.calls,
            vec![
                "GetDeviceInfo",
                "GetProtocolCapability",
                "GetDeviceCapability",
                "GetSlaveEthernetConfigInst",
                "GetSlaveEthernetConfig",
                "GetSlaveEthernetConfig",
                "GetAllWlanBasicCfg"
            ]
        );
        let info = out.device_info.expect("device info");
        assert_eq!(info.sync_code, Some(4));
        assert_eq!(info.wifi_bands.as_deref(), Some("2.4G,5G"));
        let protocol = out.protocol_capability.expect("protocol capability");
        assert_eq!(
            protocol.supported_actions,
            vec!["SetWifiLink", "SetISPExtend"]
        );
        assert_eq!(protocol.supported_events, vec!["DeviceUpdate"]);
        let names: Vec<&str> = out
            .device_capability
            .iter()
            .map(|field| field.name.as_str())
            .collect();
        assert!(names.contains(&"NewSupportedSSIDNumber"));
        assert!(!names.contains(&"NewLanMac"));
        assert_eq!(out.ethernet_ports.len(), 2);
        let first = &out.ethernet_ports[0];
        assert_eq!(first.port_id, 1);
        assert_eq!(first.enabled, Some(true));
        assert_eq!(first.status.as_deref(), Some("Up"));
        assert_eq!(first.bytes_sent.as_deref(), Some("12345678901234567890"));
        assert_eq!(first.bytes_received.as_deref(), Some("2048"));
        assert_eq!(first.bit_rate, Some(100));
        assert_eq!(out.ethernet_ports[1].enabled, Some(false));
        assert_eq!(out.wlan_slots.len(), 2);
        assert_eq!(out.wlan_slots[0].wl_inst, Some(1));
        assert_eq!(out.wlan_slots[0].status.as_deref(), Some("Up"));
        assert_eq!(out.wlan_slots[1].status.as_deref(), Some("Disabled"));
    }

    #[test]
    fn failing_section_is_reported_without_dropping_other_sections() {
        let src = Address {
            device: 1,
            service: 1,
        };
        let dst = Address {
            device: 2,
            service: AP_WIFI_SERVICE_ID,
        };
        let mut rpc = FakeRpc {
            calls: Vec::new(),
            fail_action: Some("GetDeviceCapability"),
        };
        let mut out = snapshot_stub();
        query_with_rpc(&mut rpc, src, dst, &mut out);
        assert!(out
            .errors
            .iter()
            .any(|error| error.contains("GetDeviceCapability failed")));
        assert!(out.device_info.is_some());
        assert!(out.protocol_capability.is_some());
        assert_eq!(out.ethernet_ports.len(), 2);
        assert_eq!(out.wlan_slots.len(), 2);
    }
}
