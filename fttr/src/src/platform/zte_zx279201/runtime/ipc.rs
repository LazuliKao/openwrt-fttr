// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! Unix-socket IPC command dispatcher for ZTE ZX279201, aligned with
//! the shared controller commands supported on peer OLT platforms.

use crate::{
    controller::{
        optical_owner::{OpticalClient, OpticalCommand},
        service,
        ubus_mib::UBUS_ERROR_INTERNAL,
    },
    ipc::SubDevice,
    platform::{openwrt::network, zte_zx279201::status},
    pon_engine::PonEngine,
};
use std::{
    io::{self, Write},
    os::unix::net::UnixStream,
    sync::{Arc, Mutex},
};

fn write_json_line(stream: &mut UnixStream, value: &serde_json::Value) {
    let _ = serde_json::to_writer(&mut *stream, value);
    let _ = stream.write_all(b"\n");
}

pub(super) fn ipc_handler(
    devices: Arc<Mutex<Vec<SubDevice>>>,
    pon_engine: Arc<Mutex<PonEngine>>,
    services: service::States,
    optics: OpticalClient,
) -> impl Fn(UnixStream, &str) + Send + Sync + 'static {
    move |mut stream, line| {
        if line == "BRIDGE SETUP" {
            let response = match network::setup_bridge() {
                Ok(()) => serde_json::json!({"status": "success"}),
                Err(error) => serde_json::json!({"status": "error", "error": error.to_string()}),
            };
            write_json_line(&mut stream, &response);
        } else if let Some(_request) = line.strip_prefix("HL202 ") {
            #[cfg(feature = "device-hl202")]
            crate::controller::hl202::start(
                stream,
                _request.to_string(),
                pon_engine.clone(),
                services.clone(),
            );
            #[cfg(not(feature = "device-hl202"))]
            let _ = stream.write_all(
                b"{\"schema_version\":1,\"error\":{\"code\":\"adapter_disabled\",\"message\":\"HL202 adapter not compiled\"}}\n",
            );
        } else if let Some(request) = line.strip_prefix("PROVISIONING ") {
            let _ = stream.write_all(crate::provisioning::control(request).as_bytes());
        } else if let Some(request) = line.strip_prefix("FEC_PM ") {
            let result = serde_json::from_str::<crate::controller::fec::Command>(request)
                .map_err(io::Error::other)
                .and_then(|command| crate::controller::fec::control(command, &services));
            let response =
                result.unwrap_or_else(|error| serde_json::json!({"error": error.to_string()}));
            write_json_line(&mut stream, &response);
        } else if let Some(request) = line.strip_prefix("OMCI_SNAPSHOT ") {
            let result =
                serde_json::from_str::<crate::controller::attribute_probe::Command>(request)
                    .map_err(io::Error::other)
                    .and_then(|command| {
                        crate::controller::attribute_probe::snapshot(
                            optics.platform,
                            command,
                            &services,
                            &stream,
                        )
                    });
            let response =
                result.unwrap_or_else(|error| serde_json::json!({"error": error.to_string()}));
            write_json_line(&mut stream, &response);
        } else if let Some(request) = line.strip_prefix("OMCI_SET_ONCE ") {
            let result =
                serde_json::from_str::<crate::controller::attribute_probe::Command>(request)
                    .map_err(io::Error::other)
                    .and_then(|command| {
                        crate::controller::attribute_probe::set_once(
                            optics.platform,
                            command,
                            &services,
                            &stream,
                        )
                    });
            let response =
                result.unwrap_or_else(|error| serde_json::json!({"error": error.to_string()}));
            write_json_line(&mut stream, &response);
        } else if let Some(request) = line.strip_prefix("OMCI_EVTO_RULE ") {
            let result =
                serde_json::from_str::<crate::controller::attribute_probe::EvtoRuleCommand>(
                    request,
                )
                .map_err(io::Error::other)
                .and_then(|command| {
                    crate::controller::attribute_probe::evto_rule(
                        optics.platform,
                        command,
                        &services,
                        &stream,
                    )
                });
            let response =
                result.unwrap_or_else(|error| serde_json::json!({"error": error.to_string()}));
            write_json_line(&mut stream, &response);
        } else if let Some(request) = line.strip_prefix("OMCI_REBOOT ") {
            let response =
                match serde_json::from_str::<crate::controller::onu_reboot::Command>(request) {
                    Ok(command) => {
                        crate::controller::onu_reboot::dispatch(command, &services, &stream)
                    }
                    Err(error) => {
                        serde_json::json!({"status":"not_sent", "error":error.to_string()})
                    }
                };
            write_json_line(&mut stream, &response);
        } else if let Some(request) = line.strip_prefix("OMCI_ATTRIBUTE ") {
            let result =
                serde_json::from_str::<crate::controller::attribute_probe::Command>(request)
                    .map_err(io::Error::other)
                    .and_then(|command| {
                        crate::controller::attribute_probe::control(command, &services)
                    });
            let response =
                result.unwrap_or_else(|error| serde_json::json!({"error": error.to_string()}));
            write_json_line(&mut stream, &response);
        } else if let Some(request) = line.strip_prefix("MIB ") {
            let result = serde_json::from_str::<crate::controller::inventory::MibCommand>(request)
                .map_err(io::Error::other)
                .and_then(|command| {
                    let progress = command
                        .progress_id
                        .as_deref()
                        .map(crate::controller::inventory::MibProgressReporter::new)
                        .transpose()?;
                    crate::controller::inventory::control(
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
                    let _ = stream.write_all(b"\n");
                }
                Err(error) => write_json_line(
                    &mut stream,
                    &serde_json::json!({
                        "schema_version": 1,
                        "error": {"code": format!("{:?}", error.kind()), "message": error.to_string()}
                    }),
                ),
            }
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
            let reply = serde_json::from_value(crate::provisioning::snapshot())
                .map_err(|_| UBUS_ERROR_INTERNAL)
                .and_then(|provisioning| {
                    status::snapshot(&optics, &pon_engine, &devices, &services, provisioning)
                });
            match reply {
                Ok(status) => {
                    let _ = serde_json::to_writer(&mut stream, &status);
                    let _ = stream.write_all(b"\n");
                }
                Err(_) => write_json_line(
                    &mut stream,
                    &serde_json::json!({"status": "error", "error": "status unavailable"}),
                ),
            }
        } else if line == "DEVICES" {
            let list = devices.lock().map(|d| d.clone()).unwrap_or_default();
            write_json_line(
                &mut stream,
                &serde_json::json!({"status": "success", "devices": list}),
            );
        } else if let Some(cmd) = line.strip_prefix("OPTICAL ") {
            let req = match cmd.trim() {
                "ON" => Ok(OpticalCommand::On),
                "OFF" => Ok(OpticalCommand::Off),
                "STATUS" => Ok(OpticalCommand::Status),
                "RELOAD" => Ok(OpticalCommand::Reload),
                "REINITIALIZE" => Ok(OpticalCommand::Reinitialize),
                "SHUTDOWN" => Ok(OpticalCommand::Shutdown),
                other => Err(format!("unknown optical command: {other}")),
            };
            match req {
                Ok(cmd) => match optics.request(cmd) {
                    Ok(reply) => write_json_line(&mut stream, &reply),
                    Err(e) => write_json_line(
                        &mut stream,
                        &serde_json::json!({"status": "error", "error": e.to_string()}),
                    ),
                },
                Err(msg) => write_json_line(
                    &mut stream,
                    &serde_json::json!({"status": "error", "error": msg}),
                ),
            }
        } else {
            write_json_line(
                &mut stream,
                &serde_json::json!({"status": "error", "error": "unsupported IPC command"}),
            );
        }
    }
}
