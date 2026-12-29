//! HM2004-DU hardware owner and activation schedule.
use std::io::{self, Write};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::activation::{clear_offline_hardware, RangingSession};
use crate::ipc::{self, SubDevice};
use crate::model::IpcResponse;
use crate::platform::context::PlatformContext;
use crate::platform::h3c_hm2004_du::{
    calibration as optical_calibration, diagnostics as fpga_diag, firmware as fpga, fmcs as bosa,
};
use crate::pon_engine::ploam::{
    OnuState, PloamFrame, PLOAM_REQUEST_PASSWORD, PLOAM_UPSTREAM_DYING_GASP,
    PLOAM_UPSTREAM_PASSWORD,
};
use crate::pon_engine::PonEngine;
use std::collections::{BTreeMap, BTreeSet};

mod calibration;
use crate::controller::ipc_server;
mod ubus;

use crate::controller::optical_owner::{
    OpticalActor, OpticalBackend, OpticalClient, OpticalCommand, OpticalReplyExt,
};
use fttr_api::{OpticalReply, OpticalState};

use crate::platform::slot_epoch::SlotEpochRegistry;

static SLOT_EPOCHS: SlotEpochRegistry = SlotEpochRegistry::new();

pub(super) fn slot_epochs() -> &'static SlotEpochRegistry {
    &SLOT_EPOCHS
}

fn retire_online(
    id: u8,
    online: &mut BTreeMap<u8, RangingSession>,
    services: &mut super::service::Services,
    engine: &Mutex<PonEngine>,
    pending_cleanup: &mut BTreeSet<u8>,
    reason: &str,
) {
    if online.remove(&id).is_some() {
        slot_epochs().deactivate(id);
        services.stop(id);
        engine.lock().unwrap().mark_offline(id);
        let _ = super::vport::set_port_up(id, false);
        pending_cleanup.insert(id);
        println!("[-] ONU {id} left O5 ({reason}); independent cleanup scheduled");
    }
}

pub(crate) struct RuntimeOptics<'a> {
    pub ready: bool,
    pub hardware_ready: &'a AtomicBool,
    pub stopping: &'a AtomicBool,
    pub ranging: &'a mut Option<RangingSession>,
    pub online: &'a mut BTreeMap<u8, RangingSession>,
    pub pending_cleanup: &'a mut BTreeSet<u8>,
    pub services: &'a mut super::service::Services,
    pub engine: &'a Mutex<PonEngine>,
    #[cfg(feature = "npu")]
    pub npu: Option<&'a crate::npu::ServiceHandle>,
}

impl RuntimeOptics<'_> {
    pub(crate) fn quiesce_with(
        &mut self,
        mut lower_carrier: impl FnMut(u8) -> io::Result<()>,
    ) -> io::Result<()> {
        self.pending_cleanup.extend(self.online.keys().copied());
        if let Some(session) = self.ranging.take() {
            self.pending_cleanup.insert(session.id);
        }
        self.online.clear();
        slot_epochs().clear_all();
        let mut errors = Vec::new();
        for &id in self.pending_cleanup.iter() {
            self.services.stop(id);
            match self.engine.lock() {
                Ok(mut engine) => engine.mark_offline(id),
                Err(error) => errors.push(error.to_string()),
            }
            if let Err(error) = lower_carrier(id) {
                errors.push(format!("ONU {id} carrier: {error}"));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(io::Error::other(errors.join("; ")))
        }
    }
}

impl OpticalBackend for RuntimeOptics<'_> {
    fn validate_calibration(&self) -> io::Result<()> {
        optical_calibration::resolve().map(|_| ())
    }
    fn validate_fpga_firmware(&self) -> io::Result<()> {
        let configured = crate::optical::load_fpga_firmware_source()?;
        fttr_core::h3c_firmware_source::inspect(configured)?;
        fttr_core::h3c_firmware::wait_for_driver(Duration::from_secs(5))
    }
    fn apply_fpga_firmware(&mut self) -> io::Result<()> {
        let hardware_ready = self.hardware_ready;
        initialize_fpga(self.stopping, true, || {
            self.ready = false;
            hardware_ready.store(false, Ordering::Release);
        })?;
        bosa::set_optical_tx_enable(false)?;
        initialize_runtime_services(self.stopping)?;
        // Allow OpticalActor to complete set_tx/reconcile/readback verification.
        // Shared hardware_ready stays false until OpticalActor returns success.
        self.ready = true;
        Ok(())
    }
    fn save_settings(&mut self, settings: fttr_api::OpticalSettings) -> io::Result<()> {
        crate::optical::save(settings)
    }
    fn mac_tx_allowed(&self) -> bool {
        super::pon_mac::snapshot().tx_enabled == Some(true)
    }
    fn reconcile_controls(&mut self, master_enabled: bool) -> io::Result<()> {
        let (tx, fec) = super::pon_mac::desired();
        crate::controller::pon_mac::reconcile(
            (master_enabled && tx, master_enabled && fec),
            || self.quiesce(),
            super::mac::set_downstream,
        )
    }
    fn ready(&self) -> bool {
        self.ready
    }
    fn cleanup_pending(&self) -> bool {
        !self.pending_cleanup.is_empty()
    }
    fn quiesce(&mut self) -> io::Result<()> {
        #[cfg(feature = "npu")]
        if let Some(npu) = self.npu {
            npu.withdraw();
        }
        let mut down_ids = Vec::new();
        let quiesce_result = self.quiesce_with(|id| {
            down_ids.push(id);
            Ok(())
        });
        // Lower all pending ports under a single VPORT_LOCK after watch services stop.
        let down_result = super::vport::set_ports_down(&down_ids);
        match (quiesce_result, down_result) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(e), Ok(())) | (Ok(()), Err(e)) => Err(e),
            (Err(q), Err(d)) => Err(io::Error::other(format!("{q}; {d}"))),
        }
    }
    fn set_tx(&mut self, enabled: bool) -> io::Result<()> {
        bosa::set_optical_tx_enable(enabled)
    }
    fn read_tx(&mut self) -> io::Result<bool> {
        bosa::get_optical_tx_enable()
    }
    fn desired(&self) -> io::Result<bool> {
        crate::optical::load_enabled()
    }
    fn save(&mut self, enabled: bool) -> io::Result<()> {
        crate::optical::save_enabled(enabled)
    }
}

use crate::platform::openwrt::network;

/// Capped retry cadence for recovering from `OpticalState::Unknown`.
struct RecoveryBackoff {
    next: Instant,
    delay: Duration,
}
impl Default for RecoveryBackoff {
    fn default() -> Self {
        Self {
            next: Instant::now() + Duration::from_secs(2),
            delay: Duration::from_secs(2),
        }
    }
}
impl RecoveryBackoff {
    fn due(&mut self) -> bool {
        if Instant::now() < self.next {
            return false;
        }
        self.delay = (self.delay * 2).min(Duration::from_secs(60));
        self.next = Instant::now() + self.delay;
        true
    }
}

fn start_ipc_server(
    listener: UnixListener,
    devices: Arc<Mutex<Vec<SubDevice>>>,
    pon_engine: Arc<Mutex<PonEngine>>,
    services: super::service::States,
    optics: OpticalClient,
) {
    ipc_server::start(listener, ipc_handler(devices, pon_engine, services, optics));
}

