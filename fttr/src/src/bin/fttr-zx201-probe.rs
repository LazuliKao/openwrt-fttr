// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! Hardware probe and digital bring-up test for the ZX279201 mini-OLT.
use openwrt_fttr::platform::zte_zx279201::{driver::zx279201_uapi::abi as zx279201, fpp, optical};
#[cfg(feature = "zx279201-bench")]
use std::time::Duration;
use std::{env, process};

#[cfg(feature = "zx279201-bench")]
#[path = "fttr-zx201-probe/bringup.rs"]
mod bringup;
#[cfg(feature = "zx279201-bench")]
#[path = "fttr-zx201-probe/gem_arp.rs"]
mod gem_arp;
#[cfg(feature = "zx279201-bench")]
#[path = "fttr-zx201-probe/sweeps.rs"]
mod sweeps;
#[cfg(feature = "zx279201-bench")]
#[path = "fttr-zx201-probe/ux3326s.rs"]
mod ux3326s;

#[cfg(feature = "zx279201-bench")]
use bringup::{run_bringup, Bringup};
#[cfg(feature = "zx279201-bench")]
use sweeps::{run_laser_ab, run_mode1x_test, run_rx_diag, run_rxcfg_sweep, run_sn_listen};

fn print_snapshot(dev: &zx279201::Zx279201) {
    let info = dev.info().expect("GET_INFO failed");
    let stats = dev.stats().expect("GET_STATS failed");
    println!(
        "zx279201: version={} flags=0x{:x} addr_mask=0x{:x} rx_queued={}",
        info.version, info.flags, info.addr_mask, info.rx_queued
    );
    println!(
        "stats: rx={} rx_drops={} tx={} tx_errors={}",
        stats.rx_frames, stats.rx_drops, stats.tx_frames, stats.tx_errors
    );

    match fpp::MacSnapshot::read(dev) {
        Ok(snap) => {
            println!("mac.top_status     = 0x{:08x}", snap.top_status);
            println!("mac.gpon_init_done = 0x{:08x}", snap.gpon_init_done);
            println!("mac.urx_init_done  = 0x{:08x}", snap.urx_init_done);
            println!(
                "mac.dtx_tx_cfg     = 0x{:08x} (pondis_soft={} txen={} scren={} fecen={} aesen={})",
                snap.dtx_tx_cfg.0,
                snap.dtx_tx_cfg.pondis_soft(),
                snap.dtx_tx_cfg.tx_enabled(),
                snap.dtx_tx_cfg.scrambler_enabled(),
                snap.dtx_tx_cfg.fec_enabled(),
                snap.dtx_tx_cfg.aes_enabled(),
            );
            println!("mac.dtx_supercnt   = 0x{:08x}", snap.dtx_supercnt);
            println!(
                "mac.dtx_psync      = 0x{:08x} (gpon_ok={})",
                snap.dtx_psync,
                snap.psync_ok()
            );
            println!("mac.ploamd_ctrl    = 0x{:08x}", snap.ploamd_ctrl);
            println!("mac.dba_cbac       = 0x{:08x}", snap.dba_cbac);
            println!("mac.dba_tmctrl     = 0x{:08x}", snap.dba_tmctrl);
            println!("mac.dba_cpu_ctrl   = 0x{:08x}", snap.dba_cpu_ctrl);
            println!("mac.rsmcon_0       = 0x{:08x}", snap.rsmcon_0);
            println!("mac.mopc_en        = 0x{:08x}", snap.mopc_en);
            println!("mac.omci_tpid      = 0x{:08x}", snap.omci_tpid);
            println!("mac.eth_tpid       = 0x{:08x}", snap.eth_tpid);
            println!("mac.pon_serdes_pll = 0x{:08x}", snap.pon_serdes_pll);
            println!("mac.inner_link     = 0x{:08x}", snap.inner_link);
        }
        Err(e) => eprintln!("mac snapshot failed: {e}"),
    }

    let mut hdr = [0u8; 16];
    match optical::read_regs(0x00, &mut hdr) {
        Ok(()) => {
            let hex = hdr
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<Vec<_>>()
                .join(" ");
            println!(
                "ux3326 ({} @ 0x{:02x}) 0x00..0x0f: {hex}",
                optical::ux3326_bus().unwrap_or_else(|_| "FTTR I2C".into()),
                optical::UX3326_ADDR
            );
        }
        Err(e) => eprintln!("ux3326 read failed: {e}"),
    }
}

