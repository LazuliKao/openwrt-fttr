// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

use super::{Zx201BusinessTransaction, Zx201Runtime};
#[cfg(feature = "platform-zte-zx279201")]
use crate::platform::zte_zx279201::driver::zx279201_uapi::abi as zx279201;
use crate::platform::{
    business_tx::{AllocPreparation, BusinessTransaction, GrantFloorEffect},
    zte_zx279201::{driver::PonHardware, fpp, state::MAX_O4_RANGING_ATTEMPTS},
};
use std::{
    collections::VecDeque,
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Instant,
};

struct FakeHardware {
    #[cfg(feature = "platform-zte-zx279201")]
    info: zx279201::Info,
    snap: fpp::MacSnapshot,
    claim_err: Option<io::ErrorKind>,
    optics_err: Option<io::ErrorKind>,
    init_err: Option<io::ErrorKind>,
    laser_on_err: Option<io::ErrorKind>,
    fail_restore: AtomicBool,
    poll_err: Option<io::ErrorKind>,
    fail_empty_fifo: AtomicBool,
    fail_data_drop: AtomicBool,
    fail_gem_flush: AtomicBool,
    fail_steady_bwmap: AtomicBool,
    fail_bwmap_switch: AtomicBool,
    ploamu_queue: Mutex<VecDeque<(Option<bool>, fpp::PloamuEntry)>>,
    in_ranging_window: Mutex<bool>,
    log: Mutex<Vec<String>>,
    laser: Mutex<bool>,
    saved: Mutex<bool>,
}

impl FakeHardware {
    fn idle() -> Self {
        Self {
            #[cfg(feature = "platform-zte-zx279201")]
            info: zx279201::Info {
                version: zx279201::UAPI_VERSION,
                flags: zx279201::FLAG_TRANSPORT_READY | zx279201::FLAG_DATAPATH_READY,
                addr_mask: zx279201::ADDR_MASK,
                rx_queued: 0,
            },
            snap: fpp::MacSnapshot {
                dtx_tx_cfg: fpp::DtxTxCfg(0x0000_0005),
                omci_tpid: 0x0701,
                eth_tpid: 0x0702,
                dba_cbac: 0x0001_0000,
                ..Default::default()
            },
            claim_err: None,
            optics_err: None,
            init_err: None,
            laser_on_err: None,
            fail_restore: AtomicBool::new(false),
            poll_err: None,
            fail_empty_fifo: AtomicBool::new(false),
            fail_data_drop: AtomicBool::new(false),
            fail_gem_flush: AtomicBool::new(false),
            fail_steady_bwmap: AtomicBool::new(false),
            fail_bwmap_switch: AtomicBool::new(false),
            ploamu_queue: Mutex::default(),
            in_ranging_window: Mutex::new(false),
            log: Mutex::default(),
            laser: Mutex::new(false),
            saved: Mutex::new(false),
        }
    }

    fn ops(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }
}

