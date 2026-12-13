//! Exact, non-recursive DNS answers on the FTTR management bridge.
use crate::controller::redirect_net::nft;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    net::{Ipv4Addr, SocketAddrV4, UdpSocket as StdUdpSocket},
    os::fd::{AsRawFd, RawFd},
    sync::{Arc, Mutex, Once},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpSocket, TcpStream, UdpSocket},
    sync::watch,
    task::{JoinHandle, JoinSet},
};

#[path = "dns_redirect/protocol.rs"]
mod protocol;
pub(in crate::provisioning) use protocol::encode_domain;
use protocol::{response, Domains, MAX_RESPONSE};

pub(in crate::provisioning) const PORT: u16 = 10553;
pub(super) const MARK: u32 = 0x00ac5002;
pub(super) const FIREWALL_ID: &str = "firewall.fttr_tr069_dns";
pub(super) const FIREWALL_NAME: &str = "FTTR management DNS";
const TABLE: &str = "fttr_dns_redirect";
const BRIDGE: &std::ffi::CStr = c"br-tr069";
const MAX_MESSAGE: usize = 4096;
const MAX_TCP_CLIENTS: usize = 16;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(in crate::provisioning) struct Config {
    pub advertise_dns: bool,
    pub domains: BTreeSet<String>,
}

async fn tcp_client(
    mut stream: TcpStream,
    address: Ipv4Addr,
    domains: watch::Receiver<Arc<Domains>>,
) {
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        let mut packet = [0; MAX_MESSAGE];
        let mut frame = [0; MAX_RESPONSE + 2];
        loop {
            let size = usize::from(stream.read_u16().await?);
            if !(12..=MAX_MESSAGE).contains(&size) {
                return Ok::<_, io::Error>(());
            }
            stream.read_exact(&mut packet[..size]).await?;
            let reply = response(&packet[..size], &domains.borrow(), address);
            let Some(reply) = reply else { return Ok(()) };
            let end = reply.len() + 2;
            frame[..2].copy_from_slice(&(reply.len() as u16).to_be_bytes());
            frame[2..end].copy_from_slice(&reply);
            stream.write_all(&frame[..end]).await?;
        }
    })
    .await;
}

async fn serve(
    udp: UdpSocket,
    tcp: TcpListener,
    address: Ipv4Addr,
    domains: watch::Receiver<Arc<Domains>>,
) -> io::Result<()> {
    let mut clients = JoinSet::new();
    let mut packet = [0; MAX_MESSAGE + 1];
    loop {
        tokio::select! {
            received = udp.recv_from(&mut packet) => {
                let (size, peer) = received?;
                if size <= MAX_MESSAGE {
                    let reply = response(&packet[..size], &domains.borrow(), address);
                    if let Some(reply) = reply {
                        let _ = tokio::time::timeout(Duration::from_millis(100), udp.send_to(&reply, peer)).await;
                    }
                }
            }
            accepted = tcp.accept(), if clients.len() < MAX_TCP_CLIENTS => {
                let (stream, _) = accepted?;
                clients.spawn(tcp_client(stream, address, domains.clone()));
            }
            _ = clients.join_next(), if !clients.is_empty() => {}
        }
    }
}

fn bridge_index() -> io::Result<u32> {
    // SAFETY: the interface name points to a valid NUL-terminated string.
    let index = unsafe { libc::if_nametoindex(BRIDGE.as_ptr()) };
    if index == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(index)
    }
}

