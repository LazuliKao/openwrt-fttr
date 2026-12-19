//! Feature-gated SmartLink subsystem and HWTC sub-gateway adapter facade.

pub(crate) fn smartlink_configure(cfg: &crate::provisioning::model::SmartLinkConfig) {
    #[cfg(feature = "smartlink")]
    {
        crate::smartlink::service::configure(cfg);
    }
    #[cfg(not(feature = "smartlink"))]
    {
        let _ = cfg;
    }
}

pub(crate) fn smartlink_update_topology(
    online_onus: &std::collections::BTreeSet<String>,
    source_links: Result<&std::collections::BTreeMap<String, String>, &str>,
    now: u64,
) {
    #[cfg(feature = "smartlink")]
    {
        crate::smartlink::service::global_registry().update_topology(
            online_onus.clone(),
            source_links.map(Clone::clone).map_err(str::to_owned),
            now,
        );
    }
    #[cfg(not(feature = "smartlink"))]
    {
        let _ = (online_onus, source_links, now);
    }
}

pub(crate) fn smartlink_device_view(
    optical_sn: &str,
    optical_online: bool,
    now: u64,
) -> serde_json::Value {
    #[cfg(feature = "smartlink")]
    {
        crate::smartlink::service::device_view(optical_sn, optical_online, now)
    }
    #[cfg(not(feature = "smartlink"))]
    {
        let _ = (optical_sn, optical_online, now);
        serde_json::Value::Null
    }
}

pub(crate) fn smartlink_global_view() -> serde_json::Value {
    #[cfg(feature = "smartlink")]
    {
        crate::smartlink::service::global_view()
    }
    #[cfg(not(feature = "smartlink"))]
    {
        serde_json::Value::Null
    }
}

pub(crate) fn smartlink_upload_cert(
    kind: fttr_api::SmartLinkCertKind,
    data_base64: &str,
) -> fttr_api::SmartLinkCertUploadReply {
    #[cfg(feature = "smartlink")]
    {
        match crate::smartlink::tls::install_uploaded_material(kind, data_base64) {
            Ok((path, bytes)) => fttr_api::SmartLinkCertUploadReply::Uploaded { kind, path, bytes },
            Err(error) => {
                fttr_api::SmartLinkCertUploadReply::Error(fttr_api::CommandError { error })
            }
        }
    }
    #[cfg(not(feature = "smartlink"))]
    {
        let _ = (kind, data_base64);
        fttr_api::SmartLinkCertUploadReply::Error(fttr_api::CommandError {
            error: "SmartLink certificate upload unavailable: build requires smartlink".into(),
        })
    }
}

/// On-demand read-only SmartLink inspection snapshot. Never cached.
pub(crate) fn smartlink_inspect(optical_sn: &str) -> fttr_api::SubGatewaySmartLinkSnapshot {
    #[cfg(all(feature = "device-hwtc", feature = "smartlink"))]
    {
        super::hwtc::subgateway::inspect::query_smartlink(optical_sn)
    }
    #[cfg(not(all(feature = "device-hwtc", feature = "smartlink")))]
    {
        fttr_api::SubGatewaySmartLinkSnapshot {
            sampled_at: crate::net_util::now_secs(),
            optical_sn: optical_sn.to_string(),
            generation: None,
            device_info: None,
            protocol_capability: None,
            device_capability: Vec::new(),
            ethernet_ports: Vec::new(),
            wlan_slots: Vec::new(),
            errors: vec![
                "SmartLink inspection unavailable: build requires device-hwtc and smartlink"
                    .to_string(),
            ],
        }
    }
}

pub(crate) fn smartlink_has_recoverable_tx(optical_sn: &str) -> bool {
    #[cfg(all(feature = "device-hwtc", feature = "smartlink"))]
    {
        super::hwtc::subgateway::provisioning::has_recoverable_tx(optical_sn)
    }
    #[cfg(not(all(feature = "device-hwtc", feature = "smartlink")))]
    {
        let _ = optical_sn;
        false
    }
}

pub(crate) fn smartlink_wlan_modes() -> Vec<&'static str> {
    #[cfg(all(feature = "device-hwtc", feature = "smartlink"))]
    {
        super::hwtc::subgateway::provisioning::SMARTLINK_WLAN_MODES.to_vec()
    }
    #[cfg(not(all(feature = "device-hwtc", feature = "smartlink")))]
    {
        Vec::new()
    }
}

pub(crate) async fn observe_smartlink(
    device: &crate::provisioning::model::Device,
    epoch: u64,
) -> Result<serde_json::Value, crate::provisioning::command::Failure> {
    #[cfg(all(feature = "device-hwtc", feature = "smartlink"))]
    {
        super::hwtc::subgateway::provisioning::observe(device, epoch).await
    }
    #[cfg(not(all(feature = "device-hwtc", feature = "smartlink")))]
    {
        let _ = (device, epoch);
        Err("SmartLink provisioning unavailable: build requires device-hwtc and smartlink".into())
    }
}

pub(crate) async fn recover_smartlink(
    device: crate::provisioning::model::Device,
    apply: bool,
    operation_id: u64,
    epoch: u64,
) -> Result<serde_json::Value, crate::provisioning::command::Failure> {
    #[cfg(all(feature = "device-hwtc", feature = "smartlink"))]
    {
        super::hwtc::subgateway::provisioning::recover_pending(device, apply, operation_id, epoch)
            .await
    }
    #[cfg(not(all(feature = "device-hwtc", feature = "smartlink")))]
    {
        let _ = (device, apply, operation_id, epoch);
        Err("SmartLink provisioning unavailable: build requires device-hwtc and smartlink".into())
    }
}

pub(crate) async fn run_smartlink(
    device: crate::provisioning::model::Device,
    apply: bool,
    full: bool,
    revision: String,
    operation_id: u64,
    epoch: u64,
) -> Result<serde_json::Value, crate::provisioning::command::Failure> {
    #[cfg(all(feature = "device-hwtc", feature = "smartlink"))]
    {
        super::hwtc::subgateway::provisioning::run(
            device,
            apply,
            full,
            revision,
            operation_id,
            epoch,
        )
        .await
    }
    #[cfg(not(all(feature = "device-hwtc", feature = "smartlink")))]
    {
        let _ = (device, apply, full, revision, operation_id, epoch);
        Err("SmartLink provisioning unavailable: build requires device-hwtc and smartlink".into())
    }
}