impl PonHardware for FakeHardware {
    fn validate_hardware(&self) -> io::Result<()> {
        #[cfg(feature = "platform-zte-zx279201")]
        {
            super::super::driver::zx279201_uapi::hardware::validate_preconditions(
                &self.info, &self.snap,
            )
        }
        #[cfg(not(feature = "platform-zte-zx279201"))]
        {
            if self.snap.dtx_tx_cfg != fpp::DtxTxCfg(0x0000_0005) {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "PON TX is not idle",
                ));
            }
            if self.snap.dba_cbac & fpp::DBA_CBAC_SWOVR != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "DBA switch pending",
                ));
            }
            Ok(())
        }
    }
    fn claim_exclusive_rx(&self) -> io::Result<()> {
        self.log.lock().unwrap().push("claim_rx".into());
        match self.claim_err {
            Some(kind) => Err(io::Error::new(kind, "exclusive rx busy")),
            None => Ok(()),
        }
    }
    fn prepare_optics(&self) -> io::Result<()> {
        self.log.lock().unwrap().push("prepare_optics".into());
        self.optics_err
            .map_or(Ok(()), |kind| Err(io::Error::new(kind, "optics failed")))
    }

    fn init_mac_native(&self, _profile: &super::LinkProfile) -> io::Result<()> {
        self.log.lock().unwrap().push("init_mac".into());
        *self.saved.lock().unwrap() = true;
        match self.init_err {
            Some(kind) => Err(io::Error::new(kind, "init failed")),
            None => Ok(()),
        }
    }
    fn set_laser_enabled(&self, enabled: bool) -> io::Result<()> {
        self.log.lock().unwrap().push(format!("laser:{enabled}"));
        if enabled {
            if let Some(kind) = self.laser_on_err {
                return Err(io::Error::new(kind, "laser on failed"));
            }
        }
        *self.laser.lock().unwrap() = enabled;
        Ok(())
    }
    fn read_laser_enabled(&self) -> io::Result<bool> {
        Ok(*self.laser.lock().unwrap())
    }
    fn read_dtx_tx_cfg(&self) -> io::Result<u32> {
        let on = *self.laser.lock().unwrap();
        Ok(if on {
            fpp::DtxTxCfg::enable_tx(fpp::DtxTxCfg::BIT_PONDIS_SOFT)
        } else {
            fpp::DtxTxCfg::BIT_PONDIS_SOFT
        })
    }
    fn send_ploamd(
        &self,
        onu_id: u8,
        msg_id: u8,
        _payload: &[u8; 10],
        _repeats: u8,
    ) -> io::Result<u32> {
        self.log
            .lock()
            .unwrap()
            .push(format!("ploamd:{onu_id:02x}:{msg_id:02x}"));
        Ok(0)
    }
    fn send_extended_burst_length(&self, onu_id: u8, pre: u8, ranged: u8) -> io::Result<u32> {
        self.log
            .lock()
            .unwrap()
            .push(format!("eblen:{onu_id:02x}:{pre:02x}:{ranged:02x}"));
        Ok(0)
    }
    fn send_configure_port_id(&self, onu_id: u8, gem_port: u16, activate: bool) -> io::Result<u32> {
        self.log
            .lock()
            .unwrap()
            .push(format!("cfg_port:{onu_id}:{gem_port}:{activate}"));
        Ok(0)
    }
    fn send_assign_alloc_id(&self, onu_id: u8, alloc_id: u16) -> io::Result<u32> {
        self.log
            .lock()
            .unwrap()
            .push(format!("assign_alloc:{onu_id}:{alloc_id:#x}"));
        Ok(0)
    }
    fn set_urx_tcont_entry(&self, alloc_id: u16, onu_id: u8, enable: bool) -> io::Result<()> {
        self.log
            .lock()
            .unwrap()
            .push(format!("tcont:{alloc_id:#x}:{onu_id}:{enable}"));
        Ok(())
    }
    fn set_gem_dest(&self, gem_id: u16, dest: u8) -> io::Result<()> {
        self.log
            .lock()
            .unwrap()
            .push(format!("gem_dest:{gem_id:#x}:{dest}"));
        if gem_id == 0x100
            && dest == fpp::URSM_DEST_DROP
            && self.fail_data_drop.load(Ordering::Relaxed)
        {
            return Err(io::Error::other("simulated data GEM drop failure"));
        }
        Ok(())
    }
    fn dba_commit_gpon_bwmap(&self, entries: &[(u32, u32)], cycles: u16) -> io::Result<u8> {
        self.log
            .lock()
            .unwrap()
            .push(format!("bwmap:n={}:cyc={cycles}", entries.len()));
        if cycles == 0 && self.fail_steady_bwmap.load(Ordering::Relaxed) {
            return Err(io::Error::other("simulated steady BWmap commit failure"));
        }
        let is_ranging = entries.iter().any(|&(w0, _)| (w0 & (1 << 27)) != 0);
        *self.in_ranging_window.lock().unwrap() = is_ranging;
        Ok(1)
    }
    fn wait_bwmap_switch(&self) -> io::Result<()> {
        if self.fail_bwmap_switch.load(Ordering::Relaxed) {
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "BWmap switch pending",
            ))
        } else {
            Ok(())
        }
    }
    fn reset_idle_bwmap(&self) -> io::Result<()> {
        self.log.lock().unwrap().push("idle_bwmap".into());
        Ok(())
    }
    fn flush_business_gem(&self, gem: u16) -> io::Result<()> {
        self.log.lock().unwrap().push(format!("flush_gem:{gem:#x}"));
        if self.fail_gem_flush.load(Ordering::Relaxed) {
            Err(io::Error::other("simulated GEM flush failure"))
        } else {
            Ok(())
        }
    }
    fn poll_ploamu(&self) -> io::Result<Option<fpp::PloamuEntry>> {
        if let Some(kind) = self.poll_err {
            return Err(io::Error::new(kind, "poll failed"));
        }
        let ranging = *self.in_ranging_window.lock().unwrap();
        let mut q = self.ploamu_queue.lock().unwrap();
        if q.front()
            .is_some_and(|&(needs_ranging, _)| needs_ranging.is_none_or(|r| r == ranging))
        {
            Ok(q.pop_front().map(|(_, entry)| entry))
        } else if q.is_empty() && self.fail_empty_fifo.load(Ordering::Relaxed) {
            Err(io::Error::other("simulated FIFO read failure"))
        } else {
            Ok(None)
        }
    }
    fn read_onu_alarm_word(&self, onu_id: u8) -> io::Result<u32> {
        self.log.lock().unwrap().push(format!("onu_alarm:{onu_id}"));
        Ok(3)
    }
    fn restore_mac(&self) -> io::Result<()> {
        self.log.lock().unwrap().push("restore".into());
        if self.fail_restore.load(Ordering::Relaxed) {
            return Err(io::Error::other("restore failed"));
        }
        *self.laser.lock().unwrap() = false;
        *self.saved.lock().unwrap() = false;
        Ok(())
    }
}

fn sn_entry() -> fpp::PloamuEntry {
    fpp::PloamuEntry {
        onu_id: 0xff,
        msg_id: fpp::PLOAMU_MSG_SN_ONU,
        payload: [b'T', b'E', b'S', b'T', 1, 2, 3, 4, 0, 0],
        crc: 0,
        bit_shift: 0,
        is_sn_response: true,
        crc_error: false,
        is_ranging: false,
        actual_frame: 0,
        expected_frame: 0,
        expected_start: 0,
        actual_start: 0,
        vendor_ind: 0,
    }
}

fn ranging_entry(onu_id: u8) -> fpp::PloamuEntry {
    fpp::PloamuEntry {
        onu_id,
        msg_id: fpp::PLOAMU_MSG_SN_ONU,
        payload: [b'T', b'E', b'S', b'T', 1, 2, 3, 4, 0, 0],
        crc: 0,
        bit_shift: 0,
        is_sn_response: false,
        crc_error: false,
        is_ranging: true,
        actual_frame: 1,
        expected_frame: 0,
        expected_start: 14201,
        actual_start: 14201,
        vendor_ind: 0,
    }
}