fn bind_device(fd: RawFd) -> io::Result<()> {
    // SAFETY: fd is a live socket, and the supplied buffer is a NUL-terminated ifname.
    let result = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_BINDTODEVICE,
            BRIDGE.as_ptr().cast(),
            BRIDGE.to_bytes_with_nul().len() as _,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

struct Listener {
    domains: watch::Sender<Arc<Domains>>,
    handle: JoinHandle<()>,
    ifindex: u32,
}
impl Listener {
    fn start(address: Ipv4Addr, domains: Arc<Domains>, ifindex: u32) -> io::Result<Self> {
        let addr = SocketAddrV4::new(address, PORT);
        let udp = StdUdpSocket::bind(addr)?;
        bind_device(udp.as_raw_fd())?;
        udp.set_nonblocking(true)?;
        let (domains, rx) = watch::channel(domains);
        let (udp, tcp) = crate::runtime::block_on(async move {
            let tcp = TcpSocket::new_v4()?;
            bind_device(tcp.as_raw_fd())?;
            tcp.set_reuseaddr(true)?;
            tcp.bind(addr.into())?;
            Ok::<_, io::Error>((
                UdpSocket::from_std(udp)?,
                tcp.listen(MAX_TCP_CLIENTS as u32)?,
            ))
        })?;
        let handle = crate::runtime::spawn(async move {
            if let Err(error) = serve(udp, tcp, address, rx).await {
                eprintln!("[-] Management DNS listener stopped: {error}");
            }
        });
        Ok(Self {
            domains,
            handle,
            ifindex,
        })
    }

    fn active_on(&self, ifindex: u32) -> bool {
        self.ifindex == ifindex && !self.handle.is_finished()
    }
}
impl Drop for Listener {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

fn render_rules(addresses: &BTreeSet<Ipv4Addr>) -> String {
    let mut script = nft::render_delete_script(None, TABLE);
    if addresses.is_empty() {
        return script;
    }
    use std::fmt::Write;
    let bridge = BRIDGE.to_str().unwrap();
    writeln!(script, "table ip {TABLE} {{").unwrap();
    script.push_str("chain prerouting { type nat hook prerouting priority -101; policy accept;\n");
    for ip in addresses {
        writeln!(script, "iifname \"{bridge}\" ip daddr {ip} meta l4proto {{ tcp, udp }} th dport 53 counter dnat to {ip}:{PORT}").unwrap();
    }
    script.push_str("}\nchain input { type filter hook input priority -1; policy accept;\n");
    for ip in addresses {
        // Mark only the management flows translated from the public DNS port.
        // fw4's later input exception does not open the internal port directly.
        writeln!(script, "iifname \"{bridge}\" ip daddr {ip} meta l4proto {{ tcp, udp }} th dport {PORT} ct status dnat ct original ip daddr {ip} ct original proto-dst 53 meta mark set {MARK:#x}").unwrap();
    }
    script.push_str("}\n}\n");
    script
}

#[derive(Default)]
struct Runtime {
    listeners: BTreeMap<Ipv4Addr, Listener>,
    installed: Option<(BTreeSet<Ipv4Addr>, String)>,
    inactive_clean: bool,
}
static RUNTIME: Mutex<Option<Runtime>> = Mutex::new(None);

fn readback() -> Result<String, String> {
    super::run("nft", &["-s", "list", "table", "ip", TABLE])
}

fn endpoints<'a>(
    d: &'a super::Desired,
    previous: Option<&'a super::Desired>,
) -> Result<BTreeMap<Ipv4Addr, &'a Config>, String> {
    let mut endpoints = BTreeMap::new();
    if let Some(config) = d.dns() {
        let address = |desired: &super::Desired| {
            desired
                .address
                .parse::<Ipv4Addr>()
                .map_err(|_| "invalid management DNS address")
        };
        endpoints.insert(address(d)?, config);
        if let Some(p) = d.previous_dns(previous) {
            endpoints.insert(address(p)?, p.dns().unwrap());
        }
    }
    Ok(endpoints)
}

pub(super) fn needs_reconcile(d: &super::Desired, previous: Option<&super::Desired>) -> bool {
    let Ok(endpoints) = endpoints(d, previous) else {
        return true;
    };
    let state = RUNTIME.lock().unwrap();
    if endpoints.is_empty() {
        return state.as_ref().map_or_else(
            || nft::tables_present(None, TABLE).is_ok_and(|(_, present)| present),
            |state| !state.inactive_clean,
        );
    }
    let Ok(ifindex) = bridge_index() else {
        return true;
    };
    !state.as_ref().is_some_and(|state| {
        state.listeners.len() == endpoints.len()
            && endpoints.iter().all(|(ip, config)| {
                state.listeners.get(ip).is_some_and(|listener| {
                    listener.active_on(ifindex)
                        && wire_domains(config)
                            .is_ok_and(|domains| **listener.domains.borrow() == domains)
                })
            })
            && state
                .installed
                .as_ref()
                .is_some_and(|(_, expected)| readback().is_ok_and(|found| found == *expected))
    })
}

fn wire_domains(config: &Config) -> Result<Domains, String> {
    config
        .domains
        .iter()
        .map(|d| encode_domain(d))
        .collect::<Option<Domains>>()
        .ok_or_else(|| "invalid management DNS domain in applied revision".into())
}