#[cfg(feature = "zx279201-bench")]
fn run_init_test(dev: &zx279201::Zx279201) {
    let result = fpp::probe_gpon_dtx(dev).expect("digital DTX probe failed");
    println!(
        "init_test: dtx_tx_cfg previous=0x{:08x} active=0x{:08x} restored",
        result.previous_cfg, result.active_cfg
    );
    let c0 = result.supercnt_before;
    let c1 = result.supercnt_after;
    println!(
        "init_test: dtx_supercnt c0={} c1={} delta={}",
        c0,
        c1,
        c1.wrapping_sub(c0)
    );

    println!(
        "init_test: ploamd No_Message busy cleared (dplm_ctl=0x{:08x})",
        result.ploamd_ctrl
    );
}

#[cfg(feature = "zx279201-bench")]
fn run_omci_tx_test(dev: &zx279201::Zx279201) {
    let before = dev.stats().expect("GET_STATS before failed");
    let dummy_omci = [0u8; fpp::OMCI_HW_CRC_PDU_LEN];
    let wire = fpp::encode_omci_eth_frame(&dummy_omci);
    let res = dev.tx_frame(zx279201::TPID_OMCI, 0, &wire);
    let after = dev.stats().expect("GET_STATS after failed");
    println!(
        "omci_tx_test: result={res:?} tx={}->{} tx_errors={}->{} rx={}->{}",
        before.tx_frames,
        after.tx_frames,
        before.tx_errors,
        after.tx_errors,
        before.rx_frames,
        after.rx_frames
    );
}

fn parse_u32_arg(raw: &str) -> u32 {
    if let Some(hex) = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16)
    } else {
        raw.parse::<u32>()
    }
    .unwrap_or_else(|e| {
        eprintln!("invalid register address '{raw}': {e}");
        process::exit(2);
    })
}

#[cfg(feature = "zx279201-bench")]
fn run_dba_check(dev: &zx279201::Zx279201) {
    for (label, reg) in [
        ("dba_cycmapa_g", fpp::REG_DBA_CYCMAPA_G),
        ("dba_cycmapb_g", fpp::REG_DBA_CYCMAPB_G),
        ("dba_cbac", fpp::REG_DBA_CBAC),
        ("dba_tmctrl", fpp::REG_DBA_TMCTRL),
        ("dba_cbas", fpp::REG_DBA_CBAS),
        ("dba_cpu_ctrl", fpp::REG_DBA_CPU_CTRL),
        ("dba_chs", fpp::REG_DBA_CHS),
        ("ursm_ind_cmd_040005", fpp::REG_URSM_IND_CMD),
        ("rsmcon_0_040009", fpp::REG_RSMCON_0),
        ("ursm_ind_cmd_041005", fpp::REG_URSM_IND_CMD_G_FPP),
        ("ursm_ind_sta_041006", fpp::REG_URSM_IND_STA_G_FPP),
        ("ursm_ind_data0_041007", fpp::REG_URSM_IND_DATA0_G_FPP),
        ("rsmcon_0_041009", fpp::REG_RSMCON_0_G_FPP),
    ] {
        match dev.reg_read(reg) {
            Ok(v) => println!("dba_check: {label:22} @ 0x{reg:06x} = 0x{v:08x}"),
            Err(e) => eprintln!("dba_check: {label:22} @ 0x{reg:06x} failed: {e}"),
        }
    }
    match fpp::dba_bwm_read_words(dev, 0, 0, 2) {
        Ok(words) => println!("dba_check: bwm_read(mem=0, addr=0, n=2) = {words:08x?}"),
        Err(e) => eprintln!("dba_check: bwm_read failed: {e}"),
    }
    match fpp::dba_map_entry_read(dev, 0, 0) {
        Ok((w0, w1)) => println!("dba_check: mapa_gpon[0] = (0x{w0:08x}, 0x{w1:08x})"),
        Err(e) => eprintln!("dba_check: mapa_gpon[0] failed: {e}"),
    }
    match fpp::dba_map_entry_read(dev, 1, 0) {
        Ok((w0, w1)) => println!("dba_check: mapb_gpon[0] = (0x{w0:08x}, 0x{w1:08x})"),
        Err(e) => eprintln!("dba_check: mapb_gpon[0] failed: {e}"),
    }
    match fpp::poll_ploamu(dev) {
        Ok(Some(e)) => println!(
            "dba_check: ploamu pending onu={} msg=0x{:02x} sn={} crc_err={}",
            e.onu_id, e.msg_id, e.is_sn_response, e.crc_error
        ),
        Ok(None) => println!("dba_check: ploamu fifo empty (upppfdts=0)"),
        Err(e) => eprintln!("dba_check: ploamu poll failed: {e}"),
    }
    match fpp::urx_ind_read_words(dev, 0, 0, 2) {
        Ok(words) => println!("dba_check: urx_read(mem=0, addr=0, n=2) = {words:08x?}"),
        Err(e) => eprintln!("dba_check: urx_read failed: {e}"),
    }
}

