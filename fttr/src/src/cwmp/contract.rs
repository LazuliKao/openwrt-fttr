//! A contract describes paths and behavior, not a device's object instances.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Location {
    Parent,
    Connection,
}

#[derive(Clone, Copy, Debug)]
pub struct Field {
    pub name: &'static str,
    pub location: Location,
    pub kind: ValueKind,
    pub readback: ReadbackRule,
    pub ignored_wlan_references: &'static [u32],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValueKind {
    String,
    Boolean,
    UnsignedInt,
    Int,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadbackRule {
    Exact,
    Boolean,
    Set,
    TaggedOnly(u32),
    ServiceSet,
    Secret,
}
#[derive(Clone, Copy, Debug, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Support {
    Supported,
    Unverified,
    Unsupported,
}
#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct Capabilities {
    pub wan: Support,
    pub wlan: Support,
    pub binding: Support,
}
pub const UNVERIFIED: Capabilities = Capabilities {
    wan: Support::Unverified,
    wlan: Support::Unverified,
    binding: Support::Unverified,
};
#[derive(Clone, Copy, Debug)]
pub enum ReferenceEncoding {
    FullPathsComma,
    EndpointFlags {
        lan: &'static [Field],
        wlan: &'static [Field],
    },
}
#[derive(Clone, Copy, Debug)]
pub struct OperationRequirements {
    pub disable_wan_before_write: bool,
    pub settle_seconds: u64,
    /// Allow explicit provisioning of owned WANs, but never automatic writes.
    pub explicit_owned_wan: bool,
}
impl Field {
    pub fn path(self, parent: &str, connection: &str) -> String {
        format!(
            "{}{}",
            match self.location {
                Location::Parent => parent,
                Location::Connection => connection,
            },
            self.name
        )
    }
}

#[derive(Clone, Copy, Debug)]
pub struct WanContract {
    pub service: Field,
    pub vlan: Field,
    pub enabled: Option<Field>,
    pub priority: Field,
    pub binding: Option<Field>,
    pub cloud_cpe: Option<Field>,
}
/// TR-069 boolean values are spelled differently by firmware ("1", "true",
/// "TRUE"); compare them semantically everywhere a switch is interpreted.
pub fn boolean_value(value: &str) -> Option<bool> {
    match value.trim() {
        v if v.eq_ignore_ascii_case("1") || v.eq_ignore_ascii_case("true") => Some(true),
        v if v.eq_ignore_ascii_case("0") || v.eq_ignore_ascii_case("false") => Some(false),
        _ => None,
    }
}

impl WanContract {
    pub fn tagged(self, mut value: impl FnMut(&str) -> Option<String>) -> Option<bool> {
        if let Some(field) = self.enabled {
            let value = value(field.name)?;
            match field.readback {
                ReadbackRule::TaggedOnly(tag) => value.trim().parse::<u32>().ok().map(|v| v == tag),
                _ => boolean_value(&value),
            }
        } else {
            value(self.vlan.name)?.parse::<u32>().ok().map(|v| v != 0)
        }
    }
    /// Preserve current readback requirements: parent VLAN changes also need
    /// parent priority; connection-local priority is checked during configuration.
    pub fn classification_paths(self, parent: &str, connection: &str) -> Vec<String> {
        let mut paths = vec![self.service.path(parent, connection)];
        if let Some(field) = self.enabled {
            paths.push(field.path(parent, connection));
        }
        paths.push(self.vlan.path(parent, connection));
        if self.priority.location == Location::Parent {
            paths.push(self.priority.path(parent, connection));
        }
        paths
    }
}

/// Which TR-069 parameter group carries the authentication/encryption pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecurityGroup {
    /// BeaconType=None: `BasicEncryptionModes` + `BasicAuthenticationMode`.
    Basic,
    /// WPA2 / WPA3 / WPA2+WPA3: `IEEE11iEncryptionModes` + `IEEE11iAuthenticationMode`.
    Ieee11i,
    /// WPA/WPA2 mixed: the `WPA*` group and the `IEEE11i*` group are both written.
    WpaAndIeee11i,
}

/// One encryption mode this model has verified, with the values it expects.
///
/// The list is the capability statement: a mode that is absent from it is not
/// provisioned on this model, and only that WLAN item is blocked.
#[derive(Clone, Copy, Debug)]
pub struct WlanSecuritySpec {
    pub mode: crate::provisioning::model::WifiSecurity,
    /// BeaconType written for this mode.
    pub beacon: &'static str,
    /// Authentication value written to the group named by `group`.
    pub authentication: &'static str,
    /// Encryption value written for this mode.
    pub encryption: &'static str,
    pub group: SecurityGroup,
}

