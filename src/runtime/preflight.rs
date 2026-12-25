use std::ffi::CString;
use std::fs;
use std::io;
use std::mem::MaybeUninit;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use crossbeam_channel::Sender;

use crate::events::{AppEvent, LogLevel};
use crate::runtime::process::EnvConfig;
use crate::runtime::{CommandRunner, RuntimeError};

const DEFAULT_OS_RELEASE: &str = "/etc/os-release";

#[derive(Debug, Clone)]
pub struct PreflightOptions<'a> {
    pub check_root: bool,
    pub os_release_path: &'a Path,
    pub disk_paths: &'a [&'a Path],
    pub min_disk_mb: u64,
    pub events: Option<&'a Sender<AppEvent>>,
}

/// Verify that `path` exists and identifies Ubuntu (case-insensitive).
pub fn check_os_release(path: &Path) -> Result<(), RuntimeError> {
    let content =
        fs::read_to_string(path).map_err(|_| RuntimeError::UnsupportedOs(path.to_path_buf()))?;
    if !content.to_ascii_lowercase().contains("ubuntu") {
        return Err(RuntimeError::UnsupportedOs(path.to_path_buf()));
    }
    Ok(())
}

/// Return free space in MiB on the filesystem backing `path` using `statvfs(2)`.
pub fn free_mb(path: &Path) -> Result<u64, RuntimeError> {
    let c_path = CString::new(path.as_os_str().as_bytes()).map_err(|_| RuntimeError::Io {
        path: path.to_path_buf(),
        source: io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL byte"),
    })?;
    let mut buf = MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `c_path` is a valid NUL-terminated path and `buf` points to writable `statvfs` storage.
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), buf.as_mut_ptr()) };
    if rc != 0 {
        return Err(RuntimeError::Io {
            path: path.to_path_buf(),
            source: io::Error::last_os_error(),
        });
    }
    // SAFETY: `statvfs` returned 0, so `buf` is fully initialized.
    let stat = unsafe { buf.assume_init() };
    let block_size = if stat.f_frsize > 0 {
        u128::from(stat.f_frsize)
    } else {
        u128::from(stat.f_bsize)
    };
    let bytes = u128::from(stat.f_bavail) * block_size;
    Ok((bytes / (1024 * 1024)) as u64)
}

/// Standard preflight entry point matching v1 semantics (skipped in read-only mode).
pub fn run_preflight(
    runner: &dyn CommandRunner,
    env: &EnvConfig,
    readonly: bool,
    events: Option<&Sender<AppEvent>>,
) -> Result<(), RuntimeError> {
    if readonly {
        return Ok(());
    }
    let disk_paths = [Path::new("/"), Path::new("/var"), Path::new("/usr/local")];
    run_preflight_with_options(
        runner,
        &PreflightOptions {
            check_root: true,
            os_release_path: Path::new(DEFAULT_OS_RELEASE),
            disk_paths: &disk_paths,
            min_disk_mb: env.min_disk_mb,
            events,
        },
    )
}

/// Configurable preflight check (root, Ubuntu `/etc/os-release`, architecture notice, disk space).
pub fn run_preflight_with_options(
    runner: &dyn CommandRunner,
    opts: &PreflightOptions<'_>,
) -> Result<(), RuntimeError> {
    if opts.check_root {
        // SAFETY: `geteuid` has no preconditions and cannot fail.
        if unsafe { libc::geteuid() } != 0 {
            return Err(RuntimeError::RequiresRoot);
        }
    }
    check_os_release(opts.os_release_path)?;

    emit_step(opts.events, "Preflight checks");

    let arch = runner.dpkg_arch().unwrap_or_else(|_| "unknown".to_string());
    if matches!(arch.as_str(), "amd64" | "arm64") {
        emit_log(opts.events, LogLevel::Ok, format!("Architecture: {arch}"));
    } else {
        emit_log(
            opts.events,
            LogLevel::Warn,
            format!(
                "Architecture {arch} is untested — several modules only ship amd64/arm64 builds"
            ),
        );
    }

    if opts.min_disk_mb > 0 {
        let mut low = Vec::new();
        let mut first_free = None;
        for path in opts.disk_paths {
            if !path.is_dir() {
                continue;
            }
            if let Ok(avail) = free_mb(path) {
                if first_free.is_none() {
                    first_free = Some((path, avail));
                }
                if avail < opts.min_disk_mb {
                    low.push(format!("{} ({avail} MB)", path.display()));
                }
            }
        }
        if !low.is_empty() {
            return Err(RuntimeError::LowDiskSpace {
                min_mb: opts.min_disk_mb,
                details: low.join(" "),
            });
        }
        if let Some((path, avail)) = first_free {
            emit_log(
                opts.events,
                LogLevel::Ok,
                format!("Filesystem {} · {avail} MiB available", path.display()),
            );
        }
    }

    Ok(())
}

fn emit_step(events: Option<&Sender<AppEvent>>, message: &str) {
    if let Some(tx) = events {
        let _ = tx.send(AppEvent::Step {
            module: None,
            message: message.to_string(),
        });
    }
}

fn emit_log(events: Option<&Sender<AppEvent>>, level: LogLevel, message: String) {
    if let Some(tx) = events {
        let _ = tx.send(AppEvent::LogLine {
            module: None,
            level,
            message,
        });
    }
}
