// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! ZWRT userspace hardware backend over `/dev/peripheral` and `mini-olt`.
//!
//! The kernel owns PON SerDes power and the laser lease. GPON receiver
//! configuration, the scheduler and discovery share the repository's FPP
//! implementation. The kernel does not fence ordinary writes by lease owner.

use super::rx::ZwrtRxDispatcher;
use crate::{
    platform::zte_zx279201::{
        driver::PonHardware,
        fpp::{self, FppRegIo},
        profile::{self, LinkProfile, PonMode, Rx, Serdes},
        ONU_COUNT,
    },
    pon_engine::omci::session::OmciTransport,
};
use fttr_core::{
    platform::zx279201::Board,
    zwrt::{
        PeripheralDevice, DEVICE_PATH, GPIO_UX3326_RST_N_BIT, REG_CHIP_ID, REG_GPIO_OUT,
        REG_INNER_LINK, REG_MINIOLT_TX_DIS, REG_PON_SERDES_PLL, REG_PON_SERDES_RATE, REG_TOP,
    },
};
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

const LASER_LEASE_MS: u32 = 30_000;
const LASER_LEASE_RENEW_MARGIN: Duration = Duration::from_secs(5);
const TPID_REGISTERS: [u32; 4] = [0x050002, 0x050003, 0x050005, 0x050006];

fn admit_link_profile(board: Board, chip_id: u32) -> io::Result<&'static LinkProfile> {
    let profile = profile::resolve(board, chip_id, PonMode::Gpon)?;
    // Qualify additional receiver/SerDes pairs independently before opening
    // them in the ZWRT runtime. The register snapshot is scoped to this pair.
    if (profile.rx, profile.serdes) != (Rx::Av5Ffff, Serdes::FfffNative) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("ZWRT has no qualified startup path for {}", profile.name),
        ));
    }
    Ok(profile)
}

fn verify_native_rate(rate: u32) -> io::Result<()> {
    let compatible = fpp::GPON_SERDES_FFFF_PROFILE
        .iter()
        .any(|&(addr, value)| addr == REG_PON_SERDES_RATE && value == rate);
    if !compatible {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("ZWRT kernel selected an unqualified SerDes rate word {rate:#010x}"),
        ));
    }
    Ok(())
}

struct ZwrtDevice {
    device: PeripheralDevice,
    chip_id: u32,
}

impl FppRegIo for ZwrtDevice {
    fn reg_read(&self, addr: u32) -> io::Result<u32> {
        self.device.read_reg(addr)
    }

    fn reg_write(&self, addr: u32, value: u32) -> io::Result<()> {
        self.device.write_reg(addr, value)?;
        // Confirm the SPI read path remains usable after a write. In particular,
        // an all-ones chip ID alone cannot distinguish a valid board from a bus fault.
        let current = validate_chip_id(self)?;
        if current != self.chip_id {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "ZWRT chip ID changed after register {addr:#08x} write: {:#010x} -> {current:#010x}",
                    self.chip_id
                ),
            ));
        }
        Ok(())
    }

    fn with_register_transaction<T>(&self, run: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        // All callers hold `ZwrtHardware.inner`; this boundary intentionally
        // relies on that mutex so compound indirect transactions stay ordered.
        run()
    }
}

#[derive(Clone, Copy, Debug)]
struct ZwrtSavedMac {
    dtx_tx_cfg: u32,
    dtx_psync_cfg: u32,
    giant_frame_en: u32,
    rogue_cfg0: u32,
    xgpon_sel: u32,
    tpid: [u32; TPID_REGISTERS.len()],
    urx_trdis: u32,
    urx_rxcfg: u32,
    urx_del_cfg0: u32,
    urx_win_cfg: u32,
    urx_ponrst: u32,
    urx_hunt_time: u32,
    desp_in_fifo_gap: u32,
    mopc_en: u32,
    dba_ploam_ctrl: u32,
    dba_tmctrl: u32,
    dba_state: fpp::DbaMapState,
    tcont_sn: u32,
    rsmcon: u32,
    dba_cpu_ctrl: u32,
}