#[test]
fn rejects_bad_abi_dirty_state_and_owner_conflict_without_writes() {
    #[cfg(feature = "platform-zte-zx279201")]
    {
        let mut bad_abi = FakeHardware::idle();
        bad_abi.info.version = 1;
        let rt = Zx201Runtime::with_hardware(Arc::new(bad_abi));
        assert_eq!(
            rt.initialize(true).unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
    }

    let mut active_tx = FakeHardware::idle();
    active_tx.snap.dtx_tx_cfg = fpp::DtxTxCfg(0x0000_0002);
    let rt = Zx201Runtime::with_hardware(Arc::new(active_tx));
    assert_eq!(
        rt.initialize(true).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );

    let mut active_swovr = FakeHardware::idle();
    active_swovr.snap.dba_cbac = fpp::DBA_CBAC_SWOVR;
    let rt = Zx201Runtime::with_hardware(Arc::new(active_swovr));
    assert_eq!(
        rt.initialize(true).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );

    let mut stale_cbae = FakeHardware::idle();
    stale_cbae.snap.dba_cbac = fpp::DBA_CBAC_CBAE;
    let stale_cbae = Arc::new(stale_cbae);
    let rt = Zx201Runtime::with_hardware(stale_cbae.clone());
    rt.initialize(true).unwrap();
    assert_eq!(
        stale_cbae.ops(),
        vec!["claim_rx", "prepare_optics", "init_mac", "laser:true"]
    );

    let mut busy = FakeHardware::idle();
    busy.claim_err = Some(io::ErrorKind::WouldBlock);
    let busy = Arc::new(busy);
    let rt = Zx201Runtime::with_hardware(busy.clone());
    assert_eq!(
        rt.initialize(true).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    assert_eq!(busy.ops(), vec!["claim_rx"]);
}

#[test]
fn disabled_tx_initializes_without_optical_side_effects() {
    let hw = Arc::new(FakeHardware::idle());
    let rt = Zx201Runtime::with_hardware(hw.clone());
    rt.initialize(false).unwrap();
    assert_eq!(hw.ops(), vec!["claim_rx"]);
    assert!(!rt.diagnostics().laser_on);
    rt.shutdown().unwrap();
    rt.shutdown().unwrap();
    assert_eq!(hw.ops(), vec!["claim_rx"]);
}

#[test]
fn startup_fences_existing_downstream_before_enabling_tx_and_retries_failure() {
    use crate::platform::zte_zx279201::driver::Downstream;
    struct Ports {
        hw: Arc<FakeHardware>,
        fail: AtomicBool,
    }
    impl Downstream for Ports {
        fn nni_present(&self) -> bool {
            true
        }
        fn nni_name(&self) -> &'static str {
            "test-nni"
        }
        fn bring_nni_up(&self, _: &AtomicBool) -> io::Result<()> {
            Ok(())
        }
        fn is_owned_port(&self, _: &str, _: u8) -> bool {
            true
        }
        fn set_port_up(&self, _: u8, _: bool) -> io::Result<()> {
            Ok(())
        }
        fn bring_all_ports_down(&self) -> io::Result<()> {
            self.hw.log.lock().unwrap().push("fence".into());
            if self.fail.load(Ordering::Relaxed) {
                Err(io::Error::other("fence failed"))
            } else {
                Ok(())
            }
        }
        fn remove_ports(&self) -> io::Result<()> {
            Ok(())
        }
        fn gem_vid(&self, _: u8) -> u16 {
            0
        }
        fn retire_port(
            &self,
            _: u8,
        ) -> io::Result<crate::platform::zte_zx279201::driver::RetireCompletion> {
            Ok(crate::platform::zte_zx279201::driver::RetireCompletion::Confirmed)
        }
    }
    let hw = Arc::new(FakeHardware::idle());
    let ports: &'static Ports = Box::leak(Box::new(Ports {
        hw: hw.clone(),
        fail: AtomicBool::new(true),
    }));
    let mut rt = Zx201Runtime::with_hardware(hw.clone());
    rt.downstream = Some(ports);
    assert!(rt.initialize(true).is_err());
    assert!(!hw.ops().iter().any(|op| op == "laser:true"));
    assert_eq!(rt.diagnostics().cleanup_ok, Some(false));
    ports.fail.store(false, Ordering::Relaxed);
    rt.shutdown().unwrap();
    rt.initialize(true).unwrap();
    let ops = hw.ops();
    let on = ops.iter().position(|op| op == "laser:true").unwrap();
    assert_eq!(ops[on - 1], "fence");
    rt.shutdown().unwrap();
}

