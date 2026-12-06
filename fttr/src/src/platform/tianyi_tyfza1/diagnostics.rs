//! Tianyi TYFZA1 Cane 2.5G FPGA & UX3326S hardware diagnostics.
use super::{
    fpga::{
        is_valid_version, CaneBus, CaneDevice, CaneOlt, FpgaGeneration, REG_ASIC_CHIP_ID,
        REG_DS_GEM_BASE, REG_FPGA_DEVICE, REG_GPON_CTRL, REG_LED_CTRL, REG_MODE, REG_OMCI_MODE,
        REG_PANGO_DBA_BASE, REG_PLOAM_RX_PTR, REG_SLOT_DBA_BASE, REG_SLOT_STATE_BASE,
        REG_TX_DISABLE, REG_US_GEM_BASE, REG_VERSION, REG_XGMAC_CTRL, STATUS_ASIC, STATUS_DONE,
    },
    optical,
};
use crate::platform::{backend::PlatformDiagnostics, diagnostics::BosaCalibrationEvidence};
use fttr_api::{FpgaCounterDescriptor, FpgaDiagnosticRequest, FpgaGrant, FpgaOnu, FpgaSnapshot};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    io,
    path::Path,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

pub(crate) struct Tyfza1Diagnostics;

impl PlatformDiagnostics for Tyfza1Diagnostics {
    fn read_fpga_reg(&self, address: u32) -> io::Result<u32> {
        let mut dev = CaneDevice::open()?;
        dev.read_reg(address)
    }

    fn write_fpga_reg(&self, address: u32, value: u32) -> io::Result<()> {
        let mut dev = CaneDevice::open()?;
        dev.write_reg(address, value)
    }

    fn read_bosa_reg(&self, address: u32) -> io::Result<u32> {
        let reg = u8::try_from(address).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "BOSA register address must be within 0..=0xff",
            )
        })?;
        let mut olt = CaneOlt::new(CaneDevice::open()?);
        optical::ux3326s_read_reg(&mut olt, reg).map(u32::from)
    }

    fn write_bosa_reg(&self, address: u32, value: u32) -> io::Result<()> {
        let reg = u8::try_from(address).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "BOSA register address must be within 0..=0xff",
            )
        })?;
        let val = u8::try_from(value).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "BOSA register value must be within 0..=0xff",
            )
        })?;
        let mut olt = CaneOlt::new(CaneDevice::open()?);
        optical::ux3326s_write_reg(&mut olt, reg, val)
    }

    fn load_bitstream(&self, path: &Path) -> io::Result<()> {
        let mut dev = CaneDevice::open()?;
        let st = dev.status()?;
        if (st.flags & STATUS_ASIC) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "UMM1001M FTTR OLT ASIC does not use an SPI FPGA bitstream",
            ));
        }
        let end = dev.load_bitstream_path(path, true)?;
        if !is_valid_version(end.fpga_version) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "Cane FPGA loaded {} bytes but read invalid version 0x{:08x}",
                    end.bytes_loaded, end.fpga_version
                ),
            ));
        }
        Ok(())
    }

    fn firmware_status(&self) -> String {
        match CaneDevice::open().and_then(|dev| dev.status()) {
            Ok(st) if (st.flags & STATUS_ASIC) != 0 => {
                format!("asic_ready (UMM1001M 0x{:08x})", st.fpga_version)
            }
            Ok(st) if (st.flags & STATUS_DONE) != 0 && is_valid_version(st.fpga_version) => {
                format!("ready (0x{:08x})", st.fpga_version)
            }
            Ok(st) if (st.flags & STATUS_DONE) != 0 => {
                format!("loaded_unverified (0x{:08x})", st.fpga_version)
            }
            Ok(_) => "not_loaded".into(),
            Err(error) => format!("unavailable ({error})"),
        }
    }

    fn fpga_diag(&self, args: &[String]) -> io::Result<()> {
        let mut onu_id = None;
        let mut is_json = false;
        let mut offline = false;
        for arg in args {
            match arg.as_str() {
                "--json" | "-j" => is_json = true,
                "--offline" => offline = true,
                "all" => onu_id = None,
                other => {
                    if let Ok(id) = other.parse::<u8>() {
                        onu_id = Some(id);
                    }
                }
            }
        }
        let req = FpgaDiagnosticRequest { onu_id };
        let snapshot = if offline {
            let mut olt = CaneOlt::new(CaneDevice::open()?);
            read_fpga_snapshot(&req, &mut olt)?
        } else {
            let command = format!("FPGA_DIAG {}", serde_json::to_string(&req)?);
            let response = crate::ipc::send_ipc_command(&command)?;
            let value: serde_json::Value = serde_json::from_str(&response)?;
            if let Some(error) = value.get("error") {
                return Err(io::Error::other(format!("FPGA diagnostic IPC: {error}")));
            }
            serde_json::from_value(value).map_err(io::Error::other)?
        };
        if is_json {
            println!(
                "{}",
                serde_json::to_string_pretty(&snapshot).unwrap_or_default()
            );
        } else {
            let hw_title = if snapshot.limitations.contains("UMM1001M") {
                "UMM1001M 2.5G ASIC"
            } else if snapshot.limitations.contains("Pango") {
                "Pango P2GL 2.5G FPGA"
            } else {
                "Cane 2.5G FPGA"
            };
            println!(
                "{hw_title} Diagnostic (read {} us, slots: {})",
                snapshot.read_duration_us,
                snapshot.onus.len()
            );
            for (k, v) in &snapshot.raw_registers {
                println!("  {k:<18} = 0x{v:08x} ({v})");
            }
            for onu in &snapshot.onus {
                println!(
                    "  slot {:02}: mgmt=0x{:08x} biz=0x{:08x} status_lo=0x{:04x} eqd_lo=0x{:04x}",
                    onu.slot,
                    onu.management.bandwidth_raw,
                    onu.business.bandwidth_raw,
                    onu.lob,
                    onu.bip
                );
            }
        }
        Ok(())
    }

    fn set_optical_tx_enable(&self, enabled: bool) -> io::Result<()> {
        let mut olt = CaneOlt::new(CaneDevice::open()?);
        olt.set_tx_enabled(enabled)?;
        if let Ok(blob) = optical::load_factory_calibration() {
            let _ = optical::sync_laser_tx_state_for(&mut olt, blob.chip_type, blob.i2c_addr, enabled);
        }
        Ok(())
    }

    fn get_optical_tx_enable(&self) -> io::Result<bool> {
        let mut olt = CaneOlt::new(CaneDevice::open()?);
        olt.is_tx_enabled()
    }

    fn calibrate_bosa(&self, source: &Path, offset: u64) -> io::Result<BosaCalibrationEvidence> {
        let blob = optical::load_calibration_file(source, offset)?;
        let mut olt = CaneOlt::new(CaneDevice::open()?);
        olt.set_tx_enabled(false)?;
        let _ = optical::sync_laser_tx_state_for(&mut olt, blob.chip_type, blob.i2c_addr, false);
        let _receipt = optical::program_calibration(&mut olt, &blob, || Ok(()))?;
        Ok(BosaCalibrationEvidence {
            chip_id: blob.chip_type,
            page: 0,
            table_bytes: blob.raw.len(),
        })
    }
}

