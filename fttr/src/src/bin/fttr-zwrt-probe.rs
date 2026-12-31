// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! Strictly read-only ZWRT native `/dev/peripheral` ABI probe.
//!
//! This tool never issues power, lease, laser, SerDes, OMCI, DBA or business
//! writes. It refuses unverified boards and an active native `zte-fttrd`.

use openwrt_fttr::platform::zte_zx279201::driver::zwrt;
use std::process;

fn usage() -> ! {
    eprintln!(
        "Usage: fttr-zwrt-probe\n  \
         Read-only ZWRT ZX279201 peripheral ABI probe; no hardware writes are issued."
    );
    process::exit(2);
}

fn main() {
    if std::env::args_os().nth(1).is_some() {
        usage();
    }
    match zwrt::probe_read_only() {
        Ok(report) => {
            println!("[+] {report}");
            println!(
                "    native_kmod={} native_service={} i2c_dt_node={}",
                report.profile.native_kmod,
                report.profile.native_service,
                report.profile.i2c_dt_node
            );
        }
        Err(error) => {
            eprintln!("[-] ZWRT read-only probe failed: {error}");
            process::exit(1);
        }
    }
}
