//! Tianyi TYFZA1 hardware owner, Cane 2.5G FPGA lifecycle, and 16-slot OLT poller.
use super::{
    diagnostics,
    fpga::{is_valid_version, CaneDevice, CaneOlt, MAX_SLOTS, STATUS_ASIC, STATUS_DONE},
    omci::{OmciHub, OmciQueues},
    optical, vport, RESOURCES,
};
use crate::{
    controller::{
        ipc_server, lifetime,
        optical_owner::{OpticalActor, OpticalBackend, OpticalClient, OpticalCommand},
        service,
        ubus_mib::UBUS_ERROR_INTERNAL,
    },
    ipc::{self, SubDevice},
    platform::{
        context::{ChannelGuard, ManagementLease, PlatformContext},
        openwrt::network,
    },
    pon_engine::{
        omci::wire::BaselineFrame,
        ploam::{OnuState, PloamFrame},
        PonEngine,
    },
};
use fttr_api::{
    DataPathOffloadStatus, DataPathStatus, FpgaDiagnosticRequest, FpgaSnapshot,
    MeasurementEvidence, Measurements, OpticalState, OpticalTransceiverStatus, StatusReply,
    SyncStatusReply,
};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::net::UnixStream,
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering},
        mpsc, Arc, Mutex, OnceLock,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const BITSTREAM_FILE_CANDIDATES: &[&str] = &[
    "/lib/firmware/cane-top.bin",
    "/lib/firmware/FTTR_TOP.sbit",
    "/root/top.bin",
];
const FACTORY_FPGA_OFFSET: u64 = 0x10000;
const FACTORY_FPGA_MAX_BYTES: u64 = 0x7e0000;
const SQFSCAT_STDERR_CAP: u64 = 4096;
const SQFSCAT_CANDIDATES: &[(&str, &[&str])] = &[
    ("sqfscat", &["-da", "4", "-fr", "4"]),
    ("/usr/sbin/sqfscat", &["-da", "4", "-fr", "4"]),
    ("/usr/bin/sqfscat", &["-da", "4", "-fr", "4"]),
    ("unsquashfs", &["-cat", "-da", "4", "-fr", "4"]),
    ("/usr/sbin/unsquashfs", &["-cat", "-da", "4", "-fr", "4"]),
    ("/usr/bin/unsquashfs", &["-cat", "-da", "4", "-fr", "4"]),
];
const STATUS_SAMPLE_ACTIVE_INTERVAL: Duration = Duration::from_secs(2);
const STATUS_SAMPLE_IDLE_INTERVAL: Duration = Duration::from_secs(5);
const STATUS_MAX_AGE: Duration = Duration::from_secs(12);
const SLOT_POLL_INTERVAL: Duration = Duration::from_millis(500);
const DDM_SAMPLE_INTERVAL: Duration = Duration::from_secs(10);
const FLOWTABLE_RECONCILE_INTERVAL: Duration = Duration::from_secs(5);
const OFFLOAD_CACHE_TTL: Duration = Duration::from_secs(3);
const LOOP_MAX_WAIT: Duration = Duration::from_millis(500);
const FULL_IDENTITY_POLL_STRIDE: u32 = 10;
const STALE_HOLD_POLL_STRIDE: u32 = 20;
const PANEL_LEDS_OFF_FLAG: &str = "/var/run/rtl9617c_leds_off";

const LED_STATE_UNKNOWN: u8 = 0;
const LED_STATE_OFF: u8 = 1;
const LED_STATE_ON: u8 = 2;

fn panel_leds_stealth_off() -> bool {
    Path::new(PANEL_LEDS_OFF_FLAG).exists()
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct LiveSlot {
    epoch: u64,
    vendor: [u8; 4],
    serial: [u8; 4],
    eqd: u32,
    raw_status: u32,
}

impl LiveSlot {
    fn serial_string(&self) -> String {
        let vendor = String::from_utf8_lossy(&self.vendor);
        format!(
            "{vendor}{:02X}{:02X}{:02X}{:02X}",
            self.serial[0], self.serial[1], self.serial[2], self.serial[3]
        )
    }
}

#[derive(Clone)]
struct PortCounters {
    at: Instant,
    epoch: u64,
    serial: String,
    tx: Option<u64>,
    rx: Option<u64>,
    tx_kbps: Option<f64>,
    rx_kbps: Option<f64>,
    measurements: Measurements,
}

#[derive(Clone, Default)]
struct StatusSample {
    at: Option<Instant>,
    tx_enabled: Option<bool>,
    ports: BTreeMap<u8, PortCounters>,
}

impl StatusSample {
    fn fresh(&self) -> bool {
        self.at.is_some_and(|at| at.elapsed() < STATUS_MAX_AGE)
    }
}

#[derive(Clone)]
struct OffloadCache {
    at: Instant,
    status: DataPathOffloadStatus,
}

struct RuntimeState {
    olt: Mutex<Option<CaneOlt<CaneDevice>>>,
    omci: Mutex<Option<OmciHub>>,
    omci_queues: OmciQueues,
    live_slots: Mutex<BTreeMap<u8, LiveSlot>>,
    next_epoch: AtomicU64,
    cleanup_pending: AtomicBool,
    last_led_state: AtomicU8,
    status: Mutex<Arc<StatusSample>>,
    offload_cache: Mutex<Option<OffloadCache>>,
}

static STATE: OnceLock<RuntimeState> = OnceLock::new();

fn runtime_state() -> &'static RuntimeState {
    STATE.get_or_init(|| RuntimeState {
        olt: Mutex::new(None),
        omci: Mutex::new(None),
        omci_queues: Arc::new(Mutex::new(BTreeMap::new())),
        live_slots: Mutex::new(BTreeMap::new()),
        next_epoch: AtomicU64::new(1),
        cleanup_pending: AtomicBool::new(false),
        last_led_state: AtomicU8::new(LED_STATE_UNKNOWN),
        status: Mutex::new(Arc::default()),
        offload_cache: Mutex::new(None),
    })
}

fn sync_fttr_led(any_o5: bool, force: bool) {
    let effective_on = any_o5 && !panel_leds_stealth_off();
    let target = if effective_on {
        LED_STATE_ON
    } else {
        LED_STATE_OFF
    };
    let state = runtime_state();
    if !force && state.last_led_state.load(Ordering::Acquire) == target {
        return;
    }
    if with_olt(|olt| olt.set_led_online(effective_on)).is_ok() {
        state.last_led_state.store(target, Ordering::Release);
    }
}

fn with_olt<T>(f: impl FnOnce(&mut CaneOlt<CaneDevice>) -> io::Result<T>) -> io::Result<T> {
    let mut guard = runtime_state()
        .olt
        .lock()
        .map_err(|_| io::Error::other("TYFZA1 OLT mutex poisoned"))?;
    let olt = guard
        .as_mut()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "TYFZA1 OLT uninitialized"))?;
    f(olt)
}

pub(super) fn with_olt_or_open<T>(
    f: impl FnOnce(&mut CaneOlt<CaneDevice>) -> io::Result<T>,
) -> io::Result<T> {
    let mut guard = runtime_state()
        .olt
        .lock()
        .map_err(|_| io::Error::other("TYFZA1 OLT mutex poisoned"))?;
    if let Some(olt) = guard.as_mut() {
        return f(olt);
    }
    drop(guard);
    let mut olt = CaneOlt::new(CaneDevice::open()?);
    f(&mut olt)
}

fn registration_mismatch() -> io::Error {
    io::Error::new(
        io::ErrorKind::NotConnected,
        "ONU registration epoch is no longer active",
    )
}

pub(super) fn open_epoch(id: u8, expected: Option<u64>) -> io::Result<u64> {
    let slots = runtime_state()
        .live_slots
        .lock()
        .map_err(|_| io::Error::other("TYFZA1 slot lock poisoned"))?;
    let slot = slots.get(&id).ok_or_else(registration_mismatch)?;
    if let Some(exp) = expected {
        if slot.epoch != exp {
            return Err(registration_mismatch());
        }
    }
    Ok(slot.epoch)
}

pub(super) fn send_omci(id: u8, epoch: Option<u64>, frame: &BaselineFrame) -> io::Result<()> {
    open_epoch(id, epoch)?;
    let guard = runtime_state()
        .omci
        .lock()
        .map_err(|_| io::Error::other("TYFZA1 OMCI hub mutex poisoned"))?;
    let hub = guard
        .as_ref()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "TYFZA1 OMCI hub inactive"))?;
    hub.send(id, frame)
}

pub(super) fn receive_omci(id: u8, epoch: Option<u64>) -> io::Result<Option<BaselineFrame>> {
    open_epoch(id, epoch)?;
    let guard = runtime_state()
        .omci
        .lock()
        .map_err(|_| io::Error::other("TYFZA1 OMCI hub mutex poisoned"))?;
    let hub = guard
        .as_ref()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "TYFZA1 OMCI hub inactive"))?;
    Ok(hub.pop_rx(id))
}

const ASSIGN_ALLOC_PLOAM_REPEATS: usize = 3;
const ASSIGN_ALLOC_SETTLE_DELAY: Duration = Duration::from_millis(5);

fn commit_business(
    modified: &mut bool,
    disarmed: &mut bool,
    configure: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    if !*modified {
        // Mark before touching hardware so a failed partial write is revoked on Drop.
        *modified = true;
        configure()?;
    }
    *disarmed = true;
    Ok(())
}

fn should_revoke_on_drop(modified: bool, disarmed: bool) -> bool {
    modified && !disarmed
}

fn configure_business_datapath(id: u8, epoch: u64) -> io::Result<()> {
    open_epoch(id, Some(epoch))?;
    let res = super::active_resources().onu(id)?;
    with_olt(|olt| {
        // Pango P2GL hardware MAC auto-transmits Assign_Alloc-ID during ranging;
        // Cane Gen2 FPGA and UMM1001M ASIC need standard G.984.3 Assign_Alloc-ID
        // (0x0A) for the slot's business Alloc-ID before enabling T-CONT 1 DBA.
        if !olt.is_pango_gen1()? {
            let frame = PloamFrame::gpon_assign_alloc_id(id, res.alloc_id, true);
            for _ in 0..ASSIGN_ALLOC_PLOAM_REPEATS {
                olt.send_ploam(&frame)?;
            }
            thread::sleep(ASSIGN_ALLOC_SETTLE_DELAY);
        }
        olt.activate_slot_dba(id)
    })
}

