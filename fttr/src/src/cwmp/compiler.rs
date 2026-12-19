//! Convert business intent to a parameter plan using resolved object instances.
use super::{
    codec::encode_services,
    contract::{Contract, ReadbackRule, Support},
    path::*,
};
use crate::provisioning::model::BindingIntent;
use crate::provisioning::model::{ConnectionMode, Parameter, ParameterKind, VlanMode, WanIntent};

pub struct Plan {
    pub parameters: Vec<Parameter>,
    pub guard: String,
}

pub fn compile_wlan(
    intent: &crate::provisioning::model::WlanIntent,
    contract: &Contract,
    endpoints: &EndpointMap,
) -> Result<Vec<Parameter>, String> {
    if contract.capability_groups.wlan != super::contract::Support::Supported {
        return Err("WLAN contract is unverified".into());
    }
    if intent.ssid.is_empty() || intent.ssid.len() > 32 {
        return Err("SSID must be 1..32 bytes".into());
    }
    let root = format!("{}.", endpoints.resolve(&intent.endpoint)?);
    let mut output = Vec::new();
    // A parameter is written once: on firmwares whose radio switch is `Enable`
    // itself, the enabled intent and the radio switch name the same parameter.
    let mut add = |name: &str, value: String, kind, secret| {
        let path = format!("{root}{name}");
        output.retain(|p: &Parameter| p.name != path);
        output.push(Parameter {
            name: path,
            value,
            kind,
            secret,
        })
    };
    add("SSID", intent.ssid.clone(), ParameterKind::String, false);
    if let Some(value) = intent.enabled {
        add(
            "Enable",
            if value { "1" } else { "0" }.into(),
            ParameterKind::Boolean,
            false,
        );
    }
    if let Some(value) = intent.broadcast {
        add(
            contract.wlan.advertisement,
            if value { "1" } else { "0" }.into(),
            ParameterKind::Boolean,
            false,
        );
    }
    if intent.enabled.unwrap_or(true) {
        add(
            contract.wlan.radio_enabled,
            "1".into(),
            ParameterKind::Boolean,
            false,
        );
    }
    let security = intent.security.or_else(|| {
        intent
            .key
            .as_ref()
            .map(|_| crate::provisioning::model::WifiSecurity::Wpa2Psk)
    });
    if let Some(sec) = security {
        use super::contract::SecurityGroup;
        let Some(spec) = contract.wlan.security.iter().find(|s| s.mode == sec) else {
            return Err(format!(
                "security mode '{sec}' is not supported by contract '{}'",
                contract.id
            ));
        };
        // Validate the key before emitting anything so a bad intent never
        // produces a half-populated plan.
        let key = if spec.group == SecurityGroup::Basic {
            None
        } else {
            let key = intent
                .key
                .as_deref()
                .ok_or_else(|| format!("{sec} key required"))?;
            if !(8..=63).contains(&key.len()) {
                return Err(format!("{sec} key must be 8..63 bytes"));
            }
            Some(key)
        };
        add(
            "BeaconType",
            spec.beacon.into(),
            ParameterKind::String,
            false,
        );
        match spec.group {
            SecurityGroup::Basic => {
                add(
                    "BasicEncryptionModes",
                    spec.encryption.into(),
                    ParameterKind::String,
                    false,
                );
                add(
                    "BasicAuthenticationMode",
                    spec.authentication.into(),
                    ParameterKind::String,
                    false,
                );
            }
            SecurityGroup::Ieee11i => {
                add(
                    "IEEE11iEncryptionModes",
                    spec.encryption.into(),
                    ParameterKind::String,
                    false,
                );
                add(
                    "IEEE11iAuthenticationMode",
                    spec.authentication.into(),
                    ParameterKind::String,
                    false,
                );
            }
            SecurityGroup::WpaAndIeee11i => {
                add(
                    "WPAEncryptionModes",
                    spec.encryption.into(),
                    ParameterKind::String,
                    false,
                );
                add(
                    "WPAAuthenticationMode",
                    spec.authentication.into(),
                    ParameterKind::String,
                    false,
                );
                add(
                    "IEEE11iEncryptionModes",
                    spec.encryption.into(),
                    ParameterKind::String,
                    false,
                );
                add(
                    "IEEE11iAuthenticationMode",
                    spec.authentication.into(),
                    ParameterKind::String,
                    false,
                );
            }
        }
        if let Some(key) = key {
            add(
                "PreSharedKey.1.KeyPassphrase",
                key.into(),
                ParameterKind::String,
                true,
            );
        }
    }
    Ok(output)
}