impl ZwrtSavedMac {
    fn capture(dev: &impl FppRegIo) -> io::Result<Self> {
        let mut tpid = [0; TPID_REGISTERS.len()];
        for (value, reg) in tpid.iter_mut().zip(TPID_REGISTERS) {
            *value = dev.reg_read(reg)?;
        }
        Ok(Self {
            dtx_tx_cfg: dev.reg_read(fpp::REG_DTX_TX_CFG)?,
            dtx_psync_cfg: dev.reg_read(fpp::REG_DTX_PSYNC_CFG)?,
            giant_frame_en: dev.reg_read(fpp::REG_GIANT_FRAME_EN)?,
            rogue_cfg0: dev.reg_read(fpp::REG_ROGUE_CFG0)?,
            xgpon_sel: dev.reg_read(fpp::REG_GREG_XGPON_SEL)?,
            tpid,
            urx_trdis: dev.reg_read(fpp::REG_URX_TRDIS)?,
            urx_rxcfg: dev.reg_read(fpp::REG_URX_RXCFG)?,
            urx_del_cfg0: dev.reg_read(fpp::REG_URX_DEL_CFG0)?,
            urx_win_cfg: dev.reg_read(fpp::REG_URX_WIN_CFG)?,
            urx_ponrst: dev.reg_read(fpp::REG_URX_PONRST)?,
            urx_hunt_time: dev.reg_read(fpp::REG_URX_HUNT_TIME)?,
            desp_in_fifo_gap: dev.reg_read(fpp::REG_DESP_IN_FIFO_GAP)?,
            mopc_en: dev.reg_read(fpp::REG_MOPC_EN)?,
            dba_ploam_ctrl: dev.reg_read(fpp::REG_DBA_PLOAM_CTRL)?,
            dba_tmctrl: dev.reg_read(fpp::REG_DBA_TMCTRL)?,
            dba_state: fpp::dba_map_state(dev)?,
            tcont_sn: fpp::urx_ind_read(dev, fpp::URX_TCONT_MEM_ID, fpp::GPON_ALLOC_ID_SN.into())?,
            rsmcon: dev.reg_read(fpp::REG_RSMCON_0_G_FPP)?,
            dba_cpu_ctrl: dev.reg_read(fpp::REG_DBA_CPU_CTRL)?,
        })
    }

    fn restore_checked(&self, dev: &impl FppRegIo) -> io::Result<()> {
        let mut errors = Vec::new();
        let mut step = |label: &str, result: io::Result<()>| {
            if let Err(error) = result {
                errors.push(format!("{label}: {error}"));
            }
        };
        // The caller parks TX and verifies its lease before restoring.
        step("dba_cbae_off", fpp::dba_set_cbae(dev, false));
        step("dba_cpu_ctrl", dev.reg_write(fpp::REG_DBA_CPU_CTRL, 0));
        step(
            "dba_cycmapa",
            dev.reg_write(
                fpp::REG_DBA_CYCMAPA_G,
                self.dba_state.cycle_a & fpp::DBA_CYCMAP_CYCCON_MASK,
            ),
        );
        step(
            "dba_cycmapb",
            dev.reg_write(
                fpp::REG_DBA_CYCMAPB_G,
                self.dba_state.cycle_b & fpp::DBA_CYCMAP_CYCCON_MASK,
            ),
        );
        step(
            "dba_tmctrl",
            dev.reg_write(fpp::REG_DBA_TMCTRL, self.dba_tmctrl),
        );
        step(
            "dba_ploam_ctrl",
            dev.reg_write(fpp::REG_DBA_PLOAM_CTRL, self.dba_ploam_ctrl),
        );
        step(
            "rsmcon_0",
            dev.reg_write(fpp::REG_RSMCON_0_G_FPP, self.rsmcon),
        );
        step("mopc_en", dev.reg_write(fpp::REG_MOPC_EN, self.mopc_en));
        step(
            "tcont_sn",
            fpp::urx_ind_write(
                dev,
                fpp::URX_TCONT_MEM_ID,
                fpp::GPON_ALLOC_ID_SN.into(),
                self.tcont_sn,
            ),
        );
        for onu_id in 0..ONU_COUNT as u8 {
            let alloc_id = fpp::GPON_ALLOC_ID_DATA_BASE + u16::from(onu_id);
            step(
                "tcont_data",
                fpp::set_urx_tcont_entry(dev, alloc_id, onu_id, false),
            );
            step("gem_data", fpp::set_gem_dest(dev, alloc_id, 0));
        }
        step(
            "urx_trdis",
            dev.reg_write(fpp::REG_URX_TRDIS, self.urx_trdis),
        );
        step(
            "urx_rxcfg",
            dev.reg_write(fpp::REG_URX_RXCFG, self.urx_rxcfg),
        );
        step(
            "urx_del_cfg0",
            dev.reg_write(fpp::REG_URX_DEL_CFG0, self.urx_del_cfg0),
        );
        step(
            "urx_win_cfg",
            dev.reg_write(fpp::REG_URX_WIN_CFG, self.urx_win_cfg),
        );
        step(
            "urx_ponrst",
            dev.reg_write(fpp::REG_URX_PONRST, self.urx_ponrst),
        );
        step(
            "urx_hunt_time",
            dev.reg_write(fpp::REG_URX_HUNT_TIME, self.urx_hunt_time),
        );
        step(
            "desp_in_fifo_gap",
            dev.reg_write(fpp::REG_DESP_IN_FIFO_GAP, self.desp_in_fifo_gap),
        );
        step(
            "rogue_cfg0",
            dev.reg_write(fpp::REG_ROGUE_CFG0, self.rogue_cfg0),
        );
        step(
            "giant_frame_en",
            dev.reg_write(fpp::REG_GIANT_FRAME_EN, self.giant_frame_en),
        );
        step(
            "dtx_psync_cfg",
            dev.reg_write(fpp::REG_DTX_PSYNC_CFG, self.dtx_psync_cfg),
        );
        step(
            "xgpon_sel",
            dev.reg_write(fpp::REG_GREG_XGPON_SEL, self.xgpon_sel),
        );
        for (reg, value) in TPID_REGISTERS.into_iter().zip(self.tpid) {
            step("tpid", dev.reg_write(reg, value));
        }
        step(
            "dba_cpu_ctrl",
            dev.reg_write(fpp::REG_DBA_CPU_CTRL, self.dba_cpu_ctrl),
        );
        step(
            "dba_cbac",
            dev.reg_write(
                fpp::REG_DBA_CBAC,
                (self.dba_state.cbac & fpp::DBA_CBAC_RW_MASK) & !fpp::DBA_CBAC_SWOVR,
            ),
        );
        // Never restore a lit laser or implicitly drop the kernel lease.
        step(
            "dtx_tx_cfg",
            dev.reg_write(fpp::REG_DTX_TX_CFG, (self.dtx_tx_cfg & !0x02) | 0x01),
        );
        if errors.is_empty() {
            Ok(())
        } else {
            Err(io::Error::other(errors.join("; ")))
        }
    }
}

