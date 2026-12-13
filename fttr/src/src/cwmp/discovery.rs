//! Pure matching over read-only GetParameterNames/GetParameterValues evidence.
//! No ACS writes and no task scheduling occur in this module.
use super::contract::*;
#[cfg(test)]
use super::vendor;

#[derive(Clone, Debug)]
pub struct Evidence {
    pub path: String,
    pub writable: Option<bool>,
    pub kind: Option<ScalarType>,
}

pub use super::contract::ValueKind as ScalarType;

#[derive(Debug)]
pub enum Resolution {
    Matched(&'static Contract),
    Ambiguous(Vec<&'static str>),
    Incomplete,
}

/// Compare exact paths in one real parent/connection pair. This avoids merging
/// unrelated instances, accepting wrong object levels, or counting prefix hits.
pub fn match_wan(evidence: &[Evidence], parent: &str, connection: &str) -> Resolution {
    super::matching::match_wan(evidence, parent, connection)
}

/// Exact known identity takes precedence. Parameter validity is checked later
/// by the normal read/discover/write pipeline; it must not trigger silent fallback.
pub fn specialization(optical_vendor: &str, product_class: &str) -> Option<&'static Contract> {
    #[cfg(feature = "device-hwtc")]
    if optical_vendor == "HWTC" && product_class == "V152" {
        return Some(&crate::devices::hwtc::cwmp::V152_CONTRACT);
    }
    #[cfg(feature = "device-hwtc")]
    if optical_vendor == "HWTC" && product_class == "K155-11" {
        return Some(&crate::devices::hwtc::cwmp::K155_CONTRACT);
    }
    #[cfg(feature = "device-hl202")]
    if optical_vendor == "H3CT" && product_class == "HL202-DU-C" {
        return Some(&crate::devices::hl202::cwmp::CONTRACT);
    }
    #[cfg(feature = "device-zte")]
    if (optical_vendor == "9866" || optical_vendor == "ZTEG" || optical_vendor == "ZTE")
        && product_class.contains("G7615")
    {
        return Some(&crate::devices::zte::g7615av5::cwmp::CONTRACT);
    }
    #[cfg(feature = "device-zte")]
    if (optical_vendor == "9866" || optical_vendor == "ZTEG" || optical_vendor == "ZTE")
        && (product_class == "ZXHN G1612" || product_class == "G1612")
    {
        return Some(&crate::devices::zte::g1612::cwmp::CONTRACT);
    }
    #[cfg(feature = "device-umzq")]
    if let Some(contract) = crate::devices::umzq::specialization(optical_vendor, product_class) {
        return Some(contract);
    }
    let _ = (optical_vendor, product_class);
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    const P: &str = "InternetGatewayDevice.WANDevice.1.WANConnectionDevice.3.";
    const C: &str = "InternetGatewayDevice.WANDevice.1.WANConnectionDevice.3.WANIPConnection.2.";
    fn evidence(c: &Contract) -> Vec<Evidence> {
        let w = c.wan;
        let mut fields = vec![w.service, w.vlan, w.priority];
        fields.extend(w.enabled);
        fields
            .into_iter()
            .map(|f| Evidence {
                path: f.path(P, C),
                writable: Some(true),
                kind: Some(f.kind),
            })
            .collect()
    }
    #[test]
    fn cm_mark_names_are_distinct_from_the_plain_cm_candidate() {
        let ppp = format!("{P}WANPPPConnection.3.");
        // Evidence read on hardware: a writable string plus two writable xsd:int fields.
        let names = [
            "X_CMCC_ServiceList",
            "X_CMCC_VLANIDMark",
            "X_CMCC_802-1pMark",
        ];
        let evidence = |connection: &str| {
            [ScalarType::String, ScalarType::Int, ScalarType::Int]
                .into_iter()
                .enumerate()
                .map(|(i, kind)| Evidence {
                    path: format!("{connection}{}", names[i]),
                    writable: Some(true),
                    kind: Some(kind),
                })
                .collect::<Vec<_>>()
        };
        let plain = vendor::cm::BASE;
        let marked = vendor::cm_mark::BASE;
        assert_eq!(marked.vendor, plain.vendor);
        assert!(!marked.writes_verified);
        for connection in [C, ppp.as_str()] {
            let Resolution::Matched(found) = match_wan(&evidence(connection), P, connection) else {
                panic!("missing match")
            };
            assert_eq!(found.id, marked.id);
        }
        // The same names without the suffix, or typed unsignedInt, are not this candidate.
        let mut values = evidence(C);
        values[1].path = format!("{C}X_CMCC_VLANID");
        assert!(matches!(match_wan(&values, P, C), Resolution::Incomplete));
        let mut values = evidence(C);
        values[2].kind = Some(ScalarType::UnsignedInt);
        assert!(matches!(match_wan(&values, P, C), Resolution::Incomplete));
    }
    #[test]
    fn exact_paths_select_vendor_but_do_not_authorize_unverified_writes() {
        for c in vendor::candidates() {
            let Resolution::Matched(found) = match_wan(&evidence(c), P, C) else {
                panic!("missing match")
            };
            assert_eq!(found.id, c.id);
            assert!(!found.writes_verified);
        }
    }
    #[test]
    fn aliases_wrong_levels_and_missing_writability_are_not_guessed() {
        let mut values = evidence(&vendor::cu::BASE);
        values.extend(evidence(&vendor::hw::BASE));
        assert!(matches!(match_wan(&values, P, C), Resolution::Ambiguous(_)));
        let mut values = evidence(&vendor::hw::BASE);
        values[1].path = format!("{P}X_HW_VLAN");
        assert!(matches!(match_wan(&values, P, C), Resolution::Incomplete));
        values = evidence(&vendor::hw::BASE);
        values[0].writable = None;
        assert!(matches!(match_wan(&values, P, C), Resolution::Incomplete));
        values = evidence(&vendor::hw::BASE);
        values[1].kind = Some(ScalarType::String);
        assert!(matches!(match_wan(&values, P, C), Resolution::Incomplete));
    }
    #[cfg(feature = "device-hl202")]
    #[test]
    fn hl202_identity_has_explicit_specialization() {
        assert_eq!(specialization("H3CT", "HL202-DU-C").unwrap().id, "hl202-cu");
        assert!(specialization("H3CT", "HL202-other").is_none());
        assert!(specialization("HWTC", "HL202-DU-C").is_none());
    }
    #[cfg(feature = "device-hwtc")]
    #[test]
    fn hwtc_identity_has_explicit_specialization() {
        assert_eq!(specialization("HWTC", "V152").unwrap().id, "hwtc-v152-hw");
        assert_eq!(
            specialization("HWTC", "K155-11").unwrap().id,
            "hwtc-k155-hw"
        );
        assert!(specialization("HWTC", "other").is_none());
    }
    #[cfg(feature = "device-zte")]
    #[test]
    fn zte_identity_has_explicit_specialization() {
        assert_eq!(
            specialization("ZTEG", "G7615AV5").unwrap().id,
            "zte-g7615av5-cm"
        );
        assert_eq!(
            specialization("ZTE", "G7615AV5").unwrap().id,
            "zte-g7615av5-cm"
        );
        assert_eq!(
            specialization("ZTEG", "ZXHN G1612").unwrap().id,
            "zte-g1612-ct"
        );
        assert!(specialization("ZTEG", "G7616").is_none());
        assert!(specialization("HWTC", "G7615AV5").is_none());
    }
}