pub fn compile_binding(
    intent: &crate::provisioning::model::BindingIntent,
    contract: &Contract,
    objects: &WanObjects,
    endpoints: &EndpointMap,
) -> Result<Plan, String> {
    if intent.endpoints.is_empty() {
        return Err("binding requires logical endpoints".into());
    }
    if contract.capability_groups.binding == super::contract::Support::Unsupported {
        return Ok(Plan {
            parameters: Vec::new(),
            guard: String::new(),
        });
    }
    let _field = contract
        .wan
        .binding
        .ok_or("LAN/SSID binding contract is unverified")?;
    if contract.capability_groups.binding != super::contract::Support::Supported
        || contract.references.is_none()
    {
        return Err("binding capability/reference encoding is unverified".into());
    }
    let (parent, connection) = objects.paths()?;
    if let Some(super::contract::ReferenceEncoding::EndpointFlags { lan, wlan }) =
        contract.references
    {
        let mut selected = std::collections::BTreeSet::new();
        for endpoint in &intent.endpoints {
            let path = endpoints.resolve(endpoint)?;
            let (kind, index) = path.rsplit_once('.').ok_or("invalid binding endpoint")?;
            let index: usize = index.parse().map_err(|_| "invalid binding instance")?;
            let offset = if kind.ends_with(".LANEthernetInterfaceConfig")
                && (1..=lan.len()).contains(&index)
            {
                index - 1
            } else if kind.ends_with(".WLANConfiguration") && (1..=wlan.len()).contains(&index) {
                lan.len() + index - 1
            } else {
                return Err("endpoint outside contract binding switch range".into());
            };
            selected.insert(offset);
        }
        return Ok(Plan {
            guard: contract.wan.service.path(&parent, &connection),
            parameters: contract
                .binding_fields()
                .into_iter()
                .enumerate()
                .map(|(index, field)| Parameter {
                    name: field.path(&parent, &connection),
                    value: if selected.contains(&index) { "1" } else { "0" }.into(),
                    kind: ParameterKind::UnsignedInt,
                    secret: false,
                })
                .collect(),
        });
    }
    let field = _field;
    let values: Result<Vec<_>, _> = intent
        .endpoints
        .iter()
        .map(|e| endpoints.resolve(e))
        .collect();
    Ok(Plan {
        guard: contract.wan.service.path(&parent, &connection),
        parameters: vec![Parameter {
            name: field.path(&parent, &connection),
            value: values?.join(","),
            kind: ParameterKind::String,
            secret: false,
        }],
    })
}

