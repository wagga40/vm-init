use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crossbeam_channel::Sender;
use tempfile::NamedTempFile;

use crate::cli::ProgressMode;
use crate::config::accounts::TargetAccount;
use crate::config::ModuleId;
use crate::events::AppEvent;
use crate::reconcile::CmdOutput;
use crate::runtime::process::{command_label, run_command_supervised, Cancellation, EnvConfig};
use crate::runtime::redact::Redactor;
use crate::runtime::RuntimeError;

pub const XDG_ENV_VARS: [&str; 5] = [
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
    "XDG_RUNTIME_DIR",
];

const MAX_SYMLINK_DEPTH: usize = 40;
const CMP_BUF_LEN: usize = 8192;

/// Safely write stdin to `dest` as the current (already privilege-dropped) account.
/// Rejects directory targets, resolves symlinks so writes never replace a symlink or escape
/// directory permissions, creates `<dest>.vm-init.bak` when replacing different content,
/// and atomically renames a `0644` temp file from the target's parent directory.
pub fn internal_write_user_file(dest: &Path, mut stdin: impl Read) -> Result<(), RuntimeError> {
    if dest.as_os_str().is_empty() || dest.to_string_lossy().ends_with('/') {
        return Err(RuntimeError::ExpectedFile(dest.to_path_buf()));
    }

    let effective_dest = resolve_target_path(dest)?;
    let parent = effective_dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    fs::create_dir_all(parent).map_err(|source| RuntimeError::Io {
        path: parent.to_path_buf(),
        source,
    })?;

    let mut tmp = NamedTempFile::new_in(parent).map_err(|source| RuntimeError::Io {
        path: parent.to_path_buf(),
        source,
    })?;
    io::copy(&mut stdin, tmp.as_file_mut()).map_err(|source| RuntimeError::Io {
        path: effective_dest.clone(),
        source,
    })?;
    tmp.as_file_mut()
        .flush()
        .map_err(|source| RuntimeError::Io {
            path: effective_dest.clone(),
            source,
        })?;
    tmp.as_file_mut()
        .seek(SeekFrom::Start(0))
        .map_err(|source| RuntimeError::Io {
            path: effective_dest.clone(),
            source,
        })?;

    match fs::symlink_metadata(&effective_dest) {
        Ok(meta) if meta.file_type().is_dir() => {
            return Err(RuntimeError::ExpectedFile(dest.to_path_buf()));
        }
        Ok(meta) if meta.file_type().is_file() => {
            if files_equal(tmp.as_file_mut(), &effective_dest)? {
                return Ok(());
            }
            let backup = PathBuf::from(format!("{}.vm-init.bak", effective_dest.display()));
            fs::copy(&effective_dest, &backup).map_err(|source| RuntimeError::Io {
                path: backup.clone(),
                source,
            })?;
            fs::set_permissions(&backup, meta.permissions()).map_err(|source| {
                RuntimeError::Io {
                    path: backup,
                    source,
                }
            })?;
        }
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(source) => {
            return Err(RuntimeError::Io {
                path: effective_dest,
                source,
            });
        }
    }

    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o644)).map_err(|source| {
        RuntimeError::Io {
            path: effective_dest.clone(),
            source,
        }
    })?;

    tmp.persist(&effective_dest)
        .map_err(|err| RuntimeError::Io {
            path: effective_dest,
            source: err.error,
        })?;
    Ok(())
}

/// Write `content` to `dest` by re-execing the current binary with `--internal-write-user-file`
/// dropped to `account.uid` / `account.gid` with `current_dir("/")` and all `XDG_*` variables removed.
pub fn write_user_file_as(
    account: &TargetAccount,
    dest: &Path,
    content: &[u8],
) -> Result<(), RuntimeError> {
    let exe = std::env::current_exe().map_err(|source| RuntimeError::Io {
        path: PathBuf::from("<current_exe>"),
        source,
    })?;
    write_user_file_as_with_exe(&exe, account, dest, content)
}

