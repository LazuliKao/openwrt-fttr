// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! Board identities and optical bus selection for the ZX279201 companion.

use super::{adapter::PlatformId, SelectionError};

/// OMCI GEM TPID shared by the ZX279201 protocol definitions. Ownership of the
/// kernel/user-space transport framing remains backend-specific.
pub const TPID_OMCI: u16 = 0x0701;

/// Device-tree optical bus node shared by the validated ZX279201 boards.
pub const OPTICS_DT_NODE: &str = "/sys/firmware/devicetree/base/i2c-fttr-bob";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Board {
    G7615Av5,
    G7615V2,
    G7715V5,
    G100P17N3,
    /// Uncatalogued ZX279201 board admitted via generic GPON profile.
    Generic,
}

/// Known ZX279201 board variants.
pub const KNOWN_BOARDS: [Board; 4] = [
    Board::G7615Av5,
    Board::G7615V2,
    Board::G7715V5,
    Board::G100P17N3,
];

#[cfg(feature = "platform-zte-zx279201")]
pub struct OpticsSpec {
    pub dt_node: &'static str,
    pub legacy_bus: Option<&'static str>,
    pub address: u16,
    pub allow_legacy_calibration: bool,
}

#[cfg(feature = "platform-zte-zx279201")]
const STANDARD_OPTICS: OpticsSpec = OpticsSpec {
    dt_node: super::zx279201::OPTICS_DT_NODE,
    legacy_bus: None,
    address: crate::zte_offline::UX3326_ADDR,
    allow_legacy_calibration: false,
};

#[cfg(feature = "platform-zte-zx279201")]
pub struct BoardSpec {
    pub optics: OpticsSpec,
}

#[cfg(feature = "platform-zte-zx279201")]
const AV5: BoardSpec = BoardSpec {
    optics: OpticsSpec {
        legacy_bus: Some(crate::zte_offline::I2C_BUS_PATH),
        allow_legacy_calibration: true,
        ..STANDARD_OPTICS
    },
};

#[cfg(feature = "platform-zte-zx279201")]
const STANDARD: BoardSpec = BoardSpec {
    optics: STANDARD_OPTICS,
};

#[cfg(any(
    feature = "platform-zte-zx279201",
    feature = "platform-zte-zx279201-zwrt"
))]
pub struct OpticalEndpoint {
    pub bus: String,
    pub address: u16,
}

pub(super) const BOARD_IDENTITIES: &[&str] = &[
    Board::G7615Av5.name(),
    Board::G7615V2.name(),
    Board::G7715V5.name(),
    Board::G100P17N3.name(),
    Board::Generic.name(),
];

