// Copyright 2026 Lazuli Kao / openwrt-fttr contributors
// SPDX-License-Identifier: Apache-2.0

//! Read-only ZWRT probe helpers and native-service exclusion checks.

use std::{fs, io, path::Path};

pub(crate) fn proc_comm_conflicts(comm: &str) -> bool {
    comm.trim() == "zte-fttrd"
}

/// Detect the native ZWRT daemon through peers. Never signals or modifies it.
///
/// Failure to read `proc_root` is an error, not "no service": the exclusion
/// gate must fail closed before any hardware node is opened.
pub(crate) fn native_service_active(proc_root: &Path) -> io::Result<bool> {
    let entries = fs::read_dir(proc_root)?;
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        match fs::read_to_string(entry.path().join("comm")) {
            Ok(comm) => {
                if proc_comm_conflicts(&comm) {
                    return Ok(true);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // The process exited between readdir and reading its comm.
            }
            Err(error) => return Err(error),
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_service_detection_is_read_only_and_checks_comm() {
        let root = std::env::temp_dir().join(format!("fttr-zwrt-proc-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("101")).unwrap();
        fs::create_dir_all(root.join("202")).unwrap();
        fs::create_dir_all(root.join("not-a-pid")).unwrap();
        fs::write(root.join("not-a-pid/comm"), "zte-fttrd\n").unwrap();
        fs::write(root.join("101/comm"), "fttrd\n").unwrap();
        assert!(!native_service_active(&root).unwrap());

        fs::write(root.join("101/comm"), "zte-fttrd\n").unwrap();
        assert!(native_service_active(&root).unwrap());
        assert!(proc_comm_conflicts("zte-fttrd\r\n"));
        let _ = fs::remove_dir_all(&root);
        assert!(
            native_service_active(Path::new("/tmp/fttr-zwrt-missing-proc-root-never-exists"))
                .is_err()
        );
    }

    #[test]
    fn native_service_detection_fails_closed_on_unreadable_comm() {
        let root =
            std::env::temp_dir().join(format!("fttr-zwrt-proc-error-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("303/comm")).unwrap();
        assert!(native_service_active(&root).is_err());
        let _ = fs::remove_dir_all(&root);
    }
}