impl Runtime {
    fn reconcile(&mut self, endpoints: BTreeMap<Ipv4Addr, &Config>) -> Result<(), String> {
        let addresses = endpoints.keys().copied().collect::<BTreeSet<_>>();
        let mut additions = BTreeMap::new();
        let mut updates = BTreeMap::new();
        let ifindex = if addresses.is_empty() {
            0
        } else {
            bridge_index().map_err(|e| format!("cannot resolve management bridge: {e}"))?
        };
        for (ip, config) in endpoints {
            let wire = Arc::new(wire_domains(config)?);
            if self
                .listeners
                .get(&ip)
                .is_some_and(|l| l.active_on(ifindex))
            {
                updates.insert(ip, wire);
            } else {
                if let Some(mut old) = self.listeners.remove(&ip) {
                    old.handle.abort();
                    let _ = crate::runtime::block_on(&mut old.handle);
                }
                additions.insert(
                    ip,
                    Listener::start(ip, wire, ifindex)
                        .map_err(|e| format!("cannot bind management DNS listener: {e}"))?,
                );
            }
        }

        if addresses.is_empty() {
            let (_, present) = nft::tables_present(None, TABLE)?;
            if present {
                nft::run_nft_batch(&render_rules(&addresses))?;
            }
            self.installed = None;
            self.inactive_clean = true;
        } else {
            self.inactive_clean = false;
            let matches = self.installed.as_ref().is_some_and(|(previous, rules)| {
                previous == &addresses && readback().is_ok_and(|found| found == *rules)
            });
            if !matches {
                self.installed = None;
                nft::run_nft_batch(&render_rules(&addresses))?;
                self.installed = Some((addresses.clone(), readback()?));
            }
        }
        self.listeners.retain(|ip, _| addresses.contains(ip));
        self.listeners.append(&mut additions);
        for (ip, wire) in updates {
            self.listeners[&ip].domains.send_if_modified(|current| {
                if *current == wire {
                    return false;
                }
                *current = wire;
                true
            });
        }
        Ok(())
    }
}

pub(super) fn configure(
    d: &super::Desired,
    previous: Option<&super::Desired>,
) -> Result<(), String> {
    if crate::runtime::is_stopping() {
        return Err("service is stopping".into());
    }
    let endpoints = endpoints(d, previous)?;
    let mut state = RUNTIME.lock().unwrap();
    if crate::runtime::is_stopping() {
        return Err("service is stopping".into());
    }
    if endpoints.is_empty() && state.as_ref().is_some_and(|s| s.inactive_clean) {
        return Ok(());
    }
    static SHUTDOWN: Once = Once::new();
    if !endpoints.is_empty() {
        SHUTDOWN.call_once(|| {
            crate::runtime::spawn_service("management DNS cleanup", async {
                crate::runtime::cancelled().await;
                let _ = crate::runtime::spawn_blocking(|| {
                    let mut runtime = RUNTIME.lock().unwrap();
                    if let Some(state) = runtime.take() {
                        drop(state);
                        if let Err(error) =
                            nft::run_nft_batch(&nft::render_delete_script(None, TABLE))
                        {
                            eprintln!("[-] Management DNS cleanup failed: {error}");
                        }
                    }
                })
                .await;
            });
        });
    }
    let runtime = state.get_or_insert_with(Runtime::default);
    runtime
        .reconcile(endpoints)
        .map_err(|e| format!("management DNS: {e}"))
}

#[cfg(test)]
#[test]
#[ignore = "local smoke fixture: requires an isolated namespace and client fixture"]
fn local_namespace_smoke() {
    let script = std::env::var("FTTR_LOCAL_DNS_CLIENT").unwrap();
    assert_ne!(
        std::fs::read_link("/proc/self/ns/net").unwrap(),
        std::fs::read_link("/proc/1/ns/net").unwrap(),
        "run the smoke test in a dedicated network namespace"
    );
    let mut runtime = Runtime::default();
    let config = Config {
        advertise_dns: true,
        domains: BTreeSet::from(["rms.example.invalid".into()]),
    };
    let address = Ipv4Addr::new(192, 0, 2, 1);
    runtime
        .reconcile(BTreeMap::from([(address, &config)]))
        .unwrap();
    let run = |ns, mode| {
        assert!(std::process::Command::new("ip")
            .args(["netns", "exec", ns, "python3", &script, mode])
            .status()
            .unwrap()
            .success());
    };
    run("fttr-mgmt", "management");
    run("fttr-lan", "lan");
    runtime.reconcile(BTreeMap::new()).unwrap();
    assert!(!nft::tables_present(None, TABLE).unwrap().1);
    run("fttr-mgmt", "removed");
}
