// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! ZTE ZX279201 ubus handlers driven by shared `fttr_api` wire contracts.
use super::{optical, status};
use crate::{
    controller::{
        optical_owner::{OpticalClient, OpticalCommand, OpticalReplyExt},
        service,
        ubus_mib::UBUS_ERROR_INTERNAL,
    },
    ipc::SubDevice,
    platform::ubus_common::{self, response},
    pon_engine::PonEngine,
};
use fttr_api::*;
use serde::{de::DeserializeOwned, Serialize};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

fn bind<Q: DeserializeOwned + 'static, R: Serialize + 'static>(
    method: &Method<Q, R>,
    handler: impl Fn(Q) -> Result<R, i32> + Send + Sync + 'static,
) -> (String, openwrt_ubus::MethodHandler) {
    (
        method.name.into(),
        Box::new(move |_, message| {
            let mut payload = message.cloned().unwrap_or_else(|| serde_json::json!({}));
            if let Some(object) = payload.as_object_mut() {
                object.remove("ubus_rpc_session");
            }
            let request = serde_json::from_value(payload).map_err(|_| 2)?;
            serde_json::to_value(handler(request)?).map_err(|_| UBUS_ERROR_INTERNAL)
        }),
    )
}

fn optical_call(optics: &OpticalClient, command: OpticalCommand) -> Result<OpticalReply, i32> {
    let response = match optics.request(command) {
        Ok(response) => response,
        Err(error) => OpticalReply::unavailable(
            command,
            optics.hardware_ready.load(Ordering::Acquire),
            error,
        ),
    };
    serde_json::from_value::<OpticalReply>(response).map_err(|_| UBUS_ERROR_INTERNAL)
}

#[derive(Clone)]
struct Handlers {
    optics: OpticalClient,
    devices: Arc<Mutex<Vec<SubDevice>>>,
    engine: Arc<Mutex<PonEngine>>,
    services: service::States,
    jobs: fttr_jobs::Jobs,
    topology: Arc<Mutex<crate::controller::topology::Cache>>,
}

impl Handlers {
    fn get_capabilities(&self, _: EmptyRequest) -> Result<Capabilities, i32> {
        Ok(crate::capabilities::compiled())
    }

    fn get_platform_info(&self, _: EmptyRequest) -> Result<PlatformInfoReply, i32> {
        Ok(self.optics.platform.info())
    }

    fn get_fpga_firmware(&self, _: EmptyRequest) -> Result<FpgaFirmwareReply, i32> {
        Err(4)
    }

    fn select_fpga_firmware(&self, _: FpgaFirmwareSelectRequest) -> Result<FpgaFirmwareReply, i32> {
        Err(4)
    }

    fn apply_fpga_firmware(&self, _: EmptyRequest) -> Result<JobStartReply, i32> {
        Err(4)
    }

    fn fpga_diagnostic(&self, _request: FpgaDiagnosticRequest) -> Result<FpgaDiagnosticReply, i32> {
        Ok(FpgaDiagnosticReply::Error {
            error: "FPGA diagnostic unsupported on ZX279201".into(),
        })
    }

    fn optical_status(&self, _: EmptyRequest) -> Result<OpticalReply, i32> {
        optical_call(&self.optics, OpticalCommand::Status)
    }

    fn optical_set(&self, request: OpticalSetRequest) -> Result<OpticalReply, i32> {
        optical_call(&self.optics, OpticalCommand::Set(request))
    }

    fn get_status(&self, _: EmptyRequest) -> Result<StatusReply, i32> {
        let provisioning =
            serde_json::from_value::<SyncStatusReply>(crate::provisioning::snapshot())
                .map_err(|_| UBUS_ERROR_INTERNAL)?;
        let mut status = status::snapshot(
            &self.optics,
            &self.engine,
            &self.devices,
            &self.services,
            provisioning,
        )?;
        if let Some(jobs) = self.jobs.snapshot() {
            status.jobs = serde_json::from_value(jobs).ok();
        }
        status.ipc = Some(crate::controller::ipc_server::metrics::snapshot());
        Ok(status)
    }