/// Compile only after contract resolution. WAN ownership later recompiles plans
/// against the actual AddObject/inventory instance, retaining disabled Enable.
pub fn compile_device(device: &mut crate::provisioning::model::Device, endpoints: &EndpointMap) {
    let contract = device.contract();
    retain_applicable(device, contract);
    for item in &mut device.items {
        if contract.requirements.explicit_owned_wan
            && (item.auto_instance.is_none()
                || (item.wan_intent.is_none() && item.binding_intent.is_none()))
        {
            item.parameters.clear();
            item.blocked = Some("selected contract requires an allocated WAN intent".into());
            continue;
        }
        let objects = WanObjects {
            parent: item.auto_instance.unwrap_or(1),
            connection: 1,
            kind: ConnectionKind::Ip,
        };
        let result = if let Some(intent) = &item.wan_intent {
            compile_wan(intent, contract, &objects, endpoints)
                .map(|plan| (plan.parameters, Some(plan.guard)))
        } else if let Some(intent) = &item.wlan_intent {
            compile_wlan(intent, contract, endpoints).map(|p| (p, None))
        } else if let Some(intent) = &item.binding_intent {
            compile_binding(intent, contract, &objects, endpoints)
                .map(|plan| (plan.parameters, Some(plan.guard)))
        } else {
            continue;
        };
        match result {
            Ok((parameters, guard)) => {
                item.parameters = parameters;
                item.guard = guard;
                item.blocked = None;
            }
            Err(reason) => {
                item.parameters.clear();
                item.blocked = Some(reason);
            }
        }
    }
}

/// Project a shared template onto the capabilities of one device.
pub fn retain_applicable(device: &mut crate::provisioning::model::Device, contract: &Contract) {
    use crate::provisioning::model::{EndpointRef, ItemKind};

    if contract.capability_groups.wlan != Support::Unsupported {
        return;
    }
    let wired = |endpoint: &EndpointRef| !matches!(endpoint, EndpointRef::Ssid { .. });
    device.items.retain_mut(|item| {
        if item.kind == ItemKind::Ssid {
            return false;
        }
        if let Some(intent) = &mut item.wan_intent {
            intent.bindings.retain(wired);
        }
        if let Some(intent) = &mut item.binding_intent {
            intent.endpoints.retain(wired);
            return !intent.endpoints.is_empty();
        }
        true
    });
}

pub fn compile_wan(
    intent: &WanIntent,
    contract: &Contract,
    objects: &WanObjects,
    endpoints: &EndpointMap,
) -> Result<Plan, String> {
    if contract.capability_groups.wan != super::contract::Support::Supported {
        return Err("CWMP write contract is unverified".into());
    }
    if intent.services.iter().any(|s| {
        !contract
            .supported_services
            .iter()
            .any(|known| s.eq_ignore_ascii_case(known))
    }) {
        return Err("requested service encoding is unverified by this contract".into());
    }
    if intent.mode != ConnectionMode::Bridge || matches!(objects.kind, ConnectionKind::Ppp) {
        return Err("business WAN mode is not verified by this contract".into());
    }
    let vlan = match intent.vlan {
        VlanMode::Untagged => 0,
        VlanMode::Tagged(v) if (1..=4094).contains(&v) => v,
        _ => return Err("invalid VLAN".into()),
    };
    if intent.priority > 7 {
        return Err("invalid priority".into());
    }
    if intent
        .services
        .iter()
        .any(|s| super::codec::service_tokens(s).any(|t| t.eq_ignore_ascii_case("TR069")))
    {
        return Err("management service cannot be compiled as a business WAN".into());
    }
    if vlan == 0
        && (intent.internet
            || intent
                .services
                .iter()
                .any(|s| s.eq_ignore_ascii_case("INTERNET")))
    {
        return Err("untagged INTERNET is reserved for fallback".into());
    }
    let (parent, connection) = objects.paths()?;
    let w = contract.wan;
    let mut parameters = Vec::new();
    let mut add = |name: String, value: String, kind| {
        // A contract field may be reached from more than one intent branch
        // (service/enable/vlan/priority); CWMP rejects duplicate names, so the
        // last planned value wins.
        parameters.retain(|p: &Parameter| p.name != name);
        parameters.push(Parameter {
            name,
            value,
            kind,
            secret: false,
        })
    };
    add(
        format!("{connection}ConnectionType"),
        "IP_Bridged".into(),
        ParameterKind::String,
    );
    add(
        format!("{connection}NATEnabled"),
        "0".into(),
        ParameterKind::Boolean,
    );
    if !intent.services.is_empty() {
        let tokens: Vec<_> = intent.services.iter().map(String::as_str).collect();
        let value = encode_services(&tokens, contract.service_encoding).map_err(str::to_owned)?;
        add(
            w.service.path(&parent, &connection),
            value,
            ParameterKind::String,
        );
    }
    if intent.internet {
        if let Some(f) = w.cloud_cpe {
            add(
                f.path(&parent, &connection),
                "1".into(),
                ParameterKind::Boolean,
            );
        }
    }
    if let Some(f) = w.enabled {
        let (value, kind) = match f.readback {
            ReadbackRule::TaggedOnly(tag) if vlan != 0 => {
                (tag.to_string(), ParameterKind::UnsignedInt)
            }
            ReadbackRule::TaggedOnly(_) => {
                return Err("untagged VLAN mode is unverified by this contract".into())
            }
            _ => (
                if vlan == 0 { "0" } else { "1" }.into(),
                ParameterKind::Boolean,
            ),
        };
        add(f.path(&parent, &connection), value, kind);
    }
    // The wire type follows the type the device reported for the field.
    let number = |kind| match kind {
        super::contract::ValueKind::Int => ParameterKind::Int,
        _ => ParameterKind::UnsignedInt,
    };
    add(
        w.vlan.path(&parent, &connection),
        vlan.to_string(),
        number(w.vlan.kind),
    );
    add(
        w.priority.path(&parent, &connection),
        intent.priority.to_string(),
        number(w.priority.kind),
    );
    if !intent.bindings.is_empty() {
        let plan = compile_binding(
            &BindingIntent {
                endpoints: intent.bindings.clone(),
            },
            contract,
            objects,
            endpoints,
        )?;
        for p in plan.parameters {
            add(p.name, p.value, p.kind);
        }
    }
    add(
        format!("{connection}Enable"),
        if intent.enabled { "1" } else { "0" }.into(),
        ParameterKind::Boolean,
    );
    Ok(Plan {
        parameters,
        guard: w.service.path(&parent, &connection),
    })
}