pub(crate) struct CaneManagementLease {
    id: u8,
    epoch: u64,
    business_modified: bool,
    disarmed: bool,
}

impl CaneManagementLease {
    pub(crate) fn open(id: u8, expected: Option<u64>) -> io::Result<Self> {
        let epoch = open_epoch(id, expected)?;
        Ok(Self {
            id,
            epoch,
            business_modified: false,
            disarmed: false,
        })
    }
}

impl ManagementLease for CaneManagementLease {
    fn set_business_grant_floor(&mut self, bytes: u16) -> io::Result<()> {
        // Mark before touching hardware so partial configuration is cleaned up.
        // A read-only management lease must not revoke persistent business.
        self.business_modified = true;
        if bytes == 0 {
            revoke_business_for_epoch(self.id, Some(self.epoch))
        } else {
            configure_business_datapath(self.id, self.epoch)
        }
    }

    fn set_management_grant_floor(&mut self, _bytes: u16) -> io::Result<()> {
        open_epoch(self.id, Some(self.epoch))?;
        Ok(())
    }

    fn disarm(&mut self) -> io::Result<()> {
        commit_business(&mut self.business_modified, &mut self.disarmed, || {
            configure_business_datapath(self.id, self.epoch)
        })
    }
}

impl Drop for CaneManagementLease {
    fn drop(&mut self) {
        if should_revoke_on_drop(self.business_modified, self.disarmed)
            && open_epoch(self.id, Some(self.epoch)).is_ok()
        {
            let _ = with_olt(|olt| olt.revoke_slot_business_dba(self.id));
        }
    }
}

pub(crate) struct CaneChannelGuard;
impl ChannelGuard for CaneChannelGuard {}

pub(crate) fn send_ploam(frame: &PloamFrame, epoch: Option<u64>) -> io::Result<()> {
    if let Some(exp) = epoch {
        open_epoch(frame.onu_id, Some(exp))?;
    }
    with_olt(|olt| olt.send_ploam(frame))
}

pub(super) fn revoke_business_for_epoch(id: u8, epoch: Option<u64>) -> io::Result<()> {
    if let Some(exp) = epoch {
        if open_epoch(id, Some(exp)).is_err() {
            return Ok(());
        }
    }
    let _ = vport::set_port_up(id, false);
    with_olt(|olt| olt.revoke_slot_business_dba(id))
}

/// Attempts to locate and stream the Cane FPGA bitstream if the FPGA is not
/// already loaded with a valid Cane version.
fn ensure_bitstream_loaded(dev: &mut CaneDevice) -> io::Result<()> {
    let st = dev.status()?;
    if (st.flags & STATUS_ASIC) != 0 {
        println!(
            "[+] UMM1001M FTTR OLT ASIC detected (id=0x{:08x}); skipping SPI FPGA bitstream upload.",
            st.fpga_version
        );
        return Ok(());
    }
    if (st.flags & STATUS_DONE) != 0 && is_valid_version(st.fpga_version) {
        println!(
            "[+] Cane FPGA already loaded (version 0x{:08x}); skipping SPI bitstream upload.",
            st.fpga_version
        );
        return Ok(());
    }

    for candidate in BITSTREAM_FILE_CANDIDATES {
        if Path::new(candidate).is_file() {
            println!("[*] Loading Cane FPGA bitstream from {candidate}...");
            let end = dev.load_bitstream_path(Path::new(candidate), false)?;
            if is_valid_version(end.fpga_version) {
                println!(
                    "[+] Cane FPGA loaded {} bytes from {candidate} (version 0x{:08x}).",
                    end.bytes_loaded, end.fpga_version
                );
                return Ok(());
            }
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "Cane FPGA version invalid after loading {candidate}: 0x{:08x}",
                    end.fpga_version
                ),
            ));
        }
    }

    // Fall back to factory UBI volume (`ubi0_*` named "factory", offset 0x10000).
    // Stock Tianyi TYFZA1 stores either a SquashFS 4.0 + XZ image (`hsqs`) containing
    // `top.bin` or a raw bitstream starting at `FACTORY_FPGA_OFFSET`.
    if let Some(ubi_path) = find_ubi_volume_by_name("factory") {
        let mut file = fs::File::open(&ubi_path).map_err(|err| {
            io::Error::new(
                err.kind(),
                format!(
                    "unable to open factory UBI volume {}: {err}",
                    ubi_path.display()
                ),
            )
        })?;
        file.seek(SeekFrom::Start(FACTORY_FPGA_OFFSET))
            .map_err(|err| {
                io::Error::new(
                    err.kind(),
                    format!(
                        "unable to seek factory UBI volume {} to +0x{FACTORY_FPGA_OFFSET:x}: {err}",
                        ubi_path.display()
                    ),
                )
            })?;
        let mut superblock = [0u8; 96];
        file.read_exact(&mut superblock).map_err(|err| {
            io::Error::new(
                err.kind(),
                format!(
                    "unable to read factory UBI volume {} at +0x{FACTORY_FPGA_OFFSET:x}: {err}",
                    ubi_path.display()
                ),
            )
        })?;
        if let Some(sq_bytes) = parse_squashfs_image_bytes(&superblock) {
            println!(
                "[*] Extracting Cane FPGA bitstream (top.bin) from SquashFS at {} (+0x{:x}, {} bytes)...",
                ubi_path.display(),
                FACTORY_FPGA_OFFSET,
                sq_bytes
            );
            let end = load_bitstream_from_factory_squashfs(dev, &mut file, &superblock, sq_bytes)?;
            if is_valid_version(end.fpga_version) {
                println!(
                    "[+] Cane FPGA loaded {} bytes from factory SquashFS (version 0x{:08x}).",
                    end.bytes_loaded, end.fpga_version
                );
                return Ok(());
            }
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "Cane FPGA version invalid after loading factory SquashFS: 0x{:08x}",
                    end.fpga_version
                ),
            ));
        }
        if superblock[..16].iter().any(|&b| b != 0xff && b != 0x00) {
            file.seek(SeekFrom::Start(FACTORY_FPGA_OFFSET))?;
            println!(
                "[*] Loading raw Cane FPGA bitstream from {} (+0x{:x})...",
                ubi_path.display(),
                FACTORY_FPGA_OFFSET
            );
            let mut limited = file.take(FACTORY_FPGA_MAX_BYTES);
            let end = dev.load_bitstream_from_reader(&mut limited, false)?;
            if is_valid_version(end.fpga_version) {
                println!(
                    "[+] Cane FPGA loaded {} bytes from factory UBI (version 0x{:08x}).",
                    end.bytes_loaded, end.fpga_version
                );
                return Ok(());
            }
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "Cane FPGA version invalid after loading raw factory UBI bitstream: 0x{:08x}",
                    end.fpga_version
                ),
            ));
        }
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "factory UBI volume {} (+0x{:x}) contains no SquashFS image or raw Cane FPGA bitstream; place a bitstream at /lib/firmware/cane-top.bin",
                ubi_path.display(),
                FACTORY_FPGA_OFFSET
            ),
        ));
    }

    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!(
            "Cane FPGA not loaded (flags=0x{:x}, ver=0x{:08x}): no bitstream file in {:?} and no UBI volume named \"factory\" detected",
            st.flags, st.fpga_version, BITSTREAM_FILE_CANDIDATES
        ),
    ))
}

fn parse_squashfs_image_bytes(superblock: &[u8; 96]) -> Option<u64> {
    if &superblock[..4] != b"hsqs" {
        return None;
    }
    let bytes_used = u64::from_le_bytes(superblock[40..48].try_into().ok()?);
    if !(96..=FACTORY_FPGA_MAX_BYTES).contains(&bytes_used) {
        return None;
    }
    // SquashFS 4.0 images are padded to a 4096-byte boundary.
    let padded = (bytes_used + 4095) & !4095;
    Some(padded.min(FACTORY_FPGA_MAX_BYTES))
}

struct StagedTempFile {
    path: std::path::PathBuf,
}

impl Drop for StagedTempFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn create_private_staging_file(
    dir: &Path,
    prefix: &str,
    suffix: &str,
) -> io::Result<(fs::File, StagedTempFile)> {
    use std::os::unix::fs::OpenOptionsExt;
    static STAGE_SEQ: AtomicU64 = AtomicU64::new(0);

    ipc::ensure_private_dir(dir)?;
    let pid = std::process::id();
    for _ in 0..32 {
        let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let candidate = dir.join(format!("{prefix}-{pid}-{seq}-{nanos:x}{suffix}"));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .mode(0o600)
            .open(&candidate)
        {
            Ok(file) => return Ok((file, StagedTempFile { path: candidate })),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "unable to allocate unique private staging file",
    ))
}

fn format_stderr_summary(bytes: &[u8]) -> String {
    let joined: String = String::from_utf8_lossy(bytes)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("; ");
    const MAX_CHARS: usize = 320;
    if joined.chars().count() <= MAX_CHARS {
        joined
    } else {
        let mut truncated: String = joined.chars().take(MAX_CHARS).collect();
        truncated.push_str("...");
        truncated
    }
}