impl Board {
    pub const fn name(self) -> &'static str {
        match self {
            Self::G7615Av5 => "zte,g7615av5",
            Self::G7615V2 => "zte,g7615v2",
            Self::G7715V5 => "zte,g7715v5",
            Self::G100P17N3 => "zte,g100p-17n3",
            Self::Generic => "zte,zx279201",
        }
    }

    pub(super) fn identify<'a>(
        names: impl IntoIterator<Item = &'a str>,
    ) -> Result<Self, SelectionError> {
        let mut selected = None;
        let mut saw_generic = false;
        for name in names {
            if name == Self::Generic.name() {
                saw_generic = true;
                continue;
            }
            if let Some(board) = KNOWN_BOARDS.into_iter().find(|board| board.name() == name) {
                if selected.is_some_and(|previous| previous != board) {
                    return Err(SelectionError::InvalidResources(
                        PlatformId::ZteZx279201,
                        "conflicting ZX279201 board identities".into(),
                    ));
                }
                selected = Some(board);
            }
        }
        if let Some(board) = selected {
            Ok(board)
        } else if saw_generic {
            Ok(Self::Generic)
        } else {
            Err(SelectionError::UnknownPlatform)
        }
    }

    pub(super) fn identify_or_generic<'a>(
        names: impl IntoIterator<Item = &'a str>,
    ) -> Result<Self, SelectionError> {
        match Self::identify(names) {
            Ok(board) => Ok(board),
            Err(SelectionError::UnknownPlatform) => Ok(Self::Generic),
            Err(err) => Err(err),
        }
    }

    /// Return the raw OpenWrt board name when present, falling back to the
    /// detected `Board::name()`.
    pub fn detect_board_name() -> Option<String> {
        let (board, _) = super::read_identities();
        if let Some(raw) = board.as_deref().map(super::trim_board) {
            if !raw.is_empty() {
                return Some(raw.to_owned());
            }
        }
        Self::detect().ok().map(|b| b.name().to_owned())
    }

    pub fn detect() -> Result<Self, SelectionError> {
        Self::detect_for(false)
    }

    /// Diagnostic-only identity lookup. Permits read-only diagnostics builds
    /// while using the same ZX279201 board identification rules.
    pub fn detect_diagnostics() -> Result<Self, SelectionError> {
        Self::detect_for(true)
    }

    fn detect_for(diagnostics: bool) -> Result<Self, SelectionError> {
        // Diagnostics and runtime admission must not share a cache: a
        // diagnostics-only lookup must never let a later runtime `detect()`
        // bypass `identify_from_values` validation.
        static BOARD: std::sync::OnceLock<Board> = std::sync::OnceLock::new();
        static BOARD_DIAGNOSTICS: std::sync::OnceLock<Board> = std::sync::OnceLock::new();
        let cache = if diagnostics {
            &BOARD_DIAGNOSTICS
        } else {
            &BOARD
        };
        if let Some(board) = cache.get() {
            return Ok(*board);
        }
        let (board, dt) = super::read_identities();
        let identified = if diagnostics {
            super::detect_diagnostics()
        } else {
            super::detect()
        };
        let detected = identified.and_then(|id| {
            if id != PlatformId::ZteZx279201 {
                return Err(SelectionError::UnknownPlatform);
            }
            Self::identify_or_generic(
                board
                    .as_deref()
                    .map(super::trim_board)
                    .into_iter()
                    .chain(super::dt_names(&dt)),
            )
        })?;
        Ok(*cache.get_or_init(|| detected))
    }

    #[cfg(feature = "platform-zte-zx279201")]
    pub const fn spec(self) -> &'static BoardSpec {
        match self {
            Self::G7615Av5 => &AV5,
            Self::G7615V2 | Self::G7715V5 | Self::G100P17N3 | Self::Generic => &STANDARD,
        }
    }
}

#[cfg(any(
    feature = "platform-zte-zx279201",
    feature = "platform-zte-zx279201-zwrt"
))]
const I2C_ADAPTER_ROOTS: [&str; 2] = ["/sys/class/i2c-adapter", "/sys/bus/i2c/devices"];

#[cfg(any(
    feature = "platform-zte-zx279201",
    feature = "platform-zte-zx279201-zwrt"
))]
fn find_adapter_for_dt_node(
    node: &std::path::Path,
    roots: &[&std::path::Path],
) -> std::io::Result<String> {
    use std::{fs, io};
    let mut bus: Option<String> = None;
    let mut saw_root = false;
    let mut last_err: Option<io::Error> = None;
    for root in roots {
        let entries = match fs::read_dir(root) {
            Ok(entries) => {
                saw_root = true;
                entries
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                last_err = Some(io::Error::new(
                    err.kind(),
                    format!(
                        "cannot read I2C adapter directory {}: {err}",
                        root.display()
                    ),
                ));
                continue;
            }
            Err(err) => {
                return Err(io::Error::new(
                    err.kind(),
                    format!(
                        "cannot read I2C adapter directory {}: {err}",
                        root.display()
                    ),
                ));
            }
        };
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str().filter(|name| {
                name.strip_prefix("i2c-")
                    .is_some_and(|n| n.parse::<u32>().is_ok())
            }) else {
                continue;
            };
            if fs::canonicalize(entry.path().join("of_node")).is_ok_and(|target| target == node) {
                let candidate = format!("/dev/{name}");
                if let Some(existing) = &bus {
                    if existing != &candidate {
                        return Err(io::Error::other("multiple adapters for i2c-fttr-bob"));
                    }
                } else {
                    bus = Some(candidate);
                }
            }
        }
    }
    if let Some(bus) = bus {
        return Ok(bus);
    }
    if !saw_root {
        return Err(last_err.unwrap_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "no I2C adapter sysfs directory found",
            )
        }));
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "no I2C adapter matches the i2c-fttr-bob DT node",
    ))
}