#[cfg(test)]
mod tests {
    #[cfg(any(feature = "device-hl202", feature = "device-hwtc"))]
    use super::*;

    #[cfg(feature = "device-hl202")]
    fn wlan_intent(
        security: crate::provisioning::model::WifiSecurity,
    ) -> crate::provisioning::model::WlanIntent {
        crate::provisioning::model::WlanIntent {
            endpoint: crate::provisioning::model::EndpointRef::Ssid { radio: 2, slot: 1 },
            ssid: "test".into(),
            enabled: None,
            broadcast: None,
            security: Some(security),
            key: Some("passphrase".into()),
        }
    }

    #[cfg(feature = "device-hl202")]
    fn wlan_endpoints() -> EndpointMap {
        let mut map = EndpointMap::default();
        map.0.insert(
            crate::provisioning::model::EndpointRef::Ssid { radio: 2, slot: 1 },
            "InternetGatewayDevice.LANDevice.1.WLANConfiguration.1".into(),
        );
        map
    }

    #[cfg(feature = "device-hl202")]
    fn value(parameters: &[Parameter], name: &str) -> Option<String> {
        parameters
            .iter()
            .find(|p| p.name.ends_with(&format!(".{name}")))
            .map(|p| p.value.clone())
    }

    /// Every keyed mode must follow the contract's own mapping; the WPA3 pair
    /// previously wrote PSKAuthentication, which HL202 turns into WPA-PSK.
    #[cfg(feature = "device-hl202")]
    #[test]
    fn security_matrix_follows_the_contract() {
        use crate::provisioning::model::WifiSecurity;
        let c = super::super::registry::lookup("hl202-cu").unwrap();
        let map = wlan_endpoints();
        for (mode, beacon, auth, encrypt) in [
            (
                WifiSecurity::Wpa2Psk,
                "WPA2",
                "PSKAuthentication",
                "AESEncryption",
            ),
            (
                WifiSecurity::Wpa3Sae,
                "WPA3",
                "SAEAuthentication",
                "AESEncryption",
            ),
            (
                WifiSecurity::Wpa2PskWpa3Sae,
                "WPA2/WPA3",
                "PSKandSAEAuthentication",
                "AESEncryption",
            ),
            (
                WifiSecurity::WpaPskWpa2Psk,
                "WPA/WPA2",
                "PSKAuthentication",
                "TKIPandAESEncryption",
            ),
        ] {
            let plan = compile_wlan(&wlan_intent(mode), c, &map).unwrap();
            assert_eq!(
                value(&plan, "BeaconType").as_deref(),
                Some(beacon),
                "{mode}"
            );
            assert_eq!(
                value(&plan, "IEEE11iAuthenticationMode").as_deref(),
                Some(auth),
                "{mode}"
            );
            assert_eq!(
                value(&plan, "IEEE11iEncryptionModes").as_deref(),
                Some(encrypt),
                "{mode}"
            );
        }
    }