fn extract_bitstream_with_candidates(
    staged_path: &Path,
    candidates: &[(&str, &[&str])],
    max_bytes: u64,
) -> io::Result<Vec<u8>> {
    use std::process::{Command, Stdio};

    let mut spawned = None;
    for &(program, args) in candidates {
        match Command::new(program)
            .args(args)
            .arg(staged_path)
            .arg("top.bin")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => {
                spawned = Some((program, child));
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => {
                return Err(io::Error::new(
                    err.kind(),
                    format!("failed spawning {program} to extract top.bin: {err}"),
                ));
            }
        }
    }

    let (program, mut child) = spawned.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "neither sqfscat nor unsquashfs was found (checked PATH, /usr/sbin, /usr/bin); install package squashfs-tools-unsquashfs or place the Cane FPGA bitstream at /lib/firmware/cane-top.bin",
        )
    })?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other(format!("{program} stdout pipe unavailable")))?;
    let stderr = child.stderr.take();

    let mut bitstream = Vec::with_capacity((max_bytes.min(4 * 1024 * 1024)) as usize);
    let mut stderr_buf = Vec::new();
    let read_res = thread::scope(|scope| {
        let stderr_reader = stderr.map(|err_pipe| {
            scope.spawn(move || {
                let mut buf = Vec::new();
                let _ = err_pipe.take(SQFSCAT_STDERR_CAP).read_to_end(&mut buf);
                buf
            })
        });
        let out_res = stdout.take(max_bytes + 1).read_to_end(&mut bitstream);
        if let Some(handle) = stderr_reader {
            if let Ok(buf) = handle.join() {
                stderr_buf = buf;
            }
        }
        out_res
    });

    let status = child.wait()?;
    read_res?;

    let stderr_summary = format_stderr_summary(&stderr_buf);
    if !status.success() {
        let detail = if stderr_summary.is_empty() {
            String::new()
        } else {
            format!(": {stderr_summary}")
        };
        return Err(io::Error::other(format!(
            "{program} failed extracting top.bin from factory SquashFS ({status}){detail}"
        )));
    }
    if bitstream.is_empty() {
        let detail = if stderr_summary.is_empty() {
            String::new()
        } else {
            format!(" ({stderr_summary})")
        };
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            format!("{program} extracted empty top.bin from factory SquashFS{detail}"),
        ));
    }
    if bitstream.len() as u64 > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("extracted top.bin exceeds maximum allowed size ({max_bytes} bytes)"),
        ));
    }
    Ok(bitstream)
}

fn load_bitstream_from_factory_squashfs(
    dev: &mut CaneDevice,
    ubi_file: &mut fs::File,
    superblock: &[u8; 96],
    sq_bytes: u64,
) -> io::Result<super::fpga::CaneFpgaLoadEnd> {
    let (mut out, staged) =
        create_private_staging_file(Path::new(ipc::RUNTIME_DIR), "cane-factory", ".sqsh")?;

    out.write_all(superblock)?;
    let mut remaining = ubi_file.take(sq_bytes.saturating_sub(superblock.len() as u64));
    io::copy(&mut remaining, &mut out)?;
    out.flush()?;
    drop(out);

    let bitstream = extract_bitstream_with_candidates(
        &staged.path,
        SQFSCAT_CANDIDATES,
        FACTORY_FPGA_MAX_BYTES,
    )?;
    let mut cursor = io::Cursor::new(&bitstream);
    dev.load_bitstream_from_reader(&mut cursor, false)
}

fn find_ubi_volume_by_name(target: &str) -> Option<std::path::PathBuf> {
    let entries = fs::read_dir("/sys/class/ubi").ok()?;
    for entry in entries.flatten() {
        let name_path = entry.path().join("name");
        if fs::read_to_string(&name_path).is_ok_and(|value| value.trim() == target) {
            let dev_name = entry.file_name();
            let dev_path = Path::new("/dev").join(dev_name);
            if dev_path.exists() {
                return Some(dev_path);
            }
        }
    }
    None
}

fn calibration_checkpoint(stopping: &AtomicBool, deadline: Instant) -> io::Result<()> {
    if stopping.load(Ordering::Acquire) {
        Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "controller is stopping",
        ))
    } else if Instant::now() >= deadline {
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "calibration programming deadline",
        ))
    } else {
        Ok(())
    }
}

const SOC_P6_FPGA_MODE_SYSFS: &str = "/sys/devices/platform/soc/4f550d000.phy/p6_fpga_mode";

fn configure_soc_p6_serdes_mode(generation: super::fpga::FpgaGeneration) -> bool {
    let mode = match generation {
        super::fpga::FpgaGeneration::PangoGen1 => "pango",
        super::fpga::FpgaGeneration::CaneGen2 | super::fpga::FpgaGeneration::Umm1001mAsic => "cane",
    };
    if Path::new(SOC_P6_FPGA_MODE_SYSFS).exists() {
        let already_set =
            fs::read_to_string(SOC_P6_FPGA_MODE_SYSFS).is_ok_and(|cur| cur.trim() == mode);
        if already_set {
            println!("[+] SoC Port 6 SerDes FPGA mode already set: {mode}.");
            return false;
        }
        match fs::write(SOC_P6_FPGA_MODE_SYSFS, format!("{mode}\n")) {
            Ok(()) => {
                println!("[+] Configured SoC Port 6 SerDes FPGA mode: {mode}.");
                return true;
            }
            Err(err) => eprintln!("[!] Failed to set {SOC_P6_FPGA_MODE_SYSFS}={mode}: {err}"),
        }
    }
    false
}

fn initialize_hardware(
    pon_engine: &Mutex<PonEngine>,
    stopping: &AtomicBool,
) -> io::Result<OpticalState> {
    if stopping.load(Ordering::Acquire) {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "stopping"));
    }

    // Publish UCI pin table before discovering any ONUs.
    if let Ok(mut engine) = pon_engine.lock() {
        let _ = engine.sync_startup_pins(&RESOURCES, None);
    }

    let mut dev = CaneDevice::open()?;
    ensure_bitstream_loaded(&mut dev)?;

    let mut olt = CaneOlt::new(dev);
    let loaded_key = super::fpga::load_fpga_ciphertext();
    let (key_words, key_src) = match loaded_key {
        Some((words, src)) => (Some(words), src),
        None => (None, "default".to_string()),
    };
    let auth = olt.authenticate_and_pre_reset_with_key(key_words, &key_src)?;
    let generation = auth.generation;
    super::fpga::set_active_generation(generation);
    if let Ok(mut engine) = pon_engine.lock() {
        engine.resources = super::active_resources();
    }
    match generation {
        super::fpga::FpgaGeneration::Umm1001mAsic => {
            println!(
                "[+] UMM1001M FTTR OLT ASIC initialized (id=0x{:08x}, chip_id={:08x?}).",
                auth.version, auth.digest
            );
        }
        super::fpga::FpgaGeneration::PangoGen1 | super::fpga::FpgaGeneration::CaneGen2 => {
            let fpga_label = if auth.pango_gen1 {
                match auth.fpga_device {
                    0 => "XILINX A7",
                    1 => "PANGO P2GL",
                    _ => "Gen1 FPGA",
                }
            } else {
                "Cane Gen2"
            };
            println!(
                "[+] {fpga_label} FPGA authenticated (ver=0x{:08x}, key={}, auth_alarm={}, chip_id={:08x?}).",
                auth.version,
                auth.ciphertext_source,
                auth.status & 1,
                auth.digest
            );
            if (auth.status & 1) != 0 {
                eprintln!(
                    "[!] FPGA auth_alarm=1 (CipherAuth:FAIL) on 0x{:08x}; this board requires its per-device HW_OLTFPGA_CIPHERTEXT (from stock ubi_Config/config_hs.xml) in factory@0x4c00, /etc/fttr/fpga_ciphertext, or UCI fttr.optical.fpga_ciphertext.",
                    auth.version
                );
            }
        }
    }

    // Synchronize the SoC Port 6 SerDes mode with the loaded FPGA generation.
    // On Cane Gen2 (or when switching Port 6 SerDes mode), take `fttr0` down
    // before reconfiguring so `bring_nni_up()` triggers a kernel Port 6 SerDes
    // + XGE6 MAC resync. On Pango Gen1 when `fttr0` is already UP in `pango`
    // mode, avoid needlessly bouncing the HSGMII link during daemon restarts.
    let nni_already_up = fs::read_to_string(format!("/sys/class/net/{}/carrier", vport::NNI_IFACE))
        .is_ok_and(|val| val.trim() == "1");
    let mode_changed = configure_soc_p6_serdes_mode(generation);
    if !auth.pango_gen1 || mode_changed || !nni_already_up {
        vport::bring_nni_down()?;
        if !auth.pango_gen1 {
            let wtg_locked = olt.init_wtg_serdes()?;
            let (pon_sts, pon_locked) = olt.init_olt_pon_serdes()?;
            if wtg_locked && pon_locked {
                println!("[+] Cane FPGA WTG & OLT PON SerDes locked (status=0x{pon_sts:08x}).");
            } else {
                eprintln!(
                    "[!] Cane FPGA SerDes APB poll incomplete (wtg_locked={wtg_locked}, pon_locked={pon_locked}, status=0x{pon_sts:08x}); continuing with bitstream-managed SerDes."
                );
            }
        }
    }

    vport::bring_nni_up(stopping)?;
    vport::ensure_nni_flowtable_offload();
    olt.init_gpon_mac_and_omci(false)?;

    let cal_deadline = Instant::now() + Duration::from_secs(60);
    let cal_blob = optical::load_factory_calibration()?;
    let chip_name = cal_blob.chip_name();
    let cal_receipt = optical::program_calibration(&mut olt, &cal_blob, || {
        calibration_checkpoint(stopping, cal_deadline)
    })?;
    println!(
        "[+] {chip_name} OLT optical calibration applied from {} ({} writes, verified={}).",
        cal_blob.source, cal_receipt.register_writes, cal_receipt.live_signature_verified
    );

    vport::prepare_ports(stopping, generation)?;

    let desired_enabled = crate::optical::load_enabled()?;
    let settings = crate::optical::settings();
    let tx_on = desired_enabled && settings.downstream_tx_enabled;
    olt.set_tx_enabled(tx_on)?;
    let init_post_tx = (|| -> io::Result<(bool, OmciHub)> {
        if let Err(err) = optical::sync_laser_tx_state(&mut olt, tx_on) {
            eprintln!("[!] Failed to sync OLT BOSA laser TX state: {err}");
        }
        let actual = olt.is_tx_enabled()?;
        if actual {
            thread::sleep(Duration::from_millis(50));
        }
        let _ = optical::read_raw_ddm(&mut olt);
        crate::controller::pon_mac::record(Ok(crate::platform::resources::PonMacReadback {
            raw: Some(u32::from(!actual)),
            tx_enabled: Some(actual),
            fec_enabled: None,
        }));
        let hub = OmciHub::start(
            vport::NNI_IFACE,
            runtime_state().omci_queues.clone(),
            generation,
        )?;
        Ok((actual, hub))
    })();
    let (actual, hub) = match init_post_tx {
        Ok(res) => res,
        Err(error) => {
            if tx_on {
                let _ = olt.set_tx_enabled(false);
                let _ = optical::sync_laser_tx_state(&mut olt, false);
            }
            return Err(error);
        }
    };

    // Publish OMCI hub and OLT handle together after all initialization succeeds.
    runtime_state()
        .last_led_state
        .store(LED_STATE_UNKNOWN, Ordering::Release);
    {
        let mut slot = runtime_state()
            .omci
            .lock()
            .map_err(|_| io::Error::other("TYFZA1 OMCI hub mutex poisoned"))?;
        *slot = Some(hub);
    }
    if let Err(error) = runtime_state()
        .olt
        .lock()
        .map_err(|_| io::Error::other("TYFZA1 OLT mutex poisoned"))
        .map(|mut slot| *slot = Some(olt))
    {
        if let Ok(mut omci_slot) = runtime_state().omci.lock() {
            *omci_slot = None;
        }
        return Err(error);
    }

    Ok(if actual {
        OpticalState::Enabled
    } else {
        OpticalState::Disabled
    })
}

