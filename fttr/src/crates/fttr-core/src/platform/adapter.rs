// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

/// Stable identity for a gateway/OLT platform supported by this userspace.
/// This is separate from `devices::*`, which describes downstream ONUs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlatformId {
    H3cHm2004Du,
    FiberhomeAn4475G2,
    TianyiTyfza1,
    ZteZx279201,
}

impl PlatformId {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::H3cHm2004Du => "h3c-hm2004-du",
            Self::FiberhomeAn4475G2 => "fiberhome-an4475-g2",
            Self::TianyiTyfza1 => "tianyi-tyfza1",
            Self::ZteZx279201 => "zte-zx279201",
        }
    }
}

/// What is currently implemented for this platform in the Rust userspace.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlatformImplementation {
    /// Hardware operations and a runtime entry are implemented by the platform.
    Runtime,
    /// Raw diagnostics exist; initialization and the full ONU runtime do not.
    DiagnosticsOnly,
    /// Identity-only adapter. No platform driver or hardware operations exist.
    CompileableStub,
}

/// Whether the exact runtime identifiers have been confirmed from device data.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IdentificationStatus {
    Verified,
    PendingHardwareEvidence,
}

/// Descriptive metadata used by platform registration and runtime selection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PlatformDescriptor {
    pub id: PlatformId,
    pub vendor: &'static str,
    pub model: &'static str,
    /// Exact device-tree `compatible` values. Empty until verified from DTS.
    pub device_tree_compatibles: &'static [&'static str],
    /// Exact OpenWrt board names, when verified. Never match by substring.
    pub board_names: &'static [&'static str],
    pub identification: IdentificationStatus,
    pub implementation: PlatformImplementation,
}

/// Compile-time identity metadata. Hardware operations implement PlatformBackend.
pub trait PlatformAdapter {
    const DESCRIPTOR: PlatformDescriptor;
}

const TIANYI_IDENTITIES: &[&str] = &[
    "tianyi,tyfza1-2p5g",
    "tianyi,tyfza1-4ge",
    "tianyi,tyfza1-2p5g-asic",
    "tianyi,tyfza1-4ge-asic",
];

impl PlatformId {
    pub const fn descriptor(self) -> PlatformDescriptor {
        let (vendor, model, identities, implementation): (_, _, &[_], _) = match self {
            Self::H3cHm2004Du => (
                "H3C",
                "HM2004-DU",
                &["h3c,hm2004-du"],
                PlatformImplementation::Runtime,
            ),
            // Exact PonWrt board DTS identity, not the original generic AN7581 EVB ID.
            Self::FiberhomeAn4475G2 => (
                "FiberHome",
                "AN4475-G2",
                &["fiberhome,an4475-g2"],
                PlatformImplementation::Runtime,
            ),
            Self::TianyiTyfza1 => (
                "Tianyi",
                "TYFZA1",
                TIANYI_IDENTITIES,
                PlatformImplementation::Runtime,
            ),
            Self::ZteZx279201 => (
                "ZTE",
                "ZX279201 GPON mini-OLT",
                super::zx279201::BOARD_IDENTITIES,
                PlatformImplementation::Runtime,
            ),
        };
        PlatformDescriptor {
            id: self,
            vendor,
            model,
            device_tree_compatibles: identities,
            board_names: identities,
            identification: IdentificationStatus::Verified,
            implementation,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn h3c_descriptor_matches_existing_board_gate() {
        let descriptor = PlatformId::H3cHm2004Du.descriptor();
        assert_eq!(descriptor.id, PlatformId::H3cHm2004Du);
        assert_eq!(descriptor.device_tree_compatibles, &["h3c,hm2004-du"]);
        assert_eq!(descriptor.board_names, &["h3c,hm2004-du"]);
        assert_eq!(descriptor.identification, IdentificationStatus::Verified);
        assert_eq!(descriptor.implementation, PlatformImplementation::Runtime);
    }

    #[test]
    fn tianyi_tyfza1_descriptor_matches_verified_dts_identity() {
        let descriptor = PlatformId::TianyiTyfza1.descriptor();
        assert_eq!(descriptor.id, PlatformId::TianyiTyfza1);
        assert_eq!(
            descriptor.device_tree_compatibles,
            &[
                "tianyi,tyfza1-2p5g",
                "tianyi,tyfza1-4ge",
                "tianyi,tyfza1-2p5g-asic",
                "tianyi,tyfza1-4ge-asic",
            ]
        );
        assert_eq!(
            descriptor.board_names,
            &[
                "tianyi,tyfza1-2p5g",
                "tianyi,tyfza1-4ge",
                "tianyi,tyfza1-2p5g-asic",
                "tianyi,tyfza1-4ge-asic",
            ]
        );
        assert_eq!(descriptor.identification, IdentificationStatus::Verified);
        assert_eq!(descriptor.implementation, PlatformImplementation::Runtime);
    }

    #[test]
    fn fiberhome_source_identity_advertises_runtime() {
        let descriptor = PlatformId::FiberhomeAn4475G2.descriptor();
        assert_eq!(descriptor.device_tree_compatibles, &["fiberhome,an4475-g2"]);
        assert_eq!(descriptor.board_names, &["fiberhome,an4475-g2"]);
        assert_eq!(descriptor.implementation, PlatformImplementation::Runtime);
    }

    #[test]
    fn zte_zx279201_descriptor_advertises_runtime() {
        let descriptor = PlatformId::ZteZx279201.descriptor();
        for board in [
            "zte,g7615av5",
            "zte,g7615v2",
            "zte,g7715v5",
            "zte,g100p-17n3",
            "zte,zx279201",
        ] {
            assert!(
                descriptor.device_tree_compatibles.contains(&board),
                "{board}"
            );
            assert!(descriptor.board_names.contains(&board), "{board}");
        }
        assert_eq!(descriptor.identification, IdentificationStatus::Verified);
        assert_eq!(descriptor.implementation, PlatformImplementation::Runtime);
    }
}
