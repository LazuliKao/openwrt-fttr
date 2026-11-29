use crate::{ipc::SubDevice, pon_engine::PonEngine};

/// Number of fttr downstream ports actually bridged into br-lan, from the same
/// UCI option bridge setup uses (`fttr.h3c.lan_ports`, 1..=16). Reporting this
/// makes the backend status the single source of truth for topology/UI. An
/// absent or invalid value means "all" (16), preserving stock behaviour.
pub(super) fn reported_switch_port_count() -> u8 {
    const DEFAULT: u8 = 16;
    let Ok(view) = crate::config::load() else {
        return DEFAULT;
    };
    let raw = view.option("h3c", "lan_ports").unwrap_or_default();
    match raw.trim().parse::<u8>() {
        Ok(n) if (1..=16).contains(&n) => n,
        _ => DEFAULT,
    }
}

pub(super) fn snapshot(
    engine: &PonEngine,
    services: &crate::controller::service::States,
    sources: (&[SubDevice], fttr_api::SyncStatusReply),
) -> fttr_api::StatusReply {
    crate::platform::status::snapshot(
        engine,
        services,
        sources,
        crate::platform::status::Hardware {
            switch_port_count: reported_switch_port_count(),
            supports_pinning: true,
            ranging_source: |id| {
                format!(
                    "FMCS directed ranging register 0x{:08x}",
                    0x01010020u32 + 4 * u32::from(id)
                )
            },
            has_pon_mac_fec: true,
            onu_us_fec: std::collections::BTreeMap::new(),
            data_path: super::dataplane::data_path,
            fpga_status: super::firmware::get_fpga_status().to_string(),
            pon_mac: Some(super::pon_mac::snapshot()),
            optical_transceiver: super::fmcs::get_optical_status(),
            npu: Some(crate::npu::status()),
        },
    )
}