struct HardwareInner {
    device: ZwrtDevice,
    chip_id: u32,
    saved: Option<ZwrtSavedMac>,
    prepared_gpio: Option<u32>,
    power_owned: bool,
    power_path: PathBuf,
    optics_prepared: bool,
    lease_until: Option<Instant>,
    lease_lost: bool,
}

impl HardwareInner {
    fn arm_lease(&mut self) -> io::Result<()> {
        if self.lease_lost {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "ZWRT laser lease lost",
            ));
        }
        match self.device.device.arm_laser_lease(LASER_LEASE_MS) {
            Ok(actual) => {
                let actual = if actual == 0 { LASER_LEASE_MS } else { actual };
                self.lease_until = Some(Instant::now() + Duration::from_millis(u64::from(actual)));
                Ok(())
            }
            Err(error) => {
                self.lease_until = None;
                self.lease_lost = true;
                Err(error)
            }
        }
    }

    fn ensure_lease(&mut self) -> io::Result<()> {
        if let Some(until) = self.lease_until {
            if Instant::now() + LASER_LEASE_RENEW_MARGIN < until {
                return Ok(());
            }
        }
        // Renewal must never silently clear a kernel forced_off latch.
        self.arm_lease()
    }

    fn park_laser(&mut self) -> io::Result<()> {
        self.arm_lease()?;
        let power = read_power(&self.power_path);
        let dtx_result = if matches!(power, Ok(true)) {
            park_dtx(&self.device)
        } else {
            Ok(())
        };
        let tx_dis = read_tx_dis(&self.device)?;
        if tx_dis & 1 == 0 {
            // This ioctl drops the kernel's owning FD even though it parks TX.
            // Reacquire before any subsequent mutation, including rollback.
            let write = self.device.device.write_reg(REG_MINIOLT_TX_DIS, tx_dis | 1);
            self.lease_until = None;
            self.arm_lease()?;
            write?;
        }
        dtx_result?;
        if read_tx_dis(&self.device)? & 1 == 0
            || (power? && self.device.reg_read(fpp::REG_DTX_TX_CFG)? & 3 != 1)
        {
            return Err(io::Error::other("ZWRT laser disable readback mismatch"));
        }
        Ok(())
    }

    fn cleanup_prepared(&mut self) -> io::Result<()> {
        self.arm_lease()?;
        if let Some(gpio) = self.prepared_gpio {
            self.device.reg_write(REG_GPIO_OUT, gpio)?;
            self.prepared_gpio = None;
        }
        if self.power_owned {
            set_power(&self.power_path, false)?;
            self.lease_until = None;
            self.power_owned = false;
        }
        self.optics_prepared = false;
        super::super::optics::invalidate_live_calibration();
        Ok(())
    }
}

pub(crate) struct ZwrtHardware {
    rx: Arc<ZwrtRxDispatcher>,
    inner: Mutex<HardwareInner>,
}

fn validate_chip_id(dev: &impl FppRegIo) -> io::Result<u32> {
    let first = dev.reg_read(REG_CHIP_ID)?;
    let second = dev.reg_read(REG_CHIP_ID)?;
    if first != second {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("ZWRT chip ID changed across reads: {first:#010x} -> {second:#010x}"),
        ));
    }
    if first != 0 && first != 0xFFFF_FFFF {
        return Ok(first);
    }
    if (first >> 16) == 0x201D || (first & 0xFFFF) == 0x201D {
        return Ok(first);
    }
    for reg in [REG_TOP, REG_GPIO_OUT, REG_PON_SERDES_PLL] {
        let Ok(v1) = dev.reg_read(reg) else {
            continue;
        };
        let Ok(v2) = dev.reg_read(reg) else {
            continue;
        };
        if v1 != 0 && v1 != 0xFFFF_FFFF && v1 == v2 {
            return Ok(first);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        format!("invalid ZWRT chip ID {first:#010x}: read path not verified"),
    ))
}

