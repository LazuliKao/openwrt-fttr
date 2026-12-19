//! CMIOT device-specific CWMP contracts.
mod p2ng_cin;

pub(crate) use p2ng_cin::CONTRACT;

// CMIOT variants may report different product labels. Identity is the full
// serial; the configured contract is checked against the actual WAN tree.
pub(super) fn matches_cwmp(optical_sn: &str, serial: &str) -> bool {
    optical_sn
        .get(..4)
        .is_some_and(|v| v.eq_ignore_ascii_case("CIOT"))
        && optical_sn
            .get(4..)
            .is_some_and(|v| v.len() == 8 && v.bytes().all(|b| b.is_ascii_hexdigit()))
        && optical_sn.eq_ignore_ascii_case(serial)
}