    fn get_topology(&self, _: EmptyRequest) -> Result<TopologyReply, i32> {
        ubus_common::get_topology(&self.topology, &self.engine, &self.services, || {
            self.get_status(EmptyRequest {})
        })
    }

    fn get_topology_node(&self, request: TopologyNodeRequest) -> Result<TopologyNodeReply, i32> {
        ubus_common::get_topology_node(
            &self.topology,
            &self.engine,
            &self.services,
            || self.get_status(EmptyRequest {}),
            request,
        )
    }

    fn get_topology_clients(
        &self,
        request: TopologyClientsRequest,
    ) -> Result<TopologyClientsReply, i32> {
        ubus_common::get_topology_clients(
            &self.topology,
            &self.engine,
            &self.services,
            || self.get_status(EmptyRequest {}),
            request,
        )
    }

    fn get_device_mac_hints(
        &self,
        request: DeviceMacHintsRequest,
    ) -> Result<DeviceMacHintsReply, i32> {
        ubus_common::get_device_mac_hints(
            &self.topology,
            &self.engine,
            &self.services,
            || self.get_status(EmptyRequest {}),
            request,
        )
    }

    fn get_sync(&self, _: EmptyRequest) -> Result<SyncStatusReply, i32> {
        serde_json::from_value(crate::provisioning::snapshot()).map_err(|_| UBUS_ERROR_INTERNAL)
    }

    fn config_check(&self, _: EmptyRequest) -> Result<ConfigCheckReply, i32> {
        serde_json::from_str(&crate::provisioning::control("{\"op\":\"check\"}"))
            .map_err(|_| UBUS_ERROR_INTERNAL)
    }

    fn config_check_candidate(
        &self,
        request: ConfigCandidateRequest,
    ) -> Result<ConfigCheckReply, i32> {
        Ok(crate::provisioning::check_candidate(request))
    }

    fn config_reload(&self, _: EmptyRequest) -> Result<ConfigReloadReply, i32> {
        serde_json::from_str(&crate::provisioning::control("{\"op\":\"reload\"}"))
            .map_err(|_| UBUS_ERROR_INTERNAL)
    }

    fn sync(&self, request: SyncRequest) -> Result<SyncReply, i32> {
        let payload = request.provisioning_request().map_err(|_| 2)?;
        serde_json::from_str(&crate::provisioning::control(&payload.to_string()))
            .map_err(|_| UBUS_ERROR_INTERNAL)
    }

    fn onu_reboot(&self, request: OnuRebootRequest) -> Result<JobStartReply, i32> {
        let command = crate::controller::onu_reboot::Command {
            onu_id: request.onu_id,
            serial: request.serial,
            generation: request.generation,
        };
        crate::controller::onu_reboot::start_ubus(command, &self.services, &self.jobs)
    }

    fn scan_topology_clients(&self, _: EmptyRequest) -> Result<JobStartReply, i32> {
        ubus_common::scan_topology_clients(&self.jobs)
    }

    fn restart_service(&self, _: EmptyRequest) -> Result<RestartReply, i32> {
        std::thread::Builder::new()
            .name("service-restart".into())
            .spawn(|| {
                std::thread::sleep(Duration::from_millis(500));
                let _ = openwrt_ubus::Ubus::connect(None).and_then(|mut bus| {
                    bus.call(
                        "service",
                        "event",
                        Some(&serde_json::json!({"type": "fttr.restart", "data": {}})),
                        5000,
                    )
                });
            })
            .map_err(|_| UBUS_ERROR_INTERNAL)?;
        Ok(RestartReply { restarting: true })
    }

    fn npu_status(&self, _: EmptyRequest) -> Result<NpuStatus, i32> {
        Err(4)
    }

    fn npu_set(&self, _request: NpuSetRequest) -> Result<NpuSetReply, i32> {
        Err(4)
    }

    fn mib_start(&self, request: MibStartRequest) -> Result<JobStartReply, i32> {
        crate::controller::ubus_mib::start(
            self.optics.platform,
            self.engine.clone(),
            self.services.clone(),
            &self.jobs,
            request,
        )
    }