#[test]
fn optics_failure_on_owned_hardware_keeps_mac_and_laser_off() {
    let mut hw = FakeHardware::idle();
    hw.optics_err = Some(io::ErrorKind::NotFound);
    let hw = Arc::new(hw);
    let rt = Zx201Runtime::with_hardware(hw.clone());
    assert_eq!(
        rt.set_laser(true).unwrap_err().kind(),
        io::ErrorKind::NotConnected
    );
    assert!(hw.ops().is_empty());
    rt.initialize(true).unwrap();
    assert_eq!(hw.ops(), vec!["claim_rx", "prepare_optics"]);
    assert!(rt.diagnostics().initialized);
    assert!(!rt.diagnostics().laser_on);
    assert_eq!(
        rt.set_laser(true).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    assert_eq!(
        hw.ops(),
        vec!["claim_rx", "prepare_optics", "prepare_optics"]
    );
}

#[test]
fn partial_init_and_laser_failure_run_cleanup_path() {
    let mut init_fail = FakeHardware::idle();
    init_fail.init_err = Some(io::ErrorKind::TimedOut);
    let init_fail = Arc::new(init_fail);
    let rt = Zx201Runtime::with_hardware(init_fail.clone());
    assert_eq!(
        rt.initialize(true).unwrap_err().kind(),
        io::ErrorKind::TimedOut
    );
    assert_eq!(
        init_fail.ops(),
        vec![
            "claim_rx",
            "prepare_optics",
            "init_mac",
            "laser:false",
            "restore"
        ]
    );

    let mut laser_fail = FakeHardware::idle();
    laser_fail.laser_on_err = Some(io::ErrorKind::PermissionDenied);
    let laser_fail = Arc::new(laser_fail);
    let rt = Zx201Runtime::with_hardware(laser_fail.clone());
    assert_eq!(
        rt.initialize(true).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(
        laser_fail.ops(),
        vec![
            "claim_rx",
            "prepare_optics",
            "init_mac",
            "laser:true",
            "laser:false",
            "restore"
        ]
    );
    assert_eq!(rt.diagnostics().cleanup_ok, Some(true));
}

#[test]
fn failed_restore_of_partial_init_blocks_reenable_and_reuses_snapshot() {
    let mut fake = FakeHardware::idle();
    fake.init_err = Some(io::ErrorKind::TimedOut);
    fake.fail_restore.store(true, Ordering::Relaxed);
    let hw = Arc::new(fake);
    let rt = Zx201Runtime::with_hardware(hw.clone());
    let err = rt.initialize(true).unwrap_err();
    assert!(err.to_string().contains("restore failed"));
    assert_eq!(rt.diagnostics().cleanup_ok, Some(false));
    assert!(*hw.saved.lock().unwrap());
    assert_eq!(
        rt.initialize(true).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    assert!(rt.set_laser(true).is_err());
    hw.fail_restore.store(false, Ordering::Relaxed);
    rt.shutdown().unwrap();
    assert_eq!(rt.diagnostics().cleanup_ok, Some(true));
    assert!(!*hw.saved.lock().unwrap());
    assert_eq!(
        hw.ops()
            .iter()
            .filter(|op| op.as_str() == "restore")
            .count(),
        2
    );
}

#[test]
fn board_profile_applies_to_broadcast_and_ranged_burst_length() {
    use fttr_core::platform::zx279201::Board;
    for board in [
        Board::G7615Av5,
        Board::G7615V2,
        Board::G7715V5,
        Board::G100P17N3,
        Board::Generic,
    ] {
        let expected = ["eblen:ff:77:11", "eblen:00:77:11"];
        let hw = Arc::new(FakeHardware::idle());
        hw.ploamu_queue
            .lock()
            .unwrap()
            .extend([(Some(false), sn_entry()), (Some(true), ranging_entry(0))]);
        let rt = Zx201Runtime {
            profile: super::super::profile::resolve(board, u32::MAX, super::PonMode::Gpon).unwrap(),
            ..Zx201Runtime::with_hardware(hw.clone())
        };
        rt.initialize(true).unwrap();
        rt.run_discovery_cycle(false).unwrap();
        let ops = hw.ops();
        assert_eq!(
            ops.iter()
                .filter(|op| op.starts_with("eblen:"))
                .map(String::as_str)
                .collect::<Vec<_>>(),
            expected
        );
    }
}

#[test]
fn discovery_omcc_only_then_business_transaction_and_stale_epoch_protection() {
    let hw = Arc::new(FakeHardware::idle());
    hw.ploamu_queue
        .lock()
        .unwrap()
        .push_back((Some(false), sn_entry()));
    hw.ploamu_queue
        .lock()
        .unwrap()
        .push_back((Some(true), ranging_entry(0)));

    let rt = Arc::new(Zx201Runtime::with_hardware(hw.clone()));
    rt.initialize(true).unwrap();
    rt.run_discovery_cycle(false).unwrap();
    assert_eq!(rt.diagnostics().active_onus, 1);
    assert_eq!(rt.diagnostics().bwmap_commits, 1);
    assert!(!hw.ops().iter().any(|op| op.starts_with("assign_alloc:")));

    // OMCI-only discovery keeps business forwarding gated; explicit
    // provisioning arms it through the shared business transaction contract.
    rt.run_discovery_cycle(true).unwrap();
    let mut tx = Zx201BusinessTransaction::open_with_runtime(rt.clone(), 0, Some(1)).unwrap();
    assert_eq!(
        tx.prepare_business_alloc().unwrap(),
        AllocPreparation::SoftwarePloamSent
    );
    assert_eq!(
        tx.configure_grant_floors(None, Some(1300)).unwrap(),
        GrantFloorEffect::UnsupportedByPlatform
    );
    let before_commit = rt.diagnostics().bwmap_commits;
    tx.commit().unwrap();
    assert!(rt.diagnostics().bwmap_commits > before_commit);
    assert!(hw.ops().iter().any(|op| op == "assign_alloc:0:0x100"));
    assert!(hw.ops().iter().any(|op| op == "tcont:0x100:0:true"));
    assert!(hw.ops().iter().any(|op| op == "gem_dest:0x100:1"));

    rt.retire_onu(0, 1).unwrap();
    let err = Zx201BusinessTransaction::open_with_runtime(rt.clone(), 0, Some(1))
        .err()
        .unwrap();
    assert_eq!(err.kind(), io::ErrorKind::NotConnected);
    drop(tx);
    assert!(rt.ensure_epoch(0, Some(1)).is_err());

    rt.shutdown().unwrap();
}

#[test]
fn raw_gpon_dying_gasp_retires_only_the_target_onu() {
    let hw = Arc::new(FakeHardware::idle());
    let mut other = sn_entry();
    other.payload[4] ^= 1;
    hw.ploamu_queue.lock().unwrap().extend([
        (Some(false), sn_entry()),
        (Some(false), other),
        (Some(true), ranging_entry(0)),
        (Some(true), ranging_entry(1)),
    ]);

    let rt = Zx201Runtime::with_hardware(hw.clone());
    rt.initialize(true).unwrap();
    rt.run_discovery_cycle(true).unwrap();
    assert_eq!(rt.diagnostics().active_onus, 2);
    let commits = rt.diagnostics().bwmap_commits;

    // First word carries ONU-ID and message ID; word 3 bit 9 is the MAC CRC flag.
    let pee = fpp::PloamuEntry::decode([0x0006_0000, 0, 0, 0, 0, 0]);
    let bad_crc = fpp::PloamuEntry::decode([0x0003_0000, 0, 0, 0x200, 0, 0]);
    let unknown_onu = fpp::PloamuEntry::decode([0xfe03_0000, 0, 0, 0, 0, 0]);
    hw.ploamu_queue
        .lock()
        .unwrap()
        .extend([(None, pee), (None, bad_crc), (None, unknown_onu)]);
    let poll = rt.poll_ploamu_events().unwrap();
    assert!(!poll.map_changed);
    assert_eq!(poll.frames.len(), 1);
    assert_eq!(poll.frames[0].message_id, 0x06);
    assert_eq!(rt.diagnostics().active_onus, 2);
    assert_eq!(rt.diagnostics().bwmap_commits, commits);

    let dg = fpp::PloamuEntry::decode([0x0003_0000, 0, 0, 0, 0, 0]);
    hw.ploamu_queue.lock().unwrap().push_back((None, dg));
    assert!(rt.poll_ploamu_events().unwrap().map_changed);
    let remaining = rt.active_slots().unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].onu_id, 1);
    assert!(hw.ops().iter().any(|op| op == "gem_dest:0x100:0"));
    assert!(!hw.ops().iter().any(|op| op == "gem_dest:0x101:0"));
    assert_eq!(rt.diagnostics().bwmap_commits, commits + 1);
    rt.shutdown().unwrap();
}

#[test]
fn fifo_read_error_after_dying_gasp_does_not_skip_cleanup() {
    let hw = Arc::new(FakeHardware::idle());
    hw.ploamu_queue
        .lock()
        .unwrap()
        .extend([(Some(false), sn_entry()), (Some(true), ranging_entry(0))]);
    let rt = Zx201Runtime::with_hardware(hw.clone());
    rt.initialize(true).unwrap();
    rt.run_discovery_cycle(true).unwrap();
    let commits = rt.diagnostics().bwmap_commits;

    let pee = fpp::PloamuEntry::decode([0x0006_0000, 0, 0, 0, 0, 0]);
    let dg = fpp::PloamuEntry::decode([0x0003_0000, 0, 0, 0, 0, 0]);
    hw.ploamu_queue
        .lock()
        .unwrap()
        .extend([(None, pee), (None, dg)]);
    hw.fail_empty_fifo.store(true, Ordering::Relaxed);
    assert!(rt.poll_ploamu_events().is_err());
    assert!(rt.active_slots().unwrap().is_empty());
    assert_eq!(rt.diagnostics().bwmap_commits, commits + 1);
    assert_eq!(
        rt.state.lock().unwrap().registry.retiring_slots().count(),
        0
    );

    hw.fail_empty_fifo.store(false, Ordering::Relaxed);
    let poll = rt.poll_ploamu_events().unwrap();
    assert_eq!(poll.frames.len(), 1);
    assert_eq!(poll.frames[0].message_id, 0x06);
    rt.shutdown().unwrap();
}

#[test]
fn retirement_quarantines_id_until_cleanup_and_bwmap_commit_succeed() {
    let hw = Arc::new(FakeHardware::idle());
    let rt = Zx201Runtime::with_hardware(hw.clone());
    rt.initialize(true).unwrap();
    let register = || {
        hw.ploamu_queue
            .lock()
            .unwrap()
            .extend([(Some(false), sn_entry()), (Some(true), ranging_entry(0))]);
        rt.run_discovery_cycle(true)
    };
    register().unwrap();
    let epoch = rt.active_slots().unwrap()[0].epoch;

    hw.fail_data_drop.store(true, Ordering::Relaxed);
    let dg = fpp::PloamuEntry::decode([0x0003_0000, 0, 0, 0, 0, 0]);
    hw.ploamu_queue.lock().unwrap().push_back((None, dg));
    assert!(rt.poll_ploamu_events().unwrap().map_changed);
    assert!(rt.active_slots().unwrap().is_empty());
    assert!(rt.ensure_epoch(0, Some(epoch)).is_err());
    {
        let mut guard = rt.state.lock().unwrap();
        assert_eq!(guard.registry.retiring_slots().count(), 1);
        let slot = guard.registry.discover(*b"TEST", [0; 4]).unwrap();
        assert_eq!(slot.onu_id, 1);
    }

    hw.fail_data_drop.store(false, Ordering::Relaxed);
    hw.fail_bwmap_switch.store(true, Ordering::Relaxed);
    {
        let _hw = rt.hw_lock.lock().unwrap();
        assert!(rt.reconcile_retirements_locked(true, true).is_err());
        assert_eq!(
            rt.state.lock().unwrap().registry.retiring_slots().count(),
            1
        );
    }
    hw.fail_bwmap_switch.store(false, Ordering::Relaxed);
    rt.state.lock().unwrap().next_retirement_retry = None;
    assert!(!rt.poll_ploamu_events().unwrap().map_changed);
    assert_eq!(
        rt.state.lock().unwrap().registry.retiring_slots().count(),
        0
    );
    register().unwrap();
    let new_epoch = rt.ensure_epoch(0, None).unwrap();
    assert!(new_epoch > epoch);
    assert!(rt.retire_onu(0, epoch).is_err());
    assert_eq!(rt.ensure_epoch(0, Some(new_epoch)).unwrap(), new_epoch);
    rt.shutdown().unwrap();
}

#[test]
fn shutdown_parks_tx_and_retries_failed_purge_before_restoring_mac() {
    let hw = Arc::new(FakeHardware::idle());
    let rt = Zx201Runtime::with_hardware(hw.clone());
    rt.initialize(true).unwrap();
    hw.ploamu_queue
        .lock()
        .unwrap()
        .extend([(Some(false), sn_entry()), (Some(true), ranging_entry(0))]);
    rt.run_discovery_cycle(true).unwrap();
    let epoch = rt.ensure_epoch(0, None).unwrap();
    hw.fail_gem_flush.store(true, Ordering::Relaxed);

    assert!(rt.shutdown().unwrap_err().to_string().contains("GEM flush"));
    assert!(!hw.read_laser_enabled().unwrap());
    assert!(rt.ensure_epoch(0, Some(epoch)).is_err());
    assert!(rt.initialize(true).is_err());
    assert!(hw
        .ops()
        .ends_with(&["flush_gem:0x100".into(), "idle_bwmap".into()]));
    assert!(!hw.ops().contains(&"restore".into()));

    hw.fail_gem_flush.store(false, Ordering::Relaxed);
    rt.shutdown().unwrap();
    assert_eq!(rt.diagnostics().cleanup_ok, Some(true));
    assert!(hw.ops().ends_with(&[
        "flush_gem:0x100".into(),
        "idle_bwmap".into(),
        "restore".into()
    ]));
    assert_eq!(
        rt.state.lock().unwrap().registry.retiring_slots().count(),
        0
    );
}

#[test]
fn retirement_blocks_onu_id_reuse_while_gem_flush_fails() {
    let hw = Arc::new(FakeHardware::idle());
    let rt = Zx201Runtime::with_hardware(hw.clone());
    rt.initialize(true).unwrap();

    hw.ploamu_queue
        .lock()
        .unwrap()
        .extend([(Some(false), sn_entry()), (Some(true), ranging_entry(0))]);
    rt.run_discovery_cycle(true).unwrap();
    let old_epoch = rt.ensure_epoch(0, None).unwrap();

    hw.fail_gem_flush.store(true, Ordering::Relaxed);
    let err = rt.retire_onu(0, old_epoch).unwrap_err();
    assert!(err.to_string().contains("GEM flush"));
    assert!(rt.active_slots().unwrap().is_empty());
    assert!(rt.ensure_epoch(0, Some(old_epoch)).is_err());
    assert_eq!(
        rt.state.lock().unwrap().registry.retiring_slots().count(),
        1
    );

    // A newly discovered peer must not reuse ONU-ID 0 while GEM flush is unconfirmed.
    // Discovery still registers the peer on ONU-ID 1 and surfaces the pending flush error.
    let mut peer = sn_entry();
    peer.payload[4] ^= 1;
    hw.ploamu_queue
        .lock()
        .unwrap()
        .extend([(Some(false), peer), (Some(true), ranging_entry(1))]);
    let disc_err = rt.run_discovery_cycle(true).unwrap_err();
    assert!(disc_err.to_string().contains("GEM flush"));
    let active = rt.active_slots().unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].onu_id, 1);

    // Once hardware GEM flush succeeds on retry, ONU-ID 0 leaves retirement and can be reused.
    hw.fail_gem_flush.store(false, Ordering::Relaxed);
    rt.state.lock().unwrap().next_retirement_retry = None;
    assert!(!rt.poll_ploamu_events().unwrap().map_changed);
    assert_eq!(
        rt.state.lock().unwrap().registry.retiring_slots().count(),
        0
    );

    let mut third = sn_entry();
    third.payload[4] ^= 2;
    hw.ploamu_queue
        .lock()
        .unwrap()
        .extend([(Some(false), third), (Some(true), ranging_entry(0))]);
    rt.run_discovery_cycle(true).unwrap();
    assert!(rt.ensure_epoch(0, None).unwrap() > old_epoch);
    rt.shutdown().unwrap();
}

