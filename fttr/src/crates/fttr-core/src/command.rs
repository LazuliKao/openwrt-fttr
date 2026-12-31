//! Bounded process execution for platform workers and reconcilers.
use std::{
    io::{self, Read, Write},
    os::fd::AsRawFd,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

/// Maximum bytes read from synchronous command output to prevent memory blowup.
const MAX_SYNC_OUTPUT_BYTES: u64 = 65536;

/// Bounded synchronous process execution with timeout and output limit.
/// Drain a nonblocking pipe while the child runs, including after it exits.
pub fn run_sync(program: &str, args: &[&str], timeout: Duration) -> io::Result<String> {
    run_sync_inner(program, args, None, timeout)
}

/// Bounded synchronous process execution feeding `stdin_data` before waiting.
#[cfg_attr(
    not(any(
        feature = "platform-h3c-hm2004-du",
        feature = "platform-fiberhome-an4475-g2",
        feature = "platform-tianyi-tyfza1",
        feature = "platform-zte-zx279201"
    )),
    allow(dead_code)
)]
pub fn run_sync_with_stdin(
    program: &str,
    args: &[&str],
    stdin_data: &[u8],
    timeout: Duration,
) -> io::Result<String> {
    run_sync_inner(program, args, Some(stdin_data), timeout)
}

/// Execute `ip` link commands via `ip -batch -` in chunks, falling back per command on failure.
#[cfg_attr(
    not(any(
        feature = "platform-h3c-hm2004-du",
        feature = "platform-fiberhome-an4475-g2",
        feature = "platform-tianyi-tyfza1",
        feature = "platform-zte-zx279201"
    )),
    allow(dead_code)
)]
pub fn run_ip_batch(commands: &[String], timeout: Duration) -> io::Result<()> {
    const CHUNK: usize = 64;
    for chunk in commands.chunks(CHUNK) {
        let mut payload = String::new();
        for cmd in chunk {
            payload.push_str(cmd);
            payload.push('\n');
        }
        if run_sync_with_stdin("ip", &["-batch", "-"], payload.as_bytes(), timeout).is_ok() {
            continue;
        }
        for cmd in chunk {
            let parts: Vec<&str> = cmd.split_whitespace().collect();
            run_sync("ip", &parts, timeout).map(|_| ())?;
        }
    }
    Ok(())
}

fn run_sync_inner(
    program: &str,
    args: &[&str],
    stdin_data: Option<&[u8]>,
    timeout: Duration,
) -> io::Result<String> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(if stdin_data.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd.spawn()?;

    let mut exit_status = None;
    let result = (|| {
        if let Some(input) = stdin_data {
            if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(input)?;
            }
        }
        let mut stdout = child.stdout.take().unwrap();
        let fd = stdout.as_raw_fd();
        // SAFETY: stdout owns a live pipe descriptor throughout these calls.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let deadline = Instant::now() + timeout;
        let mut bytes = Vec::new();
        let mut buffer = [0; 4096];
        let mut eof = false;
        loop {
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("{program} timed out after {timeout:?}"),
                ));
            }
            if !eof {
                match stdout.read(&mut buffer) {
                    Ok(0) => eof = true,
                    Ok(n) => {
                        bytes.extend_from_slice(&buffer[..n]);
                        if bytes.len() as u64 > MAX_SYNC_OUTPUT_BYTES {
                            return Err(io::Error::other("command exceeds output limit"));
                        }
                        continue;
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => (),
                    Err(error) => return Err(error),
                }
            }
            if exit_status.is_none() {
                match child.try_wait() {
                    Ok(Some(status)) => exit_status = Some(status),
                    Ok(None) => (),
                    Err(e) => return Err(e),
                }
            }
            if let Some(status) = exit_status {
                if !status.success() {
                    return Err(io::Error::other(format!("{program}: exited with {status}")));
                }
                if eof {
                    return String::from_utf8(bytes).map_err(io::Error::other);
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    })();
    if result.is_err() {
        let _ = child.kill();
    }
    if exit_status.is_none() {
        match child.wait() {
            Ok(_) => (),
            Err(e) if e.raw_os_error() == Some(libc::ECHILD) => (),
            Err(e) => return Err(e),
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_rejects_unavailable_exit_status() {
        const ISOLATED: &str = "FTTR_TEST_IGNORED_SIGCHLD";
        if std::env::var_os(ISOLATED).is_some() {
            // SAFETY: this branch runs only in a dedicated test subprocess.
            // Ignoring SIGCHLD automatically reaps children on Linux.
            assert_ne!(
                unsafe { libc::signal(libc::SIGCHLD, libc::SIG_IGN) },
                libc::SIG_ERR
            );
            let error = run_sync("sh", &["-c", "exit 7"], Duration::from_secs(2)).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(libc::ECHILD));
            return;
        }

        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "command::tests::sync_rejects_unavailable_exit_status",
            ])
            .env(ISOLATED, "1")
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn sync_drains_pipe_and_rejects_truncation() {
        let output = run_sync(
            "head",
            &["-c", "60000", "/dev/zero"],
            Duration::from_secs(2),
        )
        .unwrap();
        assert_eq!(output.len(), 60000);
        let error = run_sync(
            "head",
            &["-c", "65537", "/dev/zero"],
            Duration::from_secs(2),
        )
        .unwrap_err();
        assert!(error.to_string().contains("output limit"));
    }

    #[test]
    fn sync_bounds_quiet_and_inherited_pipe_hangs() {
        for args in [&["-c", "exec sleep 2"][..], &["-c", "sleep 2 & exit 0"][..]] {
            let start = Instant::now();
            let error = run_sync("sh", args, Duration::from_millis(100)).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::TimedOut);
            assert!(start.elapsed() < Duration::from_secs(1));
        }
        assert!(run_sync("sh", &["-c", "exit 1"], Duration::from_secs(1)).is_err());
    }
}
