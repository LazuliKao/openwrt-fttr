//! Synchronous kernel admission controls shared by the daemon and CLI.
use crate::platform::adapter::PlatformId;
use fttr_api::NpuAdmissionModel;
use std::{
    fs, io,
    path::{Path, PathBuf},
};

pub const DIRECTIONS: &str = "/sys/module/airoha_eth/parameters/fttr_offload_directions";

pub fn admission_model_for(id: PlatformId) -> Option<NpuAdmissionModel> {
    match id {
        PlatformId::H3cHm2004Du | PlatformId::FiberhomeAn4475G2 => {
            Some(NpuAdmissionModel::DirectionOnly)
        }
        PlatformId::TianyiTyfza1 | PlatformId::ZteZx279201 => None,
    }
}

/// CLI processes have no daemon-initialized resource override. Validate the
/// same static resource table used by a freshly resolved runtime backend.
pub fn offline_platform(id: PlatformId) -> Option<(NpuAdmissionModel, usize)> {
    let resources: Option<&crate::resources::Resources> = match id {
        #[cfg(feature = "platform-h3c-hm2004-du")]
        PlatformId::H3cHm2004Du => Some(&crate::h3c_resources::RESOURCES),
        #[cfg(feature = "platform-fiberhome-an4475-g2")]
        PlatformId::FiberhomeAn4475G2 => Some(&crate::fiberhome::resources::RESOURCES),
        _ => None,
    };
    let resources = resources?;
    resources.validate().ok()?;
    Some((admission_model_for(id)?, resources.onu_ids.len()))
}

fn text(path: impl AsRef<Path>) -> io::Result<String> {
    Ok(fs::read_to_string(path)?.trim().to_string())
}

pub struct Admission {
    pub directions_path: PathBuf,
    pub stopped: bool,
}

impl Admission {
    pub fn new() -> Self {
        Self::new_direction_only(DIRECTIONS)
    }

    pub fn new_direction_only(directions_path: impl Into<PathBuf>) -> Self {
        Self {
            directions_path: directions_path.into(),
            stopped: false,
        }
    }

    pub fn current_directions(&self) -> io::Result<u8> {
        match text(&self.directions_path) {
            Ok(value) => value.parse().map_err(io::Error::other),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(0),
            Err(error) => Err(error),
        }
    }

    pub fn set_directions(&self, mask: u8) -> io::Result<()> {
        let mask = if self.stopped { 0 } else { mask };
        let path = self.directions_path.as_path();
        if !path.try_exists()? {
            if mask != 0 {
                return Err(io::Error::other(
                    "fttr_offload_directions sysfs parameter unavailable",
                ));
            }
            return Ok(());
        }
        if text(path)? != mask.to_string() {
            fs::write(path, format!("{mask}\n"))?;
            if text(path)? != mask.to_string() {
                return Err(io::Error::other(
                    "NPU direction admission readback mismatch",
                ));
            }
            eprintln!("[*] NPU direction admission mask={mask}");
        }
        Ok(())
    }

    pub fn withdraw(&mut self) -> io::Result<()> {
        self.set_directions(0)
    }
}
