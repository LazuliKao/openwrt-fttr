//! Public group/template model. Expanded sections are private compiler output.
use super::{
    config::{self, Config, Section},
    model::{Item, ItemKind, LanPort, OpenwrtTarget},
};
use std::collections::{BTreeMap, BTreeSet};

fn emit(out: &mut Vec<(String, Section)>, kind: &str, id: &str, s: &Section) {
    let mut section = s.clone();
    section.kind = kind.into();
    out.push((id.into(), section));
}

// Stable, quoted encoding for business revisions only; never reparsed as input.
fn canonical_section(out: &mut String, id: &str, s: &Section) {
    let quote = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
    out.push_str(&format!("config {} {}\n", quote(&s.kind), quote(id)));
    for (key, values) in &s.options {
        for value in values {
            out.push_str(&format!(
                " {} {} {}\n",
                if values.len() > 1 { "list" } else { "option" },
                quote(key),
                quote(value)
            ));
        }
    }
}

fn section(kind: &str, values: &[(&str, &str)]) -> Section {
    Section {
        kind: kind.into(),
        options: values
            .iter()
            .map(|(k, v)| (k.to_string(), vec![v.to_string()]))
            .collect(),
    }
}
fn list<'a>(s: &'a Section, key: &str) -> impl Iterator<Item = &'a str> {
    s.options.get(key).into_iter().flatten().map(String::as_str)
}
fn get<'a>(all: &'a [(String, Section)], id: &str, kind: &str) -> Result<&'a Section, String> {
    all.iter()
        .find(|(n, s)| n == id && s.kind == kind)
        .map(|(_, s)| s)
        .ok_or_else(|| format!("unknown {kind}: {id}"))
}

fn parse_bool_flag(raw: &str, default: bool, label: &str) -> Result<bool, String> {
    match raw {
        "" => Ok(default),
        "0" | "false" => Ok(false),
        "1" | "true" => Ok(true),
        _ => Err(format!("{label} must be 0 or 1")),
    }
}

fn parse_target_cidr(raw: &str) -> Result<(std::net::Ipv4Addr, u8), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("acs_redirect target_ip is required".into());
    }
    let (ip_str, prefix) = match trimmed.split_once('/') {
        Some((ip_part, prefix_part)) => {
            if prefix_part.is_empty() || !prefix_part.bytes().all(|b| b.is_ascii_digit()) {
                return Err(format!("invalid acs_redirect CIDR prefix: {trimmed}"));
            }
            let prefix = prefix_part
                .parse::<u8>()
                .ok()
                .filter(|p| (1..=32).contains(p))
                .ok_or_else(|| format!("acs_redirect CIDR prefix must be 1..32: {trimmed}"))?;
            (ip_part, prefix)
        }
        None => (trimmed, 32),
    };
    let ip: std::net::Ipv4Addr = ip_str
        .parse()
        .map_err(|_| format!("invalid acs_redirect target_ip: {trimmed}"))?;
    if ip.is_unspecified() || ip.is_multicast() || ip.is_broadcast() {
        return Err(format!("invalid acs_redirect target_ip: {trimmed}"));
    }
    let mask = if prefix == 32 {
        u32::MAX
    } else {
        u32::MAX << (32 - prefix)
    };
    Ok((std::net::Ipv4Addr::from(u32::from(ip) & mask), prefix))
}

fn parse_acs_bridge(all: &[(String, Section)]) -> Result<super::model::AcsBridgeConfig, String> {
    use super::model::{AcsBridgeConfig, AcsPathMatch, AcsRedirectRuleConfig, AcsRedirectScope};
    use fttr_api::uci_defaults::{acs_bridge, acs_redirect};
    let switches: Vec<_> = all.iter().filter(|(_, s)| s.kind == "acs_bridge").collect();
    if switches.len() > 1 || switches.first().is_some_and(|(id, _)| id != "acs_bridge") {
        return Err("acs_bridge requires one named acs_bridge section".into());
    }
    let (enabled, management_gateway) = if let Some((_, s)) = switches.first() {
        (
            parse_bool_flag(s.get("enabled"), acs_bridge::ENABLED, "acs_bridge enabled")?,
            parse_bool_flag(
                s.get("management_gateway"),
                acs_bridge::MANAGEMENT_GATEWAY,
                "acs_bridge management_gateway",
            )?,
        )
    } else {
        (acs_bridge::ENABLED, acs_bridge::MANAGEMENT_GATEWAY)
    };

    let mut rules = Vec::new();
    for (id, s) in all.iter().filter(|(_, s)| s.kind == "acs_redirect") {
        let rule_enabled = parse_bool_flag(
            s.get("enabled"),
            acs_redirect::ENABLED,
            &format!("acs_redirect {id} enabled"),
        )?;
        let scope = match s.get_nonempty("scope", acs_redirect::SCOPE) {
            "lan" => AcsRedirectScope::Lan,
            "management" => AcsRedirectScope::Management,
            "both" => AcsRedirectScope::Both,
            other => {
                return Err(format!(
                    "acs_redirect {id} unsupported scope {other}; expected lan, management or both"
                ));
            }
        };
        let (target_ip, target_prefix) = parse_target_cidr(s.get("target_ip"))?;
        let port_raw = s.get("target_port");
        let target_port = if port_raw.is_empty() {
            acs_redirect::TARGET_PORT
        } else {
            if !port_raw.bytes().all(|b| b.is_ascii_digit()) {
                return Err(format!("acs_redirect {id} invalid target_port: {port_raw}"));
            }
            port_raw
                .parse::<u16>()
                .ok()
                .filter(|p| *p > 0)
                .ok_or_else(|| format!("acs_redirect {id} target_port must be 1..65535"))?
        };
        let path_raw = s.get("path").trim();
        let path = if path_raw.is_empty() {
            return Err(format!(
                "acs_redirect {id} path is required: enter an exact path starting with '/' or '*' for wildcard"
            ));
        } else if path_raw == "*" {
            AcsPathMatch::Wildcard
        } else {
            if !path_raw.starts_with('/')
                || path_raw
                    .bytes()
                    .any(|c| c.is_ascii_control() || c.is_ascii_whitespace())
                || path_raw.contains(['?', '#'])
                || path_raw.contains("..")
                || path_raw.contains('\\')
            {
                return Err(format!("acs_redirect {id} invalid path: {path_raw}"));
            }
            AcsPathMatch::Exact(path_raw.to_owned())
        };
        let name = (!s.get("name").is_empty()).then(|| s.get("name").to_owned());
        let device = (!s.get("device").is_empty()).then(|| s.get("device").to_owned());
        rules.push(AcsRedirectRuleConfig {
            id: id.clone(),
            name,
            enabled: rule_enabled,
            scope,
            target_ip,
            target_prefix,
            target_port,
            path,
            device,
        });
    }
    Ok(AcsBridgeConfig {
        enabled,
        management_gateway,
        rules,
    })
}

fn parse_smartlink_mac(raw: &str) -> Result<[u8; 6], String> {
    let mac = crate::net_util::parse_mac(raw)
        .map_err(|_| "smartlink local_mac must be colon-separated hex octets".to_string())?;
    if !crate::net_util::is_unicast_mac(mac) {
        return Err("smartlink local_mac must be a valid unicast MAC address".into());
    }
    Ok(mac)
}

fn validate_smartlink_path(raw: &str, key: &str) -> Result<String, String> {
    if !crate::net_util::is_valid_abs_path(raw) {
        return Err(format!(
            "smartlink {key} must be an absolute path without '..', whitespace, or control bytes"
        ));
    }
    Ok(raw.trim().to_owned())
}

fn parse_smartlink(all: &[(String, Section)]) -> Result<super::model::SmartLinkConfig, String> {
    use super::model::SmartLinkConfig;
    use fttr_api::uci_defaults::smartlink as defaults;

    let sections: Vec<_> = all.iter().filter(|(_, s)| s.kind == "smartlink").collect();
    if sections.len() > 1 || sections.first().is_some_and(|(id, _)| id != "smartlink") {
        return Err("smartlink requires one named smartlink section".into());
    }
    let Some((_, s)) = sections.first() else {
        return Ok(SmartLinkConfig::default());
    };
    let enabled = parse_bool_flag(s.get("enabled"), defaults::ENABLED, "smartlink enabled")?;
    let allow_expired_certs = parse_bool_flag(
        s.get("allow_expired_certs"),
        defaults::ALLOW_EXPIRED_CERTS,
        "smartlink allow_expired_certs",
    )?;
    let interface = s.get_nonempty("interface", defaults::INTERFACE).trim();
    if !crate::net_util::is_valid_iface_name(interface) {
        return Err(format!("smartlink invalid interface: {interface}"));
    }
    let local_ip = {
        let raw = s.get("local_ip").trim();
        if raw.is_empty() {
            None
        } else {
            let ip: std::net::Ipv4Addr = raw
                .parse()
                .map_err(|_| format!("invalid smartlink local_ip: {raw}"))?;
            if !crate::net_util::is_unicast_ipv4(ip) {
                return Err(format!(
                    "smartlink local_ip must be a unicast IPv4 address: {raw}"
                ));
            }
            Some(ip)
        }
    };
    let local_mac = {
        let raw = s.get("local_mac").trim();
        if raw.is_empty() {
            None
        } else {
            Some(parse_smartlink_mac(raw)?)
        }
    };
    let parse_optional_path = |opt: &str, default: &str| -> Result<String, String> {
        let raw = s.get(opt);
        if raw.trim().is_empty() {
            Ok(if enabled {
                default.to_string()
            } else {
                String::new()
            })
        } else {
            validate_smartlink_path(raw, opt)
        }
    };
    let cert_der_path =
        parse_optional_path("cert_der", fttr_api::uci_defaults::smartlink::CERT_DER)?;
    let ca_der_path = parse_optional_path("ca_der", fttr_api::uci_defaults::smartlink::CA_DER)?;
    let key_pkcs8_der_path =
        parse_optional_path("key_der", fttr_api::uci_defaults::smartlink::KEY_DER)?;
    if enabled && !cfg!(feature = "smartlink") {
        return Err(
            "smartlink listener enabled in config, but fttrd was compiled without smartlink feature"
                .into(),
        );
    }
    Ok(SmartLinkConfig {
        enabled,
        interface: interface.to_owned(),
        local_ip,
        local_mac,
        cert_der_path,
        ca_der_path,
        key_pkcs8_der_path,
        allow_expired_certs,
    })
}