#[cfg(feature = "zx279201-bench")]
fn run_bwmap_rw_test(dev: &zx279201::Zx279201) {
    let st = fpp::dba_map_state(dev).expect("read dba_map_state failed");
    let inactive = st.inactive_map();
    let req_res = fpp::dba_bwm_req(dev);
    let ack_res = fpp::dba_bwm_ack(dev, Duration::from_millis(50));
    println!(
        "bwmap_rw_test: req={req_res:?} ack={ack_res:?} cpu_ctrl=0x{:08x} chs=0x{:08x}",
        dev.reg_read(fpp::REG_DBA_CPU_CTRL).unwrap_or(0),
        dev.reg_read(fpp::REG_DBA_CHS).unwrap_or(0)
    );
    let orig = fpp::dba_map_entry_read(dev, inactive, 0).expect("read inactive map[0] failed");
    let (tw0, tw1) = fpp::encode_gpon_bwmap_item(0x0ff, 0x0100, 0x0140, true, false, false, 1);
    fpp::dba_map_entry_write(dev, inactive, 0, tw0, tw1).expect("write inactive map[0] failed");
    let readback =
        fpp::dba_map_entry_read(dev, inactive, 0).expect("readback inactive map[0] failed");
    let _ = fpp::dba_map_entry_write(dev, inactive, 0, orig.0, orig.1);
    let _ = fpp::dba_bwm_opt_done(dev);
    println!(
        "bwmap_rw_test: inactive_map={} orig=(0x{:08x},0x{:08x}) wrote=(0x{:08x},0x{:08x}) readback=(0x{:08x},0x{:08x}) match={}",
        inactive, orig.0, orig.1, tw0, tw1, readback.0, readback.1, readback == (tw0, tw1)
    );
}

#[cfg(feature = "zx279201-bench")]
fn require_av5_probe(option: &str) {
    use fttr_core::platform::zx279201::Board;
    if !matches!(Board::detect(), Ok(Board::G7615Av5)) {
        eprintln!("{option}: this diagnostic write sequence requires a G7615AV5");
        process::exit(2);
    }
}