fn miniolt_power_path() -> io::Result<PathBuf> {
    let direct = [
        Path::new("/sys/class/net/fttr0/device/miniolt_power").to_path_buf(),
        Path::new("/sys/class/net/mini-olt/device/miniolt_power").to_path_buf(),
    ];
    for candidate in direct {
        if candidate.exists() {
            return Ok(candidate);
        }
    }
    let root = Path::new("/sys/bus/spi/devices");
    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.flatten() {
            let candidate = entry.path().join("miniolt_power");
            if candidate.exists() {
                return Ok(candidate);
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "ZWRT miniolt_power sysfs attribute not found",
    ))
}

fn read_power(path: &Path) -> io::Result<bool> {
    let value = fs::read_to_string(path)?;
    match value.trim() {
        "0" => Ok(false),
        "1" => Ok(true),
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unexpected miniolt_power value `{other}`"),
        )),
    }
}

fn set_power(path: &Path, on: bool) -> io::Result<()> {
    fs::write(path, if on { "1\n" } else { "0\n" })?;
    let actual = read_power(path)?;
    if actual != on {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "miniolt_power readback mismatch after writing {}",
                if on { 1 } else { 0 }
            ),
        ));
    }
    Ok(())
}

fn check_pon_idle(dev: &impl FppRegIo) -> io::Result<()> {
    let dtx = dev.reg_read(fpp::REG_DTX_TX_CFG)?;
    if dtx & 0x01 == 0 || dtx & 0x02 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            format!("ZWRT PON TX is not idle (dtx_tx_cfg=0x{dtx:08x}); refusing takeover"),
        ));
    }
    let cbac = dev.reg_read(fpp::REG_DBA_CBAC)?;
    if cbac & fpp::DBA_CBAC_SWOVR != 0 {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            format!("ZWRT DBA switch is still pending (dba_cbac=0x{cbac:08x}); refusing takeover"),
        ));
    }
    Ok(())
}

fn read_tx_dis(dev: &impl FppRegIo) -> io::Result<u32> {
    let tx_dis = dev.reg_read(REG_MINIOLT_TX_DIS)?;
    if tx_dis == u32::MAX {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "ZWRT TX_DIS read returned all ones",
        ));
    }
    Ok(tx_dis)
}

fn check_tx_parked(dev: &impl FppRegIo) -> io::Result<()> {
    let tx_dis = read_tx_dis(dev)?;
    if tx_dis & 1 == 0 {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            format!("ZWRT laser is not confirmed parked (tx_dis=0x{tx_dis:08x})"),
        ));
    }
    Ok(())
}

fn check_takeover_idle(dev: &impl FppRegIo, powered: bool) -> io::Result<()> {
    check_tx_parked(dev)?;
    // The native ioctl rejects GPON MAC accesses before SerDes power-up.
    if powered {
        check_pon_idle(dev)?;
    }
    Ok(())
}

fn park_dtx(dev: &impl FppRegIo) -> io::Result<()> {
    let dtx = dev.reg_read(fpp::REG_DTX_TX_CFG)?;
    if dtx == u32::MAX {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "ZWRT DTX TX config read returned all ones",
        ));
    }
    dev.reg_write(fpp::REG_DTX_TX_CFG, (dtx & !0x02) | 1)
}

fn check_powered_startup(dev: &impl FppRegIo, was_on: bool) -> io::Result<()> {
    check_tx_parked(dev)?;
    if !was_on {
        // The cold MAC need not start in software-disable state. Assert it
        // while the independent TX_DIS gate is still parked.
        park_dtx(dev)?;
    }
    check_pon_idle(dev)
}

fn join_cleanup(error: io::Error, cleanup: io::Result<()>) -> io::Error {
    match cleanup {
        Ok(()) => error,
        Err(cleanup) => io::Error::new(error.kind(), format!("{error}; cleanup: {cleanup}")),
    }
}

fn tpid_bridge_values(host_mac: [u8; 6], previous: [u32; 4]) -> [u32; 4] {
    // The native bank packs the two private EtherTypes in the upper half
    // of each word. Leave the other EtherTypes and the third address word alone.
    [
        u32::from(u16::from_be_bytes([host_mac[0], host_mac[1]])),
        u32::from_be_bytes([host_mac[2], host_mac[3], host_mac[4], host_mac[5]]),
        (u32::from(super::frame::OMCI_TPID) << 16) | (previous[2] & 0xffff),
        (0x0702 << 16) | (previous[3] & 0xffff),
    ]
}