fn parse_dns_redirect(
    all: &[(String, Section)],
    management: Option<&super::management_network::Desired>,
) -> Result<Option<super::management_network::dns_redirect::Config>, String> {
    use super::management_network::dns_redirect::{encode_domain, Config};
    use fttr_api::uci_defaults::{dns_redirect as defaults, dns_redirect_rule as rule_defaults};

    let mut switches = all.iter().filter(|(_, s)| s.kind == "dns_redirect");
    let switch = switches.next();
    if switches.next().is_some() {
        return Err("only one dns_redirect section allowed".into());
    }
    let (mode, advertise_dns) = if let Some((_, s)) = switch {
        if s.get_nonempty("scope", defaults::SCOPE) != defaults::SCOPE {
            return Err("dns_redirect scope must be management".into());
        }
        if s.get_nonempty("unmatched", defaults::UNMATCHED) != defaults::UNMATCHED {
            return Err("dns_redirect unmatched must be refuse".into());
        }
        (
            s.get_nonempty("enabled", defaults::ENABLED),
            parse_bool_flag(
                s.get("advertise_dns"),
                defaults::ADVERTISE_DNS,
                "dns_redirect advertise_dns",
            )?,
        )
    } else {
        (defaults::ENABLED, defaults::ADVERTISE_DNS)
    };
    if !matches!(mode, "auto" | "0" | "1") {
        return Err("dns_redirect enabled must be auto, 0 or 1".into());
    }
    let mut domains = std::collections::BTreeSet::new();
    for (id, s) in all.iter().filter(|(_, s)| s.kind == "dns_redirect_rule") {
        let active = parse_bool_flag(
            s.get("enabled"),
            rule_defaults::ENABLED,
            "dns_redirect_rule enabled",
        )?;
        if s.get_nonempty("answer", rule_defaults::ANSWER) != rule_defaults::ANSWER {
            return Err(format!("dns_redirect_rule {id}: answer must be management"));
        }
        let raw = s.get("domain");
        let domain = raw.strip_suffix('.').unwrap_or(raw).to_ascii_lowercase();
        if encode_domain(&domain).is_none() {
            return Err(format!("dns_redirect_rule {id}: invalid exact DNS domain"));
        }
        if active && !domains.insert(domain) {
            return Err(format!(
                "dns_redirect_rule {id}: duplicate enabled DNS domain"
            ));
        }
    }
    let management = management.filter(|d| d.enabled);
    let enabled = match mode {
        "0" => false,
        "1" => {
            if management.is_none() {
                return Err("dns_redirect requires an enabled management network".into());
            }
            if domains.is_empty() {
                return Err("dns_redirect requires at least one enabled dns_redirect_rule".into());
            }
            true
        }
        _ => {
            cfg!(feature = "acs")
                && management.is_some_and(|d| d.acs_enabled)
                && !domains.is_empty()
        }
    };
    Ok(enabled.then_some(Config {
        advertise_dns,
        domains,
    }))
}

pub(super) fn openwrt_items(target: &OpenwrtTarget) -> Vec<Item> {
    let mut items = Vec::new();
    for net in &target.networks {
        let service_type = if net.classification.iter().any(|c| c == "INTERNET") {
            "internet".to_string()
        } else if !net.classification.is_empty() {
            net.classification.join(",").to_ascii_lowercase()
        } else {
            "other".to_string()
        };
        let empty = |id: String, kind: ItemKind, service_type: String| Item {
            wlan_intent: None,
            binding_intent: None,
            id,
            kind,
            service_type,
            parameters: Vec::new(),
            guard: None,
            blocked: None,
            wan_ref: None,
            auto_instance: None,
            wan_intent: None,
        };
        items.push(empty(
            net.id.to_string(),
            ItemKind::DeviceService,
            service_type.clone(),
        ));
        for &(port, _) in &net.ports {
            let role = match port {
                LanPort::Lan1 => "lan1",
                LanPort::Lan2 => "lan2",
                LanPort::Lan3 => "lan3",
                LanPort::Lan4 => "lan4",
            };
            items.push(empty(
                format!("{}:{role}", net.id),
                ItemKind::PortBinding,
                service_type.clone(),
            ));
        }
    }
    for wlan in &target.wlans {
        items.push(Item {
            wlan_intent: None,
            binding_intent: None,
            id: wlan.id.to_string(),
            kind: ItemKind::Ssid,
            service_type: "wifi".into(),
            parameters: Vec::new(),
            guard: None,
            blocked: None,
            wan_ref: None,
            auto_instance: None,
            wan_intent: None,
        });
    }
    items
}

pub fn compile(text: &str) -> Result<Config, String> {
    compile_view(&crate::config::View::parse(text)?)
}
fn resolve_wifi<'a>(
    rows: &'a [(String, Section)],
    template: &str,
    reference: &str,
) -> Result<&'a str, String> {
    let mut matches = rows.iter().filter(|(id, row)| {
        row.kind == "wifi" && row.get("template") == template && id == reference
    });
    matches
        .next()
        .filter(|_| matches.next().is_none())
        .map(|(id, _)| id.as_str())
        .ok_or_else(|| format!("{template}: missing, ambiguous or cross-template SSID reference"))
}