/// Variant of [`write_user_file_as`] that invokes an explicit binary path (used by tests).
pub fn write_user_file_as_with_exe(
    exe: &Path,
    account: &TargetAccount,
    dest: &Path,
    content: &[u8],
) -> Result<(), RuntimeError> {
    let mut cmd = Command::new(exe);
    cmd.arg("--internal-write-user-file")
        .arg(dest)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    apply_user_context(&mut cmd, account);

    let mut child = cmd.spawn().map_err(|source| RuntimeError::Io {
        path: exe.to_path_buf(),
        source,
    })?;
    if let Some(mut stdin) = child.stdin.take() {
        let write_res = stdin.write_all(content);
        drop(stdin);
        if let Err(source) = write_res {
            if source.kind() != ErrorKind::BrokenPipe {
                let _ = child.wait();
                return Err(RuntimeError::Io {
                    path: dest.to_path_buf(),
                    source,
                });
            }
        }
    }
    let output = child
        .wait_with_output()
        .map_err(|source| RuntimeError::Io {
            path: dest.to_path_buf(),
            source,
        })?;
    if !output.status.success() {
        return Err(RuntimeError::CommandFailed {
            command: format!("--internal-write-user-file {}", dest.display()),
            status: output.status.code().unwrap_or(1),
            message: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_as_user_cmd(
    account: &TargetAccount,
    program: &str,
    args: &[&str],
    env: &EnvConfig,
    cancel: &Cancellation,
    redactor: &Redactor,
    events: Option<&Sender<AppEvent>>,
    module: Option<ModuleId>,
    verbose: bool,
) -> Result<CmdOutput, RuntimeError> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    apply_user_context(&mut cmd, account);

    let label = command_label(program, args);
    run_command_supervised(
        &mut cmd,
        None,
        env.cmd_timeout,
        env.stop_grace,
        &label,
        module,
        verbose,
        cancel,
        redactor,
        events,
        env.progress_interval,
        ProgressMode::Off,
        || {},
    )
}

fn apply_user_context(cmd: &mut Command, account: &TargetAccount) {
    cmd.current_dir("/");
    for key in XDG_ENV_VARS {
        cmd.env_remove(key);
    }
    cmd.env("HOME", &account.home)
        .env("USER", &account.name)
        .env("LOGNAME", &account.name);

    // SAFETY: `geteuid` and `getegid` have no preconditions and cannot fail.
    let current_euid = unsafe { libc::geteuid() };
    // SAFETY: `getegid` has no preconditions and cannot fail.
    let current_egid = unsafe { libc::getegid() };

    if current_euid == 0 {
        let target_gid = account.gid;
        let target_uid = account.uid;
        // SAFETY: Runs between `fork` and `exec` while still `euid == 0`; invokes only
        // credential-dropping syscalls (`setgroups`, `setgid`, `setuid`) in required order
        // (clearing supplementary groups before dropping UID) with no allocation or locking.
        unsafe {
            cmd.pre_exec(move || {
                if libc::setgroups(0, std::ptr::null()) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::setgid(target_gid) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::setuid(target_uid) != 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    } else {
        if account.gid != current_egid {
            cmd.gid(account.gid);
        }
        if account.uid != current_euid {
            cmd.uid(account.uid);
        }
    }
}

fn resolve_target_path(dest: &Path) -> Result<PathBuf, RuntimeError> {
    let mut current = dest.to_path_buf();
    for _ in 0..MAX_SYMLINK_DEPTH {
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_dir() => {
                return Err(RuntimeError::ExpectedFile(dest.to_path_buf()));
            }
            Ok(meta) if meta.file_type().is_symlink() => {
                let target = fs::read_link(&current).map_err(|source| RuntimeError::Io {
                    path: current.clone(),
                    source,
                })?;
                current = if target.is_absolute() {
                    target
                } else {
                    match current.parent() {
                        Some(parent) => parent.join(target),
                        None => target,
                    }
                };
            }
            Ok(_) => return Ok(current),
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(current),
            Err(source) => {
                return Err(RuntimeError::Io {
                    path: current,
                    source,
                });
            }
        }
    }
    Err(RuntimeError::SymlinkLoop(dest.to_path_buf()))
}

fn files_equal(candidate: &mut File, existing_path: &Path) -> Result<bool, RuntimeError> {
    let mut existing = File::open(existing_path).map_err(|source| RuntimeError::Io {
        path: existing_path.to_path_buf(),
        source,
    })?;
    let cand_len = candidate
        .metadata()
        .map_err(|source| RuntimeError::Io {
            path: existing_path.to_path_buf(),
            source,
        })?
        .len();
    let exist_len = existing
        .metadata()
        .map_err(|source| RuntimeError::Io {
            path: existing_path.to_path_buf(),
            source,
        })?
        .len();
    if cand_len != exist_len {
        return Ok(false);
    }

    let mut a = [0u8; CMP_BUF_LEN];
    let mut b = [0u8; CMP_BUF_LEN];
    loop {
        let na = candidate.read(&mut a).map_err(|source| RuntimeError::Io {
            path: existing_path.to_path_buf(),
            source,
        })?;
        let nb = existing.read(&mut b).map_err(|source| RuntimeError::Io {
            path: existing_path.to_path_buf(),
            source,
        })?;
        if na != nb || a[..na] != b[..nb] {
            return Ok(false);
        }
        if na == 0 {
            return Ok(true);
        }
    }
}