fn apply_tpid_bridge(dev: &impl FppRegIo, host_mac: [u8; 6], previous: [u32; 4]) -> io::Result<()> {
    let values = tpid_bridge_values(host_mac, previous);
    for (reg, value) in TPID_REGISTERS.into_iter().zip(values) {
        // Match ZWRT's `zx201_write_checked`: `ZwrtDevice::reg_write` verifies
        // the SPI read path via `validate_chip_id`. Log any readback mismatch
        // without aborting startup (e.g. masked or write-only bits).
        dev.reg_write(reg, value)?;
        let actual = dev.reg_read(reg)?;
        if actual != value {
            eprintln!(
                "zte-zx279201: ZWRT TPID readback differs at {reg:#x}: wrote={value:#010x} read={actual:#010x}"
            );
        }
    }
    Ok(())
}

fn apply_zwrt_init(
    dev: &impl FppRegIo,
    profile: &LinkProfile,
    host_mac: [u8; 6],
    saved: &ZwrtSavedMac,
) -> io::Result<()> {
    dev.reg_write(fpp::REG_DTX_TX_CFG, (saved.dtx_tx_cfg & !0x02) | 0x01)?;
    dev.reg_write(fpp::REG_GIANT_FRAME_EN, 1)?;
    dev.reg_write(fpp::REG_DTX_PSYNC_CFG, fpp::GPON_PSYNC_VALUE)?;
    apply_tpid_bridge(dev, host_mac, saved.tpid)?;
    dev.reg_write(fpp::REG_ROGUE_CFG0, 0)?;
    fpp::configure_gpon_receiver(
        dev,
        saved.xgpon_sel,
        dev.reg_read(fpp::REG_URX_PON_201)?,
        profile,
    )?;

    for onu_id in 0..ONU_COUNT as u8 {
        let alloc_id = fpp::GPON_ALLOC_ID_DATA_BASE + u16::from(onu_id);
        fpp::set_urx_tcont_entry(dev, alloc_id, onu_id, false)?;
        fpp::set_gem_dest(dev, alloc_id, fpp::URSM_DEST_DROP)?;
    }

    fpp::init_gpon_scheduler(dev, saved.desp_in_fifo_gap)?;
    dev.reg_write(fpp::REG_DBA_CPU_CTRL, 0)?;
    dev.reg_write(fpp::REG_DTX_TX_CFG, (saved.dtx_tx_cfg & !0x02) | 0x01)
}

impl ZwrtHardware {
    pub(super) fn open() -> io::Result<(Arc<dyn PonHardware>, &'static LinkProfile)> {
        let board = Board::detect().map_err(io::Error::other)?;
        let _board_profile = super::profile::admit(board).map_err(io::Error::other)?;
        if super::probe::native_service_active(Path::new("/proc"))? {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "native ZWRT service `zte-fttrd` is running; refusing to take over PON hardware",
            ));
        }
        let mut device = ZwrtDevice {
            device: PeripheralDevice::open(Path::new(DEVICE_PATH))?,
            chip_id: 0,
        };
        let chip_id = validate_chip_id(&device)?;
        let profile = admit_link_profile(board, chip_id)?;
        device.chip_id = chip_id;
        let power_path = miniolt_power_path()?;
        check_takeover_idle(&device, read_power(&power_path)?)?;
        let mut inner = HardwareInner {
            device,
            chip_id,
            saved: None,
            prepared_gpio: None,
            power_owned: false,
            power_path,
            optics_prepared: false,
            lease_until: None,
            lease_lost: false,
        };
        // ETIMEDOUT and EBUSY both prevent takeover. No unfenced write is
        // allowed to clear the driver's forced-off latch on this path.
        inner.arm_lease()?;
        let rx = Arc::new(ZwrtRxDispatcher::open()?);
        let hardware: Arc<dyn PonHardware> = Arc::new(Self {
            rx,
            inner: Mutex::new(inner),
        });
        Ok((hardware, profile))
    }

    fn lock_inner(&self) -> io::Result<std::sync::MutexGuard<'_, HardwareInner>> {
        self.inner
            .lock()
            .map_err(|_| io::Error::other("ZWRT hardware state lock poisoned"))
    }

    fn verify_chip(&self, inner: &HardwareInner) -> io::Result<()> {
        let current = validate_chip_id(&inner.device)?;
        if current != inner.chip_id {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "ZWRT chip ID changed during register write: {:#010x} -> {current:#010x}",
                    inner.chip_id
                ),
            ));
        }
        Ok(())
    }
}

impl PonHardware for ZwrtHardware {
    fn validate_hardware(&self) -> io::Result<()> {
        let mut inner = self.lock_inner()?;
        inner.arm_lease()?;
        self.verify_chip(&inner)?;
        check_takeover_idle(&inner.device, read_power(&inner.power_path)?)
    }

