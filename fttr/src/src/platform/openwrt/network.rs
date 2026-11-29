//! Linux network setup from a selected platform's topology.
use crate::platform::resources::Resources;
use std::{io, process::Command};

pub fn setup_bridge(resources: &Resources, bridge: &str) -> io::Result<()> {
    setup_bridge_limited(resources, bridge, resources.downstream_interfaces.len())
}

/// Bring up management interfaces and bridge at most `port_count` downstream
/// interfaces. Missing netdevs (a smaller kmod active-port count) are skipped
/// instead of failing the whole startup.
pub fn setup_bridge_limited(
    resources: &Resources,
    bridge: &str,
    port_count: usize,
) -> io::Result<()> {
    for interface in resources.management_interfaces {
        if interface_present(interface) {
            let _ = link(&["set", interface, "up"]);
        }
    }
    for (index, interface) in resources.downstream_interfaces.iter().enumerate() {
        if index >= port_count || !interface_present(interface) {
            continue;
        }
        link(&["set", interface, "up"])?;
        link(&["set", interface, "master", bridge])?;
    }
    Ok(())
}

fn interface_present(name: &str) -> bool {
    std::path::Path::new("/sys/class/net").join(name).exists()
}
fn link(args: &[&str]) -> io::Result<()> {
    let status = Command::new("ip").arg("link").args(args).status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "ip link {}: {status}",
            args.join(" ")
        )))
    }
}