    /// A mode absent from the contract is refused by name, so the status line
    /// tells the operator which value and which model disagreed.
    #[cfg(feature = "device-hl202")]
    #[test]
    fn unsupported_security_names_the_mode_and_contract() {
        use crate::provisioning::model::WifiSecurity;
        const ONLY_WPA2: &[super::super::contract::WlanSecuritySpec] =
            &[super::super::contract::TR098_SECURITY[2]];
        let mut c = *super::super::registry::lookup("hl202-cu").unwrap();
        c.wlan.security = ONLY_WPA2;
        let err = match compile_wlan(&wlan_intent(WifiSecurity::Wpa3Sae), &c, &wlan_endpoints()) {
            Ok(_) => panic!("unsupported mode must not compile"),
            Err(err) => err,
        };
        assert!(err.contains("wpa3-sae"), "{err}");
        assert!(err.contains("hl202-cu"), "{err}");
    }

    #[cfg(feature = "device-hl202")]
    #[test]
    fn capabilities_publish_the_supported_modes() {
        let c = super::super::registry::lookup("hl202-cu").unwrap();
        assert_eq!(
            c.capabilities()["wlan_modes"],
            serde_json::json!([
                "none",
                "wpa-psk/wpa2-psk",
                "wpa2-psk",
                "wpa3-sae",
                "wpa2-psk/wpa3-sae"
            ])
        );
    }
    #[cfg(feature = "device-hwtc")]
    #[test]
    fn v152_binding_switches_use_actual_instances_and_clear_unselected_ports() {
        use crate::provisioning::model::EndpointRef;
        let c = super::super::registry::lookup("hwtc-v152-hw").unwrap();
        let objects = WanObjects {
            parent: 3,
            connection: 2,
            kind: ConnectionKind::Ip,
        };
        let binding = BindingIntent {
            endpoints: vec![EndpointRef::Lan(1), EndpointRef::Ssid { radio: 5, slot: 2 }],
        };
        let mut map = EndpointMap::default();
        assert!(compile_binding(&binding, c, &objects, &map).is_err());
        map.0.insert(
            EndpointRef::Lan(1),
            "InternetGatewayDevice.LANDevice.1.LANEthernetInterfaceConfig.1".into(),
        );
        map.0.insert(
            EndpointRef::Ssid { radio: 5, slot: 2 },
            "InternetGatewayDevice.LANDevice.1.WLANConfiguration.6".into(),
        );
        let plan = compile_binding(&binding, c, &objects, &map).unwrap();
        assert_eq!(plan.parameters.len(), 12);
        assert_eq!(plan.parameters.iter().filter(|p| p.value == "1").count(), 2);
        for p in &plan.parameters {
            assert!(p
                .name
                .contains("WANConnectionDevice.3.WANIPConnection.2.X_HW_LANBIND."));
            assert_eq!(p.kind, ParameterKind::UnsignedInt);
            assert_eq!(
                p.value,
                if p.name.ends_with(".Lan1Enable") || p.name.ends_with(".SSID6Enable") {
                    "1"
                } else {
                    "0"
                }
            );
        }
        let mut wan = intent();
        wan.bindings = binding.endpoints;
        let wan_plan = compile_wan(&wan, c, &objects, &map).unwrap();
        assert_eq!(
            wan_plan
                .parameters
                .iter()
                .filter(|p| p.name.contains(".X_HW_LANBIND."))
                .count(),
            12
        );
        map.0.insert(
            EndpointRef::Lan(1),
            "InternetGatewayDevice.LANDevice.1.LANEthernetInterfaceConfig.5".into(),
        );
        assert!(compile_wan(&wan, c, &objects, &map).is_err());
    }
    #[cfg(any(feature = "device-hl202", feature = "device-hwtc"))]
    fn intent() -> WanIntent {
        WanIntent {
            services: vec!["OTHER".into()],
            vlan: VlanMode::Tagged(66),
            priority: 6,
            mode: ConnectionMode::Bridge,
            bindings: vec![],
            internet: false,
            enabled: true,
        }
    }
    #[test]
    #[cfg_attr(not(feature = "device-hwtc"), ignore = "requires HWTC contract")]
    fn intent_resolves_actual_instances_and_rejects_management() {
        let c = super::super::registry::lookup("hwtc-hw").unwrap();
        #[cfg(feature = "device-hwtc")]
        {
            let objects = WanObjects {
                parent: 7,
                connection: 3,
                kind: ConnectionKind::Ip,
            };
            let plan = compile_wan(&intent(), c, &objects, &EndpointMap::default()).unwrap();
            assert!(plan
                .parameters
                .iter()
                .all(|p| p.name.contains("WANConnectionDevice.7.WANIPConnection.3.")));
            let mut i = intent();
            i.services = vec!["TR069_INTERNET".into()];
            assert!(compile_wan(&i, c, &objects, &EndpointMap::default()).is_err());
            i = intent();
            i.bindings
                .push(crate::provisioning::model::EndpointRef::Lan(2));
            assert!(compile_wan(&i, c, &objects, &EndpointMap::default()).is_err());
        }
        let _ = c;
    }
    #[cfg(feature = "device-hl202")]
    #[test]
    fn logical_binding_requires_inventory_and_parent_vlan_stays_on_parent() {
        use crate::provisioning::model::EndpointRef;
        let mut i = intent();
        i.bindings.push(EndpointRef::Lan(2));
        let c = super::super::registry::lookup("hl202-cu").unwrap();
        let objects = WanObjects {
            parent: 5,
            connection: 4,
            kind: ConnectionKind::Ip,
        };
        assert!(compile_wan(&i, c, &objects, &EndpointMap::default()).is_err());
        let mut map = EndpointMap::default();
        map.0.insert(
            EndpointRef::Lan(2),
            "InternetGatewayDevice.LANDevice.1.LANEthernetInterfaceConfig.7".into(),
        );
        let plan = compile_wan(&i, c, &objects, &map).unwrap();
        assert!(plan
            .parameters
            .iter()
            .any(|p| p.name.ends_with("WANConnectionDevice.5.X_CU_VLAN") && p.value == "66"));
        assert!(plan
            .parameters
            .iter()
            .any(|p| p.name.ends_with("WANIPConnection.4.X_CU_LanInterface")
                && p.value.ends_with(".7")));
    }
    #[cfg(feature = "device-hwtc")]
    #[test]
    fn k155_binding_unsupported_produces_empty_plan() {
        use crate::provisioning::model::EndpointRef;
        let c = super::super::registry::lookup("hwtc-k155-hw").unwrap();
        let endpoints = EndpointMap::default();
        let binding = BindingIntent {
            endpoints: vec![EndpointRef::Lan(1)],
        };
        let objects = WanObjects {
            parent: 1,
            connection: 1,
            kind: ConnectionKind::Ip,
        };
        let plan = compile_binding(&binding, c, &objects, &endpoints).unwrap();
        assert!(plan.parameters.is_empty());
    }
}