fn start_ubus_server(
    devices: Arc<Mutex<Vec<SubDevice>>>,
    pon_engine: Arc<Mutex<PonEngine>>,
    services: super::service::States,
    optics: OpticalClient,
    stopping: Arc<AtomicBool>,
) -> Option<std::thread::JoinHandle<()>> {
    let create_methods = |devices: Arc<Mutex<Vec<SubDevice>>>,
                          pon_engine: Arc<Mutex<PonEngine>>,
                          services: super::service::States,
                          optics: OpticalClient,
                          stopping: Arc<AtomicBool>|
     -> Vec<(String, openwrt_ubus::MethodHandler)> {
        ubus::methods(optics, devices, pon_engine, services, stopping)
    };

    std::thread::Builder::new()
        .name("ubus-server".into())
        .spawn(move || {
            while !stopping.load(Ordering::Acquire) {
                let mut server = match openwrt_ubus::UbusServer::new(None) {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("[-] Native ubus server connect failed: {e}; retrying in 3s");
                        std::thread::sleep(Duration::from_secs(3));
                        continue;
                    }
                };

                let methods = create_methods(
                    devices.clone(),
                    pon_engine.clone(),
                    services.clone(),
                    optics.clone(),
                    stopping.clone(),
                );
                // Exclusively register the native system 'fttr' object.
                if let Err(e) = server.add_object(fttr_api::OBJECT, methods) {
                    eprintln!("[-] Failed to register 'fttr' ubus object: {e}; retrying in 3s");
                    std::thread::sleep(Duration::from_secs(3));
                    continue;
                }
                println!("[+] Registered native ubus object 'fttr'. Starting ubus event loop.");

                if let Err(e) = server.run_loop() {
                    eprintln!("[-] ubus server run_loop exited: {e}");
                }
                if stopping.load(Ordering::Acquire) {
                    break;
                }
                println!("[!] ubus disconnected; reconnecting in 2s...");
                std::thread::sleep(Duration::from_secs(2));
            }
            println!("[*] ubus server thread stopped cleanly.");
        })
        .ok()
}

