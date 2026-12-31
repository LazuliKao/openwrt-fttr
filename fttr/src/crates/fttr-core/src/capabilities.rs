//! Compile-time support; no daemon or device access is required.
use fttr_api::{
    Capabilities, CapabilityFeatures, CapabilityFunctions, CapabilityPages, PlatformOperations,
};

pub fn compiled() -> Capabilities {
    compiled_for_version(env!("CARGO_PKG_VERSION"))
}

pub fn compiled_for_version(version: &'static str) -> Capabilities {
    use crate::platform::adapter::PlatformId;
    let operations = [
        PlatformId::H3cHm2004Du,
        PlatformId::FiberhomeAn4475G2,
        PlatformId::TianyiTyfza1,
        PlatformId::ZteZx279201,
    ]
    .into_iter()
    .filter(|id| crate::platform::is_compiled(*id))
    .map(|id| crate::platform::operations(id, cfg!(feature = "npu")));
    compiled_with_operations_for_version(operations, version)
}

/// Used to verify the offline summary against the live backend registry.
pub fn compiled_with_operations(
    operations: impl IntoIterator<Item = PlatformOperations>,
) -> Capabilities {
    compiled_with_operations_for_version(operations, env!("CARGO_PKG_VERSION"))
}

/// Used by callers that supply their own crate version.
pub fn compiled_with_operations_for_version(
    operations: impl IntoIterator<Item = PlatformOperations>,
    version: &'static str,
) -> Capabilities {
    let acs = cfg!(feature = "acs");
    let mqtt = cfg!(feature = "mqtt");
    let hl202 = cfg!(feature = "device-hl202");
    let hwtc = cfg!(feature = "device-hwtc");
    let smartlink = cfg!(feature = "smartlink");
    let operations: Vec<_> = operations.into_iter().collect();
    let hardware = operations
        .iter()
        .any(|ops| ops.fpga_diagnostics || ops.bosa_diagnostics);
    let optical = operations.iter().any(|ops| ops.optical_control);
    let omci_mib = operations.iter().any(|ops| ops.omci_mib);
    let offload = operations.iter().any(|ops| ops.npu_offload);
    let calibration = operations
        .iter()
        .any(|ops| ops.calibration_profile.is_some());
    Capabilities {
        schema_version: 1,
        version,
        features: CapabilityFeatures {
            acs,
            acs_bridge: cfg!(feature = "acs-bridge"),
            mqtt,
            mqtt_bridge: cfg!(feature = "mqtt-bridge"),
            smartlink,
            npu: cfg!(feature = "npu"),
            device_hl202: hl202,
            device_hwtc: hwtc,
            device_star: cfg!(feature = "device-star"),
            device_zte: cfg!(feature = "device-zte"),
            device_scty: cfg!(feature = "device-scty"),
        },
        functions: CapabilityFunctions {
            optical,
            bridge_offload: offload,
            omci_mib,
            mqtt_telemetry: mqtt,
            hl202_management: hl202 && mqtt,
            smartlink_provisioning: hwtc && smartlink,
            cwmp: acs,
            command_provisioning: (hl202 && mqtt) || (hwtc && smartlink),
        },
        pages: CapabilityPages {
            status: true,
            hardware,
            npu: offload,
            calibration,
            about: true,
            config: acs || (hl202 && mqtt) || (hwtc && smartlink),
            sync: acs || (hl202 && mqtt) || (hwtc && smartlink),
            hl202: (hl202 && mqtt) || (hwtc && smartlink),
        },
        adapters: fttr_api::AdapterCapabilities {
            omci: crate::adapters::omci(),
            bootstrap: crate::adapters::bootstrap(),
            provisioning: crate::adapters::provisioning(),
        },
    }
}

pub fn json() -> String {
    serde_json::to_string_pretty(&compiled()).expect("static capabilities serialize")
}