pub(super) fn compile_view(view: &crate::config::View) -> Result<Config, String> {
    // Optical state belongs to the controller, not the expanded provisioning plan.
    // Share its validation so config check and optical startup accept the same input.
    crate::optical::settings_from_view(view).map_err(|error| error.to_string())?;
    crate::optical::calibration_from_view(view).map_err(|error| error.to_string())?;
    crate::platform::openwrt::network::validate_config(view)?;
    let all = config::sections_from_view(view)?;
    let fiberhome: Vec<_> = all.iter().filter(|(_, s)| s.kind == "fiberhome").collect();
    if fiberhome.len() > 1 || fiberhome.first().is_some_and(|(id, _)| id != "fiberhome") {
        return Err("fiberhome requires one named fiberhome section".into());
    }
    let onu_count = fiberhome
        .first()
        .map(|(_, s)| {
            let value = s.get("onu_count");
            if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                return Err("fiberhome onu_count must be 1..128".to_string());
            }
            value
                .parse::<u8>()
                .ok()
                .filter(|n| (1..=128).contains(n))
                .ok_or_else(|| "fiberhome onu_count must be 1..128".to_string())
        })
        .transpose()?;
    if let Some((_, s)) = fiberhome.first() {
        if !matches!(s.get("rx_snapshot"), "" | "0" | "1" | "false" | "true") {
            return Err("fiberhome rx_snapshot must be 0 or 1".into());
        }
    }
    crate::startup_config::parse_pon_discovery(view)?;
    if all.iter().filter(|(_, s)| s.kind == "management").count() > 1 {
        return Err("only one management network allowed".into());
    }
    let mqtt_bridge: Vec<_> = all
        .iter()
        .filter(|(_, s)| s.kind == "mqtt_bridge")
        .collect();
    if mqtt_bridge.len() > 1
        || mqtt_bridge
            .first()
            .is_some_and(|(id, _)| id != "mqtt_bridge")
    {
        return Err("mqtt_bridge requires one named mqtt_bridge section".into());
    }
    let mqtt_bridge_enabled = match mqtt_bridge
        .first()
        .map(|(_, s)| s.get("enabled"))
        .unwrap_or("")
    {
        "" => fttr_api::uci_defaults::mqtt_bridge::ENABLED,
        "0" | "false" => false,
        "1" | "true" => true,
        _ => return Err("mqtt_bridge enabled must be 0 or 1".into()),
    };
    let acs_bridge = parse_acs_bridge(&all)?;
    let smartlink = parse_smartlink(&all)?;
    // Validate every template, including ones not assigned to a group yet.
    for (id, s) in &all {
        if s.kind == "downstream" {
            // The same parser already validated the complete host bridge policy.
            continue;
        }
        if !matches!(
            s.kind.as_str(),
            "optical"
                | "calibration"
                | "acs"
                | "provisioning"
                | "management"
                | "device"
                | "group"
                | "template"
                | "network"
                | "wifi"
                | "offload"
                | "mqtt"
                | "mqtt_bridge"
                | "acs_bridge"
                | "smartlink"
                | "acs_redirect"
                | "dns_redirect"
                | "dns_redirect_rule"
                | "omci_auth"
                | "fiberhome"
                | "pon_discovery"
        ) {
            return Err(format!("unsupported section: {}", s.kind));
        }
        let allowed: &[&str] = match s.kind.as_str() {
            "fiberhome" => &["onu_count", "rx_snapshot"],
            "pon_discovery" => &["gspon_symmetric_discovery_enabled"],
            "mqtt_bridge" => &["enabled"],
            "acs_bridge" => &["enabled", "management_gateway"],
            "smartlink" => &[
                "enabled",
                "interface",
                "local_ip",
                "local_mac",
                "cert_der",
                "ca_der",
                "key_der",
                "allow_expired_certs",
            ],
            "dns_redirect" => &["enabled", "scope", "advertise_dns", "unmatched"],
            "dns_redirect_rule" => &["enabled", "domain", "answer"],
            "acs_redirect" => &[
                "enabled",
                "scope",
                "target_ip",
                "target_port",
                "path",
                "device",
                "name",
            ],
            "omci_auth" => &[
                "auth_mode",
                "auth_loid",
                "auth_password",
                "auth_ploam_password",
                "auth_ploam_password_hex",
                "schema_version",
            ],
            "optical" => &[
                "enabled",
                "downstream_tx_enabled",
                "fec_enabled",
                "fpga_firmware_source",
                "fpga_ciphertext",
            ],
            "calibration" => &["source"],
            "device" => &[
                "auth_mode",
                "auth_loid",
                "auth_password",
                "auth_ploam_password",
                "auth_ploam_password_hex",
                "name",
                "optical_sn",
                "onu_id",
                "omci_adapter",
                "bootstrap_adapter",
                "provisioning_adapter",
                "openwrt_omci_managed",
                "group",
                "wifi_cleanup",
                "wifi_cleanup_reserved",
                "connection_request",
                "connection_request_port",
                "connection_request_path",
                "connection_request_mac",
                "manage_periodic_inform",
                "connection_request_username",
                "connection_request_password",
            ],
            "group" => &["name", "template"],
            "template" => &["name"],
            "network" => &[
                "name",
                "template",
                "service_list",
                "vlan",
                "priority",
                "ssid",
                "port",
                "tagged_port",
            ],
            "wifi" => &[
                "template",
                "ssid",
                "radio",
                "security",
                "key",
                "enabled",
                "broadcast",
            ],
            "management" => &[
                "enabled",
                "mode",
                "vlan",
                "priority",
                "address",
                "dhcp_enabled",
                "dhcp_start",
                "dhcp_limit",
                "dhcp_leasetime",
            ],
            "provisioning" => &[
                "enabled",
                "allow_unsupported_as_bridge",
                "mode",
                "trigger",
                "interval_minutes",
                "freshness",
            ],
            "acs" => &[
                "enabled",
                "port",
                "path",
                "state_file",
                "username",
                "password",
            ],
            "offload" => &[
                "enabled",
                "bridge",
                "wan_upstream",
                "wan_downstream",
                "onu_bridge",
            ],
            "mqtt" => &["enabled", "hl202_enabled", "ty_fs803g_enabled"],
            _ => &[],
        };
        if let Some(key) = s.options.keys().find(|k| !allowed.contains(&k.as_str())) {
            return Err(format!("{id}: unsupported option {key}"));
        }
        if s.kind == "group" {
            get(&all, s.get("template"), "template")?;
        }
        if matches!(s.kind.as_str(), "network" | "wifi") {
            get(&all, s.get("template"), "template")?;
        }
        if s.kind == "network" {
            let configured = s
                .options
                .get("service_list")
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let labels = config::normalize_custom_vlan_service_list(configured)?;
            if labels.is_empty() {
                return Err(format!("{id}: select at least one WAN Service List label"));
            }
            let vlan = s.number("vlan", 4094)?;
            if labels.iter().any(|label| label == "INTERNET") && vlan == 0 {
                return Err(format!(
                    "{id}: untagged INTERNET WAN is not managed by ACS automation"
                ));
            }
            if !labels.is_empty() && vlan == 0 {
                return Err(format!(
                    "{id}: custom VLAN ServiceList requires a non-zero VLAN ID"
                ));
            }
            if !s.get("priority").is_empty() {
                s.number("priority", 7)?;
            }
            for wifi in list(s, "ssid") {
                resolve_wifi(&all, s.get("template"), wifi)?;
            }
            for port in list(s, "port").chain(list(s, "tagged_port")) {
                if !matches!(port, "lan1" | "lan2" | "lan3" | "lan4") {
                    return Err(format!("{id}: invalid LAN port"));
                }
            }
        }
        if s.kind == "wifi" {
            if s.get("ssid").is_empty() || s.get("ssid").len() > 32 {
                return Err(format!("{id}: SSID must be 1..32 bytes"));
            }
            if !matches!(s.get("radio"), "2g" | "5g") {
                return Err(format!("{id}: invalid radio"));
            }
            match s.get("security") {
                "" | "none" => {}
                "wpa2-psk" | "wpa3-sae" | "wpa2-psk/wpa3-sae" | "wpa-psk/wpa2-psk" => {
                    if !(8..=63).contains(&s.get("key").len()) {
                        return Err(format!("{id}: invalid Wi-Fi security"));
                    }
                }
                _ => return Err(format!("{id}: invalid Wi-Fi security")),
            }
        }
        if s.kind == "device"
            && !matches!(
                s.get("wifi_cleanup"),
                "" | "preserve" | "disable" | "delete"
            )
        {
            return Err(format!(
                "{id}: wifi_cleanup must be preserve, disable or delete"
            ));
        }
        if s.kind == "device" && !matches!(s.get("openwrt_omci_managed"), "" | "0" | "1") {
            return Err(format!("{id}: openwrt_omci_managed must be 0 or 1"));
        }
        if s.kind == "device" && !matches!(s.get("wifi_cleanup_reserved"), "" | "0" | "1") {
            return Err(format!("{id}: wifi_cleanup_reserved must be 0 or 1"));
        }
    }
    for (template, _) in all.iter().filter(|(_, s)| s.kind == "template") {
        let mut bound = BTreeSet::new();
        for (_, s) in all
            .iter()
            .filter(|(_, s)| s.kind == "network" && s.get("template") == template)
        {
            for endpoint in list(s, "ssid")
                .map(|s| format!("ssid:{s}"))
                .chain(list(s, "port").map(|s| format!("port:{s}")))
                .chain(list(s, "tagged_port").map(|s| format!("port:{s}")))
            {
                if !bound.insert(endpoint) {
                    return Err(format!("{template}: endpoint bound to multiple networks"));
                }
            }
        }
    }
    let mut expanded = Vec::new();
    let mut order = BTreeMap::<String, Vec<String>>::new();
    let mut openwrt = BTreeMap::new();
    for (id, s) in all
        .iter()
        .filter(|(_, s)| matches!(s.kind.as_str(), "acs" | "provisioning"))
    {
        emit(&mut expanded, &s.kind, id, s);
    }
    for (device, d) in all.iter().filter(|(_, s)| s.kind == "device") {
        let mut dev = d.clone();
        if dev.get("wifi_cleanup").is_empty() {
            dev.options.insert(
                "wifi_cleanup".into(),
                vec![fttr_api::uci_defaults::device::WIFI_CLEANUP.into()],
            );
        }
        if dev.get("wifi_cleanup_reserved").is_empty() {
            dev.options.insert(
                "wifi_cleanup_reserved".into(),
                vec![if fttr_api::uci_defaults::device::WIFI_CLEANUP_RESERVED {
                    "1"
                } else {
                    "0"
                }
                .into()],
            );
        }
        dev.options.insert(
            "cwmp_id".into(),
            vec![format!(
                "pending:{}",
                d.get("optical_sn").to_ascii_uppercase()
            )],
        );
        emit(&mut expanded, "device", device, &dev);
        if crate::adapters::provisioning::is_openwrt_omci(d.get("provisioning_adapter")) {
            if !d.get("group").is_empty() {
                let group = get(&all, d.get("group"), "group")?;
                openwrt.insert(
                    device.clone(),
                    super::openwrt_target::compile(&all, group.get("template"))?,
                );
            }
            continue;
        }
        let group = get(&all, d.get("group"), "group")?;
        let template_id = group.get("template");
        let mut wifi_instances = BTreeMap::new();
        let mut slots = [0u32; 2];
        let mut ids = Vec::new();
        for (id, s) in all
            .iter()
            .filter(|(_, s)| s.kind == "wifi" && s.get("template") == template_id)
        {
            let band = if s.get("radio") == "2g" { 0 } else { 1 };
            slots[band] += 1;
            if slots[band] > 4 {
                return Err(format!("{template_id}: too many SSIDs for radio"));
            }
            wifi_instances.insert(id.clone(), slots[band] + if band == 1 { 4 } else { 0 });
            let profile = format!("{device}__profile__{id}");
            let mut p = s.clone();
            p.options
                .entry("enabled".into())
                .or_insert(vec!["1".into()]);
            p.options
                .entry("broadcast".into())
                .or_insert(vec!["1".into()]);
            emit(&mut expanded, "wifi_profile", &profile, &p);
            let name = format!("wifi__{id}");
            ids.push(name.clone());
            emit(
                &mut expanded,
                "ssid",
                &format!("{device}__{name}"),
                &section(
                    "ssid",
                    &[
                        ("device", device),
                        ("profile", &profile),
                        ("radio", s.get("radio")),
                        ("slot", &slots[band].to_string()),
                    ],
                ),
            );
        }
        let mut network_ids = Vec::new();
        let mut bindings = Vec::new();
        if fttr_core::adapters::is_hwtc_smartlink(d.get("provisioning_adapter"))
            && all
                .iter()
                .any(|(_, s)| s.kind == "network" && s.get("template") == template_id)
        {
            return Err(format!(
                "{device}: HWTC SmartLink supports WLAN provisioning only; WAN networks are unsupported"
            ));
        }
        for (id, s) in all
            .iter()
            .filter(|(_, s)| s.kind == "network" && s.get("template") == template_id)
        {
            let service = format!("{device}__service__{id}");
            let configured = s.options.get("service_list").cloned().unwrap_or_default();
            let labels = config::normalize_custom_vlan_service_list(&configured)?;
            // Business classification is independent of the device's OMCI family.
            let mut service_config = s.clone();
            if service_config.get("type").is_empty() {
                service_config.options.insert(
                    "type".into(),
                    vec![if labels.iter().any(|label| label == "INTERNET") {
                        "internet".into()
                    } else {
                        "iptv".into()
                    }],
                );
            }
            emit(&mut expanded, "service", &service, &service_config);
            let name = format!("{device}__network__{id}");
            network_ids.push(name.clone());
            let label = labels.join(",");
            emit(
                &mut expanded,
                "device_service",
                &name,
                &section(
                    "device_service",
                    &[
                        ("device", device),
                        ("service", &service),
                        ("service_list", &label),
                        (
                            "enabled",
                            if s.get("enabled").is_empty() {
                                "1"
                            } else {
                                s.get("enabled")
                            },
                        ),
                    ],
                ),
            );
            if list(s, "tagged_port").next().is_some() {
                return Err(format!("{id}: tagged LAN is not supported by this backend"));
            }
            let interfaces: Vec<String> = list(s, "ssid")
                .map(|reference| {
                    let id = resolve_wifi(&all, template_id, reference)?;
                    Ok(format!(
                        "ssid:{}:{}",
                        if wifi_instances[id] <= 4 { 2 } else { 5 },
                        (wifi_instances[id] - 1) % 4 + 1
                    ))
                })
                .chain(list(s, "port").map(|p| Ok(format!("lan:{}", &p[3..]))))
                .collect::<Result<_, String>>()?;
            if !interfaces.is_empty() {
                let binding = format!("{device}__binding__{id}");
                bindings.push(binding.clone());
                let mut b = section(
                    "port_binding",
                    &[("device", device), ("device_service", &name)],
                );
                b.options.insert("interface".into(), interfaces);
                emit(&mut expanded, "port_binding", &binding, &b);
            }
        }
        network_ids.extend(ids.into_iter().map(|id| format!("{device}__{id}")));
        network_ids.extend(bindings);
        order.insert(device.clone(), network_ids);
    }
    let mut cfg = config::compile_sections(expanded)?;
    cfg.fiberhome_onu_count = onu_count;
    cfg.mqtt_bridge_enabled = mqtt_bridge_enabled;
    for rule in &acs_bridge.rules {
        if let Some(target) = &rule.device {
            super::model::resolve_configured_device(&cfg.devices, target)
                .map_err(|err| format!("acs_redirect {}: {err}", rule.id))?;
        }
    }
    cfg.acs_bridge = acs_bridge;
    cfg.smartlink = smartlink;
    if let Some(count) = onu_count {
        if cfg.onu_pins.values().any(|id| *id >= count) {
            return Err(format!(
                "configured ONU-ID exceeds fiberhome onu_count {count}"
            ));
        }
    }
    cfg.omci_auth = config::compile_auth(&all.iter().cloned().collect())?;
    let acs = all.iter().find(|(_, s)| s.kind == "acs").map(|(_, s)| s);
    let management = all
        .iter()
        .find(|(_, s)| s.kind == "management")
        .map(|(_, s)| super::management_network::Desired::parse(s, acs))
        .transpose()?;
    let dns_redirect = parse_dns_redirect(&all, management.as_ref())?;
    if let Some(mut desired) = management {
        if dns_redirect.is_some()
            && desired.acs_enabled
            && desired.port == super::management_network::dns_redirect::PORT
        {
            return Err("ACS port conflicts with the management DNS listener".into());
        }
        desired.dns_redirect = dns_redirect;
        desired.management_gateway = cfg!(feature = "acs-bridge")
            && cfg.acs_bridge.enabled
            && cfg.acs_bridge.management_gateway;
        desired.devices = cfg
            .devices
            .iter()
            .filter(|d| d.bootstrap_adapter != "none")
            .map(|d| (d.id.clone(), d.optical_sn.clone()))
            .collect();
        if all.iter().any(|(_, n)| {
            n.kind == "network"
                && n.get("vlan")
                    .parse::<u32>()
                    .ok()
                    .is_some_and(|v| desired.management.vlans.contains(&v))
        }) {
            return Err("management VLAN conflicts with a business VLAN".into());
        }
        cfg.management = Some(desired.management.clone());
        cfg.management_network = Some(desired);
    }
    cfg.groups = all
        .iter()
        .filter(|(_, s)| s.kind == "group")
        .map(|(id, s)| (id.clone(), s.get("template").into()))
        .collect();
    cfg.labels.clear();
    for (id, s) in &all {
        let label: String = if !s.get("name").is_empty() {
            s.get("name").into()
        } else if s.kind == "wifi" {
            s.get("ssid").into()
        } else if s.kind == "device" {
            s.get("optical_sn").into()
        } else {
            id.clone()
        };
        cfg.labels.insert(id.clone(), label.clone());
        if matches!(s.kind.as_str(), "wifi" | "network") && !s.get("template").is_empty() {
            let bid = super::openwrt_target::derive_business_id(&s.kind, s.get("template"), id)
                .to_string();
            cfg.labels.insert(bid.clone(), label.clone());
            if s.kind == "network" {
                for port in list(s, "port").chain(list(s, "tagged_port")) {
                    cfg.labels.insert(
                        format!("{bid}:{port}"),
                        format!("{label} ({})", port.to_ascii_uppercase()),
                    );
                }
            }
        }
    }
    cfg.assignments = all
        .iter()
        .filter(|(_, s)| s.kind == "device" && !s.get("group").is_empty())
        .map(|(id, s)| {
            (
                id.clone(),
                (
                    s.get("group").into(),
                    get(&all, s.get("group"), "group")
                        .unwrap()
                        .get("template")
                        .into(),
                ),
            )
        })
        .collect();
    cfg.devices
        .sort_by_key(|d| all.iter().position(|(id, _)| id == &d.id).unwrap());
    for d in &mut cfg.devices {
        d.openwrt.target = openwrt.remove(&d.id);
        if let Some(target) = &d.openwrt.target {
            d.items = openwrt_items(target);
        } else if let Some(expected) = order.get(&d.id) {
            d.items
                .sort_by_key(|i| expected.iter().position(|id| id == &i.id).unwrap());
        }
    }
    // Listener changes activate host configuration without scheduling business sync.
    let mut canonical = String::new();
    let mut business_canonical = String::new();
    for (id, s) in &all {
        if !matches!(
            s.kind.as_str(),
            "optical" | "calibration" | "fiberhome" | "downstream" | "pon_discovery"
        ) {
            let mut business = s.clone();
            if business.kind == "device" {
                business.options.remove("onu_id");
            }
            canonical_section(&mut canonical, id, &business);
            if !matches!(
                business.kind.as_str(),
                "management"
                    | "acs"
                    | "omci_auth"
                    | "mqtt_bridge"
                    | "acs_bridge"
                    | "acs_redirect"
                    | "smartlink"
            ) {
                if business.kind == "device" {
                    business.options.retain(|key, _| {
                        !matches!(key.as_str(), "omci_adapter" | "bootstrap_adapter")
                            && !key.starts_with("connection_request")
                            && !key.starts_with("auth_")
                    });
                }
                canonical_section(&mut business_canonical, id, &business);
            }
        }
    }
    cfg.revision = format!(
        "{:016x}",
        canonical
            .bytes()
            .fold(0xcbf29ce484222325u64, |h, b| (h ^ b as u64)
                .wrapping_mul(0x100000001b3))
    );
    cfg.business_revision = Some(format!(
        "{:016x}",
        business_canonical
            .bytes()
            .chain(crate::cwmp::registry::VERSION.to_le_bytes())
            .fold(0xcbf29ce484222325u64, |h, b| (h ^ b as u64)
                .wrapping_mul(0x100000001b3))
    ));
    // Hash only compiled intent for this device. Host/listener settings and
    // another template's edits must not manufacture a new business generation.
    struct Fingerprint(u64);
    impl std::io::Write for Fingerprint {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            for byte in bytes {
                self.0 = (self.0 ^ u64::from(*byte)).wrapping_mul(0x100000001b3);
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    for device in &cfg.devices {
        let mut hash = Fingerprint(0xcbf29ce484222325);
        serde_json::to_writer(
            &mut hash,
            &(
                crate::cwmp::registry::VERSION,
                &device.optical_sn,
                &device.cwmp_id,
                &device.provisioning_adapter,
                &device.wifi_cleanup,
                &device.wifi_cleanup_reserved,
                &device.wifi_preserve,
                &device.openwrt,
                &device.items,
            ),
        )
        .map_err(|_| "cannot fingerprint compiled device intent")?;
        cfg.device_revisions
            .insert(device.id.clone(), format!("{:016x}", hash.0));
    }
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidate_and_committed_libuci_share_template_compilation() {
        let text = "config template 't'\nconfig wifi 'z'\n option template 't'\n option radio '2g'\n option ssid 'Test Wi-Fi'\nconfig network 'n'\n option template 't'\n option vlan '100'\n list service_list 'OTHER'\n list service_list 'INTERNET'\n list ssid 'z'\nconfig group 'g'\n option template 't'\nconfig device 'd'\n option optical_sn 'TESTabcdef01'\n option omci_adapter 'generic'\n option bootstrap_adapter 'none'\n option provisioning_adapter 'none'\n option group 'g'\n";
        let json = r#"[
          {"kind":"template","name":"t","options":{}},
          {"kind":"wifi","name":"z","options":{"template":"t","radio":"2g","ssid":"Test Wi-Fi"}},
          {"kind":"network","name":"n","options":{"template":"t","vlan":"100","service_list":["OTHER","INTERNET"],"ssid":["z"]}},
          {"kind":"group","name":"g","options":{"template":"t"}},
          {"kind":"device","name":"d","options":{"optical_sn":"TESTabcdef01","omci_adapter":"generic","bootstrap_adapter":"none","provisioning_adapter":"none","group":"g"}}
        ]"#;
        let path =
            std::env::temp_dir().join(format!("fttr-candidate-parity-{}", std::process::id()));
        let compile_committed = |text: &str| {
            std::fs::write(&path, text).unwrap();
            let view = crate::config::committed(&path).unwrap();
            std::fs::remove_file(&path).unwrap();
            compile_view(&view)
        };
        let compile_candidate =
            |json: &str| compile_view(&crate::config::View::candidate(json).unwrap());
        let committed = compile_committed(text).unwrap();
        let candidate = compile_candidate(json).unwrap();
        assert_eq!(candidate.revision, committed.revision);
        assert_eq!(candidate.device_revisions, committed.device_revisions);

        let committed = compile_committed(&text.replace("list ssid 'z'", "list ssid 'missing'"));
        let candidate = compile_candidate(&json.replace(r#"["z"]"#, r#"["missing"]"#));
        assert_eq!(candidate.err().unwrap(), committed.err().unwrap());
    }

    #[test]
    fn fiberhome_count_and_pins_are_strict_and_redacted() {
        let base = "config template 't'\nconfig group 'g'\n option template 't'\nconfig device 'd'\n option optical_sn 'TESTabcdef01'\n option omci_adapter 'generic'\n option bootstrap_adapter 'none'\n option provisioning_adapter 'none'\n option group 'g'\n option onu_id '31'\n";
        assert_eq!(super::compile(base).unwrap().fiberhome_onu_count, None);
        for count in [32, 128] {
            let text = format!("{base}config fiberhome 'fiberhome'\n option onu_count '{count}'\n");
            assert_eq!(
                super::compile(&text).unwrap().fiberhome_onu_count,
                Some(count)
            );
        }
        let conflict = format!("{base}config fiberhome 'fiberhome'\n option onu_count '31'\n");
        let error = super::compile(&conflict).err().unwrap();
        assert!(!error.contains("TEST"));
        for value in ["0", "129", "", "-1", "+1", " 32"] {
            assert!(super::compile(&format!(
                "config fiberhome 'fiberhome'\n option onu_count '{value}'\n"
            ))
            .is_err());
        }
        for options in [
            "list onu_count '32'",
            "option onu_count '32'\n option onu_count '32'",
        ] {
            assert!(
                super::compile(&format!("config fiberhome 'fiberhome'\n {options}\n")).is_err()
            );
        }
        assert!(super::compile("config fiberhome 'other'\n option onu_count '32'\n").is_err());
    }

    #[test]
    fn downstream_bridge_is_independent_of_provisioning_revisions() {
        let default = super::compile("").unwrap();
        let configured = super::compile(
            "config downstream 'downstream'\noption bridge 'br-fttr'\noption bridge_ports '2'\n",
        )
        .unwrap();
        assert_eq!(default.revision, configured.revision);
        assert_eq!(default.business_revision(), configured.business_revision());
        assert!(
            super::compile("config downstream 'downstream'\noption bridge_ports '129'\n").is_err()
        );
        assert!(super::compile("config h3c 'h3c'\noption lan_ports '2'\n").is_err());
    }

    #[test]
    fn fiberhome_rx_snapshot_accepts_legacy_and_boolean_options() {
        let base = "config fiberhome 'fiberhome'\n option onu_count '128'\n";
        let legacy = super::compile(base).unwrap();
        for value in ["0", "1", "false", "true"] {
            let updated =
                super::compile(&format!("{base} option rx_snapshot '{value}'\n")).unwrap();
            assert_eq!(updated.revision, legacy.revision);
        }
        for option in [
            "option rx_snapshot 'invalid'",
            "list rx_snapshot '1'",
            "option rx_snapshot '0'\n option rx_snapshot '1'",
        ] {
            assert!(super::compile(&format!("{base} {option}\n")).is_err());
        }
    }

    #[test]
    fn gspon_startup_option_does_not_change_business_revision() {
        let base = "config pon_discovery 'pon_discovery'\n";
        let legacy = super::compile("").unwrap();
        for value in ["0", "1"] {
            let updated = super::compile(&format!(
                "{base} option gspon_symmetric_discovery_enabled '{value}'\n"
            ))
            .unwrap();
            assert_eq!(updated.revision, legacy.revision);
            assert_eq!(updated.business_revision(), legacy.business_revision());
        }
        for option in [
            "option gspon_symmetric_discovery_enabled ''",
            "list gspon_symmetric_discovery_enabled '1'",
        ] {
            assert!(super::compile(&format!("{base} {option}\n")).is_err());
        }
    }

    #[test]
    fn onu_pins_are_strict_unique_and_independent_of_business_revision() {
        let base = "config template 't'\nconfig group 'g'\n option template 't'\nconfig device 'd'\n option optical_sn 'TESTabcdef01'\n option omci_adapter 'generic'\n option bootstrap_adapter 'none'\n option provisioning_adapter 'none'\n option group 'g'\n";
        let automatic = super::compile(base).unwrap();
        for id in [0, 15, 16, 253] {
            let pinned = super::compile(&format!("{base} option onu_id '{id}'\n")).unwrap();
            assert_eq!(pinned.onu_pins["TESTABCDEF01"], id);
            assert_eq!(pinned.revision, automatic.revision);
        }
        for option in [
            "option onu_id '254'",
            "option onu_id '-1'",
            "option onu_id '+1'",
            "option onu_id '0x0f'",
            "option onu_id ''",
            "list onu_id '0'",
            "option onu_id ' 1'",
            "option onu_id '0'\n option onu_id '1'",
        ] {
            assert!(
                super::compile(&format!("{base}{option}\n")).is_err(),
                "{option}"
            );
        }
        let duplicate = format!(
            "{base} option onu_id '0'\nconfig device 'other'\n option optical_sn 'TEST12345678'\n option omci_adapter 'generic'\n option bootstrap_adapter 'none'\n option provisioning_adapter 'none'\n option group 'g'\n option onu_id '0'\n"
        );
        assert!(super::compile(&duplicate)
            .err()
            .unwrap()
            .contains("already reserved"));
    }
    // Existing end-to-end expectations now cross the intent/compiler boundary
    // explicitly, using a known HL202/HWTC object-map fixture.
    fn plan(mut cfg: Config) -> Result<Config, String> {
        for device in &mut cfg.devices {
            assert!(device.items.iter().all(|i| i.parameters.is_empty()));
            let mut endpoints = crate::cwmp::path::EndpointMap::default();
            for n in 1..=4 {
                endpoints.0.insert(
                    super::super::model::EndpointRef::Lan(n),
                    format!("InternetGatewayDevice.LANDevice.1.LANEthernetInterfaceConfig.{n}"),
                );
            }
            for radio in [2, 5] {
                for slot in 1..=4 {
                    endpoints.0.insert(
                        super::super::model::EndpointRef::Ssid { radio, slot },
                        format!(
                            "InternetGatewayDevice.LANDevice.1.WLANConfiguration.{}",
                            if radio == 2 { slot } else { slot + 4 }
                        ),
                    );
                }
            }
            if !device.uses_openwrt_omci() && !device.uses_hwtc_smartlink() {
                crate::cwmp::compiler::compile_device(device, &endpoints);
            }
        }
        Ok(cfg)
    }
    fn compile(text: &str) -> Result<Config, String> {
        plan(super::compile(text)?)
    }

    #[test]
    fn packaged_defaults_accept_controller_optical_settings() {
        let defaults = include_str!("../../../files/fttr.config");
        let compiled = super::compile(defaults).unwrap();
        assert!(!compiled.mqtt_bridge_enabled);
        let disabled = defaults.replace(
            "config optical 'optical'\n\toption enabled '1'",
            "config optical 'optical'\n\toption enabled '0'",
        );
        assert!(super::compile(&disabled).is_ok());
        assert!(super::compile("config acs 'acs'\n option enabled '0'\n").is_ok());
    }

    #[test]
    fn management_dns_defaults_to_acs_and_honors_explicit_overrides() {
        let base =
            "config management 'management'\n option address '192.0.2.1/24'\n list vlan '46'\n";
        let rule = "config dns_redirect_rule 'rms'\n option domain 'Rms.Example.Invalid.'\n";
        let acs_off = "config acs 'acs'\n option enabled '0'\n";
        let dns = |text: &str| {
            super::compile(text)
                .unwrap()
                .management_network
                .unwrap()
                .dns_redirect
        };
        let factory = include_str!("../../../files/fttr.config");
        assert!(dns(factory).is_none());
        for text in [format!("{base}{rule}"), format!("{factory}{rule}")] {
            assert_eq!(dns(&text).is_some(), cfg!(feature = "acs"));
        }
        assert!(dns(&format!("{base}{rule}{acs_off}")).is_none());

        let switch = "config dns_redirect 'management_dns'\n";
        assert!(dns(&format!("{base}{rule}{switch} option enabled '0'\n")).is_none());
        let explicit = format!("{switch} option enabled '1'\n option advertise_dns '0'\n");
        let forced = dns(&format!("{base}{rule}{acs_off}{explicit}")).unwrap();
        assert!(!forced.advertise_dns);
        assert_eq!(
            forced.domains.into_iter().collect::<Vec<_>>(),
            ["rms.example.invalid"]
        );
        assert!(super::compile(&format!("{base}{explicit}")).is_err());
        assert!(super::compile(&format!("{rule}{explicit}")).is_err());
    }

    #[test]
    fn installed_provisioning_preset_is_distinct_from_missing_options() {
        let factory = super::compile(include_str!("../../../files/fttr.config")).unwrap();
        let minimal = super::compile("config provisioning 'provisioning'\n").unwrap();
        assert!(factory.enabled && factory.automatic);
        assert_eq!(factory.interval_seconds, 30 * 60);
        assert!(!minimal.enabled && !minimal.automatic);
        assert_eq!(minimal.interval_seconds, 0);
        assert_eq!(minimal.triggers, factory.triggers);
        assert!(super::compile("config management 'management'\n").is_err());
    }

    #[test]
    fn mqtt_bridge_switch_is_strict_and_independent_of_business_revision() {
        let base = "config template 't'\nconfig group 'g'\n option template 't'\nconfig device 'd'\n option optical_sn 'H3CT1234ABCD'\n option omci_adapter 'hl202'\n option bootstrap_adapter 'none'\n option provisioning_adapter 'hl202-mqtt'\n option group 'g'\n";
        let off = super::compile(base).unwrap();
        assert!(!off.mqtt_bridge_enabled);
        let on = super::compile(&format!(
            "{base}config mqtt_bridge 'mqtt_bridge'\n option enabled '1'\n"
        ))
        .unwrap();
        assert!(on.mqtt_bridge_enabled);
        assert_eq!(off.business_revision(), on.business_revision());
        assert_ne!(off.revision, on.revision);
        for bad in [
            "config mqtt_bridge 'other'\n option enabled '1'\n",
            "config mqtt_bridge 'mqtt_bridge'\n option enabled 'yes'\n",
            "config mqtt_bridge 'mqtt_bridge'\n list enabled '1'\n",
            "config mqtt_bridge 'mqtt_bridge'\n option extra '1'\n",
        ] {
            assert!(super::compile(&format!("{base}{bad}")).is_err(), "{bad}");
        }
    }

    #[test]
    fn acs_bridge_and_redirect_rules_validate_cidr_port_path_and_device_and_keep_business_revision()
    {
        // Redirect rules select an optical device independently of its provisioning backend.
        let base = "config template 't'\nconfig group 'g'\n option template 't'\nconfig device 'd'\n option optical_sn 'H3CT1234ABCD'\n option omci_adapter 'generic'\n option bootstrap_adapter 'none'\n option provisioning_adapter 'none'\n option group 'g'\n";
        let off = super::compile(base).unwrap();
        assert!(!off.acs_bridge.enabled);
        let on = super::compile(&format!(
            "{base}config management 'management'\n option enabled '1'\n option mode 'auto'\n list vlan '46'\n option address '192.0.2.1/24'\nconfig acs_bridge 'acs_bridge'\n option enabled '1'\n option management_gateway '1'\nconfig acs_redirect 'r1'\n option scope 'lan'\n option target_ip '10.1.2.3/8'\n option target_port '9090'\n option path '*'\n option device 'H3CT1234ABCD'\nconfig acs_redirect 'r2'\n option scope 'management'\n option target_ip '10.20.30.40'\n option path '/tr069'\n"
        ))
        .unwrap();
        assert!(on.acs_bridge.enabled);
        assert!(on.acs_bridge.management_gateway);
        assert_eq!(
            on.management_network.as_ref().unwrap().management_gateway,
            cfg!(feature = "acs-bridge")
        );
        assert_eq!(on.acs_bridge.rules.len(), 2);
        assert_eq!(on.acs_bridge.rules[0].target_ip.to_string(), "10.0.0.0");
        assert_eq!(on.acs_bridge.rules[0].target_prefix, 8);
        assert_eq!(on.acs_bridge.rules[0].target_port, 9090);
        assert_eq!(
            on.acs_bridge.rules[0].path,
            crate::provisioning::model::AcsPathMatch::Wildcard
        );
        assert_eq!(
            on.acs_bridge.rules[1].path,
            crate::provisioning::model::AcsPathMatch::Exact("/tr069".into())
        );
        assert_eq!(off.business_revision(), on.business_revision());
        assert_ne!(off.revision, on.revision);

        for bad in [
            "config acs_bridge 'other'\n option enabled '1'\n",
            "config acs_bridge 'acs_bridge'\n option enabled 'yes'\n",
            "config acs_redirect 'bad'\n option target_ip '0.0.0.0/0'\n option path '*'\n",
            "config acs_redirect 'bad'\n option target_ip '10.0.0.1'\n option target_port '0'\n option path '*'\n",
            "config acs_redirect 'bad'\n option target_ip '10.0.0.1'\n",
            "config acs_redirect 'bad'\n option target_ip '10.0.0.1'\n option path 'tr069'\n",
            "config acs_redirect 'bad'\n option target_ip '10.0.0.1'\n option path '/bad/../path'\n",
            "config acs_redirect 'bad'\n option target_ip '10.0.0.1'\n option path '*'\n option scope 'wan'\n",
            "config acs_redirect 'bad'\n option target_ip '10.0.0.1'\n option path '*'\n option device 'missing'\n",
        ] {
            assert!(super::compile(&format!("{base}{bad}")).is_err(), "{bad}");
        }
        let ambiguous = format!(
            "{base}config device 'H3CT1234ABCD'\n option optical_sn 'H3CT1234ABCE'\n option omci_adapter 'generic'\n option bootstrap_adapter 'none'\n option provisioning_adapter 'none'\n option group 'g'\nconfig acs_redirect 'bad'\n option target_ip '10.0.0.1'\n option path '*'\n option device 'H3CT1234ABCD'\n"
        );
        let error = super::compile(&ambiguous).err().unwrap();
        assert!(error.contains("ambiguous device target"), "{error}");
    }

    #[test]
    fn legacy_mqtt_switches_are_accepted_and_ignored() {
        let config = "config mqtt 'mqtt'\n option enabled '1'\n option hl202_enabled '1'\n option ty_fs803g_enabled '0'\n";
        let compiled = super::compile(config).unwrap();
        assert!(compiled.devices.is_empty());
        assert!(compiled.management.is_none());
    }

    #[test]
    fn optical_validation_matches_controller_contract() {
        for text in [
            "config optical 'other'",
            "config acs 'optical'",
            "config optical 'optical'\n option enabled 'yes'",
            "config optical 'optical'\n list enabled '1'",
            "config optical 'optical'\nconfig optical 'optical'",
            "config optical 'optical'\n option unknown '1'",
            "config optical 'optical'\n option fpga_firmware_source 'invalid'",
            "config optical 'optical'\n list fpga_firmware_source 'auto'",
            "config optical 'optical'\n list fpga_ciphertext 'AAAA'",
        ] {
            assert!(super::compile(text).is_err(), "{text}");
        }
        for source in ["auto", "file", "factory"] {
            assert!(super::compile(&format!(
                "config optical 'optical'\n option fpga_firmware_source '{source}'"
            ))
            .is_ok());
        }
        assert!(
            super::compile("config optical 'optical'\n option fpga_ciphertext 'AAAA'\n").is_ok()
        );
    }

    #[test]
    fn management_vlan_list_is_strict_ordered_and_reserves_every_member() {
        let head = "config management 'management'\n option address '192.0.2.1/24'\n";
        for values in [
            "",
            " option vlan '46'\n",
            " list vlan '0'\n",
            " list vlan '4095'\n",
            " list vlan 'abc'\n",
            " list vlan '+46'\n",
            " list vlan '46'\n list vlan '046'\n",
        ] {
            assert!(
                super::compile(&format!("{head}{values}")).is_err(),
                "accepted {values:?}"
            );
        }
        let config = super::compile(&format!("{head} list vlan '47'\n list vlan '46'\n")).unwrap();
        let m = config.management.unwrap();
        assert_eq!(m.vlans, [47, 46]);
        assert_eq!(m.vlan, 47);
        assert_eq!(
            super::compile(&format!("{head} list vlan '46'\n"))
                .unwrap()
                .management
                .unwrap()
                .vlans,
            [46]
        );
        let business = "config template 't'\nconfig network 'n'\n option template 't'\n option vlan '46'\n list service_list 'INTERNET'\n";
        let error = super::compile(&format!(
            "{head} list vlan '47'\n list vlan '46'\n{business}"
        ))
        .err()
        .unwrap();
        assert!(error.contains("conflicts with a business VLAN"));
    }

    #[test]
    #[cfg_attr(
        not(all(feature = "device-hwtc", feature = "acs")),
        ignore = "requires HWTC ACS adapter"
    )]
    fn configuration_outputs_only_business_intent_before_discovery() {
        let text = "config template 't'\nconfig group 'g'\n option template 't'\nconfig device 'd'\n option optical_sn 'HWTC1234ABCD'\n option omci_adapter 'hwtc'\n option bootstrap_adapter 'manual-acs'\n option provisioning_adapter 'hwtc-hw'\n option group 'g'\nconfig network 'n'\n option template 't'\n option vlan '66'\n list service_list 'OTHER'\n list port 'lan2'\nconfig wifi 'w'\n option template 't'\n option ssid 'test'\n option radio '5g'";
        let cfg = super::compile(text).unwrap();
        assert!(cfg.devices[0]
            .items
            .iter()
            .all(|i| i.parameters.is_empty() && i.guard.is_none()));
        assert!(cfg.devices[0].items.iter().any(|i| i.wan_intent.is_some()));
        assert!(cfg.devices[0].items.iter().any(|i| i.wlan_intent.is_some()));
        assert!(cfg.devices[0].items.iter().any(|i| {
            i.binding_intent
                .as_ref()
                .is_some_and(|b| b.endpoints == [super::super::model::EndpointRef::Lan(2)])
        }));
    }

    #[test]
    fn global_bridge_fallback_policy_is_preserved() {
        let config =
            super::compile("config provisioning 'global'\n option allow_unsupported_as_bridge '1'")
                .unwrap();

        assert!(config.allow_unsupported_as_bridge);
    }

    use crate::provisioning::model::ItemKind;
    #[test]
    fn optical_policy_does_not_change_business_revision_and_legacy_fields_are_rejected() {
        let disabled =
            super::compile("config optical 'optical'\n option fec_enabled '0'\n").unwrap();
        let enabled = super::compile("config optical 'optical'\n option fec_enabled '1'\n option downstream_tx_enabled '0'\n").unwrap();
        assert_eq!(disabled.revision, enabled.revision);
        for source in ["auto", "factory", "firmware"] {
            let selected = super::compile(&format!(
                "config calibration 'calibration'\n option source '{source}'\n"
            ))
            .unwrap();
            assert_eq!(disabled.revision, selected.revision);
        }
        assert!(
            super::compile("config calibration 'calibration'\n option source 'unknown'\n").is_err()
        );
        for key in [
            "fec_enabled",
            "downstream_tx_enabled",
            "downstream_fec_enabled",
        ] {
            assert!(super::compile(&format!(
                "config provisioning 'global'\n option {key} '1'\n"
            ))
            .is_err());
        }
    }

    #[test]
    fn bootstrap_selection_is_independent_per_device_and_changes_revision() {
        if !cfg!(all(feature = "all-devices", feature = "acs")) {
            return;
        }
        let config = |option: &str| {
            format!(
                "config template 't'\nconfig group 'g'\n option template 't'\nconfig device 'h3c'\n option optical_sn 'H3CT12345678'\n option omci_adapter 'generic'\n option provisioning_adapter 'hl202-cu'\n option bootstrap_adapter 'omci-acs'\n option group 'g'\nconfig device 'k155'\n option optical_sn 'HWTC12345678'\n option omci_adapter 'hwtc'\n option provisioning_adapter 'hwtc-hw'\n option bootstrap_adapter 'manual-acs'\n option group 'g'\n{option}"
            )
        };
        let default = compile(&config("")).unwrap();
        assert!(default
            .devices
            .iter()
            .find(|d| d.id == "h3c")
            .unwrap()
            .omci_management());
        assert!(!default
            .devices
            .iter()
            .find(|d| d.id == "k155")
            .unwrap()
            .omci_management());
        let explicit_off = compile(&config(" option bootstrap_adapter 'manual-acs'\n")).unwrap();
        assert!(!explicit_off
            .devices
            .iter()
            .find(|d| d.id == "k155")
            .unwrap()
            .omci_management());
        let enabled = compile(&config(" option bootstrap_adapter 'omci-acs'\n")).unwrap();
        assert!(enabled.devices.iter().all(|d| d.omci_management()));
        assert_ne!(explicit_off.revision, enabled.revision);
        assert_eq!(
            explicit_off.business_revision(),
            enabled.business_revision()
        );
        assert!(compile(&config(" option bootstrap_adapter 'invalid'\n"))
            .err()
            .unwrap()
            .contains("bootstrap adapter"));
    }
    #[test]
    fn bootstrap_and_business_choices_are_independent_and_only_business_changes_schedule_sync() {
        for bootstrap in crate::adapters::bootstrap::available() {
            for provisioning in crate::adapters::provisioning::available() {
                let text = format!(
                    "config management 'management'\n option address '192.0.2.1/24'\n list vlan '46'\nconfig template 't'\nconfig group 'g'\n option template 't'\nconfig device 'd'\n option optical_sn 'H3CT1234ABCD'\n option group 'g'\n option omci_adapter 'generic'\n option bootstrap_adapter '{}'\n option provisioning_adapter '{}'\n",
                    bootstrap.id, provisioning.id
                );
                let config = super::compile(&text).unwrap();
                assert_eq!(config.devices[0].bootstrap_adapter, bootstrap.id);
                assert_eq!(config.devices[0].provisioning_adapter, provisioning.id);
                let host = config.management_network.as_ref().unwrap();
                assert_eq!(host.devices.contains_key("d"), bootstrap.id != "none");
                let no_bootstrap = super::compile(&text.replace(
                    &format!("option bootstrap_adapter '{}'", bootstrap.id),
                    "option bootstrap_adapter 'none'",
                ))
                .unwrap();
                assert_eq!(config.business_revision(), no_bootstrap.business_revision());
                let disabled = super::compile(&text.replace(
                    &format!("option provisioning_adapter '{}'", provisioning.id),
                    "option provisioning_adapter 'none'",
                ))
                .unwrap();
                if provisioning.id != "none" {
                    assert_ne!(config.business_revision(), disabled.business_revision());
                }
            }
        }
    }

    #[test]
    fn openwrt_v0_template_derives_deterministic_ids_across_reorder_and_edits() {
        use super::compile;

        let base = "config template 't'\nconfig group 'g'\n option template 't'\nconfig device 'd'\n option optical_sn 'TEST12345678'\n option group 'g'\n option omci_adapter 'generic'\n option bootstrap_adapter 'none'\n option provisioning_adapter 'openwrt-omci'\n option openwrt_omci_managed '1'\n";
        let first = "config wifi 'first'\n option template 't'\n option radio '2g'\n option ssid 'Lab24'\n option security 'none'\n";
        let second = "config wifi 'second'\n option template 't'\n option radio '5g'\n option ssid 'Lab5'\n option security 'none'\n";
        let network = "config network 'isolated'\n option template 't'\n option vlan '123'\n list service_list 'OTHER'\n list port 'lan1'\n list tagged_port 'lan2'\n list ssid 'first'\n list ssid 'second'\n";
        let compiled = compile(&format!("{base}{first}{second}{network}")).unwrap();
        let reordered = compile(&format!("{base}{second}{first}{network}")).unwrap();
        let renamed_ssid = compile(&format!(
            "{base}{}{second}{network}",
            first.replace("Lab24", "Lab24Updated")
        ))
        .unwrap();
        let target = compiled.devices[0].openwrt.target.as_ref().unwrap();
        assert_eq!(target.wlans.len(), 2);
        assert_eq!(target.networks[0].wlans.len(), 2);
        let item_ids: Vec<&str> = compiled.devices[0]
            .items
            .iter()
            .map(|i| i.id.as_str())
            .collect();
        let reordered_ids: Vec<&str> = reordered.devices[0]
            .items
            .iter()
            .map(|i| i.id.as_str())
            .collect();
        let edited_ids: Vec<&str> = renamed_ssid.devices[0]
            .items
            .iter()
            .map(|i| i.id.as_str())
            .collect();
        assert_eq!(item_ids.len(), 5);
        assert_eq!(item_ids, reordered_ids);
        assert_eq!(item_ids, edited_ids);
        let first_id = target
            .wlans
            .iter()
            .find(|w| w.ssid == "Lab24")
            .unwrap()
            .id
            .to_string();
        let net_id = target.networks[0].id.to_string();
        assert_eq!(
            compiled.labels.get(&first_id).map(String::as_str),
            Some("Lab24")
        );
        assert_eq!(
            compiled
                .labels
                .get(&format!("{net_id}:lan2"))
                .map(String::as_str),
            Some("isolated (LAN2)")
        );
        assert!(compiled.devices[0].openwrt.target == reordered.devices[0].openwrt.target);
        assert_eq!(
            compiled.device_revision("d"),
            reordered.device_revision("d")
        );
        assert!(compile(&format!(
            "{base}{first}{second}{}",
            network.replace("'second'", "'missing'")
        ))
        .is_err());

        let anon = compile(&format!(
            "{base}config wifi\n option template 't'\n option radio '2g'\n option ssid 'Anon24'\n option security 'none'\nconfig network\n option template 't'\n option vlan '124'\n list service_list 'OTHER'\n list ssid '_anon_wifi_3'\n"
        ))
        .unwrap();
        assert_eq!(
            anon.devices[0].openwrt.target.as_ref().unwrap().wlans.len(),
            1
        );

        let empty = compile(base).unwrap();
        let target = empty.devices[0].openwrt.target.as_ref().unwrap();
        assert!(target.wlans.is_empty() && target.networks.is_empty());
        let unassigned = compile(&base.replace(" option group 'g'\n", "")).unwrap();
        assert!(unassigned.devices[0].openwrt.target.is_none());
        assert_ne!(empty.device_revision("d"), unassigned.device_revision("d"));
        assert!(compile(&format!("{base} list omci_wlan '2g:1:legacy'\n")).is_err());
    }
    #[test]
    #[cfg_attr(
        not(all(feature = "device-hl202", feature = "acs")),
        ignore = "requires HL202 ACS adapter"
    )]
    fn hl202_internet_bridge_dhcp_and_second_radio_slots_compile_for_binding() {
        let text = "config template 't'\nconfig group 'g'\n option template 't'\nconfig device 'd'\n option optical_sn 'H3CT12345678'\n option omci_adapter 'hl202'\n option bootstrap_adapter 'manual-acs'\n option provisioning_adapter 'hl202-cu'\n option group 'g'\nconfig wifi 'a2'\n option template 't'\n option ssid 'base2'\n option radio '2g'\nconfig wifi 'a5'\n option template 't'\n option ssid 'base5'\n option radio '5g'\nconfig wifi 'b2'\n option template 't'\n option ssid 'TTTT'\n option radio '2g'\nconfig wifi 'b5'\n option template 't'\n option ssid 'YYYY'\n option radio '5g'\nconfig network 'iot'\n option template 't'\n option vlan '66'\n list service_list 'INTERNET'\n option priority '6'\n list ssid 'b2'\n list ssid 'b5'";
        let cfg = compile(text).unwrap();
        let items = &cfg.devices[0].items;
        let service = items
            .iter()
            .find(|i| i.kind == ItemKind::DeviceService)
            .unwrap();
        for (suffix, value) in [
            (".ConnectionType", "IP_Bridged"),
            (".NATEnabled", "0"),
            (".X_CU_CloudCPEEnable", "1"),
        ] {
            assert!(service
                .parameters
                .iter()
                .any(|p| p.name.ends_with(suffix) && p.value == value));
        }
        let binding = items
            .iter()
            .find(|i| i.kind == ItemKind::PortBinding)
            .unwrap();
        assert!(binding.blocked.is_none());
        assert_eq!(
            binding.parameters[0].value,
            "InternetGatewayDevice.LANDevice.1.WLANConfiguration.2,InternetGatewayDevice.LANDevice.1.WLANConfiguration.6"
        );
    }
    #[test]
    fn custom_vlan_service_list_supports_multiple_tokens() {
        if !cfg!(all(feature = "device-hl202", feature = "acs")) {
            return;
        }
        let text = "config template 't'\nconfig group 'g'\n option template 't'\nconfig device 'd'\n option optical_sn 'H3CT12345678'\n option omci_adapter 'hl202'\n option bootstrap_adapter 'manual-acs'\n option provisioning_adapter 'hl202-cu'\n option group 'g'\nconfig network 'n'\n option template 't'\n option vlan '123'\n list service_list 'iptv,VOIP'\n list service_list 'OTHER'";
        let cfg = compile(text).unwrap();
        let item = cfg.devices[0]
            .items
            .iter()
            .find(|item| item.kind == ItemKind::DeviceService)
            .unwrap();
        assert!(item
            .parameters
            .iter()
            .any(|p| { p.name.ends_with("X_CU_ServiceList") && p.value == "IPTV,VOIP,OTHER" }));
    }
    #[test]
    fn service_list_infers_internet_behavior() {
        if !cfg!(all(feature = "device-hl202", feature = "acs")) {
            return;
        }
        let head = "config template 't'\nconfig group 'g'\n option template 't'\nconfig device 'd'\n option optical_sn 'H3CT12345678'\n option omci_adapter 'hl202'\n option bootstrap_adapter 'manual-acs'\n option provisioning_adapter 'hl202-cu'\n option group 'g'\n";
        let internet = format!(
            "{head}config network 'n'\n option template 't'\n option vlan '123'\n list service_list 'INTERNET,IPTV'"
        );
        let cfg = compile(&internet).unwrap();
        let service = cfg.devices[0]
            .items
            .iter()
            .find(|item| item.kind == ItemKind::DeviceService)
            .unwrap();
        assert_eq!(service.service_type, "internet");
        assert!(service.parameters.iter().any(|parameter| {
            parameter.name.ends_with("X_CU_ServiceList") && parameter.value == "INTERNET,IPTV"
        }));

        let other = format!(
            "{head}config network 'n'\n option template 't'\n option vlan '123'\n list service_list 'OTHER,VOIP'"
        );
        let cfg = compile(&other).unwrap();
        let service = cfg.devices[0]
            .items
            .iter()
            .find(|item| item.kind == ItemKind::DeviceService)
            .unwrap();
        assert_eq!(service.service_type, "iptv");
        assert!(!service
            .parameters
            .iter()
            .any(|parameter| parameter.name.ends_with("X_CU_CloudCPEEnable")));
    }
    #[test]
    fn custom_vlan_service_list_rejects_tr069_and_untagged_internet_is_not_managed() {
        let head = "config template 't'\nconfig group 'g'\n option template 't'\nconfig device 'd'\n option optical_sn 'H3CT1234ABCD'\n option omci_adapter 'hl202'\n option bootstrap_adapter 'manual-acs'\n option provisioning_adapter 'hl202-cu'\n option group 'g'\n";
        let tr069 = format!(
            "{head}config network 'n'\n option template 't'\n option vlan '123'\n list service_list 'IPTV,TR069'"
        );
        assert!(compile(&tr069).err().unwrap().contains("TR069"));
        let untagged = format!(
            "{head}config network 'n'\n option template 't'\n option vlan '0'\n list service_list 'INTERNET'"
        );
        assert!(compile(&untagged)
            .err()
            .unwrap()
            .contains("untagged INTERNET"));
        let missing = format!("{head}config network 'n'\n option template 't'\n option vlan '123'");
        assert!(compile(&missing)
            .err()
            .unwrap()
            .contains("select at least one WAN Service List label"));
    }
    #[test]
    #[cfg_attr(
        not(all(feature = "device-hl202", feature = "device-hwtc", feature = "acs")),
        ignore = "requires both device contracts"
    )]
    fn wpa2_uses_device_beacon_contract() {
        let text = "config template 't'\nconfig group 'g'\n option template 't'\nconfig device 'h'\n option optical_sn 'H3CT12345678'\n option omci_adapter 'hl202'\n option bootstrap_adapter 'manual-acs'\n option provisioning_adapter 'hl202-cu'\n option group 'g'\nconfig device 'k'\n option optical_sn 'HWTC12345678'\n option omci_adapter 'hwtc'\n option bootstrap_adapter 'manual-acs'\n option provisioning_adapter 'hwtc-hw'\n option group 'g'\nconfig wifi 'w'\n option template 't'\n option ssid 'test'\n option radio '2g'\n option security 'wpa2-psk'\n option key 'testpassword'";
        let cfg = compile(text).unwrap();
        for d in &cfg.devices {
            let beacon = d.items[0]
                .parameters
                .iter()
                .find(|p| p.name.ends_with(".BeaconType"))
                .unwrap();
            assert_eq!(
                beacon.value,
                if d.provisioning_adapter == "hl202-cu" {
                    "WPA2"
                } else {
                    "11i"
                }
            );
        }
    }
    #[test]
    #[cfg_attr(
        not(all(feature = "device-hl202", feature = "device-hwtc", feature = "acs")),
        ignore = "requires both device contracts"
    )]
    fn wifi_security_modes_compile_expected_parameters() {
        // 1. None (Open)
        let text_none = "config template 't'\nconfig group 'g'\n option template 't'\nconfig device 'h'\n option optical_sn 'H3CT12345678'\n option omci_adapter 'hl202'\n option bootstrap_adapter 'manual-acs'\n option provisioning_adapter 'hl202-cu'\n option group 'g'\nconfig wifi 'w'\n option template 't'\n option ssid 'open_net'\n option radio '2g'\n option security 'none'";
        let cfg_none = compile(text_none).unwrap();
        let p_none = &cfg_none.devices[0].items[0].parameters;
        assert_eq!(
            p_none
                .iter()
                .find(|p| p.name.ends_with(".BeaconType"))
                .unwrap()
                .value,
            "None"
        );
        assert_eq!(
            p_none
                .iter()
                .find(|p| p.name.ends_with(".BasicEncryptionModes"))
                .unwrap()
                .value,
            "None"
        );
        assert_eq!(
            p_none
                .iter()
                .find(|p| p.name.ends_with(".BasicAuthenticationMode"))
                .unwrap()
                .value,
            "None"
        );
        assert!(p_none.iter().all(|p| !p.name.contains("PreSharedKey")));

        // 2. WPA3-SAE
        let text_wpa3 = "config template 't'\nconfig group 'g'\n option template 't'\nconfig device 'h'\n option optical_sn 'H3CT12345678'\n option omci_adapter 'hl202'\n option bootstrap_adapter 'manual-acs'\n option provisioning_adapter 'hl202-cu'\n option group 'g'\nconfig device 'k'\n option optical_sn 'HWTC12345678'\n option omci_adapter 'hwtc'\n option bootstrap_adapter 'manual-acs'\n option provisioning_adapter 'hwtc-hw'\n option group 'g'\nconfig wifi 'w'\n option template 't'\n option ssid 'wpa3_net'\n option radio '5g'\n option security 'wpa3-sae'\n option key 'pass123456'";
        let cfg_wpa3 = compile(text_wpa3).unwrap();
        for d in &cfg_wpa3.devices {
            let p = &d.items[0].parameters;
            assert_eq!(
                p.iter()
                    .find(|p| p.name.ends_with(".BeaconType"))
                    .unwrap()
                    .value,
                "WPA3"
            );
            assert_eq!(
                p.iter()
                    .find(|p| p.name.ends_with(".IEEE11iEncryptionModes"))
                    .unwrap()
                    .value,
                "AESEncryption"
            );
            assert_eq!(
                p.iter()
                    .find(|p| p.name.ends_with(".IEEE11iAuthenticationMode"))
                    .unwrap()
                    .value,
                "SAEAuthentication"
            );
            assert_eq!(
                p.iter()
                    .find(|p| p.name.ends_with(".KeyPassphrase"))
                    .unwrap()
                    .value,
                "pass123456"
            );
        }

        // 3. WPA2-PSK / WPA3-SAE mixed
        let text_wpa2_wpa3 = "config template 't'\nconfig group 'g'\n option template 't'\nconfig device 'h'\n option optical_sn 'H3CT12345678'\n option omci_adapter 'hl202'\n option bootstrap_adapter 'manual-acs'\n option provisioning_adapter 'hl202-cu'\n option group 'g'\nconfig device 'k'\n option optical_sn 'HWTC12345678'\n option omci_adapter 'hwtc'\n option bootstrap_adapter 'manual-acs'\n option provisioning_adapter 'hwtc-hw'\n option group 'g'\nconfig wifi 'w'\n option template 't'\n option ssid 'mixed_net'\n option radio '2g'\n option security 'wpa2-psk/wpa3-sae'\n option key 'pass123456'";
        let cfg_wpa2_wpa3 = compile(text_wpa2_wpa3).unwrap();
        for d in &cfg_wpa2_wpa3.devices {
            let p = &d.items[0].parameters;
            assert_eq!(
                p.iter()
                    .find(|p| p.name.ends_with(".BeaconType"))
                    .unwrap()
                    .value,
                "WPA2/WPA3"
            );
            assert_eq!(
                p.iter()
                    .find(|p| p.name.ends_with(".IEEE11iEncryptionModes"))
                    .unwrap()
                    .value,
                "AESEncryption"
            );
            assert_eq!(
                p.iter()
                    .find(|p| p.name.ends_with(".IEEE11iAuthenticationMode"))
                    .unwrap()
                    .value,
                "PSKandSAEAuthentication"
            );
            assert_eq!(
                p.iter()
                    .find(|p| p.name.ends_with(".KeyPassphrase"))
                    .unwrap()
                    .value,
                "pass123456"
            );
        }

        // 4. WPA-PSK / WPA2-PSK mixed
        let text_wpa_wpa2 = "config template 't'\nconfig group 'g'\n option template 't'\nconfig device 'h'\n option optical_sn 'H3CT12345678'\n option omci_adapter 'hl202'\n option bootstrap_adapter 'manual-acs'\n option provisioning_adapter 'hl202-cu'\n option group 'g'\nconfig device 'k'\n option optical_sn 'HWTC12345678'\n option omci_adapter 'hwtc'\n option bootstrap_adapter 'manual-acs'\n option provisioning_adapter 'hwtc-hw'\n option group 'g'\nconfig wifi 'w'\n option template 't'\n option ssid 'legacy_net'\n option radio '2g'\n option security 'wpa-psk/wpa2-psk'\n option key 'pass123456'";
        let cfg_wpa_wpa2 = compile(text_wpa_wpa2).unwrap();
        for d in &cfg_wpa_wpa2.devices {
            let p = &d.items[0].parameters;
            let expected_beacon = if d.provisioning_adapter == "hl202-cu" {
                "WPA/WPA2"
            } else {
                "WPAand11i"
            };
            assert_eq!(
                p.iter()
                    .find(|p| p.name.ends_with(".BeaconType"))
                    .unwrap()
                    .value,
                expected_beacon
            );
            assert_eq!(
                p.iter()
                    .find(|p| p.name.ends_with(".WPAEncryptionModes"))
                    .unwrap()
                    .value,
                "TKIPandAESEncryption"
            );
            assert_eq!(
                p.iter()
                    .find(|p| p.name.ends_with(".WPAAuthenticationMode"))
                    .unwrap()
                    .value,
                "PSKAuthentication"
            );
            assert_eq!(
                p.iter()
                    .find(|p| p.name.ends_with(".IEEE11iEncryptionModes"))
                    .unwrap()
                    .value,
                "TKIPandAESEncryption"
            );
            assert_eq!(
                p.iter()
                    .find(|p| p.name.ends_with(".IEEE11iAuthenticationMode"))
                    .unwrap()
                    .value,
                "PSKAuthentication"
            );
            assert_eq!(
                p.iter()
                    .find(|p| p.name.ends_with(".KeyPassphrase"))
                    .unwrap()
                    .value,
                "pass123456"
            );
        }

        // 5. Keep current key (empty security)
        let text_keep = "config template 't'\nconfig group 'g'\n option template 't'\nconfig device 'h'\n option optical_sn 'H3CT12345678'\n option omci_adapter 'hl202'\n option bootstrap_adapter 'manual-acs'\n option provisioning_adapter 'hl202-cu'\n option group 'g'\nconfig wifi 'w'\n option template 't'\n option ssid 'keep_net'\n option radio '2g'\n option security ''";
        let cfg_keep = compile(text_keep).unwrap();
        let p_keep = &cfg_keep.devices[0].items[0].parameters;
        assert!(p_keep
            .iter()
            .all(|p| !p.name.contains("BeaconType") && !p.name.contains("KeyPassphrase")));
    }
    #[test]
    fn rejects_legacy_and_acs_management() {
        assert!(compile("config device_service 'old'").is_err());
        assert!(compile("config template 't'\nconfig network 'n'\n option template 't'\n option type 'tr069'\n option vlan '46'").err().unwrap().contains("unsupported option type"));
    }
    #[test]
    #[cfg_attr(
        not(all(feature = "device-hwtc", feature = "acs")),
        ignore = "requires HWTC ACS adapter"
    )]
    fn enabled_ssid_requires_radio_but_disabled_ssid_does_not_disable_shared_radio() {
        let text = "config device 'd'\n option optical_sn 'HWTC1234ABCD'\n option cwmp_id 'test:hwtc'\n option omci_adapter 'hwtc'\n option bootstrap_adapter 'manual-acs'\n option provisioning_adapter 'hwtc-hw'\nconfig wifi_profile 'a'\n option ssid 'enabled'\n option enabled '1'\nconfig wifi_profile 'b'\n option ssid 'disabled'\n option enabled '0'\nconfig ssid 'a'\n option device 'd'\n option profile 'a'\n option radio '2g'\n option slot '1'\nconfig ssid 'b'\n option device 'd'\n option profile 'b'\n option radio '2g'\n option slot '2'";
        let text = text
            .replace("config ssid 'a'", "config ssid 'ssid_a'")
            .replace("config ssid 'b'", "config ssid 'ssid_b'");
        let cfg = plan(config::parse_expanded(&text).unwrap()).unwrap();
        let items = &cfg.devices[0].items;
        assert!(items[0]
            .parameters
            .iter()
            .any(|p| p.name.ends_with(".RadioEnabled") && p.value == "1"));
        assert!(!items[1]
            .parameters
            .iter()
            .any(|p| p.name.ends_with(".RadioEnabled")));
        assert!(items[1]
            .parameters
            .iter()
            .any(|p| p.name.ends_with(".Enable") && p.value == "0"));
    }
    #[test]
    fn rejects_cross_template_binding() {
        assert!(compile("config template 'a'\nconfig template 'b'\nconfig wifi 'w'\n option template 'b'\n option ssid 'x'\n option radio '2g'\nconfig network 'n'\n option template 'a'\n option vlan '1'\n list service_list 'INTERNET'\n list ssid 'w'").is_err());
    }
    #[test]
    fn creation_order_changes_revision() {
        assert_ne!(
            compile("config template 'z'\nconfig template 'a'")
                .unwrap()
                .revision,
            compile("config template 'a'\nconfig template 'z'")
                .unwrap()
                .revision
        );
    }
    #[test]
    #[cfg_attr(
        not(all(feature = "device-hl202", feature = "acs")),
        ignore = "requires HL202 ACS adapter"
    )]
    fn wlan_cleanup_defaults_to_disable_and_explicit_policy_is_preserved() {
        let base = "config template 't'\nconfig group 'g'\n option template 't'\nconfig device 'd'\n option optical_sn 'H3CT12345678'\n option omci_adapter 'hl202'\n option bootstrap_adapter 'manual-acs'\n option provisioning_adapter 'hl202-cu'\n option group 'g'";
        assert_eq!(compile(base).unwrap().devices[0].wifi_cleanup, "disable");
        for policy in ["preserve", "disable", "delete"] {
            let text = format!("{base}\n option wifi_cleanup '{policy}'");
            assert_eq!(compile(&text).unwrap().devices[0].wifi_cleanup, policy);
        }
        assert!(compile(&format!("{base}\n option wifi_cleanup 'remove-everything'")).is_err());
    }
    #[test]
    #[cfg_attr(
        not(all(feature = "device-hl202", feature = "acs")),
        ignore = "requires HL202 ACS adapter"
    )]
    fn reserved_wlan_cleanup_defaults_off_and_accepts_an_explicit_switch() {
        let base = "config template 't'\nconfig group 'g'\n option template 't'\nconfig device 'd'\n option optical_sn 'H3CT12345678'\n option omci_adapter 'hl202'\n option bootstrap_adapter 'manual-acs'\n option provisioning_adapter 'hl202-cu'\n option group 'g'";
        assert!(!compile(base).unwrap().devices[0].wifi_cleanup_reserved);
        assert!(
            compile(&format!("{base}\n option wifi_cleanup_reserved '1'"))
                .unwrap()
                .devices[0]
                .wifi_cleanup_reserved
        );
        assert!(
            !compile(&format!("{base}\n option wifi_cleanup_reserved '0'"))
                .unwrap()
                .devices[0]
                .wifi_cleanup_reserved
        );
        assert!(compile(&format!("{base}\n option wifi_cleanup_reserved 'yes'")).is_err());
    }
    #[test]
    #[cfg_attr(
        not(all(feature = "device-hl202", feature = "acs")),
        ignore = "requires HL202 ACS adapter"
    )]
    fn group_expansion_keeps_creation_order_and_no_public_indices() {
        let text = "config template 't'\nconfig group 'g'\n option template 't'\nconfig device 'd'\n option optical_sn 'H3CT12345678'\n option omci_adapter 'hl202'\n option bootstrap_adapter 'manual-acs'\n option provisioning_adapter 'hl202-cu'\n option group 'g'\nconfig network 'z'\n option template 't'\n option vlan '100'\n list service_list 'INTERNET'\nconfig network 'a'\n option template 't'\n option vlan '43'\n list service_list 'OTHER'\nconfig wifi 'w5'\n option template 't'\n option ssid 'five'\n option radio '5g'\nconfig wifi 'w2'\n option template 't'\n option ssid 'two'\n option radio '2g'";
        let cfg = compile(text).unwrap();
        let d = &cfg.devices[0];
        assert_eq!(
            d.items.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(),
            [
                "d__network__z",
                "d__network__a",
                "d__wifi__w5",
                "d__wifi__w2"
            ]
        );
        assert!(d.items[..2].iter().all(|i| i.auto_instance.is_some()));
        assert!(d.items[2].parameters[0]
            .name
            .contains("WLANConfiguration.5."));
        assert_eq!(cfg.assignments["d"], ("g".into(), "t".into()));
        assert!(compile(&format!("{text}\n option instance '1'")).is_err());
    }
    #[test]
    fn one_endpoint_cannot_belong_to_two_networks() {
        assert!(compile("config template 't'\nconfig network 'a'\n option template 't'\n option vlan '1'\n list service_list 'INTERNET'\n list port 'lan1'\nconfig network 'b'\n option template 't'\n option vlan '2'\n list service_list 'IPTV'\n list port 'lan1'").is_err());
    }

    #[cfg(all(feature = "device-hwtc", feature = "smartlink"))]
    #[test]
    fn hwtc_smartlink_compiles_wlan_only_and_rejects_wan_networks() {
        let wlan_only = "config template 't'\nconfig group 'g'\n option template 't'\nconfig device 'hwtc'\n option optical_sn 'HWTC0000CAFE'\n option omci_adapter 'hwtc'\n option bootstrap_adapter 'none'\n option provisioning_adapter 'hwtc-smartlink'\n option group 'g'\nconfig wifi 'w2'\n option template 't'\n option ssid 'SmartLink2G'\n option radio '2g'\n option security 'wpa2-psk'\n option key 'fixture-pass'\nconfig wifi 'w5'\n option template 't'\n option ssid 'SmartLink5G'\n option radio '5g'\n option security 'wpa2-psk'\n option key 'fixture-pass'";
        let cfg = compile(wlan_only).unwrap();
        let d = &cfg.devices[0];
        assert_eq!(d.backend(), "command");
        assert!(d.uses_hwtc_smartlink());
        assert!(!d.cwmp_enabled());
        assert_eq!(d.items.len(), 2);
        assert!(d
            .items
            .iter()
            .all(|i| i.kind == ItemKind::Ssid && i.wlan_intent.is_some()));

        let with_wan = format!(
            "{wlan_only}\nconfig network 'wan'\n option template 't'\n option vlan '100'\n list service_list 'INTERNET'"
        );
        assert!(compile(&with_wan).is_err());
        assert!(compile(&wlan_only.replace("hwtc-smartlink", "k155-smartlink")).is_err());
    }

    #[cfg(not(all(feature = "device-hwtc", feature = "smartlink")))]
    #[test]
    fn hwtc_smartlink_adapter_is_rejected_without_feature() {
        let wlan_only = "config template 't'\nconfig group 'g'\n option template 't'\nconfig device 'hwtc'\n option optical_sn 'HWTC0000CAFE'\n option omci_adapter 'hwtc'\n option bootstrap_adapter 'none'\n option provisioning_adapter 'hwtc-smartlink'\n option group 'g'";
        assert!(compile(wlan_only).is_err());
    }

    #[test]
    fn smartlink_config_is_strict_and_independent_of_business_revision() {
        let base = "config template 't'\nconfig group 'g'\n option template 't'\nconfig device 'd'\n option optical_sn 'H3CT1234ABCD'\n option omci_adapter 'generic'\n option bootstrap_adapter 'none'\n option provisioning_adapter 'none'\n option group 'g'\n";
        let off = super::compile(base).unwrap();
        assert!(!off.smartlink.enabled);
        assert_eq!(off.smartlink.interface, "br-lan");

        let enabled_cfg = format!(
            "{base}config smartlink 'smartlink'\n option enabled '1'\n option interface 'fttr4'\n option local_ip '192.0.2.1'\n option local_mac '02:00:00:00:00:01'\n option cert_der '/etc/fttr/smartlink/leaf.der'\n option ca_der '/etc/fttr/smartlink/ca.der'\n option key_der '/etc/fttr/smartlink/key.der'\n option allow_expired_certs '0'\n"
        );
        if cfg!(feature = "smartlink") {
            let on = super::compile(&enabled_cfg).unwrap();
            assert!(on.smartlink.enabled);
            assert_eq!(on.smartlink.interface, "fttr4");
            assert_eq!(
                on.smartlink.local_ip,
                Some(std::net::Ipv4Addr::new(192, 0, 2, 1))
            );
            assert_eq!(on.smartlink.local_mac, Some([0x02, 0, 0, 0, 0, 1]));
            assert_eq!(on.business_revision(), off.business_revision());
            assert_ne!(on.revision, off.revision);
        } else {
            assert!(super::compile(&enabled_cfg).is_err());
        }

        if cfg!(feature = "smartlink") {
            let defaults_only = super::compile(&format!(
                "{base}config smartlink 'smartlink'\n option enabled '1'\n"
            ))
            .unwrap();
            assert_eq!(
                defaults_only.smartlink.cert_der_path,
                "/etc/fttr/smartlink/leaf.der"
            );
            assert_eq!(
                defaults_only.smartlink.ca_der_path,
                "/etc/fttr/smartlink/ca.der"
            );
            assert_eq!(
                defaults_only.smartlink.key_pkcs8_der_path,
                "/etc/fttr/smartlink/key.der"
            );
        }

        for bad in [
            "config smartlink 'other'\n option enabled '0'\n",
            "config smartlink 'smartlink'\n option enabled 'yes'\n",
            "config smartlink 'smartlink'\n option interface 'bad/iface'\n",
            "config smartlink 'smartlink'\n option local_ip '0.0.0.0'\n",
            "config smartlink 'smartlink'\n option local_mac '01:00:5e:00:00:01'\n",
            "config smartlink 'smartlink'\n option cert_der '../secret.der'\n",
            "config smartlink 'smartlink'\n list enabled '1'\n",
        ] {
            assert!(super::compile(&format!("{base}{bad}")).is_err(), "{bad}");
        }
    }
}
