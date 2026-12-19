//! Sub-gateway management list shared by all platform ubus handlers.
use crate::{
    controller::service::States,
    pon_engine::{ploam::OnuState, PonEngine},
};
use fttr_api::{
    DeviceSmartLinkStatus, HlListReply, HlQuery, MqttSource, OpticalError, SubGatewayAdapter,
    SubGatewayDevice, SubGatewayListReply,
};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

struct ActiveOnu {
    onu_id: u16,
    model: String,
    online: bool,
}

fn active_onus(engine: &Arc<Mutex<PonEngine>>, services: &States) -> HashMap<String, ActiveOnu> {
    let (Ok(engine), Ok(services)) = (engine.lock(), services.lock()) else {
        return HashMap::new();
    };
    engine
        .active_onus
        .iter()
        .map(|onu| {
            let model = services
                .get(&onu.onu_id)
                .and_then(|service| service.identity.as_ref())
                .and_then(|identity| identity.equipment_id.clone())
                .unwrap_or_else(|| onu.model.clone());
            (
                onu.full_sn_str(),
                ActiveOnu {
                    onu_id: u16::from(onu.onu_id),
                    model,
                    online: onu.state == OnuState::O5Operation,
                },
            )
        })
        .collect()
}

use crate::net_util::now_secs;

/// List manageable sub-gateways (HL202 MQTT + configured HWTC SmartLink).
/// Reads only live runtime/registry state; no SmartLink RPC is issued here.
pub(crate) fn list(engine: &Arc<Mutex<PonEngine>>, services: &States) -> SubGatewayListReply {
    let mut devices: Vec<SubGatewayDevice> = Vec::new();

    #[cfg(feature = "device-hl202")]
    let sources: Vec<MqttSource> = {
        let value = crate::controller::hl202::control_query(HlQuery::List, engine, services);
        match serde_json::from_value::<HlListReply>(value) {
            Ok(HlListReply::List {
                devices: hl_devices,
                sources: hl_sources,
                ..
            }) => {
                for device in hl_devices {
                    devices.push(SubGatewayDevice {
                        optical_sn: device.optical_sn,
                        onu_id: device.onu_id,
                        model: device.model,
                        name: None,
                        adapter: SubGatewayAdapter::Hl202Mqtt,
                        optical_online: device.optical_online,
                        can_execute: device.can_execute,
                        mqtt: device.mqtt,
                        report_revision: device.report_revision,
                        smartlink: None,
                    });
                }
                hl_sources
            }
            Ok(HlListReply::Error { error, .. }) => {
                return SubGatewayListReply::Error {
                    schema_version: 1,
                    error,
                };
            }
            Err(_) => {
                return SubGatewayListReply::Error {
                    schema_version: 1,
                    error: OpticalError {
                        code: "unavailable".into(),
                        message: "sub-gateway list unavailable".into(),
                    },
                };
            }
        }
    };
    #[cfg(not(feature = "device-hl202"))]
    let sources: Vec<MqttSource> = Vec::new();

    let active = active_onus(engine, services);
    let now = now_secs();
    for device in crate::provisioning::controller::smartlink_subgateways() {
        let info = active.get(&device.optical_sn);
        let onu_id = info
            .map(|entry| entry.onu_id)
            .or(device.pinned_onu_id)
            .unwrap_or(0);
        let model = info
            .map(|entry| entry.model.clone())
            .filter(|model| !model.is_empty() && !model.eq_ignore_ascii_case("unknown"))
            .unwrap_or_else(|| "unknown".into());
        let online = info.is_some_and(|entry| entry.online);
        let smartlink = match crate::devices::smartlink_device_view(&device.optical_sn, online, now)
        {
            serde_json::Value::Null => None,
            value => serde_json::from_value::<DeviceSmartLinkStatus>(value).ok(),
        };
        devices.push(SubGatewayDevice {
            optical_sn: device.optical_sn,
            onu_id,
            model,
            name: device.name,
            adapter: SubGatewayAdapter::HwtcSmartlink,
            optical_online: online,
            can_execute: false,
            mqtt: None,
            report_revision: None,
            smartlink,
        });
    }

    devices.sort_by(|left, right| {
        left.onu_id
            .cmp(&right.onu_id)
            .then_with(|| left.optical_sn.cmp(&right.optical_sn))
    });
    SubGatewayListReply::List {
        schema_version: 1,
        devices,
        sources,
    }
}