fn fpga_diagnostic_snapshot(
    request: &fpga_diag::Request,
    pon_engine: &Arc<Mutex<PonEngine>>,
    services: &super::service::States,
    optics: &OpticalClient,
) -> std::io::Result<fpga_diag::Snapshot> {
    let slots = request.slots()?;
    let ready = || {
        optics
            .hardware_ready
            .load(std::sync::atomic::Ordering::Acquire)
            && !optics.stopping.load(std::sync::atomic::Ordering::Acquire)
    };
    if !ready() {
        return Err(std::io::Error::other("FPGA hardware unavailable"));
    }
    static READING: Mutex<()> = Mutex::new(());
    let _single_reader = READING
        .try_lock()
        .map_err(|_| std::io::Error::other("FPGA diagnostic reader busy"))?;
    // Identity stays inside the daemon. Compare it and the worker generation
    // around the non-atomic reads rather than attributing counters to a new ONU.
    let registrations = || -> std::io::Result<_> {
        let engine = pon_engine
            .lock()
            .map_err(|_| std::io::Error::other("PON state unavailable"))?;
        let states = services
            .lock()
            .map_err(|_| std::io::Error::other("ONU workers unavailable"))?;
        Ok(slots
            .iter()
            .map(|id| {
                let registered = engine.active_onus.iter().find(|onu| {
                    onu.onu_id == *id
                        && onu.state == crate::pon_engine::ploam::OnuState::O5Operation
                });
                (
                    *id,
                    registered.map(|onu| {
                        (
                            onu.full_sn_str(),
                            states.get(id).map(|state| state.generation),
                        )
                    }),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>())
    };
    let before = registrations()?;
    let epoch = fpga_diag::hardware_epoch()?;
    static CLOCK: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let monotonic = CLOCK
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis() as u64;
    let mut snapshot = fpga_diag::snapshot(request, bosa::read_fpga_reg)?;
    if before != registrations()? {
        return Err(std::io::Error::other(
            "ONU registration changed during FPGA diagnostic snapshot",
        ));
    }
    if !ready() || epoch != fpga_diag::hardware_epoch()? {
        return Err(std::io::Error::other(
            "FPGA hardware context changed during diagnostic snapshot",
        ));
    }
    snapshot.hardware_epoch = Some(epoch.to_string());
    snapshot.started_monotonic_ms = Some(monotonic);
    static INSTANCE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    snapshot.daemon_instance = Some(
        INSTANCE
            .get_or_init(|| {
                format!(
                    "{}-{}",
                    std::process::id(),
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_nanos()
                )
            })
            .clone(),
    );
    for onu in &mut snapshot.onus {
        onu.generation = before
            .get(&onu.slot)
            .and_then(|registered| registered.as_ref())
            .and_then(|(_, generation)| *generation)
            .map(|generation| generation.to_string());
    }
    Ok(snapshot)
}

pub(crate) fn ipc_handler(
    devices: Arc<Mutex<Vec<SubDevice>>>,
    pon_engine: Arc<Mutex<PonEngine>>,
    services: super::service::States,
    optics: OpticalClient,
) -> impl Fn(std::os::unix::net::UnixStream, &str) + Send + Sync + 'static {
    move |mut stream, line| {
        if line == "BRIDGE SETUP" {
            let response = match network::setup_bridge() {
                Ok(()) => serde_json::json!({"status":"success"}),
                Err(error) => serde_json::json!({"status":"error","error":error.to_string()}),
            };
            let _ = serde_json::to_writer(&mut stream, &response);
            let _ = stream.write_all(b"\n");
        } else if let Some(request) = line.strip_prefix("BEARER ") {
            let response = match crate::platform::openwrt::bearers::handle_ipc(
                request,
                optics.platform,
                &pon_engine,
                &services,
                &stream,
            ) {
                Ok(value) => value,
                Err(error) => serde_json::json!({"status":"error","error":error.to_string()}),
            };
            let _ = serde_json::to_writer(&mut stream, &response);
            let _ = stream.write_all(b"\n");
        } else if let Some(request) = line.strip_prefix("HL202 ") {
            #[cfg(feature = "device-hl202")]
            super::hl202::start(
                stream,
                request.to_string(),
                pon_engine.clone(),
                services.clone(),
            );
            #[cfg(not(feature = "device-hl202"))]
            {
                let _ = request;
                let _ = stream.write_all(b"{\"schema_version\":1,\"error\":{\"code\":\"adapter_disabled\",\"message\":\"HL202 adapter not compiled\"}}");
            }
        } else if let Some(request) = line.strip_prefix("FPGA_DIAG ") {
            let result = serde_json::from_str::<fpga_diag::Request>(request)
                .map_err(std::io::Error::other)
                .and_then(|request| {
                    fpga_diagnostic_snapshot(&request, &pon_engine, &services, &optics)
                });
            match result {
                Ok(snapshot) => {
                    let _ = serde_json::to_writer(&mut stream, &snapshot);
                }
                Err(error) => {
                    let _ = serde_json::to_writer(
                        &mut stream,
                        &serde_json::json!({"schema_version": 1, "error": error.to_string()}),
                    );
                }
            }
            let _ = stream.write_all(b"\n");
        } else if let Some(request) = line.strip_prefix("FEC_PM ") {
            let result = serde_json::from_str::<super::fec::Command>(request)
                .map_err(std::io::Error::other)
                .and_then(|command| super::fec::control(command, &services));
            let response =
                result.unwrap_or_else(|error| serde_json::json!({"error": error.to_string()}));
            let _ = serde_json::to_writer(&mut stream, &response);
            let _ = stream.write_all(b"\n");
        } else if let Some(request) = line.strip_prefix("OMCI_REBOOT ") {
            let response = crate::controller::onu_reboot::handle_ipc(request, &services, &stream);
            let _ = serde_json::to_writer(&mut stream, &response);
            let _ = stream.write_all(b"\n");
        } else if let Some(request) = line.strip_prefix("OMCI_ATTRIBUTE ") {
            let result = serde_json::from_str::<super::attribute_probe::Command>(request)
                .map_err(std::io::Error::other)
                .and_then(|command| super::attribute_probe::control(command, &services));
            let response =
                result.unwrap_or_else(|error| serde_json::json!({"error": error.to_string()}));
            let _ = serde_json::to_writer(&mut stream, &response);
            let _ = stream.write_all(b"\n");
        } else if let Some(request) = line.strip_prefix("OMCI_MAILBOX ") {
            let result = serde_json::from_str::<crate::controller::omci_mailbox::Command>(request)
                .map_err(std::io::Error::other)
                .and_then(|command| {
                    crate::controller::omci_mailbox::dispatch(command, &services, &stream)
                });
            let response = result.unwrap_or_else(
                |error| serde_json::json!({"status": "error", "error": error.to_string()}),
            );
            let _ = serde_json::to_writer(&mut stream, &response);
            let _ = stream.write_all(b"\n");
        } else if let Some(request) = line.strip_prefix("MIB ") {
            let request = request.to_string();
            let result = serde_json::from_str::<super::inventory::MibCommand>(&request)
                .map_err(std::io::Error::other)
                .and_then(|command| {
                    let progress = command
                        .progress_id
                        .as_deref()
                        .map(super::inventory::MibProgressReporter::new)
                        .transpose()?;
                    super::inventory::control(
                        optics.platform,
                        command.onu_id,
                        command.tables,
                        progress,
                        &services,
                    )
                });
            match result {
                Ok(report) => {
                    let _ = serde_json::to_writer(&mut stream, &report);
                }
                Err(error) => {
                    let response = serde_json::json!({"schema_version": 1, "error": {"code": format!("{:?}", error.kind()), "message": error.to_string()}});
                    let _ = serde_json::to_writer(&mut stream, &response);
                }
            }
            let _ = stream.write_all(b"\n");
        } else if let Some(request) = line.strip_prefix("PROVISIONING ") {
            let _ = stream.write_all(crate::provisioning::control(request).as_bytes());
        } else if let Some(_request) = line.strip_prefix("ACS ") {
            #[cfg(feature = "acs")]
            let response = crate::acs::control(_request);
            #[cfg(not(feature = "acs"))]
            let response =
                "{\"error\":\"ACS adapter not compiled (enable Cargo feature acs)\"}".to_string();
            let _ = stream.write_all(response.as_bytes());
        } else if line == "CAPABILITIES" {
            let _ = writeln!(stream, "{}", crate::capabilities::json());
        } else if line == "STATUS" {
            let provisioning = match serde_json::from_value(crate::provisioning::snapshot()) {
                Ok(snapshot) => snapshot,
                Err(_) => {
                    let _ = stream.write_all(
                        IpcResponse::err("Invalid provisioning snapshot contract")
                            .to_json_line()
                            .as_bytes(),
                    );
                    return;
                }
            };
            let devs = devices.lock().unwrap();
            let engine = pon_engine.lock().unwrap();
            let mut status = super::status::snapshot(&engine, &services, (&devs, provisioning));
            status.ipc = Some(ipc_server::metrics::snapshot());
            if let Ok(json_str) = serde_json::to_string_pretty(&status) {
                let _ = stream.write_all(json_str.as_bytes());
                let _ = stream.write_all(b"\n");
            }
        } else if let Some(command) = match line {
            "OPTICAL ON" => Some(OpticalCommand::On),
            "OPTICAL OFF" => Some(OpticalCommand::Off),
            "OPTICAL STATUS" => Some(OpticalCommand::Status),
            "OPTICAL RELOAD" => Some(OpticalCommand::Reload),
            "OPTICAL REINITIALIZE" => Some(OpticalCommand::Reinitialize),
            "OPTICAL SHUTDOWN" => Some(OpticalCommand::Shutdown),
            _ => None,
        } {
            let response = match optics.request(command) {
                Ok(response) => response,
                Err(error) => OpticalReply::unavailable(
                    command,
                    optics.hardware_ready.load(Ordering::Acquire),
                    error,
                ),
            };
            if let Err(error) = serde_json::to_writer(&mut stream, &response)
                .map_err(io::Error::other)
                .and_then(|()| stream.write_all(b"\n"))
            {
                eprintln!("[-] Optical IPC response failed: {error}");
            }
        } else {
            let _ = stream.write_all(
                IpcResponse::err("unsupported command")
                    .to_json_line()
                    .as_bytes(),
            );
        }
    }
}

fn restore_optical_state(
    enabled: io::Result<bool>,
    stopping: &AtomicBool,
    prepare: impl FnOnce() -> io::Result<()>,
    mut set_tx: impl FnMut(bool) -> io::Result<()>,
) -> io::Result<OpticalState> {
    set_tx(false)?;
    let enabled = enabled?;
    prepare()?;
    if enabled && !stopping.load(Ordering::Acquire) {
        if let Err(error) = set_tx(true) {
            return match set_tx(false) {
                Ok(()) => Err(error),
                Err(reset) => Err(io::Error::other(format!(
                    "{error}; recovery reset failed: {reset}"
                ))),
            };
        }
        if stopping.load(Ordering::Acquire) {
            set_tx(false)?;
            return Ok(OpticalState::Disabled);
        }
        Ok(OpticalState::Enabled)
    } else {
        Ok(OpticalState::Disabled)
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct FpgaFirmwareActivation {
    active: Option<(
        fttr_core::h3c_firmware_source::Source,
        String,
        Option<String>,
    )>,
    error: Option<String>,
}

impl FpgaFirmwareActivation {
    fn reload_started(&mut self) {
        self.active = None;
        self.error = None;
    }

    fn confirmed(
        &mut self,
        source: fttr_core::h3c_firmware_source::Source,
        path: &Path,
        sha256: Option<String>,
    ) {
        self.active = Some((source, path.display().to_string(), sha256));
        self.error = None;
    }

    fn failed(&mut self, error: impl Into<String>, reload_started: bool) {
        if reload_started {
            self.active = None;
        }
        self.error = Some(error.into());
    }
}

fn should_skip_reload(
    status: fpga::FpgaStatus,
    active_sha256: Option<&str>,
    candidate_sha256: &str,
) -> bool {
    if status != fpga::FpgaStatus::Ready {
        return false;
    }
    match active_sha256 {
        Some(active) => active == candidate_sha256,
        None => true,
    }
}

static FPGA_FIRMWARE_ACTIVATION: std::sync::LazyLock<Mutex<FpgaFirmwareActivation>> =
    std::sync::LazyLock::new(|| Mutex::new(FpgaFirmwareActivation::default()));

fn fpga_firmware_activation() -> &'static Mutex<FpgaFirmwareActivation> {
    &FPGA_FIRMWARE_ACTIVATION
}

pub(super) fn active_fpga_firmware() -> FpgaFirmwareActivation {
    fpga_firmware_activation()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

pub(super) fn record_fpga_firmware_error(error: impl Into<String>) {
    fpga_firmware_activation()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .failed(error, false);
}

fn record_existing_ready_source(
    candidate: &fttr_core::h3c_firmware_source::Candidate,
    active_sha256: Option<String>,
) {
    use fttr_core::h3c_firmware_source::Source;

    let active_source = fttr_core::h3c_firmware::get_fpga_source();
    let (source, path) = match active_source {
        Some(source) if source == candidate.source => (source, candidate.path.clone()),
        Some(Source::File) => (
            Source::File,
            std::path::PathBuf::from(fttr_core::h3c_firmware_source::FILE_IMAGE),
        ),
        Some(Source::Factory) => (Source::Factory, std::path::PathBuf::from("factory")),
        None if active_sha256.as_deref() == Some(candidate.sha256.as_str()) => {
            (candidate.source, candidate.path.clone())
        }
        None => return,
    };
    fpga_firmware_activation()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .confirmed(source, &path, active_sha256);
}

fn initialize_fpga(
    stopping: &AtomicBool,
    force_reload: bool,
    on_before_reload: impl FnOnce(),
) -> io::Result<()> {
    let mut reload_started = false;
    let result = (|| {
        if stopping.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "controller stopping",
            ));
        }
        let configured = crate::optical::load_fpga_firmware_source()?;
        let candidate = fttr_core::h3c_firmware_source::inspect(configured)?;
        if !force_reload {
            let mut status = fpga::get_fpga_status();
            // LEGACY COMPATIBILITY: wait for pre-streaming driver's probe-time auto-load.
            if status == fpga::FpgaStatus::Programming {
                status = fttr_core::h3c_firmware::legacy::wait_while_programming(
                    bosa::read_fpga_reg,
                    Duration::from_secs(90),
                    || stopping.load(Ordering::Acquire),
                )?;
            }
            let active_sha256 = fttr_core::h3c_firmware::get_fpga_sha256();
            if should_skip_reload(status, active_sha256.as_deref(), &candidate.sha256) {
                record_existing_ready_source(&candidate, active_sha256);
                return Ok(());
            }
        }
        fttr_core::h3c_firmware::wait_for_driver(Duration::from_secs(5))?;
        if stopping.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "controller stopping",
            ));
        }
        on_before_reload();
        fpga_firmware_activation()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .reload_started();
        reload_started = true;
        let fmcs_source = match candidate.source {
            fttr_core::h3c_firmware_source::Source::Factory => {
                fttr_core::h3c_fmcs::FMCS_FPGA_SOURCE_FACTORY
            }
            fttr_core::h3c_firmware_source::Source::File => {
                fttr_core::h3c_fmcs::FMCS_FPGA_SOURCE_FILE
            }
        };
        let mut stream = match fttr_core::h3c_fmcs::FpgaStream::begin(fmcs_source) {
            Ok(stream) => stream,
            // LEGACY COMPATIBILITY: fallback for pre-streaming h3c-fmcs drivers.
            Err(error) if fttr_core::h3c_firmware::legacy::is_unsupported_stream_ioctl(&error) => {
                return match candidate.source {
                    fttr_core::h3c_firmware_source::Source::File => {
                        fttr_core::h3c_firmware::legacy::trigger_file_reload_and_wait(
                            bosa::read_fpga_reg,
                            Duration::from_secs(90),
                            || stopping.load(Ordering::Acquire),
                        )?;
                        fpga_firmware_activation()
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .confirmed(candidate.source, &candidate.path, None);
                        Ok(())
                    }
                    fttr_core::h3c_firmware_source::Source::Factory => Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "legacy h3c-fmcs driver does not support streaming factory FPGA images; upgrade h3c-fmcs",
                    )),
                };
            }
            Err(error) => return Err(error),
        };
        let mut write_chunk = |chunk: &[u8]| {
            if stopping.load(Ordering::Acquire) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "controller stopping",
                ));
            }
            stream.write_chunk(chunk)
        };
        match candidate.source {
            fttr_core::h3c_firmware_source::Source::Factory => {
                fttr_core::h3c_firmware_source::stream_factory_path(
                    &candidate.path,
                    &mut write_chunk,
                )?;
            }
            fttr_core::h3c_firmware_source::Source::File => {
                fttr_core::h3c_firmware_source::stream_file_path(
                    &candidate.path,
                    &mut write_chunk,
                )?;
            }
        }
        let digest = fttr_core::h3c_firmware_source::format_sha256(stream.finish()?);
        match fpga::get_fpga_status() {
            fpga::FpgaStatus::Ready => {
                fpga_firmware_activation()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .confirmed(candidate.source, &candidate.path, Some(digest));
                Ok(())
            }
            fpga::FpgaStatus::Failed => Err(io::Error::other("FPGA programming failed")),
            other => Err(io::Error::other(format!(
                "unexpected FPGA status after streaming: {other}"
            ))),
        }
    })();
    if let Err(error) = &result {
        fpga_firmware_activation()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .failed(error.to_string(), reload_started);
    }
    result
}