    fn claim_exclusive_rx(&self) -> io::Result<()> {
        self.rx.ensure_ready()
    }

    fn prepare_optics(&self) -> io::Result<()> {
        let mut inner = self.lock_inner()?;
        inner.arm_lease()?;
        inner.optics_prepared = false;
        let result = (|| -> io::Result<()> {
            let was_on = read_power(&inner.power_path)?;
            if !was_on && inner.saved.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    "ZWRT PON power was lost after MAC initialization; restart the runtime",
                ));
            }
            check_tx_parked(&inner.device)?;
            if !was_on {
                super::super::optics::invalidate_live_calibration();
                inner.power_owned = true;
                set_power(&inner.power_path, true)?;
            }
            inner.arm_lease()?;
            check_powered_startup(&inner.device, was_on)?;
            let gpio = inner.device.reg_read(REG_GPIO_OUT)?;
            if inner.prepared_gpio.is_none() {
                inner.prepared_gpio = Some(gpio);
            }
            if gpio & GPIO_UX3326_RST_N_BIT == 0 {
                super::super::optics::invalidate_live_calibration();
                inner
                    .device
                    .reg_write(REG_GPIO_OUT, gpio | GPIO_UX3326_RST_N_BIT)?;
                thread::sleep(Duration::from_millis(10));
            }
            let link = inner.device.reg_read(REG_INNER_LINK)?;
            if link == u32::MAX || link & 1 == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    format!("ZWRT inner link is not ready (inner_link=0x{link:08x})"),
                ));
            }
            let pll = inner.device.reg_read(REG_PON_SERDES_PLL)?;
            if pll == u32::MAX || pll & 1 == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    format!("ZWRT PON SerDes PLL is not locked (pon_serdes_pll=0x{pll:08x})"),
                ));
            }
            verify_native_rate(inner.device.reg_read(REG_PON_SERDES_RATE)?)?;
            super::super::optics::ensure_initialized_from_factory()?;
            inner.optics_prepared = true;
            Ok(())
        })();
        if let Err(error) = result {
            super::super::optics::invalidate_live_calibration();
            return Err(error);
        }
        Ok(())
    }

    fn optics_cleanup_pending(&self) -> bool {
        self.lock_inner().map_or(true, |inner| {
            inner.prepared_gpio.is_some() || inner.power_owned
        })
    }

    fn renew_ownership(&self) -> io::Result<()> {
        let mut inner = self.lock_inner()?;
        if !inner.lease_lost && inner.lease_until.is_none() && !inner.power_owned {
            // A confirmed power-down has already relinquished the kernel lease.
            return Ok(());
        }
        inner.ensure_lease()
    }

    fn require_ownership(&self) -> io::Result<()> {
        let mut inner = self.lock_inner()?;
        if inner.lease_until.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "ZWRT downstream mutation requires a live laser lease",
            ));
        }
        inner.ensure_lease()
    }

    fn init_mac_native(&self, profile: &LinkProfile) -> io::Result<()> {
        let mut inner = self.lock_inner()?;
        inner.arm_lease()?;
        if !inner.optics_prepared {
            return Err(io::Error::other("ZWRT optics are not prepared"));
        }
        if inner.saved.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "ZWRT MAC rollback is pending",
            ));
        }
        let HardwareInner { device, saved, .. } = &mut *inner;
        let snapshot = saved.insert(ZwrtSavedMac::capture(device)?);
        apply_zwrt_init(device, profile, self.rx.host_mac(), snapshot)?;
        self.verify_chip(&inner)?;
        let link = inner.device.reg_read(REG_INNER_LINK)?;
        if link == u32::MAX || link & 1 == 0 {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                format!("ZWRT inner link dropped after init (inner_link=0x{link:08x})"),
            ));
        }
        Ok(())
    }

    fn restore_mac(&self) -> io::Result<()> {
        let mut inner = self.lock_inner()?;
        inner.park_laser()?;
        if let Some(saved) = inner.saved.as_ref() {
            saved.restore_checked(&inner.device)?;
            inner.saved = None;
        }
        inner.cleanup_prepared()
    }

    fn set_laser_enabled(&self, enabled: bool) -> io::Result<()> {
        let mut inner = self.lock_inner()?;
        if !enabled {
            if inner.lease_until.is_none()
                && !inner.lease_lost
                && read_power(&inner.power_path).is_ok_and(|on| !on)
            {
                return check_tx_parked(&inner.device);
            }
            return inner.park_laser();
        }
        if inner.saved.is_none() || !inner.optics_prepared {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "ZWRT MAC or optics not initialized; refusing to enable laser",
            ));
        }
        inner.arm_lease()?;
        let result = (|| {
            let tx_dis = inner.device.reg_read(REG_MINIOLT_TX_DIS)?;
            inner.device.reg_write(REG_MINIOLT_TX_DIS, tx_dis & !1)?;
            let dtx = inner.device.reg_read(fpp::REG_DTX_TX_CFG)?;
            inner
                .device
                .reg_write(fpp::REG_DTX_TX_CFG, (dtx | 0x36) & !0x09)?;
            self.verify_chip(&inner)?;
            let tx_dis_after = inner.device.reg_read(REG_MINIOLT_TX_DIS)?;
            let dtx_after = inner.device.reg_read(fpp::REG_DTX_TX_CFG)?;
            if tx_dis_after & 1 != 0 || dtx_after & 0x03 != 0x02 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "ZWRT laser enable did not stick: tx_dis=0x{tx_dis_after:08x} dtx=0x{dtx_after:08x}"
                    ),
                ));
            }
            Ok(())
        })();
        match result {
            Ok(()) => Ok(()),
            Err(error) => Err(join_cleanup(error, inner.park_laser())),
        }
    }

    fn read_laser_enabled(&self) -> io::Result<bool> {
        let mut inner = self.lock_inner()?;
        if !inner.lease_lost && inner.lease_until.is_some() {
            inner.ensure_lease()?;
        }
        if read_tx_dis(&inner.device)? & 1 != 0 {
            return Ok(false);
        }
        let dtx = inner.device.reg_read(fpp::REG_DTX_TX_CFG)?;
        Ok(dtx & 0x03 == 0x02)
    }

    fn read_dtx_tx_cfg(&self) -> io::Result<u32> {
        let inner = self.lock_inner()?;
        inner.device.reg_read(fpp::REG_DTX_TX_CFG)
    }

    fn send_ploamd(
        &self,
        onu_id: u8,
        msg_id: u8,
        payload: &[u8; 10],
        repeats: u8,
    ) -> io::Result<u32> {
        let mut inner = self.lock_inner()?;
        inner.ensure_lease()?;
        let result = fpp::send_ploamd(&inner.device, onu_id, msg_id, payload, repeats)?;
        self.verify_chip(&inner)?;
        Ok(result)
    }

    fn send_extended_burst_length(&self, onu_id: u8, pre: u8, ranged: u8) -> io::Result<u32> {
        let mut inner = self.lock_inner()?;
        inner.ensure_lease()?;
        let result = fpp::send_extended_burst_length(&inner.device, onu_id, pre, ranged)?;
        self.verify_chip(&inner)?;
        Ok(result)
    }

    fn send_configure_port_id(&self, onu_id: u8, gem_port: u16, activate: bool) -> io::Result<u32> {
        let mut inner = self.lock_inner()?;
        inner.ensure_lease()?;
        let result = fpp::send_configure_port_id(&inner.device, onu_id, gem_port, activate)?;
        self.verify_chip(&inner)?;
        Ok(result)
    }

    fn send_assign_alloc_id(&self, onu_id: u8, alloc_id: u16) -> io::Result<u32> {
        let mut inner = self.lock_inner()?;
        inner.ensure_lease()?;
        let result = fpp::send_assign_alloc_id(&inner.device, onu_id, alloc_id)?;
        self.verify_chip(&inner)?;
        Ok(result)
    }

    fn set_urx_tcont_entry(&self, alloc_id: u16, onu_id: u8, enable: bool) -> io::Result<()> {
        let mut inner = self.lock_inner()?;
        inner.ensure_lease()?;
        fpp::set_urx_tcont_entry(&inner.device, alloc_id, onu_id, enable)
    }

    fn set_gem_dest(&self, gem_id: u16, dest: u8) -> io::Result<()> {
        let mut inner = self.lock_inner()?;
        inner.ensure_lease()?;
        fpp::set_gem_dest(&inner.device, gem_id, dest)
    }

    fn dba_commit_gpon_bwmap(&self, entries: &[(u32, u32)], cycles: u16) -> io::Result<u8> {
        let mut inner = self.lock_inner()?;
        inner.ensure_lease()?;
        let result = fpp::dba_commit_gpon_bwmap(&inner.device, entries, cycles)?;
        self.verify_chip(&inner)?;
        Ok(result)
    }

    fn wait_bwmap_switch(&self) -> io::Result<()> {
        let mut inner = self.lock_inner()?;
        inner.ensure_lease()?;
        fpp::dba_wait_switch_done(&inner.device, Duration::from_millis(50))
    }

    fn reset_idle_bwmap(&self) -> io::Result<()> {
        let mut inner = self.lock_inner()?;
        inner.ensure_lease()?;
        fpp::dba_init_idle_maps(&inner.device)
    }

    fn poll_ploamu(&self) -> io::Result<Option<fpp::PloamuEntry>> {
        let mut inner = self.lock_inner()?;
        inner.ensure_lease()?;
        fpp::poll_ploamu(&inner.device)
    }

    fn read_onu_alarm_word(&self, onu_id: u8) -> io::Result<u32> {
        let mut inner = self.lock_inner()?;
        inner.ensure_lease()?;
        fpp::read_onu_alarm_word(&inner.device, onu_id)
    }

    fn open_omci_transport(&self, omcc_gem: u16, epoch: u64) -> io::Result<Box<dyn OmciTransport>> {
        Ok(Box::new(self.rx.open_epoch(omcc_gem, epoch)?))
    }

    fn retire_omci_route(&self, omcc_gem: u16, epoch: u64) {
        self.rx.retire_epoch(omcc_gem, epoch);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    struct StartupRegisters {
        powered: bool,
        tx_dis: u32,
        dtx: Cell<u32>,
        cbac: u32,
    }

    impl FppRegIo for StartupRegisters {
        fn reg_read(&self, addr: u32) -> io::Result<u32> {
            if !self.powered && matches!(addr, fpp::REG_DTX_TX_CFG | fpp::REG_DBA_CBAC) {
                return Err(io::Error::from_raw_os_error(libc::ENETDOWN));
            }
            Ok(match addr {
                REG_MINIOLT_TX_DIS => self.tx_dis,
                fpp::REG_DTX_TX_CFG => self.dtx.get(),
                fpp::REG_DBA_CBAC => self.cbac,
                _ => panic!("unexpected startup register {addr:#x}"),
            })
        }

        fn reg_write(&self, addr: u32, value: u32) -> io::Result<()> {
            assert!(self.powered);
            assert_eq!(self.tx_dis & 1, 1);
            assert_eq!(addr, fpp::REG_DTX_TX_CFG);
            self.dtx.set(value);
            Ok(())
        }

        fn with_register_transaction<T>(
            &self,
            run: impl FnOnce() -> io::Result<T>,
        ) -> io::Result<T> {
            run()
        }
    }

    #[test]
    fn startup_requires_both_laser_gates_parked_and_no_pending_dba_switch() {
        let mut registers = StartupRegisters {
            powered: true,
            tx_dis: 1,
            dtx: Cell::new(5),
            cbac: 0,
        };
        check_takeover_idle(&registers, true).unwrap();
        registers.tx_dis = 0;
        assert!(check_takeover_idle(&registers, true).is_err());
        registers.tx_dis = u32::MAX;
        assert!(check_takeover_idle(&registers, true).is_err());
        registers.tx_dis = 1;
        registers.dtx.set(2);
        assert!(check_powered_startup(&registers, true).is_err());
        assert_eq!(registers.dtx.get(), 2, "do not change a running MAC");
        registers.dtx.set(5);
        registers.cbac = fpp::DBA_CBAC_SWOVR;
        assert!(check_takeover_idle(&registers, true).is_err());
    }

    #[test]
    fn cold_takeover_never_touches_the_mac_until_powered_and_tx_is_parked() {
        let mut registers = StartupRegisters {
            powered: false,
            tx_dis: 1,
            dtx: Cell::new(0x36),
            cbac: 0,
        };
        check_takeover_idle(&registers, false).unwrap();
        assert_eq!(registers.dtx.get(), 0x36);
        registers.tx_dis = 0;
        assert!(check_takeover_idle(&registers, false).is_err());

        registers.powered = true;
        assert!(check_powered_startup(&registers, false).is_err());
        assert_eq!(registers.dtx.get(), 0x36);
        registers.tx_dis = 1;
        check_powered_startup(&registers, false).unwrap();
        assert_eq!(registers.dtx.get(), 0x35);
        registers.cbac = fpp::DBA_CBAC_SWOVR;
        assert!(check_powered_startup(&registers, false).is_err());
    }

    #[test]
    fn admission_reuses_the_native_profile_and_rejects_unqualified_pairs() {
        let board = Board::G7615Av5;
        let chip = 0xffff_ffff;
        let admitted = admit_link_profile(board, chip).unwrap();
        assert!(std::ptr::eq(
            admitted,
            profile::resolve(board, chip, PonMode::Gpon).unwrap()
        ));
        assert!(admit_link_profile(board, 0x201d_0001).is_err());
        verify_native_rate(0x6200_2200).unwrap();
        for invalid in [0, u32::MAX, 0x6000_2200, 0x6200_0000] {
            assert_eq!(
                verify_native_rate(invalid).unwrap_err().kind(),
                io::ErrorKind::Unsupported
            );
        }
    }

    #[test]
    fn native_tpid_bank_preserves_the_other_ethertypes() {
        assert_eq!(
            tpid_bridge_values([0x02, 0, 0, 0, 0, 0x01], [0, 0, 0x9100_88b5, 0x9100_8100]),
            [0x0200, 1, 0x0701_88b5, 0x0702_8100]
        );
        assert!(!TPID_REGISTERS.contains(&0x050004));
    }
}