fn main() {
    if cfg!(feature = "platform-zte-zx279201-zwrt") {
        eprintln!("multiple ZX279201 drivers compiled; refusing own-UAPI hardware diagnostics");
        process::exit(2);
    }
    let args: Vec<String> = env::args().skip(1).collect();
    if args
        .first()
        .is_some_and(|arg| arg == "--ux3326s-plan-check")
    {
        let (path, readback) = match args.as_slice() {
            [_, path] => (path, None),
            [_, path, readback] => (path, Some(std::path::Path::new(readback))),
            _ => {
                eprintln!("Usage: fttr-zx201-probe --ux3326s-plan-check <factory-jffs2-image> [pre-latch-readback.bin]");
                process::exit(2);
            }
        };
        match fttr_core::zte_calibration::check_ux3326s_olt_layout(
            std::path::Path::new(path),
            readback,
        ) {
            Ok(count) if readback.is_some() => {
                println!("UX3326S: verified {count} pre-latch register bytes offline")
            }
            Ok(count) => println!("UX3326S: prepared {count} register values offline"),
            Err(err) => {
                eprintln!("UX3326S plan: {err}");
                process::exit(1);
            }
        }
        return;
    }
    if args.first().is_some_and(|arg| arg == "--factory-cal-check") {
        use fttr_core::zte_calibration::FactoryFormat;
        let [_, chip, input, path] = args.as_slice() else {
            eprintln!("Usage: fttr-zx201-probe --factory-cal-check <ux3326|ux3326s> <record|jffs2> <path>");
            process::exit(2);
        };
        let format = match chip.as_str() {
            "ux3326" => FactoryFormat::Ux3326,
            "ux3326s" => FactoryFormat::Ux3326s,
            _ => {
                eprintln!("expected ux3326 or ux3326s");
                process::exit(2);
            }
        };
        let path = std::path::Path::new(path);
        let result = match input.as_str() {
            "record" => format.inspect_file(path),
            "jffs2" => format.inspect_image(path),
            _ => {
                eprintln!("expected record or jffs2");
                process::exit(2);
            }
        };
        match result {
            Ok(table) if table.valid => println!(
                "{}: valid per-unit record ({} bytes)",
                table.source, table.size
            ),
            Ok(table) => {
                eprintln!(
                    "{}: {}",
                    table.source,
                    table.error.as_deref().unwrap_or("invalid record")
                );
                process::exit(1);
            }
            Err(err) => {
                eprintln!("factory calibration check: {err}");
                process::exit(1);
            }
        }
        return;
    }
    if let [arg, path] = args.as_slice() {
        if arg == "--cal-check" {
            match optical::inspect_calibration_file(std::path::Path::new(path)) {
                Ok(fmt) => println!("cal_check: {path} -> {fmt:?} valid={:?}", fmt.crc_valid()),
                Err(e) => {
                    eprintln!("cal_check: {path} failed: {e}");
                    process::exit(1);
                }
            }
            return;
        }
    }
    if args.is_empty()
        || args.as_slice() == ["--snapshot"]
        || (args.len() == 2 && args[0] == "--read")
    {
        let dev = zx279201::Zx279201::open_readonly().unwrap_or_else(|e| {
            eprintln!("open {} failed: {e}", zx279201::DEVICE_PATH);
            process::exit(1);
        });
        if args.len() == 2 {
            let addr = parse_u32_arg(&args[1]);
            match dev.reg_read(addr) {
                Ok(value) => println!("reg 0x{addr:06x} = 0x{value:08x}"),
                Err(e) => {
                    eprintln!("reg 0x{addr:06x} read failed: {e}");
                    process::exit(1);
                }
            }
        } else {
            print_snapshot(&dev);
        }
        return;
    }
    #[cfg(feature = "zx279201-bench")]
    run_bench(&args);
    #[cfg(not(feature = "zx279201-bench"))]
    {
        eprintln!("unsupported read-only diagnostic argument");
        process::exit(2);
    }
}

