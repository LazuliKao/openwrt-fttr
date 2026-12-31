// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

use super::context::PlatformContext;
pub(crate) use fttr_core::platform::is_compiled;
use fttr_core::platform::{
    adapter::{IdentificationStatus, PlatformImplementation},
    descriptors,
};
pub use fttr_core::platform::{
    detect, detect_diagnostics, identify_diagnostics_from_values, identify_from_values,
    SelectionError,
};

/// Read-only build/runtime summary for support diagnostics.
pub fn report_json() -> String {
    let platforms = descriptors()
        .into_iter()
        .map(|descriptor| {
            serde_json::json!({
                "id": descriptor.id.as_str(),
                "vendor": descriptor.vendor,
                "model": descriptor.model,
                "compiled": is_compiled(descriptor.id),
                "identification": match descriptor.identification {
                    IdentificationStatus::Verified => "verified",
                    IdentificationStatus::PendingHardwareEvidence => "pending-hardware-evidence",
                },
                "implementation": match descriptor.implementation {
                    PlatformImplementation::Runtime => "runtime",
                    PlatformImplementation::DiagnosticsOnly => "diagnostics-only",
                    PlatformImplementation::CompileableStub => "stub",
                },
            })
        })
        .collect::<Vec<_>>();
    let selected = PlatformContext::detect();
    let diagnostic = detect_diagnostics();
    serde_json::json!({
        "schema_version": 1,
        "platforms": platforms,
        "selected_platform": selected.as_ref().ok().map(|platform| platform.id().as_str()),
        "selection_ready": selected.is_ok(),
        "diagnostic_platform": diagnostic.as_ref().ok().map(|id| id.as_str()),
        "diagnostic_selection_ready": diagnostic.is_ok(),
        "runtime_ready": false,
        "hardware_ready": null,
        "selection_error": selected.err().map(|error| error.to_string()),
    })
    .to_string()
}

pub fn run() -> Result<(), SelectionError> {
    run_selected(PlatformContext::detect()?)
}

pub fn run_selected(platform: PlatformContext) -> Result<(), SelectionError> {
    crate::runtime::clear_restart_marker();
    platform.backend().run(platform)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::adapter::PlatformId;

    #[test]
    fn fiberhome_identity_has_matching_runtime_backend() {
        assert_eq!(
            PlatformContext::resolve(PlatformId::FiberhomeAn4475G2).is_ok(),
            cfg!(feature = "platform-fiberhome-an4475-g2")
        );
    }

    #[cfg(feature = "npu")]
    #[test]
    fn offline_npu_selection_matches_fresh_runtime_resources() {
        for id in [PlatformId::H3cHm2004Du, PlatformId::FiberhomeAn4475G2] {
            let expected = PlatformContext::resolve(id).ok().and_then(|platform| {
                fttr_core::npu_admission::admission_model_for(id)
                    .map(|model| (model, platform.resources().onu_ids.len()))
            });
            assert_eq!(fttr_core::npu_admission::offline_platform(id), expected);
        }
        assert_eq!(
            fttr_core::npu_admission::offline_platform(PlatformId::TianyiTyfza1),
            None
        );
    }

    #[test]
    fn info_report_contains_only_platform_metadata_and_readiness() {
        let report: serde_json::Value = serde_json::from_str(&report_json()).unwrap();
        assert_eq!(report["schema_version"], 1);
        assert_eq!(report["platforms"].as_array().unwrap().len(), 4);
        assert!(report["runtime_ready"].is_boolean());
        assert!(report.get("serial_number").is_none());
    }
}