#[test]
fn acknowledged_reboot_blocks_only_its_serial_until_holdoff_expires() {
    let hw = Arc::new(FakeHardware::idle());
    let rt = Zx201Runtime::with_hardware(hw.clone());
    rt.initialize(true).unwrap();
    hw.ploamu_queue
        .lock()
        .unwrap()
        .extend([(Some(false), sn_entry()), (Some(true), ranging_entry(0))]);
    rt.run_discovery_cycle(true).unwrap();
    let old_epoch = rt.ensure_epoch(0, None).unwrap();
    rt.retire_onu(0, old_epoch).unwrap();

    let mut peer = sn_entry();
    peer.payload[4] ^= 1;
    hw.ploamu_queue.lock().unwrap().extend([
        (Some(false), sn_entry()),
        (Some(false), peer),
        (Some(true), ranging_entry(0)),
    ]);
    rt.run_discovery_cycle(true).unwrap();
    assert_ne!(
        rt.active_slots().unwrap()[0].serial,
        sn_entry().serial_number().unwrap().1
    );
    assert!(rt.diagnostics().fast_discovery_active);
    let peer_epoch = rt.ensure_epoch(0, None).unwrap();

    for until in rt
        .state
        .lock()
        .unwrap()
        .reboot_rediscovery_after
        .values_mut()
    {
        *until = Instant::now();
    }
    hw.ploamu_queue
        .lock()
        .unwrap()
        .extend([(Some(false), sn_entry()), (Some(true), ranging_entry(1))]);
    rt.run_discovery_cycle(true).unwrap();
    assert!(rt.ensure_epoch(1, None).unwrap() > old_epoch);
    assert_eq!(rt.ensure_epoch(0, None).unwrap(), peer_epoch);
    let rebooted_epoch = rt.ensure_epoch(1, None).unwrap();
    assert!(!rt.retire_optical_alarm_slots(&[(1, old_epoch)]).unwrap());
    assert!(rt
        .retire_optical_alarm_slots(&[(1, rebooted_epoch)])
        .unwrap());
    assert!(rt.ensure_epoch(1, None).is_err());
    assert_eq!(rt.ensure_epoch(0, None).unwrap(), peer_epoch);
    rt.shutdown().unwrap();
}

