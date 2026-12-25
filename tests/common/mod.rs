//! Shared cross-platform test helpers for `ai-dock` E2E suites.

use std::fs;
use std::path::{Path, PathBuf};

/// Writes a cross-platform mock executable into `dir` under `base_name`.
///
/// On Unix this creates `<dir>/<base_name>` with `0o755` permissions.
/// On Windows this creates `<dir>/<base_name>.cmd`.
pub(crate) fn write_mock_executable(
    dir: &Path,
    base_name: &str,
    unix_body: &str,
    windows_body: &str,
) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = windows_body;
        let path = dir.join(base_name);
        let script = format!("#!/bin/sh\n{unix_body}\n");
        fs::write(&path, script).expect("write unix mock script");
        let mut perms = fs::metadata(&path)
            .expect("stat unix mock script")
            .permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).expect("chmod +x unix mock script");
        path
    }
    #[cfg(windows)]
    {
        let _ = unix_body;
        let path = dir.join(format!("{base_name}.cmd"));
        let script = format!("@echo off\r\n{windows_body}\r\n");
        fs::write(&path, script.replace('\n', "\r\n"))
            .expect("write windows mock cmd");
        path
    }
}