struct RuntimeOptics<'a> {
    ready: bool,
    services: &'a mut service::Services,
    engine: &'a Mutex<PonEngine>,
    stopping: &'a AtomicBool,
}

impl OpticalBackend for RuntimeOptics<'_> {
    fn validate_calibration(&self) -> io::Result<()> {
        optical::load_factory_calibration().map(|_| ())
    }

    fn apply_calibration(&mut self) -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(60);
        let result = (|| -> io::Result<()> {
            let blob = optical::load_factory_calibration()?;
            calibration_checkpoint(self.stopping, deadline)?;
            with_olt(|olt| optical::write_calibration_unlock(olt, &blob))?;
            for (idx, &byte) in blob.registers.iter().enumerate() {
                calibration_checkpoint(self.stopping, deadline)?;
                with_olt(|olt| optical::write_calibration_register(olt, &blob, idx, byte))?;
            }
            thread::sleep(Duration::from_millis(50));
            calibration_checkpoint(self.stopping, deadline)?;
            let _ = optical::record_calibration_applied(&blob);
            Ok(())
        })();
        if let Err(ref error) = result {
            optical::record_calibration_error(error);
        }
        result
    }

    fn calibration_requires_disabled_tx(&self) -> bool {
        true
    }

    fn save_settings(&mut self, settings: fttr_api::OpticalSettings) -> io::Result<()> {
        crate::optical::save(settings)
    }

    fn mac_tx_allowed(&self) -> bool {
        crate::controller::pon_mac::snapshot().tx_enabled == Some(true)
    }

    fn reconcile_controls(&mut self, master_enabled: bool) -> io::Result<()> {
        let settings = crate::optical::settings();
        let target_tx = master_enabled
            && settings.enabled
            && settings.downstream_tx_enabled
            && !self.stopping.load(Ordering::Acquire);
        let result = with_olt(|olt| {
            olt.set_tx_enabled(target_tx)?;
            if let Err(err) = optical::sync_laser_tx_state(olt, target_tx) {
                eprintln!("[!] Failed to sync OLT BOSA laser TX state: {err}");
            }
            olt.is_tx_enabled()
        })
        .map(|actual| {
            thread::sleep(Duration::from_millis(20));
            let _ = with_olt(|olt| optical::read_raw_ddm(olt).map(|_| ()));
            crate::platform::resources::PonMacReadback {
                raw: Some(u32::from(!actual)),
                tx_enabled: Some(actual),
                fec_enabled: None,
            }
        });
        let err = result.as_ref().err().map(ToString::to_string);
        crate::controller::pon_mac::record(result);
        err.map_or(Ok(()), |msg| Err(io::Error::other(msg)))
    }

    fn ready(&self) -> bool {
        self.ready
    }

    fn cleanup_pending(&self) -> bool {
        runtime_state().cleanup_pending.load(Ordering::Acquire)
    }

    fn quiesce(&mut self) -> io::Result<()> {
        runtime_state()
            .cleanup_pending
            .store(true, Ordering::Release);
        let mut errors = Vec::new();
        let active_ids: Vec<u8> = runtime_state()
            .live_slots
            .lock()
            .map(|mut map| {
                let ids: Vec<u8> = map.keys().copied().collect();
                map.clear();
                ids
            })
            .unwrap_or_default();

        if let Ok(mut status) = runtime_state().status.lock() {
            *status = Arc::default();
        }
        if let Ok(mut engine) = self.engine.lock() {
            let ids: Vec<u8> = engine.active_onus.iter().map(|onu| onu.onu_id).collect();
            for id in ids {
                engine.mark_offline(id);
            }
        }
        if let Ok(hub) = runtime_state().omci.lock() {
            if let Some(hub) = hub.as_ref() {
                hub.clear_all();
            }
        }
        self.services.stop_all();
        if let Err(error) = vport::bring_all_ports_down() {
            errors.push(error.to_string());
        }
        if self.ready {
            for id in active_ids {
                if let Err(error) = with_olt(|olt| {
                    let _ = olt.send_ploam(&PloamFrame::new(id, 0x05, [0; 10]));
                    olt.deactivate_slot_dba(id)
                }) {
                    errors.push(format!("slot {id} deactivate: {error}"));
                }
            }
            sync_fttr_led(false, true);
        }
        if errors.is_empty() {
            if self.ready {
                runtime_state()
                    .cleanup_pending
                    .store(false, Ordering::Release);
            }
            Ok(())
        } else {
            Err(io::Error::other(errors.join("; ")))
        }
    }

    fn set_tx(&mut self, enabled: bool) -> io::Result<()> {
        if enabled && self.cleanup_pending() {
            return Err(io::Error::other("optical cleanup is incomplete"));
        }
        if enabled && self.stopping.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "controller is stopping",
            ));
        }
        let settings = crate::optical::settings();
        let target = enabled && settings.downstream_tx_enabled;
        let result = with_olt(|olt| {
            olt.set_tx_enabled(target)?;
            if let Err(err) = optical::sync_laser_tx_state(olt, target) {
                eprintln!("[!] Failed to sync OLT BOSA laser TX state: {err}");
            }
            olt.is_tx_enabled()
        })
        .map(|actual| {
            thread::sleep(Duration::from_millis(20));
            let _ = with_olt(|olt| optical::read_raw_ddm(olt).map(|_| ()));
            crate::platform::resources::PonMacReadback {
                raw: Some(u32::from(!actual)),
                tx_enabled: Some(actual),
                fec_enabled: None,
            }
        });
        let err = result.as_ref().err().map(ToString::to_string);
        crate::controller::pon_mac::record(result);
        err.map_or(Ok(()), |msg| Err(io::Error::other(msg)))
    }

    fn read_tx(&mut self) -> io::Result<bool> {
        with_olt(|olt| olt.is_tx_enabled())
    }

    fn desired(&self) -> io::Result<bool> {
        crate::optical::load_enabled()
    }

    fn save(&mut self, enabled: bool) -> io::Result<()> {
        crate::optical::save_enabled(enabled)
    }
}

fn poll_slots_once(
    pon_engine: &Mutex<PonEngine>,
    services: &mut service::Services,
    full_identity_refresh: bool,
    stale_hold_mask: &mut u16,
) -> io::Result<()> {
    let prev_slots: BTreeMap<u8, LiveSlot> = runtime_state()
        .live_slots
        .lock()
        .map(|map| map.clone())
        .unwrap_or_default();

    let mut observations = Vec::with_capacity(usize::from(MAX_SLOTS));
    for slot in 0..MAX_SLOTS {
        let cached = if full_identity_refresh {
            None
        } else {
            prev_slots
                .get(&slot)
                .map(|live| (live.raw_status, live.vendor, live.serial, live.eqd))
        };
        let check_hold = (*stale_hold_mask & (1u16 << slot)) != 0;
        let obs = with_olt(|olt| olt.poll_slot_with_cache(slot, cached, check_hold))?;
        observations.push(obs);
    }
    *stale_hold_mask = 0;

    let mut any_o5 = false;
    for obs in observations {
        let slot = obs.slot;
        let current = prev_slots.get(&slot);

        if obs.online_o5 && obs.has_serial() {
            any_o5 = true;
            let same_onu =
                current.is_some_and(|live| live.vendor == obs.vendor && live.serial == obs.serial);
            if !same_onu {
                if current.is_some() {
                    retire_slot(slot, pon_engine, services);
                }
                if let Err(error) = with_olt(|olt| olt.activate_slot_dba(slot)) {
                    eprintln!("[-] TYFZA1 slot {slot} DBA activation failed: {error}");
                    *stale_hold_mask |= 1u16 << slot;
                    continue;
                }
                let epoch = runtime_state().next_epoch.fetch_add(1, Ordering::Relaxed);
                let live = LiveSlot {
                    epoch,
                    vendor: obs.vendor,
                    serial: obs.serial,
                    eqd: obs.eqd,
                    raw_status: obs.raw_status,
                };
                let serial_str = live.serial_string();
                let vendor_str = String::from_utf8_lossy(&obs.vendor).into_owned();
                if let Ok(mut map) = runtime_state().live_slots.lock() {
                    map.insert(slot, live);
                }
                if let Ok(mut engine) = pon_engine.lock() {
                    if let Ok(displaced) = engine.confirm_platform_onu_with_rate(
                        slot,
                        obs.vendor,
                        obs.serial,
                        obs.eqd,
                        Some("GPON"),
                        Some(1.244),
                    ) {
                        for old in displaced {
                            if old != slot {
                                retire_slot(old, pon_engine, services);
                                *stale_hold_mask |= 1u16 << old;
                            }
                        }
                    }
                }
                println!(
                    "[+] TYFZA1 ONU slot {slot} entered O5 (EqD={}); starting service worker.",
                    obs.eqd
                );
                let _ = serial_str;
                services.start(slot, vendor_str);
            } else if current
                .is_some_and(|live| live.raw_status != obs.raw_status || live.eqd != obs.eqd)
            {
                if let Ok(mut map) = runtime_state().live_slots.lock() {
                    if let Some(live) = map.get_mut(&slot) {
                        live.raw_status = obs.raw_status;
                        live.eqd = obs.eqd;
                    }
                }
            }
        } else if current.is_some() {
            println!(
                "[*] TYFZA1 ONU slot {slot} left O5 (status=0x{:08x}).",
                obs.raw_status
            );
            retire_slot(slot, pon_engine, services);
            *stale_hold_mask |= 1u16 << slot;
        }
    }

    sync_fttr_led(any_o5, false);
    Ok(())
}