/// Parameter names below are part of the contract: firmwares mix TR-098 and
/// TR-181 naming for the radio and advertisement switches.
#[derive(Clone, Copy, Debug)]
pub struct WlanContract {
    /// WLANConfiguration instance per band and SSID slot. `None` marks a slot
    /// this firmware does not expose, so a template cannot silently reuse
    /// another SSID's instance (e.g. a mesh guide or vendor quick-link SSID).
    pub radio_slots: Option<[[Option<u32>; 4]; 2]>,
    /// Encryption modes this model supports, in the order they are offered.
    pub security: &'static [WlanSecuritySpec],
    pub nat_writable_exception: bool,
    pub passphrase_fallback: bool,
    /// Radio on/off parameter, written as boolean 1 when the SSID is enabled.
    pub radio_enabled: &'static str,
    /// SSID advertisement switch, written only when the intent sets broadcast.
    pub advertisement: &'static str,
    /// WLANConfiguration instances this firmware reserves for its own features
    /// (mesh onboarding, quick-link). Provisioning never writes or disables them.
    pub reserved_instances: &'static [u32],
}
/// TR-098 spellings, used by every contract verified before per-model values
/// existed. The authentication values are the ones the firmware mapping tables
/// in V152, HL202 and ZTE expect for each BeaconType.
pub const TR098_SECURITY: &[WlanSecuritySpec] = &[
    WlanSecuritySpec {
        mode: crate::provisioning::model::WifiSecurity::None,
        beacon: "None",
        authentication: "None",
        encryption: "None",
        group: SecurityGroup::Basic,
    },
    WlanSecuritySpec {
        mode: crate::provisioning::model::WifiSecurity::WpaPskWpa2Psk,
        beacon: "WPAand11i",
        authentication: "PSKAuthentication",
        encryption: "TKIPandAESEncryption",
        group: SecurityGroup::WpaAndIeee11i,
    },
    WlanSecuritySpec {
        mode: crate::provisioning::model::WifiSecurity::Wpa2Psk,
        beacon: "11i",
        authentication: "PSKAuthentication",
        encryption: "AESEncryption",
        group: SecurityGroup::Ieee11i,
    },
    WlanSecuritySpec {
        mode: crate::provisioning::model::WifiSecurity::Wpa3Sae,
        beacon: "WPA3",
        authentication: "SAEAuthentication",
        encryption: "AESEncryption",
        group: SecurityGroup::Ieee11i,
    },
    WlanSecuritySpec {
        mode: crate::provisioning::model::WifiSecurity::Wpa2PskWpa3Sae,
        beacon: "WPA2/WPA3",
        authentication: "PSKandSAEAuthentication",
        encryption: "AESEncryption",
        group: SecurityGroup::Ieee11i,
    },
];

/// TR-181 spellings. Only the BeaconType differs; the authentication and
/// encryption values are shared with TR-098.
pub const TR181_SECURITY: &[WlanSecuritySpec] = &[
    TR098_SECURITY[0],
    WlanSecuritySpec {
        beacon: "WPA/WPA2",
        ..TR098_SECURITY[1]
    },
    WlanSecuritySpec {
        beacon: "WPA2",
        ..TR098_SECURITY[2]
    },
    TR098_SECURITY[3],
    TR098_SECURITY[4],
];

/// TR-181 spellings with the open-network authentication ZTE requires: writing
/// `None` there returns fault 9007.
pub const TR181_OPEN_SYSTEM_SECURITY: &[WlanSecuritySpec] = &[
    WlanSecuritySpec {
        authentication: "OpenSystem",
        ..TR098_SECURITY[0]
    },
    WlanSecuritySpec {
        beacon: "WPA/WPA2",
        ..TR098_SECURITY[1]
    },
    WlanSecuritySpec {
        beacon: "WPA2",
        ..TR098_SECURITY[2]
    },
    TR098_SECURITY[3],
    TR098_SECURITY[4],
];

/// The layout every FTTR contract verified before per-model slots existed:
/// four SSIDs on 2.4 GHz (instances 1..4) and four on 5 GHz (instances 5..8).
pub const TR098_SLOTS: Option<[[Option<u32>; 4]; 2]> = Some([
    [Some(1), Some(2), Some(3), Some(4)],
    [Some(5), Some(6), Some(7), Some(8)],
]);
/// TR-098 names used by every contract verified before per-model names existed.
pub const TR098_WLAN: WlanContract = WlanContract {
    radio_slots: TR098_SLOTS,
    security: TR098_SECURITY,
    nat_writable_exception: false,
    passphrase_fallback: false,
    radio_enabled: "RadioEnabled",
    advertisement: "BeaconAdvertisementEnabled",
    reserved_instances: &[],
};