    fn mib_result(&self, request: JobRequest) -> Result<JobChunkReply, i32> {
        response(self.jobs.result(&request.job, request.chunk, Some("mib")))
    }

    fn job_result(&self, request: JobRequest) -> Result<JobChunkReply, i32> {
        response(self.jobs.result(&request.job, request.chunk, None))
    }

    fn job_release(&self, request: JobReleaseRequest) -> Result<JobReleaseReply, i32> {
        response(self.jobs.release(&request.job))
    }

    fn hl_query(&self, query: HlQuery) -> Result<serde_json::Value, i32> {
        #[cfg(feature = "device-hl202")]
        {
            crate::hl202_ipc::check_request_size(&query).map_err(|_| 2)?;
            if matches!(&query, HlQuery::List) {
                return Ok(crate::controller::hl202::control_query(
                    query,
                    &self.engine,
                    &self.services,
                ));
            }
            let handler = self.clone();
            Ok(self.jobs.start("hl202", move || {
                crate::controller::hl202::control_query(
                    query.clone(),
                    &handler.engine,
                    &handler.services,
                )
            }))
        }
        #[cfg(not(feature = "device-hl202"))]
        {
            let _ = query;
            Err(4)
        }
    }

    fn hl202_list(&self, _: EmptyRequest) -> Result<HlListReply, i32> {
        response(self.hl_query(HlQuery::List)?)
    }

    fn hl202_report(&self, request: HlReportRequest) -> Result<JobStartReply, i32> {
        let query = match request.target {
            HlTarget::Optical(target) => HlQuery::Report { target },
            HlTarget::Source(target) => HlQuery::SourceReport { target },
        };
        response(self.hl_query(query)?)
    }

    fn hl202_accounts_start(&self, request: HlAccountsRequest) -> Result<JobStartReply, i32> {
        self.hl_run(request.target, HlAction::AccountsRead)
    }

    fn hl202_account_update(&self, request: HlUpdateRequest) -> Result<JobStartReply, i32> {
        let entry = u8::try_from(request.entry).map_err(|_| 2)?;
        let action = match request.kind {
            AccountChange::AccountSetPassword => HlAction::AccountSetPassword {
                entry,
                password: request.password,
            },
            AccountChange::AccountSetActive => HlAction::AccountSetActive {
                entry,
                active: request.active,
            },
        };
        self.hl_run(request.target, action)
    }

    fn hl202_exec_start(&self, request: HlExecRequest) -> Result<JobStartReply, i32> {
        self.hl_run(
            request.target,
            HlAction::Exec {
                script: request.script,
                timeout_seconds: request.timeout_seconds,
            },
        )
    }

    fn hl_run(&self, selection: HlTarget, action: HlAction) -> Result<JobStartReply, i32> {
        let HlTarget::Optical(target) = selection else {
            return Err(2);
        };
        response(self.hl_query(HlQuery::Run {
            request: HlCommandRequest {
                schema_version: 1,
                target,
                action,
            },
        })?)
    }

    fn subgateway_list(&self, _: EmptyRequest) -> Result<SubGatewayListReply, i32> {
        ubus_common::subgateway_list(&self.engine, &self.services)
    }

    fn subgateway_smartlink_query(
        &self,
        request: SubGatewaySmartLinkRequest,
    ) -> Result<JobStartReply, i32> {
        ubus_common::subgateway_smartlink_query(&self.jobs, request)
    }

    fn subgateway_remote_access(
        &self,
        request: SubGatewayRemoteAccessRequest,
    ) -> Result<JobStartReply, i32> {
        ubus_common::subgateway_remote_access(&self.jobs, request)
    }

    fn subgateway_web_password(
        &self,
        request: SubGatewayWebPasswordRequest,
    ) -> Result<JobStartReply, i32> {
        ubus_common::subgateway_web_password(&self.jobs, request)
    }

    fn get_calibration(&self, _: EmptyRequest) -> Result<CalibrationInfoReply, i32> {
        Ok(CalibrationInfoReply::Native(optical::info()))
    }