#[test]
fn onu_alarm_sampling_is_o5_only_and_does_not_retire_the_slot() {
    let hw = Arc::new(FakeHardware::idle());
    let rt = Zx201Runtime::with_hardware(hw.clone());
    rt.initialize(true).unwrap();
    let mut pending = sn_entry();
    pending.payload[4] ^= 1;
    hw.ploamu_queue.lock().unwrap().extend([
        (Some(false), sn_entry()),
        (Some(false), pending),
        (Some(true), ranging_entry(0)),
    ]);
    rt.run_discovery_cycle(false).unwrap();
    assert_eq!(rt.diagnostics().pending_ranging, 1);
    let epoch = rt.ensure_epoch(0, None).unwrap();
    let before = hw.ops().len();
    let samples = rt.sample_onu_alarms().unwrap();
    assert_eq!(
        samples.into_iter().collect::<Vec<_>>(),
        vec![((0, epoch), Ok(3))]
    );
    assert_eq!(&hw.ops()[before..], &["onu_alarm:0"]);
    assert!(rt.ensure_epoch(0, Some(epoch)).is_ok());
    rt.set_laser(false).unwrap();
    assert!(rt.sample_onu_alarms().unwrap().is_empty());
    rt.shutdown().unwrap();
}

#[test]
fn stuck_o4_slot_retires_after_max_ranging_attempts() {
    let hw = Arc::new(FakeHardware::idle());
    hw.ploamu_queue
        .lock()
        .unwrap()
        .push_back((Some(false), sn_entry()));

    let rt = Zx201Runtime::with_hardware(hw.clone());
    rt.initialize(true).unwrap();
    for attempt in 0..MAX_O4_RANGING_ATTEMPTS {
        rt.run_discovery_cycle(false).unwrap();
        let expected_pending = usize::from(attempt + 1 < MAX_O4_RANGING_ATTEMPTS);
        assert_eq!(rt.diagnostics().pending_ranging, expected_pending);
    }
    assert_eq!(rt.diagnostics().active_onus, 0);
    assert!(rt.active_slots().unwrap().is_empty());
    assert!(hw.ops().iter().any(|op| op == "ploamd:00:05"));
    rt.shutdown().unwrap();
}

#[test]
fn poll_errors_propagate_instead_of_being_swallowed() {
    let mut hw = FakeHardware::idle();
    hw.poll_err = Some(io::ErrorKind::BrokenPipe);
    let rt = Zx201Runtime::with_hardware(Arc::new(hw));
    rt.initialize(true).unwrap();
    assert_eq!(
        rt.run_discovery_cycle(false).unwrap_err().kind(),
        io::ErrorKind::BrokenPipe
    );
    rt.shutdown().unwrap();
}