#[cfg(feature = "zx279201-bench")]
fn run_bench(args: &[String]) {
    let _owner = openwrt_fttr::optical::claim_owner().unwrap_or_else(|e| {
        eprintln!("optical owner unavailable: {e}");
        process::exit(1);
    });
    if args.first().is_some_and(|arg| arg == "--ux3326s-capture") {
        let [_, isolated, bus, output] = args else {
            eprintln!(
                "Usage: fttr-zx201-probe --ux3326s-capture --isolated /dev/i2c-N <new-output.bin>"
            );
            process::exit(2);
        };
        if isolated != "--isolated" {
            eprintln!("isolated bench required");
            process::exit(2);
        }
        match ux3326s::capture_to_file(bus, std::path::Path::new(output)) {
            Ok(count) => println!("UX3326S: captured {count} register bytes; selector restored"),
            Err(err) => {
                eprintln!("UX3326S capture: {err}");
                process::exit(1);
            }
        }
        return;
    }
    if args.iter().any(|arg| arg == "--gem-arp") {
        if args.first().is_none_or(|arg| arg != "--gem-arp") {
            eprintln!("Usage: {} (standalone, isolated PON only)", gem_arp::USAGE);
            process::exit(2);
        }
        if args.get(1).is_some_and(|arg| arg == "--help") && args.len() == 2 {
            println!("Usage: {} (standalone, isolated PON only)", gem_arp::USAGE);
            return;
        }
        require_av5_probe("--gem-arp");
        let result = gem_arp::Probe::open(&args[1..]).and_then(|arp| {
            run_bringup(
                arp.rx.device(),
                Bringup {
                    secs: 8,
                    max_onus: 1,
                    omcc_only: false,
                    rxcfg_val: 0x00ee,
                    steady_probe: false,
                    gem_test: false,
                },
                Some(&arp),
            )
        });
        if let Err(e) = result {
            eprintln!("gem-arp: {e}");
            process::exit(1);
        }
        return;
    }
    let dev = match zx279201::Zx279201::open() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("open {} failed: {e}", zx279201::DEVICE_PATH);
            process::exit(1);
        }
    };

    let info = dev.info().unwrap_or_else(|e| {
        eprintln!("GET_INFO failed: {e}");
        process::exit(1);
    });
    if info.version != zx279201::UAPI_VERSION {
        eprintln!("incompatible ZX279201 ABI version {}", info.version);
        process::exit(1);
    }
    let init_full = args.iter().any(|a| a == "--init-full");
    let clear_tx_dis = args.iter().any(|a| a == "--clear-tx-dis");
    let omcc_only = args.iter().any(|a| a == "--omcc-only");
    let steady_probe = args.iter().any(|a| a == "--steady-probe");
    let gem_test = args.iter().any(|a| a == "--gem-test");
    let rxcfg_val = args
        .windows(2)
        .find(|w| w[0] == "--rxcfg")
        .map(|w| parse_u32_arg(&w[1]))
        .unwrap_or(0x00ee);
    let max_onus = args
        .windows(2)
        .find(|w| w[0] == "--max-onus")
        .and_then(|w| w[1].parse::<usize>().ok())
        .unwrap_or(16);
    let mut i = 0;
    while i < args.len() {
        if matches!(
            args[i].as_str(),
            "--init-test"
                | "--serdes-init"
                | "--omci-tx-test"
                | "--dba-check"
                | "--bwmap-rw-test"
                | "--rxcfg-sweep"
                | "--rx-diag"
                | "--laser-ab"
                | "--mode1x-test"
                | "--bringup"
                | "--sn-listen"
        ) {
            require_av5_probe(&args[i]);
            if let Err(e) = dev.claim() {
                eprintln!("claim {} failed: {e}", zx279201::DEVICE_PATH);
                process::exit(1);
            }
        }
        match args[i].as_str() {
            "--init-full" | "--clear-tx-dis" | "--omcc-only" | "--steady-probe" | "--gem-test" => {}
            "--max-onus" | "--rxcfg" => {
                i += 1;
            }
            "--init-test" => run_init_test(&dev),
            "--serdes-init" => match fpp::init_gpon_pon_serdes(&dev) {
                Ok((pll, rx)) => println!(
                    "serdes_init: OK pll=0x{pll:08x} (lock={}) rx=0x{rx:08x} (los={} cdr_lock={})",
                    pll & 1,
                    rx & 1,
                    (rx >> 1) & 1
                ),
                Err(e) => {
                    eprintln!("serdes_init: FAILED: {e}");
                    process::exit(1);
                }
            },
            "--omci-tx-test" => run_omci_tx_test(&dev),
            "--snapshot" => print_snapshot(&dev),
            "--dba-check" => run_dba_check(&dev),
            "--bwmap-rw-test" => run_bwmap_rw_test(&dev),
            "--rxcfg-sweep" => run_rxcfg_sweep(&dev),
            "--rx-diag" => run_rx_diag(&dev),
            "--laser-ab" => run_laser_ab(&dev),
            "--mode1x-test" => run_mode1x_test(&dev),
            "--bringup" => {
                i += 1;
                let secs = args.get(i).and_then(|s| s.parse::<u64>().ok()).unwrap_or(8);
                if let Err(e) = run_bringup(
                    &dev,
                    Bringup {
                        secs,
                        max_onus,
                        omcc_only,
                        rxcfg_val,
                        steady_probe,
                        gem_test,
                    },
                    None,
                ) {
                    eprintln!("bringup: {e}");
                    process::exit(1);
                }
            }
            "--sn-listen" => {
                i += 1;
                let secs = args.get(i).and_then(|s| s.parse::<u64>().ok()).unwrap_or(5);
                run_sn_listen(&dev, secs, init_full, clear_tx_dis);
            }
            "--read" => {
                i += 1;
                let Some(raw) = args.get(i) else {
                    eprintln!("--read requires an address");
                    process::exit(2);
                };
                let addr = parse_u32_arg(raw);
                match dev.reg_read(addr) {
                    Ok(v) => println!("reg 0x{addr:06x} = 0x{v:08x}"),
                    Err(e) => eprintln!("reg 0x{addr:06x} read failed: {e}"),
                }
            }
            "--cal-check" => {
                i += 1;
                let Some(path) = args.get(i) else {
                    eprintln!("--cal-check requires a path");
                    process::exit(2);
                };
                match optical::inspect_calibration_file(std::path::Path::new(path)) {
                    Ok(fmt) => println!("cal_check: {path} -> {fmt:?} valid={:?}", fmt.crc_valid()),
                    Err(e) => eprintln!("cal_check: {path} failed: {e}"),
                }
            }
            other => {
                eprintln!("unknown arg: {other}");
                process::exit(2);
            }
        }
        i += 1;
    }
}