    fn get_temperature_compensation(
        &self,
        _: EmptyRequest,
    ) -> Result<TemperatureCompensationReply, i32> {
        Ok(TemperatureCompensationReply {
            supported: true,
            status: Some(optical::temp_comp_status()),
        })
    }

    fn select_calibration(&self, _: CalibrationSelectRequest) -> Result<CalibrationInfoReply, i32> {
        Ok(CalibrationInfoReply::Error(CommandError {
            error: "calibration selection unsupported on ZX279201".into(),
        }))
    }

    fn save_calibration(&self, _: CalibrationSaveRequest) -> Result<CalibrationSaveReply, i32> {
        Ok(CalibrationSaveReply::Error(CommandError {
            error: "calibration upload unsupported on ZX279201".into(),
        }))
    }

    fn upload_smartlink_cert(
        &self,
        request: SmartLinkCertUploadRequest,
    ) -> Result<SmartLinkCertUploadReply, i32> {
        ubus_common::upload_smartlink_cert(request)
    }

    fn apply_calibration(&self, _: EmptyRequest) -> Result<JobStartReply, i32> {
        response(self.jobs.start("calibration", || {
            serde_json::to_value(CalibrationApplied {
                state: None,
                success: false,
                output: None,
                error: Some("calibration write/apply remains read-only on ZX279201".into()),
            })
            .expect("calibration result is JSON serializable")
        }))
    }
}

fn sleep_until_stop(stopping: &AtomicBool, total: Duration) -> bool {
    let deadline = std::time::Instant::now() + total;
    while !stopping.load(Ordering::Acquire) {
        let now = std::time::Instant::now();
        if now >= deadline {
            return false;
        }
        std::thread::sleep(
            deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(100)),
        );
    }
    true
}

pub(super) fn start(
    optics: OpticalClient,
    devices: Arc<Mutex<Vec<SubDevice>>>,
    engine: Arc<Mutex<PonEngine>>,
    services: service::States,
    stopping: Arc<AtomicBool>,
) -> Option<std::thread::JoinHandle<()>> {
    let handlers = Handlers {
        optics,
        devices,
        engine,
        services,
        topology: Default::default(),
        jobs: {
            static JOBS: std::sync::OnceLock<fttr_jobs::Jobs> = std::sync::OnceLock::new();
            JOBS.get_or_init(|| fttr_jobs::Jobs::with_shutdown(stopping.clone()))
                .clone()
        },
    };
    std::thread::Builder::new()
        .name("ubus-server".into())
        .stack_size(256 * 1024)
        .spawn(move || {
            while !stopping.load(Ordering::Acquire) {
                let mut server = match openwrt_ubus::UbusServer::new(None) {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("[-] Native ubus server connect failed: {e}; retrying in 3s");
                        if sleep_until_stop(&stopping, Duration::from_secs(3)) {
                            break;
                        }
                        continue;
                    }
                };
                macro_rules! register {
                    ($( $id:ident, $wire:ident, $sdk:ident, $req:ident, $res:ident, $access:ident, $availability:ident, [$($param:ident),*]; )*) => {{
                        let mut methods = Vec::new();
                        $(if match $id.availability {
                            Availability::Always => true,
                            Availability::Npu => false,
                            Availability::Hl202 => cfg!(feature = "device-hl202"),
                        } {
                            let handler = handlers.clone();
                            methods.push(bind(&$id, move |request| handler.$wire(request)));
                        })*
                        methods
                    }};
                }
                let methods = fttr_methods!(register);
                if let Err(e) = server.add_object(fttr_api::OBJECT, methods) {
                    eprintln!("[-] Failed to register 'fttr' ubus object: {e}; retrying in 3s");
                    if sleep_until_stop(&stopping, Duration::from_secs(3)) {
                        break;
                    }
                    continue;
                }
                if stopping.load(Ordering::Acquire) {
                    break;
                }
                println!("[+] Registered native ubus object 'fttr' (ZTE ZX279201).");
                if let Err(e) = server.run_loop() {
                    eprintln!("[-] ubus server run_loop exited: {e}");
                }
                if sleep_until_stop(&stopping, Duration::from_secs(2)) {
                    break;
                }
            }
        })
        .ok()
}