#[cfg(feature = "platform-zte-zx279201")]
impl OpticsSpec {
    fn resolve_bus(&self, adapters: &std::path::Path) -> std::io::Result<String> {
        use std::{fs, io};
        let node = fs::canonicalize(self.dt_node);
        let node = match node {
            Ok(node) => node,
            Err(err) => {
                if let (io::ErrorKind::NotFound, Some(bus)) = (err.kind(), self.legacy_bus) {
                    return Ok(bus.into());
                }
                return Err(io::Error::new(
                    err.kind(),
                    format!("FTTR optical DT node {}: {err}", self.dt_node),
                ));
            }
        };
        find_adapter_for_dt_node(&node, &[adapters])
    }
}

#[cfg(feature = "platform-zte-zx279201")]
pub fn optical_endpoint() -> std::io::Result<&'static OpticalEndpoint> {
    use std::{io, path::Path, sync::OnceLock};
    static ENDPOINT: OnceLock<OpticalEndpoint> = OnceLock::new();
    if let Some(endpoint) = ENDPOINT.get() {
        return Ok(endpoint);
    }
    let spec = &Board::detect().map_err(io::Error::other)?.spec().optics;
    let node = std::fs::canonicalize(spec.dt_node);
    let bus = match node {
        Ok(node) => {
            let roots = I2C_ADAPTER_ROOTS.map(Path::new);
            find_adapter_for_dt_node(&node, &roots)?
        }
        Err(_) => spec.resolve_bus(Path::new(I2C_ADAPTER_ROOTS[0]))?,
    };
    Ok(ENDPOINT.get_or_init(|| OpticalEndpoint {
        bus,
        address: spec.address,
    }))
}

/// Strict ZWRT optical bus resolution.
///
/// ZWRT boards must resolve `/dev/i2c-N` from the `i2c-fttr-bob` DT node. The
/// legacy fixed `/dev/i2c-1` fallback used by the own UAPI backend is never
/// permitted here. Factory calibration writes still require an explicit
/// verified `bob_ux3326.bin` record; DDM reads and live temperature
/// compensation share this verified endpoint.
#[cfg(feature = "platform-zte-zx279201-zwrt")]
pub fn zwrt_optical_endpoint() -> std::io::Result<&'static OpticalEndpoint> {
    use std::{fs, io, path::Path, sync::OnceLock};
    static ENDPOINT: OnceLock<OpticalEndpoint> = OnceLock::new();
    if let Some(endpoint) = ENDPOINT.get() {
        return Ok(endpoint);
    }
    let node = fs::canonicalize(OPTICS_DT_NODE).map_err(|err| {
        io::Error::new(
            err.kind(),
            format!("ZWRT optical DT node {OPTICS_DT_NODE}: {err}"),
        )
    })?;
    let roots = I2C_ADAPTER_ROOTS.map(Path::new);
    let bus = find_adapter_for_dt_node(&node, &roots)?;
    Ok(ENDPOINT.get_or_init(|| OpticalEndpoint {
        bus,
        address: crate::zte_offline::UX3326_ADDR,
    }))
}

#[cfg(all(
    test,
    any(
        feature = "platform-zte-zx279201",
        feature = "platform-zte-zx279201-zwrt"
    )
))]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn find_adapter_skips_missing_root_and_matches_of_node() {
        let base = std::env::temp_dir().join(format!(
            "fttr-i2c-root-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let dt_node = base.join("dt/i2c-fttr-bob");
        let missing = base.join("missing-class");
        let bus_root = base.join("bus-i2c");
        let adapter = bus_root.join("i2c-2");
        fs::create_dir_all(&dt_node).unwrap();
        fs::create_dir_all(&adapter).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&dt_node, adapter.join("of_node")).unwrap();
        #[cfg(windows)]
        let _ = std::os::windows::fs::symlink_dir(&dt_node, adapter.join("of_node"));

        let res =
            find_adapter_for_dt_node(&fs::canonicalize(&dt_node).unwrap(), &[&missing, &bus_root]);
        if adapter.join("of_node").exists() {
            assert_eq!(res.unwrap(), "/dev/i2c-2");
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn find_adapter_reports_missing_root_path() {
        let missing = std::env::temp_dir().join(format!("fttr-i2c-missing-{}", std::process::id()));
        let err = find_adapter_for_dt_node(std::path::Path::new("/nonexistent"), &[&missing])
            .unwrap_err();
        assert!(err.to_string().contains(&missing.display().to_string()));
    }
}
