//! Stable identifiers in the same order as the runtime CWMP registry.
pub const VENDOR_CU: &str = "vendor-cu-parent-vlan";
pub const VENDOR_CM: &str = "vendor-cm-candidate";
pub const VENDOR_CM_MARK: &str = "vendor-cm-mark-candidate";
pub const VENDOR_CT: &str = "vendor-ct-candidate";
pub const VENDOR_HW: &str = "vendor-hw-connection-vlan";
pub const HL202: &str = "hl202-cu";
pub const HWTC: &str = "hwtc-hw";
pub const HWTC_V152: &str = "hwtc-v152-hw";
pub const HWTC_K155: &str = "hwtc-k155-hw";
pub const ZTE_G1612: &str = "zte-g1612-ct";
pub const ZTE_G7615AV5: &str = "zte-g7615av5-cm";
pub const UNP720Z: &str = "unp720z-cm";
pub const CMIOT_P2NG_CIN: &str = "cmiot-p2ng-cin";

pub fn display_name(id: &'static str) -> &'static str {
    match id {
        CMIOT_P2NG_CIN => "P2Ng-CIN",
        _ => id,
    }
}

pub fn available() -> Vec<&'static str> {
    let mut ids = vec![VENDOR_CU, VENDOR_CM, VENDOR_CM_MARK, VENDOR_CT, VENDOR_HW];
    if cfg!(feature = "device-hl202") {
        ids.push(HL202);
    }
    if cfg!(feature = "device-hwtc") {
        ids.extend([HWTC, HWTC_V152, HWTC_K155]);
    }
    if cfg!(feature = "device-zte") {
        ids.extend([ZTE_G1612, ZTE_G7615AV5]);
    }
    if cfg!(feature = "device-umzq") {
        ids.push(UNP720Z);
    }
    if cfg!(feature = "device-cmiot") {
        ids.push(CMIOT_P2NG_CIN);
    }
    ids
}