#[test]
fn set_laser_initializes_mac_when_deferred_from_master_only_start() {
    let hw = Arc::new(FakeHardware::idle());
    let rt = Zx201Runtime::with_hardware(hw.clone());

    rt.initialize(false).unwrap();
    assert!(rt.diagnostics().initialized);
    assert!(!rt.diagnostics().laser_on);
    assert_eq!(hw.ops(), vec!["claim_rx"]);

    let mac = rt.read_pon_mac().unwrap();
    assert_eq!(mac.tx_enabled, Some(false));
    assert_eq!(mac.fec_enabled, Some(false));
    assert_eq!(mac.raw, Some(fpp::DtxTxCfg::BIT_PONDIS_SOFT));

    rt.set_laser(true).unwrap();
    assert!(rt.diagnostics().laser_on);
    assert_eq!(
        hw.ops(),
        vec!["claim_rx", "prepare_optics", "init_mac", "laser:true"]
    );

    let mac = rt.read_pon_mac().unwrap();
    assert_eq!(mac.tx_enabled, Some(true));
    assert_eq!(
        mac.raw,
        Some(
            fpp::DtxTxCfg::BIT_ORDER
                | fpp::DtxTxCfg::BIT_AESEN
                | fpp::DtxTxCfg::BIT_SCREN
                | fpp::DtxTxCfg::BIT_TXEN
        )
    );

    let ops_before = hw.ops();
    rt.set_laser(true).unwrap();
    assert_eq!(hw.ops(), ops_before);

    rt.shutdown().unwrap();
    assert!(!rt.diagnostics().initialized);
    assert!(!rt.diagnostics().laser_on);
}

#[test]
fn disarm_onus_and_laser_off_clears_slots_and_keeps_controller_initialized() {
    let hw = Arc::new(FakeHardware::idle());
    hw.ploamu_queue
        .lock()
        .unwrap()
        .push_back((Some(false), sn_entry()));
    hw.ploamu_queue
        .lock()
        .unwrap()
        .push_back((Some(true), ranging_entry(0)));
    let rt = Zx201Runtime::with_hardware(hw.clone());
    rt.initialize(true).unwrap();
    rt.run_discovery_cycle(true).unwrap();
    assert_eq!(rt.diagnostics().active_onus, 1);

    rt.disarm_onus_and_laser_off().unwrap();
    let diag = rt.diagnostics();
    assert!(diag.initialized);
    assert!(!diag.laser_on);
    assert_eq!(diag.active_onus, 0);
    assert!(diag.fast_discovery_active);
    assert!(rt.active_slots().unwrap().is_empty());
    assert!(hw.ops().iter().any(|op| op == "ploamd:ff:05"));
    assert!(hw.ops().iter().any(|op| op == "laser:false"));

    rt.set_laser(true).unwrap();
    assert!(rt.diagnostics().laser_on);
    rt.shutdown().unwrap();
}

#[test]
fn business_transaction_prepare_sends_assign_alloc_id_and_preserves_private_ploam() {
    let hw = Arc::new(FakeHardware::idle());
    hw.ploamu_queue
        .lock()
        .unwrap()
        .push_back((Some(false), sn_entry()));
    hw.ploamu_queue
        .lock()
        .unwrap()
        .push_back((Some(true), ranging_entry(0)));
    let ack = fpp::PloamuEntry {
        onu_id: 0,
        msg_id: fpp::PLOAMU_MSG_ACK,
        payload: [0x0a, 0, 0x0a, 0x10, 0, 1, 0, 0, 0, 0],
        crc: 0,
        bit_shift: 0,
        is_sn_response: false,
        crc_error: false,
        is_ranging: false,
        actual_frame: 0,
        expected_frame: 0,
        expected_start: 0,
        actual_start: 0,
        vendor_ind: 0,
    };
    let priv_frame = fpp::PloamuEntry {
        onu_id: 0,
        msg_id: 0xee,
        payload: [1, 2, 3, 4, 5, 6, 7, 8, 9, 10],
        crc: 0,
        bit_shift: 0,
        is_sn_response: false,
        crc_error: false,
        is_ranging: false,
        actual_frame: 0,
        expected_frame: 0,
        expected_start: 0,
        actual_start: 0,
        vendor_ind: 0,
    };
    hw.ploamu_queue.lock().unwrap().push_back((None, ack));
    hw.ploamu_queue
        .lock()
        .unwrap()
        .push_back((None, priv_frame));

    let rt = Arc::new(Zx201Runtime::with_hardware(hw.clone()));
    rt.initialize(true).unwrap();
    rt.run_discovery_cycle(true).unwrap();
    let assign_before = hw
        .ops()
        .iter()
        .filter(|op| op.as_str() == "assign_alloc:0:0x100")
        .count();
    assert_eq!(assign_before, 1);

    let mut tx = Zx201BusinessTransaction::open_with_runtime(rt.clone(), 0, Some(1)).unwrap();
    assert_eq!(
        tx.prepare_business_alloc().unwrap(),
        AllocPreparation::SoftwarePloamSent
    );
    let assign_after = hw
        .ops()
        .iter()
        .filter(|op| op.as_str() == "assign_alloc:0:0x100")
        .count();
    assert_eq!(assign_after, 2);
    assert!(!hw.ops().iter().any(|op| op == "gem_dest:0x100:0"));

    let poll = rt.poll_ploamu_events().unwrap();
    assert!(!poll.map_changed);
    assert_eq!(poll.frames.len(), 1);
    assert_eq!(poll.frames[0].onu_id, 0);
    assert_eq!(poll.frames[0].message_id, 0xee);
    rt.shutdown().unwrap();
}