fn retire_slot(slot: u8, pon_engine: &Mutex<PonEngine>, services: &mut service::Services) {
    if let Ok(mut map) = runtime_state().live_slots.lock() {
        map.remove(&slot);
    }
    services.stop(slot);
    if let Ok(hub) = runtime_state().omci.lock() {
        if let Some(hub) = hub.as_ref() {
            hub.clear_slot(slot);
        }
    }
    let _ = vport::set_port_up(slot, false);
    if let Ok(mut engine) = pon_engine.lock() {
        engine.mark_offline(slot);
    }
    let _ = with_olt(|olt| olt.deactivate_slot_dba(slot));
    if let Ok(mut sample) = runtime_state().status.lock() {
        Arc::make_mut(&mut sample).ports.remove(&slot);
    }
}

fn read_sysfs_counter(path: &Path) -> (Option<u64>, MeasurementEvidence) {
    match fs::read_to_string(path) {
        Ok(text) => match text.trim().parse::<u64>() {
            Ok(val) => (
                Some(val),
                MeasurementEvidence::observed("Linux sysfs", "bytes", val.to_string()),
            ),
            Err(_) => (
                None,
                MeasurementEvidence::unavailable("Linux sysfs", "bytes", "counter_parse_error"),
            ),
        },
        Err(_) => (
            None,
            MeasurementEvidence::unavailable("Linux sysfs", "bytes", "interface_absent"),
        ),
    }
}

fn counter_rate_kbps(
    prev: Option<&PortCounters>,
    cur: Option<u64>,
    now: Instant,
    is_tx: bool,
) -> Option<f64> {
    let prev = prev?;
    let prev_val = if is_tx { prev.tx? } else { prev.rx? };
    let cur_val = cur?;
    let elapsed = now.checked_duration_since(prev.at)?.as_secs_f64();
    if elapsed <= 0.0 || cur_val < prev_val {
        return None;
    }
    Some(((cur_val - prev_val) as f64 * 8.0) / (elapsed * 1000.0))
}

fn parse_rtl9617c_fe_state(
    state_text: &str,
    flows_text: Option<&str>,
    l2fe_bridge_param: Option<&str>,
) -> DataPathOffloadStatus {
    let mut kv = BTreeMap::new();
    for token in state_text.split_whitespace() {
        if let Some((k, v)) = token.split_once('=') {
            kv.insert(k, v);
        }
    }
    let u = |key: &str| kv.get(key).and_then(|v| v.parse::<u64>().ok());
    let available = u("available").unwrap_or(0) != 0;
    let enabled = u("enabled").unwrap_or(0) != 0;
    let prepared = u("prepared").unwrap_or(0) != 0;
    let bridge_flows = u("bridge_flows").unwrap_or(0);
    let l2fe_bridge = l2fe_bridge_param
        .map(str::trim)
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("y") || v.eq_ignore_ascii_case("true"));
    let fttr_hw_flows = flows_text.map(|text| {
        text.lines()
            .filter(|line| line.contains(" in=fttr") || line.contains(" out=fttr"))
            .count()
    });
    DataPathOffloadStatus {
        enabled: Some(available && enabled),
        routed_enabled: Some(available && enabled && prepared),
        bridge_enabled: Some(l2fe_bridge || bridge_flows > 0),
        engine_attached: Some(available && prepared),
        engine_path: None,
        forwarding_verified: fttr_hw_flows.map(|count| count > 0),
    }
}

fn read_rtl9617c_offload_status() -> DataPathOffloadStatus {
    let state_text = fs::read_to_string("/sys/kernel/debug/4f4300000.ethernet/state")
        .or_else(|_| fs::read_to_string("/sys/bus/platform/devices/4f5500000.pon/fe"));
    let Ok(state_text) = state_text else {
        return DataPathOffloadStatus::default();
    };
    let l2fe_bridge = fs::read_to_string("/sys/module/rtl9617c_ni/parameters/l2fe_bridge").ok();
    // Avoid acquiring fe->lock to format the entire flows debugfs table when
    // state already reports zero active flows or offload disabled.
    let flows_nonzero = state_text.split_whitespace().any(|tok| {
        tok.strip_prefix("flows=")
            .and_then(|v| v.parse::<u64>().ok())
            .is_some_and(|n| n > 0)
    });
    let flows_text = if flows_nonzero {
        fs::read_to_string("/sys/kernel/debug/4f4300000.ethernet/flows").ok()
    } else {
        Some(String::new())
    };
    parse_rtl9617c_fe_state(&state_text, flows_text.as_deref(), l2fe_bridge.as_deref())
}

fn cached_rtl9617c_offload_status() -> DataPathOffloadStatus {
    if let Ok(guard) = runtime_state().offload_cache.lock() {
        if let Some(entry) = guard.as_ref() {
            if entry.at.elapsed() < OFFLOAD_CACHE_TTL {
                return entry.status.clone();
            }
        }
    }
    let status = read_rtl9617c_offload_status();
    if let Ok(mut guard) = runtime_state().offload_cache.lock() {
        *guard = Some(OffloadCache {
            at: Instant::now(),
            status: status.clone(),
        });
    }
    status
}

fn hl202_page_needed(pon_engine: &Mutex<PonEngine>) -> bool {
    if !cfg!(all(feature = "device-hl202", feature = "mqtt")) {
        return false;
    }
    let online_hl202 = pon_engine
        .lock()
        .map(|engine| {
            engine
                .active_onus
                .iter()
                .any(|onu| onu.vendor_id == *b"H3CT" || onu.model.starts_with("HL202"))
        })
        .unwrap_or(false);
    if online_hl202 {
        return true;
    }
    let snap = crate::provisioning::snapshot();
    snap.get("devices")
        .and_then(|v| v.as_array())
        .is_some_and(|devices| {
            devices.iter().any(|d| {
                d.get("omci_adapter").and_then(|v| v.as_str()) == Some("hl202")
                    || d.get("bootstrap_adapter").and_then(|v| v.as_str()) == Some("hl202-mqtt-acs")
                    || d.get("provisioning_adapter").and_then(|v| v.as_str()) == Some("hl202-mqtt")
                    || d.get("optical_sn")
                        .and_then(|v| v.as_str())
                        .is_some_and(|sn| sn.starts_with("H3CT"))
            })
        })
}

fn refresh_status_sample() -> bool {
    let tx_enabled = with_olt(|olt| olt.is_tx_enabled()).ok();
    let live: Vec<(u8, LiveSlot)> = runtime_state()
        .live_slots
        .lock()
        .map(|map| map.iter().map(|(&id, s)| (id, s.clone())).collect())
        .unwrap_or_default();
    let has_live = !live.is_empty();
    let previous = runtime_state()
        .status
        .lock()
        .map(|s| Arc::clone(&s))
        .unwrap_or_default();

    let mut ports = BTreeMap::new();
    let now = Instant::now();
    for (id, slot) in live {
        let Some(iface) = super::active_resources().interface(id) else {
            continue;
        };
        let base = Path::new("/sys/class/net").join(iface).join("statistics");
        let (tx, tx_ev) = read_sysfs_counter(&base.join("tx_bytes"));
        let (rx, rx_ev) = read_sysfs_counter(&base.join("rx_bytes"));
        let prev = previous.ports.get(&id).filter(|p| p.epoch == slot.epoch);
        let tx_kbps = counter_rate_kbps(prev, tx, now, true);
        let rx_kbps = counter_rate_kbps(prev, rx, now, false);
        let mut measurements = Measurements::new();
        measurements.insert("tx_bytes".into(), tx_ev);
        measurements.insert("rx_bytes".into(), rx_ev);
        if let Some(rate) = tx_kbps {
            measurements.insert(
                "current_tx_kbps".into(),
                MeasurementEvidence::observed("Linux sysfs delta", "kbps", format!("{rate:.2}")),
            );
        }
        if let Some(rate) = rx_kbps {
            measurements.insert(
                "current_rx_kbps".into(),
                MeasurementEvidence::observed("Linux sysfs delta", "kbps", format!("{rate:.2}")),
            );
        }
        ports.insert(
            id,
            PortCounters {
                at: now,
                epoch: slot.epoch,
                serial: slot.serial_string(),
                tx,
                rx,
                tx_kbps,
                rx_kbps,
                measurements,
            },
        );
    }

    if let Ok(mut guard) = runtime_state().status.lock() {
        *guard = Arc::new(StatusSample {
            at: Some(now),
            tx_enabled,
            ports,
        });
    }
    has_live
}

fn data_path(
    id: u8,
    serial: &str,
    inventory: Option<fttr_api::OnuOmciInventory>,
    sample: Option<&StatusSample>,
    offload: &DataPathOffloadStatus,
) -> DataPathStatus {
    let resources = super::active_resources();
    let iface = resources.interface(id).unwrap_or("unmapped").to_string();
    let res = resources.onu(id).ok();
    let vlan_id = match super::fpga::active_generation() {
        super::fpga::FpgaGeneration::PangoGen1 => Some(vport::pango_vid(id)),
        super::fpga::FpgaGeneration::Umm1001mAsic => Some(vport::outer_vid(id)),
        super::fpga::FpgaGeneration::CaneGen2 => Some(vport::INNER_CTAG_VID),
    };
    let port = sample
        .and_then(|s| s.ports.get(&id))
        .filter(|p| p.serial == serial);
    let mut measurements = port.map(|p| p.measurements.clone()).unwrap_or_default();
    if !measurements.contains_key("tx_bytes") {
        measurements.insert(
            "tx_bytes".into(),
            MeasurementEvidence::unavailable("Linux sysfs", "bytes", "sample_pending"),
        );
        measurements.insert(
            "rx_bytes".into(),
            MeasurementEvidence::unavailable("Linux sysfs", "bytes", "sample_pending"),
        );
    }
    let gem_ports = inventory
        .as_ref()
        .map(|inv| {
            inv.gem_ports
                .iter()
                .filter_map(|g| g.port_id)
                .collect::<Vec<_>>()
        })
        .filter(|ports| !ports.is_empty())
        .or_else(|| res.map(|r| vec![r.gem_id]));
    DataPathStatus {
        interface: iface,
        gem_ports,
        vlan_id,
        onu_inventory: inventory,
        tx_bytes: port.and_then(|p| p.tx),
        rx_bytes: port.and_then(|p| p.rx),
        current_tx_kbps: port.and_then(|p| p.tx_kbps),
        current_rx_kbps: port.and_then(|p| p.rx_kbps),
        olt_channel_gem: res.map(|r| r.gem_id),
        forwarding_verified: Some(port.is_some()),
        offload: offload.clone(),
        measurements,
    }
}