/// Reads a live Cane 2.5G FPGA register & per-slot snapshot without modifying
/// any clear-on-read counters.
pub(crate) fn read_fpga_snapshot<B: CaneBus>(
    request: &FpgaDiagnosticRequest,
    olt: &mut CaneOlt<B>,
) -> io::Result<FpgaSnapshot> {
    let slots = request.slots()?;
    let started = Instant::now();
    let started_unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;

    let mut raw_registers = BTreeMap::new();
    let generation = olt.detect_generation()?;
    let pango_gen1 = generation == FpgaGeneration::PangoGen1;
    let is_asic = generation == FpgaGeneration::Umm1001mAsic;
    let raw_version = olt.read_reg(REG_VERSION)?;
    let version = if is_asic && !is_valid_version(raw_version) {
        super::fpga::ASIC_CHIP_ID_UMM1001M
    } else {
        raw_version
    };
    raw_registers.insert("fpga_version".into(), version);

    let base_regs = [
        ("fpga_device", REG_FPGA_DEVICE),
        ("fpga_mode", REG_MODE),
        ("tx_disable", REG_TX_DISABLE),
        ("auth_status", 0x0000_005e),
        ("led_ctrl", REG_LED_CTRL),
        ("xgmac_ctrl", REG_XGMAC_CTRL),
        ("omci_mode", REG_OMCI_MODE),
        ("gpon_ctrl", REG_GPON_CTRL),
        ("ploam_rx_ptr", REG_PLOAM_RX_PTR),
    ];
    for (name, addr) in base_regs {
        raw_registers.insert(name.into(), olt.read_reg(addr)?);
    }
    if !pango_gen1 {
        // Cane Gen2 / UMM1001M APB SerDes status window (unmapped on Pango P2GL Gen1).
        for (name, addr) in [
            ("asic_chip_id", REG_ASIC_CHIP_ID),
            ("wtg_serdes_sts", 0x00c0_8008),
            ("pon_serdes_sts", 0x00c0_c5c0),
        ] {
            raw_registers.insert(name.into(), olt.read_reg(addr)?);
        }
    }

    let mut counters = BTreeMap::new();
    let mut counter_descriptors = Vec::new();
    let mut onus = Vec::with_capacity(slots.len());

    for slot in slots {
        let hw_slot = super::fpga::hw_slot_for(generation, slot);
        let st_base = REG_SLOT_STATE_BASE + u32::from(hw_slot) * 4;
        let up_st = olt.read_reg(st_base + 3)?;
        let eqd = olt.read_reg(st_base + 2)?;
        let (mgmt_raw, biz_raw) = if pango_gen1 {
            let dba_base = REG_PANGO_DBA_BASE + u32::from(hw_slot) * 2;
            (olt.read_reg(dba_base)?, olt.read_reg(dba_base + 1)?)
        } else {
            let dba_base = REG_SLOT_DBA_BASE + (u32::from(hw_slot) << 5);
            (olt.read_reg(dba_base)?, olt.read_reg(dba_base + 4)?)
        };
        let (ds_gem, us_gem) = olt.read_slot_gem_diag(slot)?;

        let ds_key = format!("slot_{slot:02}_ds_gem");
        let us_key = format!("slot_{slot:02}_us_gem");
        let ds_addr = format!("0x{:08x}", REG_DS_GEM_BASE + u32::from(hw_slot));
        let us_addr = format!("0x{:08x}", REG_US_GEM_BASE + u32::from(hw_slot));
        counters.insert(ds_key.clone(), ds_gem);
        counters.insert(us_key.clone(), us_gem);
        raw_registers.insert(ds_addr.clone(), ds_gem);
        raw_registers.insert(us_addr.clone(), us_gem);
        counter_descriptors.push(FpgaCounterDescriptor {
            key: ds_key,
            label: format!("Slot {slot} DS GEM"),
            group: "gem".into(),
            address: ds_addr,
            width_bits: 32,
            scope: format!("slot:{slot}"),
        });
        counter_descriptors.push(FpgaCounterDescriptor {
            key: us_key,
            label: format!("Slot {slot} US GEM"),
            group: "gem".into(),
            address: us_addr,
            width_bits: 32,
            scope: format!("slot:{slot}"),
        });

        let status_word = if pango_gen1 || is_asic {
            ((up_st >> 16) & 0xffff) as u16
        } else {
            (up_st & 0xffff) as u16
        };
        onus.push(FpgaOnu {
            slot,
            generation: None,
            lob: status_word,
            bip: (eqd & 0xffff) as u16,
            management: FpgaGrant {
                bandwidth_raw: mgmt_raw,
                control_raw: up_st,
                enabled_bit28: mgmt_raw != 0,
                bandwidth: mgmt_raw & 0x000f_ffff,
                weight: 0,
            },
            business: FpgaGrant {
                bandwidth_raw: biz_raw,
                control_raw: ds_gem,
                enabled_bit28: biz_raw != 0,
                bandwidth: biz_raw & 0x000f_ffff,
                weight: 0,
            },
        });
    }

    let gpon_ctrl = *raw_registers.get("gpon_ctrl").unwrap_or(&0);
    let source_sha256 = format!("{:x}", Sha256::digest(version.to_be_bytes()));
    let main_bandwidth_enabled = if pango_gen1 {
        (gpon_ctrl & 0x3) == 0x3
    } else {
        (gpon_ctrl & 0x4) != 0
    };
    let limitations = match generation {
        FpgaGeneration::PangoGen1 => {
            "Pango P2GL Gen1 FPGA direct/indirect MDIO snapshot; lob holds slot status high 16 bits and bip holds EqD low 16 bits"
        }
        FpgaGeneration::Umm1001mAsic => {
            "UMM1001M FTTR OLT ASIC direct/indirect MDIO snapshot; lob holds slot status high 16 bits and bip holds EqD low 16 bits"
        }
        FpgaGeneration::CaneGen2 => {
            "Cane 2.5G Gen2 FPGA direct/indirect MDIO snapshot; lob holds slot status low 16 bits and bip holds EqD low 16 bits"
        }
    };

    Ok(FpgaSnapshot {
        schema_version: 2,
        source_sha256,
        limitations: limitations.into(),
        started_unix_ms,
        read_duration_us: started.elapsed().as_micros() as u64,
        started_monotonic_ms: None,
        daemon_instance: None,
        hardware_epoch: Some(format!("0x{version:08x}")),
        main_bandwidth_raw: gpon_ctrl,
        main_bandwidth_enabled,
        onus,
        counters,
        counter_descriptors,
        raw_registers,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::tianyi_tyfza1::fpga::tests::MockCaneBus;

    #[test]
    fn fpga_snapshot_reads_cane_registers_and_slot_entries() {
        let mut bus = MockCaneBus::new_ready();
        bus.regs.insert(REG_GPON_CTRL, 5);
        bus.regs.insert(REG_SLOT_STATE_BASE + 3, 3);
        bus.regs.insert(REG_SLOT_DBA_BASE, 0x003c_003c);
        bus.regs.insert(REG_SLOT_DBA_BASE + 4, 0x0000_4bf0);
        bus.regs.insert(REG_DS_GEM_BASE, 0x100);
        bus.regs.insert(REG_US_GEM_BASE, 0x200);

        let mut olt = CaneOlt::new(bus);
        let snap = read_fpga_snapshot(&FpgaDiagnosticRequest { onu_id: Some(0) }, &mut olt).unwrap();
        assert_eq!(snap.schema_version, 2);
        assert!(snap.main_bandwidth_enabled);
        assert_eq!(snap.onus.len(), 1);
        assert_eq!(snap.onus[0].management.bandwidth_raw, 0x003c_003c);
        assert_eq!(snap.onus[0].business.bandwidth_raw, 0x0000_4bf0);
        assert_eq!(snap.counters.get("slot_00_ds_gem"), Some(&0x100));
        assert_eq!(snap.counters.get("slot_00_us_gem"), Some(&0x200));
    }

    #[test]
    fn fpga_snapshot_handles_pango_gen1_without_cane_apb_reads() {
        let mut bus = MockCaneBus::new_ready();
        bus.regs.insert(REG_VERSION, 0x2309_1441);
        bus.regs.insert(REG_GPON_CTRL, 0x3);
        let hw_slot = super::super::fpga::hw_slot_for(
            super::super::fpga::FpgaGeneration::PangoGen1,
            0,
        );
        bus.regs
            .insert(REG_SLOT_STATE_BASE + u32::from(hw_slot) * 4 + 3, 0xc03f_0000);
        bus.regs
            .insert(REG_SLOT_STATE_BASE + u32::from(hw_slot) * 4 + 2, 0x0953);
        bus.regs
            .insert(REG_PANGO_DBA_BASE + u32::from(hw_slot) * 2, 0x0010);
        bus.regs
            .insert(REG_PANGO_DBA_BASE + u32::from(hw_slot) * 2 + 1, 0x0200);

        let mut olt = CaneOlt::new(bus);
        let snap =
            read_fpga_snapshot(&FpgaDiagnosticRequest { onu_id: Some(0) }, &mut olt).unwrap();
        assert!(snap.main_bandwidth_enabled);
        assert!(snap.limitations.contains("Pango P2GL Gen1"));
        assert!(!snap.raw_registers.contains_key("wtg_serdes_sts"));
        assert!(!snap.raw_registers.contains_key("pon_serdes_sts"));
        assert_eq!(snap.onus[0].lob, 0xc03f);
        assert_eq!(snap.onus[0].bip, 0x0953);
    }

    #[test]
    fn fpga_snapshot_reads_umm1001m_asic_registers_and_high_status_bits() {
        let mut bus = MockCaneBus::default();
        bus.regs.insert(REG_ASIC_CHIP_ID, 0xa000_9690);
        bus.regs.insert(REG_GPON_CTRL, 0x4);
        bus.regs.insert(REG_SLOT_STATE_BASE + 3, 0x4008_0000); // O5 active
        bus.regs.insert(REG_SLOT_STATE_BASE + 2, 0x0555);
        bus.regs.insert(REG_SLOT_DBA_BASE, 0x003c_003c);
        bus.regs.insert(REG_SLOT_DBA_BASE + 4, 0x0000_4bf0);

        let mut olt = CaneOlt::new(bus);
        let snap =
            read_fpga_snapshot(&FpgaDiagnosticRequest { onu_id: Some(0) }, &mut olt).unwrap();
        assert!(snap.main_bandwidth_enabled);
        assert!(snap.limitations.contains("UMM1001M"));
        assert_eq!(snap.raw_registers.get("asic_chip_id"), Some(&0xa000_9690));
        assert_eq!(snap.onus[0].lob, 0x4008);
        assert_eq!(snap.onus[0].bip, 0x0555);
        assert_eq!(snap.onus[0].management.bandwidth_raw, 0x003c_003c);
        assert_eq!(snap.onus[0].business.bandwidth_raw, 0x0000_4bf0);
    }
}
