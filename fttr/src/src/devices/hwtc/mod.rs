//! HWTC standard OMCI bridge service; proprietary shell management unavailable.
mod bridge;
pub mod cwmp;
pub(crate) mod edge_olt_type;
pub mod k155;
pub mod service;
#[cfg(feature = "smartlink")]
pub(crate) mod subgateway;
pub mod v152;
pub(crate) use k155::ploam::is_private_message_id as is_private_ploam_message;
pub(crate) use k155::ploam::manager::PrivatePloamManager;
pub(crate) use k155::ploam::PrivateInfo;
#[cfg(all(feature = "diagnostics", feature = "platform-fiberhome-an4475-g2"))]
pub(crate) use k155::ploam::Session as PrivatePloamSession;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    Standard,
    K155,
    V152,
}

pub fn profile(equipment: Option<&str>) -> Profile {
    match equipment {
        Some("K155-11") => Profile::K155,
        Some("V152") => Profile::V152,
        _ => Profile::Standard,
    }
}