#[test]
fn cooldown_retirement_holds_id_briefly_then_allows_pinned_and_dynamic_reuse() {
    use crate::platform::zte_zx279201::driver::{Downstream, RetireCompletion};
    use std::time::Duration;

    struct CooldownPorts;
    impl Downstream for CooldownPorts {
        fn nni_present(&self) -> bool {
            true
        }
        fn nni_name(&self) -> &'static str {
            "fttr0"
        }
        fn bring_nni_up(&self, _: &AtomicBool) -> io::Result<()> {
            Ok(())
        }
        fn is_owned_port(&self, _: &str, _: u8) -> bool {
            true
        }
        fn set_port_up(&self, _: u8, _: bool) -> io::Result<()> {
            Ok(())
        }
        fn bring_all_ports_down(&self) -> io::Result<()> {
            Ok(())
        }
        fn remove_ports(&self) -> io::Result<()> {
            Ok(())
        }
        fn gem_vid(&self, _: u8) -> u16 {
            0
        }
        fn retire_port(&self, _: u8) -> io::Result<RetireCompletion> {
            Ok(RetireCompletion::Cooldown(Duration::from_secs(30)))
        }
    }

    static PORTS: CooldownPorts = CooldownPorts;
    let hw = Arc::new(FakeHardware::idle());
    let mut rt = Zx201Runtime::with_hardware(hw.clone());
    rt.downstream = Some(&PORTS);

    let (vendor, serial) = sn_entry().serial_number().unwrap();
    let sn_str = super::super::state::format_sn(vendor, serial);
    rt.set_onu_pins(std::collections::BTreeMap::from([(sn_str, 0)]));
    rt.initialize(true).unwrap();

    hw.ploamu_queue
        .lock()
        .unwrap()
        .extend([(Some(false), sn_entry()), (Some(true), ranging_entry(0))]);
    rt.run_discovery_cycle(true).unwrap();
    let epoch = rt.ensure_epoch(0, None).unwrap();

    // Retire via Dying_Gasp: enters bounded cooldown (not permanent quarantine).
    let dg = fpp::PloamuEntry::decode([0x0003_0000, 0, 0, 0, 0, 0]);
    hw.ploamu_queue.lock().unwrap().push_back((None, dg));
    assert!(rt.poll_ploamu_events().unwrap().map_changed);
    assert!(rt.diagnostics().fast_discovery_active);

    // During cooldown, neither the pinned ONU nor a dynamic ONU may reuse ID 0.
    {
        let mut guard = rt.state.lock().unwrap();
        assert_eq!(
            guard
                .registry
                .discover_on_sn(vendor, serial)
                .unwrap_err()
                .kind(),
            io::ErrorKind::AddrInUse
        );
        let dynamic = guard.registry.discover(*b"OTHR", [9, 8, 7, 6]).unwrap();
        assert_eq!(dynamic.onu_id, 1);
    }

    // Once cooldown expires, the pinned ONU reclaims ID 0 with a strictly newer epoch.
    {
        let mut guard = rt.state.lock().unwrap();
        guard
            .registry
            .expire_cooldowns(Instant::now() + Duration::from_secs(60));
    }
    hw.ploamu_queue
        .lock()
        .unwrap()
        .extend([(Some(false), sn_entry()), (Some(true), ranging_entry(0))]);
    rt.run_discovery_cycle(true).unwrap();
    let next_epoch = rt.ensure_epoch(0, None).unwrap();
    assert!(next_epoch > epoch);
    rt.shutdown().unwrap();
}

#[test]
fn optical_reconcile_recovers_from_unknown_after_cleanup_completes() {
    use super::{reconcile_optical_state, OpticalActor, OpticalBackend, OPTICAL_RECOVERY_BACKOFF};
    use fttr_api::OpticalState;
    use std::time::Duration;

    struct FakeOpticsBackend {
        cleanup_pending: bool,
        fail_quiesce: bool,
        desired: bool,
        tx_enabled: bool,
        reconcile_calls: u32,
    }

    impl OpticalBackend for FakeOpticsBackend {
        fn ready(&self) -> bool {
            true
        }
        fn cleanup_pending(&self) -> bool {
            self.cleanup_pending
        }
        fn quiesce(&mut self) -> io::Result<()> {
            if self.fail_quiesce {
                return Err(io::Error::other("transient quiesce failure"));
            }
            self.cleanup_pending = false;
            self.tx_enabled = false;
            Ok(())
        }
        fn set_tx(&mut self, enabled: bool) -> io::Result<()> {
            self.tx_enabled = enabled;
            Ok(())
        }
        fn reconcile_controls(&mut self, _master_enabled: bool) -> io::Result<()> {
            self.reconcile_calls += 1;
            Ok(())
        }
        fn read_tx(&mut self) -> io::Result<bool> {
            Ok(self.tx_enabled)
        }
        fn desired(&self) -> io::Result<bool> {
            Ok(self.desired)
        }
        fn save(&mut self, enabled: bool) -> io::Result<()> {
            self.desired = enabled;
            Ok(())
        }
    }

    let t0 = Instant::now();
    let mut optics = OpticalActor {
        state: OpticalState::Enabled,
    };
    let mut next_recovery = None;
    let mut backend = FakeOpticsBackend {
        cleanup_pending: true,
        fail_quiesce: true,
        desired: true,
        tx_enabled: false,
        reconcile_calls: 0,
    };

    // 1. Cleanup pending + quiesce failure keeps state Unknown and TX off.
    assert!(reconcile_optical_state(&mut optics, &mut backend, &mut next_recovery, t0).is_err());
    assert!(optics.state == OpticalState::Unknown);
    assert!(!backend.tx_enabled);

    // 2. Cleanup retry succeeds -> transitions Unknown -> Disabled with backoff.
    backend.fail_quiesce = false;
    reconcile_optical_state(
        &mut optics,
        &mut backend,
        &mut next_recovery,
        t0 + Duration::from_secs(1),
    )
    .unwrap();
    assert!(optics.state == OpticalState::Disabled);
    assert!(!backend.tx_enabled);
    assert!(next_recovery.is_some());

    // 3. Before backoff expires, stays Disabled.
    reconcile_optical_state(
        &mut optics,
        &mut backend,
        &mut next_recovery,
        t0 + Duration::from_secs(2),
    )
    .unwrap();
    assert!(optics.state == OpticalState::Disabled);
    assert!(!backend.tx_enabled);

    // 4. After backoff expires with desired=true, recovers cleanly to Enabled.
    reconcile_optical_state(
        &mut optics,
        &mut backend,
        &mut next_recovery,
        t0 + Duration::from_secs(1) + OPTICAL_RECOVERY_BACKOFF,
    )
    .unwrap();
    assert!(optics.state == OpticalState::Enabled);
    assert!(backend.tx_enabled);
    assert!(next_recovery.is_none());
    assert_eq!(backend.reconcile_calls, 1);

    // 5. If desired=false after cleanup, stays Disabled and never auto-enables.
    backend.desired = false;
    backend.cleanup_pending = true;
    reconcile_optical_state(
        &mut optics,
        &mut backend,
        &mut next_recovery,
        t0 + Duration::from_secs(10),
    )
    .unwrap();
    assert!(optics.state == OpticalState::Disabled);
    reconcile_optical_state(
        &mut optics,
        &mut backend,
        &mut next_recovery,
        t0 + Duration::from_secs(20),
    )
    .unwrap();
    assert!(optics.state == OpticalState::Disabled);
    assert!(!backend.tx_enabled);
    assert!(next_recovery.is_none());
}