fn initialize_runtime_services(stopping: &AtomicBool) -> io::Result<()> {
    super::vport::prepare_nni_and_ports(stopping)?;
    bosa::configure_discovery_timing()?;
    let (tx, fec) = super::pon_mac::desired();
    let applied = super::mac::set_downstream(tx, fec);
    super::pon_mac::record(
        applied
            .as_ref()
            .map(|value| *value)
            .map_err(|error| io::Error::other(error.to_string())),
    );
    applied?;
    if let Err(error) = network::prepare_management(super::active_resources()) {
        eprintln!("[-] FTTR management interfaces: {error}");
    }
    for &id in crate::platform::h3c_hm2004_du::active_resources().onu_ids {
        clear_offline_hardware(id)?;
    }
    Ok(())
}

fn initialize_hardware(stopping: &AtomicBool) -> io::Result<OpticalState> {
    initialize_fpga(stopping, false, || {})?;
    // Read committed intent before any optical enable. Invalid configuration fails closed.
    restore_optical_state(
        crate::optical::load_enabled(),
        stopping,
        || initialize_runtime_services(stopping),
        bosa::set_optical_tx_enable,
    )
}

pub fn run(platform: PlatformContext) {
    crate::runtime::block_on(run_async(platform));
}

async fn run_async(platform: PlatformContext) {
    println!("[*] Starting H3C FTTR Master Controller Daemon (Rust fttrd)...");
    let _owner = crate::optical::claim_owner().unwrap_or_else(|error| {
        eprintln!("[-] Optical ownership failed: {error}");
        std::process::exit(1);
    });
    let lifetime = tokio::select! {
        result = super::lifetime::Lifetime::start() => result.unwrap_or_else(|error| {
            eprintln!("[-] MQTT startup failed: {error}");
            std::process::exit(1);
        }),
        _ = crate::runtime::termination() => return,
    };
    #[cfg(feature = "npu")]
    let npu = crate::npu::Service::start(platform);
    #[cfg(feature = "npu")]
    let npu_handle = npu.handle();
    #[cfg(feature = "acs")]
    crate::acs::start_from_env();

    let _ = ipc::ensure_private_dir(Path::new(ipc::SUBDEV_DIR));

    // 1. Data Structures & IPC Socket Server (Start immediately so fttrctl can query)
    let devices: Arc<Mutex<Vec<SubDevice>>> = Arc::new(Mutex::new(Vec::new()));
    let pon_engine = Arc::new(Mutex::new(PonEngine::new(platform.resources())));
    super::service::init_pon_engine(pon_engine.clone());
    crate::provisioning::start(pon_engine.clone());
    let hardware_ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopping = Arc::new(AtomicBool::new(false));
    network::start(
        super::active_resources(),
        super::vport::is_downstream_port,
        hardware_ready.clone(),
        stopping.clone(),
    );
    let (optical_requests, optical_receiver) = mpsc::sync_channel(2);
    let shutdown = OpticalClient {
        platform,
        requests: optical_requests.clone(),
        hardware_ready: hardware_ready.clone(),
        stopping: stopping.clone(),
    };
    let service_states: super::service::States = Arc::new(Mutex::new(BTreeMap::new()));

    match ipc::create_socket_listener() {
        Ok(listener) => {
            start_ipc_server(
                listener,
                devices.clone(),
                pon_engine.clone(),
                service_states.clone(),
                OpticalClient {
                    platform,
                    requests: optical_requests.clone(),
                    hardware_ready: hardware_ready.clone(),
                    stopping: stopping.clone(),
                },
            );
            println!("[+] IPC socket server listening on {}", ipc::SOCKET_PATH);
        }
        Err(error) => {
            // fttrctl is unreachable without the socket; let procd rebuild the
            // process instead of running an unmanageable daemon.
            eprintln!("[-] IPC socket listener unavailable: {error}");
            std::process::exit(1);
        }
    }

    let _ubus_thread = start_ubus_server(
        devices.clone(),
        pon_engine.clone(),
        service_states.clone(),
        OpticalClient {
            platform,
            requests: optical_requests,
            hardware_ready: hardware_ready.clone(),
            stopping: stopping.clone(),
        },
        stopping.clone(),
    );

    // One hardware owner performs initialization, transitions and PLOAM reception.
    {
        let pon_engine_ploam = pon_engine.clone();
        let stopping_ploam = stopping.clone();
        let _ = thread::Builder::new()
            .name("ploam-loop".into())
            .stack_size(256 * 1024)
            .spawn(move || {
            println!("[+] Started background PLOAM discovery & reception loop.");
            let initial = initialize_hardware(&stopping_ploam);
            let (ready, state) = match initial {
                Ok(state) => (true, state),
                Err(error) if stopping_ploam.load(Ordering::Acquire) => {
                    // procd stop is a clean stop, not a fault.
                    eprintln!("[-] Hardware initialization interrupted by shutdown: {error}");
                    (false, OpticalState::Unknown)
                }
                Err(error) => {
                    eprintln!("[-] Hardware initialization failed; optical remains fail-closed and firmware apply can recover: {error}");
                    if let Err(reset) = bosa::set_optical_tx_enable(false) {
                        eprintln!("[-] Recovery reset failed: {reset}");
                    }
                    (false, OpticalState::Unknown)
                }
            };
            hardware_ready.store(ready, Ordering::Release);
            let mut last_disc = Instant::now() - Duration::from_secs(5);
            let mut last_grant = Instant::now() - Duration::from_secs(5);
            let mut last_report = Instant::now();
            let mut last_idle_sample = Instant::now() - Duration::from_secs(30);
            let (mut tx_ok, mut tx_errors, mut rx_frames, mut rx_errors) = (0u64, 0u64, 0u64, 0u64);
            let (mut grants, mut grant_errors) = (0u64, 0u64);
            let (mut rx_valid, mut rx_bad_crc_or_length) = (0u64, 0u64);
            let mut online_probes = 0u64;
            // Only one quiet-window activation at a time. B4 event bits
            // 16..31 map directly to ONU-ID slots 0..15; no ACK is guessed.
            let mut ranging: Option<RangingSession> = None;
            let mut online: BTreeMap<u8, RangingSession> = BTreeMap::new();
            let mut pending_cleanup = BTreeSet::new();
            let mut services = super::service::Services::new(platform, service_states);
            #[cfg(feature = "device-hwtc")]
            let mut private_ploam = crate::devices::hwtc::PrivatePloamManager::<()>::default();
            let mut grant_cycle = 0usize;
            let mut optics = OpticalActor { state };
            let mut mac_poll = crate::controller::pon_mac::Poll::default();
            let mut recovery = RecoveryBackoff::default();
            let mut temperature_compensation = optical_calibration::Compensator::default();
            loop {
                let mut ready = hardware_ready.load(Ordering::Acquire);
                let mac_allowed = {
                    let mut backend = RuntimeOptics {
                        ready,
                        hardware_ready: &hardware_ready,
                        stopping: &stopping_ploam,
                        ranging: &mut ranging,
                        online: &mut online,
                        pending_cleanup: &mut pending_cleanup,
                        services: &mut services,
                        engine: &pon_engine_ploam,
                        #[cfg(feature = "npu")]
                        npu: Some(&npu_handle),
                    };
                    for request in optical_receiver.try_iter().take(2) {
                        let is_firmware_recovery =
                            matches!(request.command, OpticalCommand::ApplyFpgaFirmware);
                        let response = optics.dispatch(&request, &mut backend, &stopping_ploam);
                        if is_firmware_recovery {
                            if response["status"] == "success" {
                                ready = true;
                                backend.ready = true;
                                hardware_ready.store(true, Ordering::Release);
                            } else {
                                ready = hardware_ready.load(Ordering::Acquire);
                                backend.ready = ready;
                            }
                        }
                        if let Err(error) = request.reply.send(response) {
                            eprintln!("[-] Optical reply receiver unavailable: {error}");
                        }
                    }
                    if ready && !stopping_ploam.load(Ordering::Acquire) && mac_poll.due() {
                        if let Err(error) = optics.reconcile(&mut backend) {
                            eprintln!("[-] GPON controls: {error}");
                        }
                    }
                    /*
                     * `OpticalState::Unknown` used to be a dead end: nothing in
                     * this loop ever retried, so one failed transition left the
                     * line dark until somebody ran `fttrctl optical reload`.
                     * Re-initialise autonomously with a capped backoff instead.
                     */
                    if ready
                        && !stopping_ploam.load(Ordering::Acquire)
                        && optics.state == OpticalState::Unknown
                        && recovery.due()
                    {
                        eprintln!("[*] Optical state unknown; retrying initialisation");
                        let reply = optics.handle(OpticalCommand::Reinitialize, &mut backend);
                        match reply["status"].as_str() {
                            Some("success") => eprintln!("[+] Optical transmission restored"),
                            _ => {
                                let detail = reply["error"]["message"]
                                    .as_str()
                                    .unwrap_or("unknown error");
                                eprintln!("[-] Optical re-initialisation failed: {detail}");
                            }
                        }
                    }
                    backend.mac_tx_allowed()
                };
                // Independent of the MAC TX flag: compensate the released BOSA even
                // when downstream GPON frames are administratively disabled.
                if let Err(error) = temperature_compensation.poll(
                    Instant::now(),
                    ready && !stopping_ploam.load(Ordering::Acquire) && optics.state == OpticalState::Enabled,
                    &mut optical_calibration::Hardware,
                ) {
                    // Record the failure and retry on the next cycle. Resetting the
                    // BOSA and forcing OpticalState::Unknown here would hold the optical
                    // port in reset permanently: the loop below skips every state that
                    // is not Enabled, so compensation would never be rescheduled.
                    eprintln!("[-] Temperature compensation failed (kept optical state, will retry): {error}");
                    let mut runtime = optical_calibration::RUNTIME.write().unwrap();
                    runtime.compensation.reason = "write_failed_retry".into();
                    runtime.compensation.error = Some(error.to_string());
                }
                if stopping_ploam.load(Ordering::Acquire) || !ready || !mac_allowed || optics.state != OpticalState::Enabled {
                    #[cfg(feature = "device-hwtc")]
                    private_ploam.clear(&mut services.states.lock().unwrap());
                    thread::sleep(Duration::from_millis(10));
                    continue;
                }
                #[cfg(feature = "device-hwtc")]
                {
                    let outgoing = {
                        let mut states = services.states.lock().unwrap();
                        private_ploam.sync_online(
                            &mut states,
                            online.iter().map(|(&id, reg)| (id, reg.serial, 0, ())),
                            |_, _| true,
                            Instant::now(),
                        );
                        private_ploam.drain_outgoing(Instant::now())
                    };
                    for (id, (), frame) in outgoing {
                        if let Err(error) = bosa::send_ploam_msg(&frame.to_bytes()) {
                            tx_errors += 1;
                            private_ploam.mark_send_failed(id);
                            eprintln!("[-] ONU {id} private PLOAM send failed: {error}");
                        } else {
                            tx_ok += 1;
                        }
                    }
                }
                for id in pending_cleanup.clone() {
                    if let Ok(_lock) = crate::platform::openwrt::onu_lock::lock_onu(id) {
                        slot_epochs().deactivate(id);
                        match clear_offline_hardware(id) {
                            Ok(()) => {
                                pending_cleanup.remove(&id);
                                last_disc = Instant::now() - Duration::from_secs(1);
                                last_grant = Instant::now() - Duration::from_secs(1);
                                println!("[+] ONU {id} offline cleanup complete; fresh discovery enabled");
                            }
                            Err(e) => eprintln!(
                                "[-] ONU {id} offline cleanup failed; discovery held: {e}"
                            ),
                        }
                    }
                }
                if !pending_cleanup.is_empty() {
                    thread::sleep(Duration::from_millis(10));
                    continue;
                }
                // Use independent 200ms overhead and 100ms serial grant
                // timers; advertise before granting.
                if ranging.is_none() && last_disc.elapsed() >= Duration::from_millis(200) {
                    let engine = pon_engine_ploam.lock().unwrap();
                    let frames = super::activation::discovery_frames();
                    drop(engine);
                    for frame in &frames {
                        let bytes = frame.to_bytes();
                        if let Err(e) = bosa::send_ploam_msg(&bytes) {
                            tx_errors += 1;
                            eprintln!("[-] Discovery PLOAM send failed: {e}");
                        } else {
                            tx_ok += 1;
                        }
                    }
                    last_disc = Instant::now();
                }
                if last_grant.elapsed() >= Duration::from_millis(50) {
                    // One directed activation window, then round-robin live ONU
                    // windows. With no activation the first window discovers new SNs.
                    let target = super::activation::grant_target(
                        ranging.as_ref().map(|session| session.id),
                        online.keys().copied(),
                        grant_cycle,
                    );
                    grant_cycle = grant_cycle.wrapping_add(1);
                    let grant = (u32::from(target) << 18)
                        | if target == 0xfe {
                            bosa::SERIAL_NUMBER_GRANT
                        } else {
                            (202 * 19440 + 124) / 125
                        };
                    match bosa::write_fpga_reg(bosa::FPGA_SERIAL_NUMBER_GRANT, grant) {
                        Ok(()) => grants += 1,
                        Err(e) => {
                            grant_errors += 1;
                            if grant_errors == 1 || last_report.elapsed() >= Duration::from_secs(30)
                            {
                                eprintln!("[-] Discovery grant failed: {e}");
                            }
                        }
                    }
                    last_grant = Instant::now();
                    if let Some(RangingSession {
                        id,
                        ranged: Some(at),
                        allocated,
                        confirmed,
                        ..
                    }) = ranging.as_mut()
                    {
                        if !*allocated && at.elapsed() >= Duration::from_millis(40) {
                            let frame = PloamFrame::configure_omcc_port_id(*id);
                            let mut sent = true;
                            for _ in 0..3 {
                                if bosa::send_ploam_msg(&frame.to_bytes()).is_ok() {
                                    tx_ok += 1;
                                } else {
                                    tx_errors += 1;
                                    sent = false;
                                }
                            }
                            *allocated = sent;
                        }
                        if *allocated && !*confirmed {
                            // Request_Password is downstream ID 09 (upstream
                            // Password is 02). Keep strict validation on replies.
                            let frame = PloamFrame::new(*id, PLOAM_REQUEST_PASSWORD, [0; 10]);
                            if bosa::send_ploam_msg(&frame.to_bytes()).is_ok() {
                                tx_ok += 1;
                            } else {
                                tx_errors += 1;
                            }
                        }
                    }
                }

                if let Some(RangingSession {
                    id,
                    armed,
                    measured,
                    ranged,
                    ..
                }) = ranging.as_mut()
                {
                    if ranged.is_none() {
                        if let Ok(events) = bosa::read_fpga_reg(0xb4) {
                            let mask = 1u32 << (16 + *id);
                            if events & mask == 0 {
                                *armed = true;
                            }
                            if *armed && events & mask != 0 {
                                let address = 0x01010020 + 4 * u32::from(*id);
                                if let Ok(bits) = bosa::read_fpga_reg(address) {
                                    if bits != 0 {
                                        println!("[+] Ranging measurement: ONU={id}, address=0x{address:08X}, EqD bits={bits}");
                                        *measured = Some(bits);
                                    }
                                }
                            }
                        }
                    }
                }

                // Drain a bounded batch before issuing any authentication request:
                // a Password already in the software FIFO is not its response.
                let mut ploam_rx_drained = false;
                for _ in 0..16 {
                    let Ok(rx_data) = bosa::recv_ploam_msg() else {
                        rx_errors += 1;
                        break;
                    };
                    if rx_data.is_empty() {
                        ploam_rx_drained = true;
                        break;
                    }
                    rx_frames += 1;
                    // Keep private PLOAM and Password payloads out of logs even on CRC failure.
                    #[cfg(feature = "device-hwtc")]
                    let is_private_ploam = rx_data
                        .get(1)
                        .copied()
                        .is_some_and(crate::devices::hwtc::is_private_ploam_message);
                    #[cfg(not(feature = "device-hwtc"))]
                    let is_private_ploam = matches!(rx_data.get(1), Some(0xee | 0xf0..=0xf4));
                    if !is_private_ploam
                        && rx_data.get(1) != Some(&PLOAM_UPSTREAM_PASSWORD)
                        && (rx_data.get(1) != Some(&4)
                            || last_idle_sample.elapsed() >= Duration::from_secs(30))
                    {
                        println!("[*] Upstream PLOAM raw: {:02X?}", rx_data);
                        if rx_data.get(1) == Some(&4) {
                            last_idle_sample = Instant::now();
                        }
                    }
                    if let Some(frame) = PloamFrame::from_bytes(&rx_data) {
                        rx_valid += 1;
                        if (online.contains_key(&frame.onu_id) || frame.onu_id == 0xff)
                            && bosa::is_downstream_echo(&rx_data)
                        {
                            continue;
                        }
                        if frame.message_id == PLOAM_UPSTREAM_DYING_GASP
                            && online.contains_key(&frame.onu_id)
                        {
                            retire_online(frame.onu_id, &mut online, &mut services,
                                &pon_engine_ploam, &mut pending_cleanup, "upstream Dying_Gasp");
                            continue;
                        }
                        #[cfg(feature = "device-hwtc")]
                        if private_ploam.contains_onu(frame.onu_id) {
                            private_ploam.receive(
                                &frame,
                                &mut services.states.lock().unwrap(),
                                Instant::now(),
                            );
                        }
                        #[cfg(not(feature = "device-hwtc"))]
                        let _ = frame;
                        if let Some(session) = ranging.as_mut() {
                            session.observe(&rx_data, Instant::now());
                        }
                        if let Some(session) = online.get_mut(&rx_data[0]) {
                            session.observe(&rx_data, Instant::now());
                            if frame.message_id == PLOAM_UPSTREAM_PASSWORD {
                                services.observe_password(&frame);
                            }
                        }
                        let msg_id = rx_data[1];
                        if msg_id == 0x01 && frame.onu_id == 0xff {
                            if let Some((&id, _)) = online.iter().find(|(_, session)|
                                session.back_in_discovery(&rx_data[2..10], Instant::now()))
                            {
                                // A confirmed ONU soliciting an ID again is already
                                // out of O5, even if another ONU is currently ranging.
                                retire_online(id, &mut online, &mut services, &pon_engine_ploam,
                                    &mut pending_cleanup, "registered serial returned to discovery");
                                continue;
                            }
                        }
                        if msg_id == 0x01 && rx_data[0] == 0xff && ranging.is_none() {
                            let mut vendor = [0u8; 4];
                            let mut sn = [0u8; 4];
                            vendor.copy_from_slice(&rx_data[2..6]);
                            sn.copy_from_slice(&rx_data[6..10]);
                            println!(
                                "[+] PLOAM: Captured upstream ONU serial: Vendor={:?}, SN={:02X?}",
                                String::from_utf8_lossy(&vendor),
                                sn
                            );
                            let mut engine = pon_engine_ploam.lock().unwrap();
                            let onu = match engine.try_register_onu(vendor, sn) {
                                Ok(onu) => onu,
                                Err(error) => {
                                    eprintln!("[-] ONU allocation rejected: {error}");
                                    continue;
                                }
                            };
                            let onu_id = onu.onu_id;
                            if online.contains_key(&onu_id) || pending_cleanup.contains(&onu_id) {
                                drop(engine);
                                continue;
                            }
                            if onu_id > 15 {
                                eprintln!("[-] ONU-ID {onu_id} has no verified FPGA ranging slot");
                                drop(engine);
                                continue;
                            }
                            let act_frames = engine.activate_onu(onu_id);
                            drop(engine);
                            let baseline = bosa::read_fpga_reg(0xb4);
                            let mut assigned = baseline.is_ok();
                            if assigned {
                                for _ in 0..3 {
                                    for f in &act_frames {
                                        if let Err(e) = bosa::send_ploam_msg(&f.to_bytes()) {
                                            assigned = false;
                                            tx_errors += 1;
                                            eprintln!("[-] Assign ONU-ID {onu_id} failed: {e}");
                                        } else {
                                            tx_ok += 1;
                                        }
                                    }
                                }
                            }
                            if assigned {
                                let mut serial = [0u8; 8];
                                serial[..4].copy_from_slice(&vendor);
                                serial[4..].copy_from_slice(&sn);
                                ranging = Some(RangingSession {
                                    id: onu_id,
                                    serial,
                                    started: Instant::now(),
                                    armed: baseline.unwrap() & (1u32 << (16 + onu_id)) == 0,
                                    matched: false,
                                    measured: None,
                                    ranged: None,
                                    allocated: false,
                                    confirmed: false,
                                    last_valid_rx: Instant::now(),
                                    last_probe: Instant::now(),
                                });
                                last_grant = Instant::now() - Duration::from_secs(1);
                                println!("[*] ONU {onu_id} assigned; requesting directed ranging");
                            }
                        } else if let Some(RangingSession {
                            id,
                            serial,
                            matched,
                            ranged,
                            allocated,
                            confirmed,
                            ..
                        }) = ranging.as_mut()
                        {
                            if msg_id == 1 && rx_data[0] == *id && rx_data[2..10] == serial[..] {
                                *matched = true;
                                println!("[+] Ranging matched unicast serial for ONU {id}");
                            } else if !*confirmed
                                && rx_data[0] == *id
                                && ranged.is_some()
                                && (msg_id == PLOAM_UPSTREAM_PASSWORD
                                    || (*allocated
                                        && crate::pon_engine::ploam::PloamAck::from_frame(&frame)
                                            .is_some_and(|ack| {
                                                ack.matches_downstream(
                                                    &PloamFrame::configure_omcc_port_id(*id),
                                                )
                                            })))
                            {
                                *confirmed = true;
                                println!("[+] ONU {id} CRC-valid post-ranging response msg=0x{msg_id:02X}: O5 protocol confirmed");
                                if let Some(onu) = pon_engine_ploam
                                    .lock()
                                    .unwrap()
                                    .active_onus
                                    .iter_mut()
                                    .find(|o| o.onu_id == *id)
                                {
                                    onu.state = OnuState::O5Operation;
                                }
                                // Data-plane carrier still requires separate hardware evidence.
                            }
                        }
                    } else {
                        rx_bad_crc_or_length += 1;
                    }
                }

                if let Some(RangingSession {
                    id,
                    matched,
                    measured,
                    ranged,
                    ..
                }) = ranging.as_mut()
                {
                    if *matched && ranged.is_none() {
                        if let Some(bits) = *measured {
                            let frame = PloamFrame::assign_delay(*id, bits);
                            let mut sent = true;
                            for _ in 0..3 {
                                if bosa::send_ploam_msg(&frame.to_bytes()).is_ok() {
                                    tx_ok += 1;
                                } else {
                                    tx_errors += 1;
                                    sent = false;
                                }
                            }
                            if sent {
                                *ranged = Some(Instant::now());
                                if let Some(onu) = pon_engine_ploam
                                    .lock()
                                    .unwrap()
                                    .active_onus
                                    .iter_mut()
                                    .find(|o| o.onu_id == *id)
                                {
                                    onu.eq_delay = Some(bits);
                                }
                                println!("[+] Ranging_Time sent: ONU={id}, measured EqD={bits} bits, copies=3; awaiting valid O5 response");
                            }
                        }
                    }
                }

                if ranging.as_ref().is_some_and(|session| session.confirmed) {
                    let session = ranging.take().unwrap();
                    let id = session.id;
                    let vendor = pon_engine_ploam
                        .lock()
                        .unwrap()
                        .active_onus
                        .iter()
                        .find(|onu| onu.onu_id == id)
                        .unwrap()
                        .vendor_str();
                    online.insert(id, session);
                    slot_epochs().activate(id);
                    services.start(id, vendor);
                    println!("[+] ONU {id} moved to independent online set; discovery remains enabled (online={})", online.len());
                }
                let now = Instant::now();
                // Nudge confirmed ONUs that have gone quiet on downstream
                // PLOAM (e.g. HWTC K662d keeps OMCI alive but never answers
                // REQUEST_PASSWORD). Idle-triggered and rate-limited by
                // RangingSession::probe_due so quiet links stay quiet.
                for session in online.values_mut() {
                    if !session.probe_due(now) {
                        continue;
                    }
                    session.note_probe(now);
                    let frame = PloamFrame::new(session.id, PLOAM_REQUEST_PASSWORD, [0; 10]);
                    match bosa::send_ploam_msg(&frame.to_bytes()) {
                        Ok(()) => {
                            tx_ok += 1;
                            online_probes += 1;
                        }
                        Err(_) => tx_errors += 1,
                    }
                }
                let reboot_pending = services.reboot_pending(now);
                let departures: Vec<_> = {
                    let states = services.states.lock().unwrap();
                    online.iter().filter_map(|(&id, session)| {
                        let state = states.get(&id);
                        if reboot_pending.contains(&id) {
                            return Some((id, "OMCI reboot acknowledged"));
                        }
                        let evidence = state.map(|state| *state.omci_evidence.lock().unwrap()).unwrap_or_default();
                        session.online_expired(now, evidence).then_some((id, "upstream liveness expired"))
                    }).collect()
                };
                for (id, reason) in departures {
                    retire_online(id, &mut online, &mut services, &pon_engine_ploam,
                        &mut pending_cleanup, reason);
                }
                // Authentication changes cancel workers without disturbing PLOAM.
                services.refresh_auth();
                if ploam_rx_drained {
                    services.poll_password_requests();
                }
                if let Some(session) = ranging.as_ref().filter(|s| s.expired(Instant::now())) {
                    let id = session.id;
                    println!("[-] ONU {id} activation expired (confirmed={}); revoke O5/EqD and re-register", session.confirmed);
                    pon_engine_ploam.lock().unwrap().mark_offline(id);
                    if let Err(e) = super::vport::set_port_up(id, false) {
                        eprintln!("[-] ONU {id} port down: {e}");
                    }
                    ranging = None;
                    pending_cleanup.insert(id);
                }

                if last_report.elapsed() >= Duration::from_secs(30) {
                    println!("[*] PLOAM counters: SPI TX accepted={tx_ok}, TX errors={tx_errors}, serial grants={grants}, grant errors={grant_errors}, online probes={online_probes}, upstream frames={rx_frames}, valid frames={rx_valid}, bad CRC/length={rx_bad_crc_or_length}, RX errors={rx_errors}");
                    last_report = Instant::now();
                }

                // Poll the receiver every 10ms.
                thread::sleep(Duration::from_millis(10));
            }
        });
    }

    // 4. Keep the controller alive and own MQTT supervision when compiled in.
    let restart = tokio::select! {
        result = lifetime.wait(devices) => {
            eprintln!("[-] Controller supervision stopped: {result:?}");
            true
        }
        result = crate::runtime::termination() => {
            if let Err(error) = result { eprintln!("[-] Signal handler failed: {error}");
            }
            false
        }
    };
    #[cfg(feature = "npu")]
    npu.stop();
    stopping.store(true, Ordering::Release);
    network::wake();
    crate::runtime::request_stop();
    let optical =
        crate::runtime::spawn_blocking(move || shutdown.request(OpticalCommand::Shutdown));
    let (optical, ()) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(4), optical),
        crate::runtime::shutdown(),
    );
    match optical {
        Ok(Ok(Ok(_))) => (),
        result => eprintln!("[-] Optical shutdown not confirmed: {result:?}"),
    }
    if let Err(error) = super::vport::bring_all_ports_down() {
        eprintln!("[-] Shutdown VPORT bring-down: {error}");
    }
    crate::controller::mqtt_bridge::shutdown();
    crate::controller::acs_bridge::shutdown();
    #[cfg(feature = "smartlink")]
    crate::smartlink::service::stop_runtime();
    #[cfg(feature = "acs")]
    crate::acs::shutdown();
    if !restart && !crate::runtime::is_restart_shutdown() {
        if let Err(error) = super::vport::remove_ports() {
            eprintln!("[-] Shutdown VPORT removal: {error}");
        }
    }
    if restart {
        std::process::exit(1);
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;
    use crate::pon_engine::ploam::PloamFrame;
    #[test]
    fn firmware_state_changes_only_after_confirmed_load_and_clears_on_reload_failure() {
        use fttr_core::h3c_firmware_source::Source;

        let mut state = FpgaFirmwareActivation::default();
        let file_hash = "a".repeat(64);
        let factory_hash = "b".repeat(64);
        state.confirmed(
            Source::File,
            Path::new("/lib/firmware/FTTR_TOP.sbit"),
            Some(file_hash.clone()),
        );

        // Saving a different configured source does not change the active FPGA.
        let mut configured_source = fttr_api::FpgaFirmwareSource::File;
        assert_eq!(configured_source, fttr_api::FpgaFirmwareSource::File);
        configured_source = fttr_api::FpgaFirmwareSource::Factory;
        assert_eq!(configured_source, fttr_api::FpgaFirmwareSource::Factory);
        assert_eq!(state.active.as_ref().unwrap().0, Source::File);
        assert_eq!(
            state.active.as_ref().unwrap().2.as_deref(),
            Some(file_hash.as_str())
        );

        state.reload_started();
        assert!(state.active.is_none());
        state.failed("FPGA programming failed", true);
        assert!(state.active.is_none());
        assert_eq!(state.error.as_deref(), Some("FPGA programming failed"));

        state.reload_started();
        state.confirmed(
            Source::Factory,
            Path::new("/dev/ubi0_4"),
            Some(factory_hash.clone()),
        );
        assert_eq!(state.active.as_ref().unwrap().0, Source::Factory);
        assert_eq!(state.active.as_ref().unwrap().1, "/dev/ubi0_4");
        assert_eq!(
            state.active.as_ref().unwrap().2.as_deref(),
            Some(factory_hash.as_str())
        );
        assert_eq!(state.error, None);
    }

    #[test]
    fn restart_skips_reload_only_when_ready_and_sha256_does_not_differ() {
        let hash_a = "a".repeat(64);
        let hash_b = "b".repeat(64);
        assert!(!should_skip_reload(
            fpga::FpgaStatus::NotStarted,
            Some(&hash_a),
            &hash_a
        ));
        assert!(!should_skip_reload(
            fpga::FpgaStatus::Failed,
            Some(&hash_a),
            &hash_a
        ));
        assert!(should_skip_reload(
            fpga::FpgaStatus::Ready,
            Some(&hash_a),
            &hash_a
        ));
        assert!(!should_skip_reload(
            fpga::FpgaStatus::Ready,
            Some(&hash_a),
            &hash_b
        ));
        assert!(should_skip_reload(fpga::FpgaStatus::Ready, None, &hash_a));
    }

    #[test]
    fn optical_boot_restores_off_without_any_enable_and_stop_interrupts_restore() {
        for (desired, stop, expected) in [
            (false, false, vec![false]),
            (true, false, vec![false, true]),
            (true, true, vec![false]),
        ] {
            let stopping = AtomicBool::new(stop);
            let mut writes = Vec::new();
            let state = restore_optical_state(
                Ok(desired),
                &stopping,
                || Ok(()),
                |enabled| {
                    writes.push(enabled);
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(writes, expected);
            assert!(
                state
                    == if desired && !stop {
                        OpticalState::Enabled
                    } else {
                        OpticalState::Disabled
                    }
            );
        }
        let stopping = AtomicBool::new(false);
        let mut writes = Vec::new();
        let state = restore_optical_state(
            Ok(true),
            &stopping,
            || Ok(()),
            |enabled| {
                writes.push(enabled);
                if enabled {
                    stopping.store(true, Ordering::Release);
                }
                Ok(())
            },
        )
        .unwrap();
        assert!(state == OpticalState::Disabled);
        assert_eq!(writes, [false, true, false]);
    }

    #[test]
    fn optical_boot_failure_never_authorizes_discovery_and_reasserts_reset() {
        let stopping = AtomicBool::new(false);
        let mut writes = Vec::new();
        let failed = restore_optical_state(
            Ok(true),
            &stopping,
            || Ok(()),
            |enabled| {
                writes.push(enabled);
                if enabled {
                    Err(io::Error::other("calibration failed after reset release"))
                } else {
                    Ok(())
                }
            },
        );
        assert!(failed.is_err());
        assert_eq!(writes, [false, true, false]);
        writes.clear();
        assert!(restore_optical_state(
            Err(io::Error::other("invalid configuration")),
            &stopping,
            || panic!("must not prepare invalid configuration"),
            |enabled| {
                writes.push(enabled);
                Ok(())
            }
        )
        .is_err());
        assert_eq!(writes, [false]);
    }

    #[test]
    fn only_valid_directed_rx_keeps_operation_alive_and_activation_is_bounded() {
        let start = Instant::now();
        let mut session = RangingSession {
            id: 1,
            serial: [0; 8],
            started: start,
            armed: true,
            matched: true,
            measured: Some(248248),
            ranged: Some(start),
            allocated: true,
            confirmed: true,
            last_valid_rx: start,
            last_probe: start,
        };
        let later = start + Duration::from_secs(14);
        session.observe(&PloamFrame::new(2, 4, [0; 10]).to_bytes(), later);
        let mut bad = PloamFrame::new(1, 4, [0; 10]).to_bytes();
        bad[3] ^= 1;
        session.observe(&bad, later);
        session.observe(&bad[..12], later);
        // Confirmed evidence now has a 120s keepalive window, so a 15s gap
        // without downstream PLOAM frames no longer expires the session.
        assert!(!session.expired(start + Duration::from_secs(15)));
        session.observe(&PloamFrame::new(1, 4, [0; 10]).to_bytes(), later);
        assert!(!session.expired(start + Duration::from_secs(15)));
        // The valid directed RX above refreshed last_valid_rx to `later`, so
        // the 120s confirmed-evidence window is anchored there, not at `start`.
        assert!(session.expired(later + Duration::from_secs(121)));
        // A measured but never confirmed activation must not remain O4 forever.
        session.confirmed = false;
        assert!(session.expired(start + Duration::from_secs(10)));
    }
}