/// The same object with TR-181 BeaconType spellings.
pub const TR181_WLAN: WlanContract = WlanContract {
    security: TR181_SECURITY,
    ..TR098_WLAN
};

#[derive(Clone, Copy, Debug)]
pub struct Contract {
    pub supported_services: &'static [&'static str],
    pub id: &'static str,
    pub vendor: &'static str,
    pub wan: WanContract,
    pub wlan: WlanContract,
    /// Only observed/validated implementations may authorize automatic writes.
    pub writes_verified: bool,
    pub capability_groups: Capabilities,
    pub references: Option<ReferenceEncoding>,
    pub requirements: OperationRequirements,
    pub service_encoding: Option<super::codec::ServiceEncoding>,
}

impl Contract {
    pub fn binding_fields(&self) -> Vec<Field> {
        if let Some(ReferenceEncoding::EndpointFlags { lan, wlan }) = self.references {
            lan.iter().chain(wlan).copied().collect()
        } else {
            self.wan.binding.into_iter().collect()
        }
    }

    pub fn capabilities(&self) -> serde_json::Value {
        serde_json::json!({
            "wan":self.capability_groups.wan,
            "wlan":self.capability_groups.wlan,
            "binding":self.capability_groups.binding,
            "combined_services":if self.service_encoding.is_some() {"supported"} else {"unverified"},
            "wlan_modes":self.wlan_modes(),
        })
    }

    /// Encryption modes an SSID may use on this contract. A candidate contract
    /// advertises none because it cannot carry an SSID at all.
    pub fn wlan_modes(&self) -> Vec<&'static str> {
        if self.capability_groups.wlan != Support::Supported {
            return Vec::new();
        }
        self.wlan.security.iter().map(|s| s.mode.as_str()).collect()
    }
}

pub const fn connection(name: &'static str) -> Field {
    Field {
        name,
        location: Location::Connection,
        kind: ValueKind::String,
        readback: ReadbackRule::Exact,
        ignored_wlan_references: &[],
    }
}
pub const fn parent(name: &'static str) -> Field {
    Field {
        name,
        location: Location::Parent,
        kind: ValueKind::String,
        readback: ReadbackRule::Exact,
        ignored_wlan_references: &[],
    }
}

pub const fn unsigned(mut field: Field) -> Field {
    field.kind = ValueKind::UnsignedInt;
    field
}
pub const fn signed(mut field: Field) -> Field {
    field.kind = ValueKind::Int;
    field
}
pub const fn boolean(mut field: Field) -> Field {
    field.kind = ValueKind::Boolean;
    field.readback = ReadbackRule::Boolean;
    field
}
pub const fn tagged_only(mut field: Field, tag: u32) -> Field {
    field.kind = ValueKind::UnsignedInt;
    field.readback = ReadbackRule::TaggedOnly(tag);
    field
}
pub const fn reference(mut field: Field) -> Field {
    field.readback = ReadbackRule::Set;
    field
}
pub const fn services(mut field: Field) -> Field {
    field.readback = ReadbackRule::ServiceSet;
    field
}
pub const fn ignore_wlan(mut field: Field, instances: &'static [u32]) -> Field {
    field.ignored_wlan_references = instances;
    field
}

pub fn equivalent_field(field: Field, desired: &str, observed: &str) -> bool {
    match field.readback {
        ReadbackRule::Boolean => {
            boolean_value(desired).is_some() && boolean_value(desired) == boolean_value(observed)
        }
        ReadbackRule::TaggedOnly(tag) => {
            desired.parse::<u32>() == Ok(tag) && observed.trim().parse::<u32>() == Ok(tag)
        }
        ReadbackRule::ServiceSet => {
            super::codec::service_tokens(desired)
                .map(str::to_ascii_uppercase)
                .collect::<std::collections::BTreeSet<_>>()
                == super::codec::service_tokens(observed)
                    .map(str::to_ascii_uppercase)
                    .collect()
        }
        ReadbackRule::Set => {
            let tokens = |value: &str| {
                value
                    .split(',')
                    .filter(|v| !v.is_empty())
                    .filter(|v| {
                        !v.trim_end_matches('.')
                            .rsplit_once(".WLANConfiguration.")
                            .and_then(|(_, n)| n.parse::<u32>().ok())
                            .is_some_and(|n| field.ignored_wlan_references.contains(&n))
                    })
                    .map(str::to_owned)
                    .collect::<std::collections::BTreeSet<_>>()
            };
            tokens(desired) == tokens(observed)
        }
        ReadbackRule::Exact | ReadbackRule::Secret => desired == observed,
    }
}