pub(crate) fn fpga_diagnostic_snapshot(
    request: &FpgaDiagnosticRequest,
    pon_engine: &Arc<Mutex<PonEngine>>,
    services: &service::States,
    optics: &OpticalClient,
) -> io::Result<FpgaSnapshot> {
    if !optics.hardware_ready.load(Ordering::Acquire) || optics.stopping.load(Ordering::Acquire) {
        return Err(io::Error::other(format!(
            "{} hardware unavailable",
            super::fpga::active_generation().hardware_label()
        )));
    }
    let mut snapshot = with_olt(|olt| diagnostics::read_fpga_snapshot(request, olt))?;
    if let (Ok(engine), Ok(states)) = (pon_engine.lock(), services.lock()) {
        for onu in &mut snapshot.onus {
            let active = engine
                .active_onus
                .iter()
                .any(|o| o.onu_id == onu.slot && o.state == OnuState::O5Operation);
            if active {
                onu.generation = states.get(&onu.slot).map(|s| s.generation.to_string());
            }
        }
    }
    static CLOCK: OnceLock<Instant> = OnceLock::new();
    snapshot.started_monotonic_ms =
        Some(CLOCK.get_or_init(Instant::now).elapsed().as_millis() as u64);
    static INSTANCE: OnceLock<String> = OnceLock::new();
    snapshot.daemon_instance = Some(
        INSTANCE
            .get_or_init(|| {
                format!(
                    "{}-{}",
                    std::process::id(),
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_nanos()
                )
            })
            .clone(),
    );
    Ok(snapshot)
}

pub(crate) fn status_snapshot(
    optics: &OpticalClient,
    pon_engine: &Mutex<PonEngine>,
    devices: &Mutex<Vec<SubDevice>>,
    services: &service::States,
    provisioning: SyncStatusReply,
) -> Result<StatusReply, i32> {
    let calibration = optical::info().application;
    let (measurements, measurement_evidence) = optical::snapshot_ddm_evidence();
    let devices = devices.lock().map_err(|_| UBUS_ERROR_INTERNAL)?;
    let engine = pon_engine.lock().map_err(|_| UBUS_ERROR_INTERNAL)?;
    let status = runtime_state()
        .status
        .lock()
        .map(|s| Arc::clone(&s))
        .unwrap_or_default();
    let ready = optics.hardware_ready.load(Ordering::Acquire);
    let sample = (ready && status.fresh()).then_some(status.as_ref());
    let offload = if ready && !engine.active_onus.is_empty() {
        cached_rtl9617c_offload_status()
    } else {
        DataPathOffloadStatus::default()
    };

    Ok(crate::platform::status::snapshot(
        &engine,
        services,
        (&devices, provisioning),
        crate::platform::status::Hardware {
            downstream: network::status(),
            supports_pinning: false,
            ranging_source: |_| match super::fpga::active_generation() {
                super::fpga::FpgaGeneration::PangoGen1 => {
                    "Pango P2GL 2.5G FPGA hardware auto-ranging EqD".into()
                }
                super::fpga::FpgaGeneration::CaneGen2 => {
                    "Cane 2.5G FPGA hardware auto-ranging EqD".into()
                }
                super::fpga::FpgaGeneration::Umm1001mAsic => {
                    "UMM1001M 2.5G ASIC hardware auto-ranging EqD".into()
                }
            },
            has_pon_mac_fec: false,
            onu_us_fec: BTreeMap::new(),
            data_path: &|id, serial, inventory| data_path(id, serial, inventory, sample, &offload),
            fpga_status: if ready {
                "ready".into()
            } else {
                "not_ready".into()
            },
            olt_hardware_type: Some(super::fpga::active_generation().hardware_type().into()),
            olt_hardware_label: Some(super::fpga::active_generation().hardware_label().into()),
            pon_mac: Some(crate::controller::pon_mac::snapshot()),
            optical_transceiver: OpticalTransceiverStatus {
                calibration_sha256: calibration.sha256,
                calibration_applied: calibration.applied,
                model: optical::active_chip_name().into(),
                wavelength_tx_nm: 1490,
                wavelength_rx_nm: 1310,
                phy_rate_downlink_gbps: 2.488,
                phy_rate_uplink_gbps: 1.244,
                tx_power_dbm: measurements[3],
                laser_bias_current_ma: measurements[2],
                temperature_celsius: measurements[0],
                vcc_voltage: measurements[1],
                tx_enabled: sample.and_then(|s| s.tx_enabled),
                measurements: measurement_evidence,
            },
            npu: None,
        },
    ))
}

fn ipc_handler(
    devices: Arc<Mutex<Vec<SubDevice>>>,
    pon_engine: Arc<Mutex<PonEngine>>,
    services: service::States,
    optics: OpticalClient,
) -> impl Fn(UnixStream, &str) + Send + Sync + 'static {
    move |mut stream, line| {
        if line == "BRIDGE SETUP" {
            let response = match network::setup_bridge() {
                Ok(()) => serde_json::json!({"status": "success"}),
                Err(error) => serde_json::json!({"status": "error", "error": error.to_string()}),
            };
            let _ = serde_json::to_writer(&mut stream, &response);
            let _ = stream.write_all(b"\n");
        } else if let Some(request) = line.strip_prefix("FPGA_DIAG ") {
            let result = serde_json::from_str::<FpgaDiagnosticRequest>(request)
                .map_err(io::Error::other)
                .and_then(|req| fpga_diagnostic_snapshot(&req, &pon_engine, &services, &optics));
            match result {
                Ok(snapshot) => {
                    let _ = serde_json::to_writer(&mut stream, &snapshot);
                }
                Err(error) => {
                    let _ = serde_json::to_writer(
                        &mut stream,
                        &serde_json::json!({"error": error.to_string()}),
                    );
                }
            }
            let _ = stream.write_all(b"\n");
        } else if let Some(request) = line.strip_prefix("HL202 ") {
            #[cfg(feature = "device-hl202")]
            crate::controller::hl202::start(
                stream,
                request.to_string(),
                pon_engine.clone(),
                services.clone(),
            );
            #[cfg(not(feature = "device-hl202"))]
            {
                let _ = request;
                let _ = stream.write_all(
                    b"{\"schema_version\":1,\"error\":{\"code\":\"adapter_disabled\",\"message\":\"HL202 adapter not compiled\"}}",
                );
            }
        } else if let Some(request) = line.strip_prefix("PROVISIONING ") {
            let _ = stream.write_all(crate::provisioning::control(request).as_bytes());
        } else if let Some(request) = line.strip_prefix("FEC_PM ") {
            let result = serde_json::from_str::<crate::controller::fec::Command>(request)
                .map_err(io::Error::other)
                .and_then(|command| crate::controller::fec::control(command, &services));
            let response =
                result.unwrap_or_else(|error| serde_json::json!({"error": error.to_string()}));
            let _ = serde_json::to_writer(&mut stream, &response);
            let _ = stream.write_all(b"\n");
        } else if let Some(request) = line.strip_prefix("OMCI_SNAPSHOT ") {
            let result =
                serde_json::from_str::<crate::controller::attribute_probe::Command>(request)
                    .map_err(io::Error::other)
                    .and_then(|command| {
                        crate::controller::attribute_probe::snapshot(
                            optics.platform,
                            command,
                            &services,
                            &stream,
                        )
                    });
            let response =
                result.unwrap_or_else(|error| serde_json::json!({"error": error.to_string()}));
            let _ = serde_json::to_writer(&mut stream, &response);
            let _ = stream.write_all(b"\n");
        } else if let Some(request) = line.strip_prefix("OMCI_SET_ONCE ") {
            let result =
                serde_json::from_str::<crate::controller::attribute_probe::Command>(request)
                    .map_err(io::Error::other)
                    .and_then(|command| {
                        crate::controller::attribute_probe::set_once(
                            optics.platform,
                            command,
                            &services,
                            &stream,
                        )
                    });
            let response =
                result.unwrap_or_else(|error| serde_json::json!({"error": error.to_string()}));
            let _ = serde_json::to_writer(&mut stream, &response);
            let _ = stream.write_all(b"\n");
        } else if let Some(request) = line.strip_prefix("OMCI_EVTO_RULE ") {
            let result =
                serde_json::from_str::<crate::controller::attribute_probe::EvtoRuleCommand>(
                    request,
                )
                .map_err(io::Error::other)
                .and_then(|command| {
                    crate::controller::attribute_probe::evto_rule(
                        optics.platform,
                        command,
                        &services,
                        &stream,
                    )
                });
            let response =
                result.unwrap_or_else(|error| serde_json::json!({"error": error.to_string()}));
            let _ = serde_json::to_writer(&mut stream, &response);
            let _ = stream.write_all(b"\n");
        } else if let Some(request) = line.strip_prefix("OMCI_ATTRIBUTE ") {
            let result =
                serde_json::from_str::<crate::controller::attribute_probe::Command>(request)
                    .map_err(io::Error::other)
                    .and_then(|command| {
                        crate::controller::attribute_probe::control(command, &services)
                    });
            let response =
                result.unwrap_or_else(|error| serde_json::json!({"error": error.to_string()}));
            let _ = serde_json::to_writer(&mut stream, &response);
            let _ = stream.write_all(b"\n");
        } else if let Some(request) = line.strip_prefix("MIB ") {
            let result = serde_json::from_str::<crate::controller::inventory::MibCommand>(request)
                .map_err(io::Error::other)
                .and_then(|command| {
                    let progress = command
                        .progress_id
                        .as_deref()
                        .map(crate::controller::inventory::MibProgressReporter::new)
                        .transpose()?;
                    crate::controller::inventory::control(
                        optics.platform,
                        command.onu_id,
                        command.tables,
                        progress,
                        &services,
                    )
                });
            match result {
                Ok(report) => {
                    let _ = serde_json::to_writer(&mut stream, &report);
                }
                Err(error) => {
                    let _ = serde_json::to_writer(
                        &mut stream,
                        &serde_json::json!({"schema_version": 1, "error": {"code": format!("{:?}", error.kind()), "message": error.to_string()}}),
                    );
                }
            }
            let _ = stream.write_all(b"\n");
        } else if let Some(_request) = line.strip_prefix("ACS ") {
            #[cfg(feature = "acs")]
            let response = crate::acs::control(_request);
            #[cfg(not(feature = "acs"))]
            let response =
                "{\"error\":\"ACS adapter not compiled (enable Cargo feature acs)\"}".to_string();
            let _ = stream.write_all(response.as_bytes());
        } else if line == "CAPABILITIES" {
            let _ = writeln!(stream, "{}", crate::capabilities::json());
        } else if line == "STATUS" {
            let reply = serde_json::from_value(crate::provisioning::snapshot())
                .map_err(|_| UBUS_ERROR_INTERNAL)
                .and_then(|provisioning| {
                    status_snapshot(&optics, &pon_engine, &devices, &services, provisioning)
                });
            match reply {
                Ok(status) => {
                    let _ = serde_json::to_writer(&mut stream, &status);
                }
                Err(_) => {
                    let _ = serde_json::to_writer(
                        &mut stream,
                        &serde_json::json!({"status": "error", "error": "status unavailable"}),
                    );
                }
            }
            let _ = stream.write_all(b"\n");
        } else if line == "DEVICES" {
            let list = devices.lock().map(|d| d.clone()).unwrap_or_default();
            let _ = serde_json::to_writer(
                &mut stream,
                &serde_json::json!({"status": "success", "devices": list}),
            );
            let _ = stream.write_all(b"\n");
        } else if let Some(cmd) = line.strip_prefix("OPTICAL ") {
            let req = match cmd.trim() {
                "ON" => Ok(OpticalCommand::On),
                "OFF" => Ok(OpticalCommand::Off),
                "STATUS" => Ok(OpticalCommand::Status),
                "RELOAD" => Ok(OpticalCommand::Reload),
                "REINITIALIZE" => Ok(OpticalCommand::Reinitialize),
                "SHUTDOWN" => Ok(OpticalCommand::Shutdown),
                other => Err(format!("unknown optical command: {other}")),
            };
            match req {
                Ok(cmd) => match optics.request(cmd) {
                    Ok(reply) => {
                        let _ = serde_json::to_writer(&mut stream, &reply);
                    }
                    Err(e) => {
                        let _ = serde_json::to_writer(
                            &mut stream,
                            &serde_json::json!({"status": "error", "error": e.to_string()}),
                        );
                    }
                },
                Err(msg) => {
                    let _ = serde_json::to_writer(
                        &mut stream,
                        &serde_json::json!({"status": "error", "error": msg}),
                    );
                }
            }
            let _ = stream.write_all(b"\n");
        } else {
            let _ = serde_json::to_writer(
                &mut stream,
                &serde_json::json!({"status": "error", "error": "unsupported IPC command"}),
            );
            let _ = stream.write_all(b"\n");
        }
    }
}

pub fn run(platform: PlatformContext) {
    crate::runtime::block_on(run_async(platform));
}

async fn run_async(platform: PlatformContext) {
    println!("[*] Starting Tianyi TYFZA1 FTTR Master Controller Daemon (Rust fttrd)...");
    let _owner = crate::optical::claim_owner().unwrap_or_else(|error| {
        eprintln!("[-] Optical ownership failed: {error}");
        std::process::exit(1);
    });
    let lifetime = tokio::select! {
        result = lifetime::Lifetime::start() => result.unwrap_or_else(|error| {
            eprintln!("[-] MQTT startup failed: {error}");
            std::process::exit(1);
        }),
        _ = crate::runtime::termination() => return,
    };
    #[cfg(feature = "acs")]
    crate::acs::start_from_env();

    let _ = ipc::ensure_private_dir(Path::new(ipc::SUBDEV_DIR));
    let devices: Arc<Mutex<Vec<SubDevice>>> = Arc::new(Mutex::new(Vec::new()));
    let pon_engine = Arc::new(Mutex::new(PonEngine::new(platform.resources())));
    service::init_pon_engine(pon_engine.clone());
    crate::provisioning::start(pon_engine.clone());
    let _ = crate::capabilities::set_runtime_menu_page("hl202", hl202_page_needed(&pon_engine));

    let hardware_ready = Arc::new(AtomicBool::new(false));
    let stopping = Arc::new(AtomicBool::new(false));
    network::start(
        network::PortActivation::OpticalGate,
        &RESOURCES,
        vport::is_downstream_port,
        hardware_ready.clone(),
        stopping.clone(),
    );

    let (optical_requests, optical_receiver) = mpsc::sync_channel(2);
    let shutdown_client = OpticalClient {
        platform,
        requests: optical_requests.clone(),
        hardware_ready: hardware_ready.clone(),
        stopping: stopping.clone(),
    };
    let service_states: service::States = Arc::new(Mutex::new(BTreeMap::new()));

    match ipc::create_socket_listener() {
        Ok(listener) => {
            ipc_server::start(
                listener,
                ipc_handler(
                    devices.clone(),
                    pon_engine.clone(),
                    service_states.clone(),
                    OpticalClient {
                        platform,
                        requests: optical_requests.clone(),
                        hardware_ready: hardware_ready.clone(),
                        stopping: stopping.clone(),
                    },
                ),
            );
            println!("[+] IPC socket server listening on {}", ipc::SOCKET_PATH);
        }
        Err(error) => {
            eprintln!("[-] IPC socket listener unavailable: {error}");
            std::process::exit(1);
        }
    }

    let _ubus_thread = super::ubus::start(
        OpticalClient {
            platform,
            requests: optical_requests.clone(),
            hardware_ready: hardware_ready.clone(),
            stopping: stopping.clone(),
        },
        devices.clone(),
        pon_engine.clone(),
        service_states.clone(),
        stopping.clone(),
    );

    let pon_engine_loop = pon_engine.clone();
    let states_loop = service_states.clone();
    let stopping_loop = stopping.clone();
    let ready_loop = hardware_ready.clone();
    let (fault_sender, fault_receiver) = tokio::sync::oneshot::channel::<String>();
    let mut fault_sender = Some(fault_sender);

    let cane_thread = thread::Builder::new()
        .name("tyfza1-cane-loop".into())
        .stack_size(256 * 1024)
        .spawn(move || {
            const INIT_ATTEMPTS: u32 = 3;
            let mut initial = initialize_hardware(&pon_engine_loop, &stopping_loop);
            for attempt in 1..INIT_ATTEMPTS {
                if initial.is_ok() || stopping_loop.load(Ordering::Acquire) {
                    break;
                }
                if let Err(error) = &initial {
                    eprintln!(
                        "[-] Cane FPGA init failed (retry {attempt}/{}): {error}",
                        INIT_ATTEMPTS - 1
                    );
                }
                let deadline = Instant::now() + Duration::from_secs(u64::from(2 * attempt));
                while Instant::now() < deadline && !stopping_loop.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(100));
                }
                initial = initialize_hardware(&pon_engine_loop, &stopping_loop);
            }

            let (ready, state) = match initial {
                Ok(state) => (true, state),
                Err(error) => {
                    if !stopping_loop.load(Ordering::Acquire) {
                        if let Some(sender) = fault_sender.take() {
                            let _ = sender.send(format!(
                                "TYFZA1 Cane FPGA initialization failed permanently: {error}"
                            ));
                        }
                    }
                    (false, OpticalState::Unknown)
                }
            };
            ready_loop.store(ready, Ordering::Release);

            let mut services = service::Services::new(platform, states_loop);
            let mut optics = OpticalActor { state };
            let mut next_status_sample = Instant::now();
            let mut next_ddm_sample = Instant::now();
            let mut next_flowtable_check = Instant::now();
            let mut next_slot_poll = Instant::now();
            let mut poll_failures = 0u8;
            let mut poll_tick = 0u32;
            let mut stale_hold_mask = u16::MAX;

            while ready_loop.load(Ordering::Acquire) && !stopping_loop.load(Ordering::Acquire) {
                {
                    let mut backend = RuntimeOptics {
                        ready: ready_loop.load(Ordering::Acquire),
                        services: &mut services,
                        engine: &pon_engine_loop,
                        stopping: &stopping_loop,
                    };
                    for request in optical_receiver.try_iter().take(2) {
                        let response = optics.dispatch(&request, &mut backend, &stopping_loop);
                        let _ = request.reply.send(response);
                    }
                }
                if stopping_loop.load(Ordering::Acquire) {
                    break;
                }

                services.refresh_auth();

                let now = Instant::now();
                if now >= next_flowtable_check {
                    vport::reconcile_nni_flowtable_offload();
                    let _ = crate::capabilities::set_runtime_menu_page(
                        "hl202",
                        hl202_page_needed(&pon_engine_loop),
                    );
                    next_flowtable_check = Instant::now() + FLOWTABLE_RECONCILE_INTERVAL;
                }

                if Instant::now() >= next_ddm_sample {
                    let _ = with_olt(|olt| optical::read_raw_ddm(olt).map(|_| ()));
                    next_ddm_sample = Instant::now() + DDM_SAMPLE_INTERVAL;
                }

                if Instant::now() >= next_status_sample {
                    let has_live = refresh_status_sample();
                    let interval = if has_live {
                        STATUS_SAMPLE_ACTIVE_INTERVAL
                    } else {
                        STATUS_SAMPLE_IDLE_INTERVAL
                    };
                    next_status_sample = Instant::now() + interval;
                }

                if optics.state == OpticalState::Enabled && Instant::now() >= next_slot_poll {
                    let full_identity_refresh = poll_tick % FULL_IDENTITY_POLL_STRIDE == 0;
                    if poll_tick % STALE_HOLD_POLL_STRIDE == 0 {
                        stale_hold_mask = u16::MAX;
                    }
                    poll_tick = poll_tick.wrapping_add(1);
                    match poll_slots_once(
                        &pon_engine_loop,
                        &mut services,
                        full_identity_refresh,
                        &mut stale_hold_mask,
                    ) {
                        Ok(()) => poll_failures = 0,
                        Err(error) => {
                            poll_failures += 1;
                            eprintln!("[-] TYFZA1 slot poll error ({poll_failures}/5): {error}");
                            if poll_failures >= 5 {
                                ready_loop.store(false, Ordering::Release);
                                if let Some(sender) = fault_sender.take() {
                                    let _ = sender.send(format!("Cane FPGA polling lost: {error}"));
                                }
                                break;
                            }
                        }
                    }
                    next_slot_poll = Instant::now() + SLOT_POLL_INTERVAL;
                }

                let now = Instant::now();
                let mut next_deadline = next_status_sample
                    .min(next_ddm_sample)
                    .min(next_flowtable_check);
                if optics.state == OpticalState::Enabled {
                    next_deadline = next_deadline.min(next_slot_poll);
                }
                let wait = next_deadline
                    .saturating_duration_since(now)
                    .min(LOOP_MAX_WAIT);
                if !wait.is_zero() {
                    if let Ok(request) = optical_receiver.recv_timeout(wait) {
                        let mut backend = RuntimeOptics {
                            ready: ready_loop.load(Ordering::Acquire),
                            services: &mut services,
                            engine: &pon_engine_loop,
                            stopping: &stopping_loop,
                        };
                        let response = optics.dispatch(&request, &mut backend, &stopping_loop);
                        let _ = request.reply.send(response);
                    }
                }
            }

            // Drain any pending Shutdown request cleanly before exiting.
            {
                let mut backend = RuntimeOptics {
                    ready: ready_loop.load(Ordering::Acquire),
                    services: &mut services,
                    engine: &pon_engine_loop,
                    stopping: &stopping_loop,
                };
                let mut handled_shutdown = false;
                for request in optical_receiver.try_iter() {
                    handled_shutdown |= matches!(request.command, OpticalCommand::Shutdown);
                    let response = optics.dispatch(&request, &mut backend, &stopping_loop);
                    let _ = request.reply.send(response);
                }
                // Bounded drain: main thread may send OpticalCommand::Shutdown right as
                // `stopping` flips; wait briefly so it receives a clean confirmation
                // without double-quiescing the optical backend.
                let drain_deadline = Instant::now() + Duration::from_millis(500);
                while !handled_shutdown && Instant::now() < drain_deadline {
                    match optical_receiver.recv_timeout(Duration::from_millis(50)) {
                        Ok(request) => {
                            handled_shutdown |= matches!(request.command, OpticalCommand::Shutdown);
                            let response = optics.dispatch(&request, &mut backend, &stopping_loop);
                            let _ = request.reply.send(response);
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
                if !handled_shutdown {
                    let _ = backend.quiesce();
                    let _ = backend.set_tx(false);
                }
            }
            if let Ok(mut hub) = runtime_state().omci.lock() {
                *hub = None;
            }
            if let Ok(mut olt) = runtime_state().olt.lock() {
                *olt = None;
            }
        })
        .expect("spawn TYFZA1 Cane runtime thread");

    let mut exit_code = 0;
    tokio::select! {
        result = lifetime.wait(devices.clone()) => {
            eprintln!("[-] Controller supervision stopped: {result:?}");
            exit_code = 1;
        }
        _ = crate::runtime::termination() => {
            println!("[*] Termination signal received; shutting down Tianyi TYFZA1 FTTR controller...");
        }
        result = fault_receiver => {
            match result {
                Ok(fault) => eprintln!("[-] {fault}"),
                Err(_) => eprintln!("[-] TYFZA1 Cane runtime thread exited unexpectedly"),
            }
            exit_code = 1;
        }
    }

    stopping.store(true, Ordering::Release);
    network::wake();
    crate::runtime::request_stop();
    let optical =
        crate::runtime::spawn_blocking(move || shutdown_client.request(OpticalCommand::Shutdown));
    let (optical, ()) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(4), optical),
        crate::runtime::shutdown(),
    );
    match optical {
        Ok(Ok(Ok(_))) => (),
        result => eprintln!("[-] Optical shutdown not confirmed: {result:?}"),
    }
    let join_handle = crate::runtime::spawn_blocking(move || cane_thread.join());
    match tokio::time::timeout(Duration::from_secs(4), join_handle).await {
        Ok(Ok(Ok(()))) => (),
        result => eprintln!("[-] TYFZA1 Cane runtime thread did not join cleanly: {result:?}"),
    }
    crate::controller::mqtt_bridge::shutdown();
    crate::controller::acs_bridge::shutdown();
    #[cfg(feature = "smartlink")]
    crate::smartlink::service::stop_runtime();
    #[cfg(feature = "acs")]
    crate::acs::shutdown();
    if exit_code == 0 && !crate::runtime::is_restart_shutdown() {
        if let Err(error) = vport::remove_ports() {
            eprintln!("[-] Shutdown VPORT removal: {error}");
        }
    }
    if exit_code != 0 {
        std::process::exit(exit_code);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rtl9617c_l3fe_offload_state_and_fttr_flows() {
        let state = "available=1 enabled=1 prepared=1 pon_attached=1 bindings=6 error=0 flows=2 hash_entries=65536 counter_slots=32 counted_flows=2 activity_flows=1 installs=10 deletes=8 rejected=0 bridge_flows=1";
        let flows = "ipv4 cookie=1 in=fttr0 out=wan hash=10 counter=1 cos=0 cos_set=0 proto=6 packets=100 bytes=12000\n";
        let status = parse_rtl9617c_fe_state(state, Some(flows), Some("N\n"));
        assert_eq!(status.enabled, Some(true));
        assert_eq!(status.routed_enabled, Some(true));
        assert_eq!(status.bridge_enabled, Some(true));
        assert_eq!(status.engine_attached, Some(true));
        assert_eq!(status.forwarding_verified, Some(true));

        let idle_state = "available=1 enabled=1 prepared=1 pon_attached=1 bindings=6 error=0 flows=0 bridge_flows=0";
        let idle = parse_rtl9617c_fe_state(idle_state, Some(""), Some("N"));
        assert_eq!(idle.enabled, Some(true));
        assert_eq!(idle.bridge_enabled, Some(false));
        assert_eq!(idle.forwarding_verified, Some(false));
    }

    #[test]
    fn private_staging_file_is_0600_unique_and_cleaned_up_on_drop() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("fttr-cane-stage-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let staged_path = {
            let (mut file, staged) =
                create_private_staging_file(&dir, "cane-factory", ".sqsh").unwrap();
            file.write_all(b"hsqs").unwrap();
            assert_eq!(
                fs::symlink_metadata(&dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                fs::symlink_metadata(&staged.path)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
            staged.path.clone()
        };
        assert!(!staged_path.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_sqfscat_reports_actionable_package_hint() {
        let missing = &[
            ("/nonexistent/sqfscat", &["-da", "4"][..]),
            ("/nonexistent/unsquashfs", &["-cat"][..]),
        ];
        let err = extract_bitstream_with_candidates(Path::new("/tmp/dummy.sqsh"), missing, 1024)
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        let msg = err.to_string();
        assert!(msg.contains("squashfs-tools-unsquashfs"), "{msg}");
        assert!(msg.contains("/lib/firmware/cane-top.bin"), "{msg}");
    }

    #[test]
    fn sqfscat_fallback_succeeds_and_failure_surfaces_stderr() {
        let fallback = &[
            ("/nonexistent/sqfscat", &[][..]),
            ("/bin/sh", &["-c", "printf 'CANE'", "--"][..]),
        ];
        let data = extract_bitstream_with_candidates(Path::new("/tmp/dummy.sqsh"), fallback, 1024)
            .unwrap();
        assert_eq!(data, b"CANE");

        let failing = &[(
            "/bin/sh",
            &[
                "-c",
                "echo 'top.bin: not found in archive' >&2; exit 1",
                "--",
            ][..],
        )];
        let err = extract_bitstream_with_candidates(Path::new("/tmp/dummy.sqsh"), failing, 1024)
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("top.bin: not found in archive"), "{msg}");
    }

    #[test]
    fn read_only_lease_does_not_revoke_business_on_drop() {
        assert!(!should_revoke_on_drop(false, false));
        assert!(should_revoke_on_drop(true, false));
        assert!(!should_revoke_on_drop(true, true));
    }

    #[test]
    fn disarm_commits_business_once_and_prevents_drop_revocation() {
        let (mut modified, mut disarmed) = (false, false);
        let mut calls = 0usize;
        commit_business(&mut modified, &mut disarmed, || {
            calls += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(calls, 1);
        assert!(modified);
        assert!(disarmed);
        assert!(!should_revoke_on_drop(modified, disarmed));
    }

    #[test]
    fn failed_business_commit_stays_armed_for_drop_cleanup() {
        let (mut modified, mut disarmed) = (false, false);
        let error = commit_business(&mut modified, &mut disarmed, || {
            Err(io::Error::other("injected write failure"))
        });
        assert!(error.is_err());
        assert!(modified);
        assert!(!disarmed);
        assert!(should_revoke_on_drop(modified, disarmed));
    }

    #[test]
    fn already_modified_business_disarms_without_reconfiguration() {
        let (mut modified, mut disarmed) = (true, false);
        commit_business(&mut modified, &mut disarmed, || {
            panic!("unexpected reconfiguration")
        })
        .unwrap();
        assert!(disarmed);
        assert!(!should_revoke_on_drop(modified, disarmed));
    }
}
