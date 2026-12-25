#[cfg(target_os = "linux")]
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
#[cfg(target_os = "linux")]
use std::os::unix::io::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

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

    let mut attempt = 0u32;
    let spawn_res = loop {
        match cmd.spawn() {
            Ok(child) => break Ok(child),
            Err(err) if err.raw_os_error() == Some(libc::ETXTBSY) && attempt < 8 => {
                attempt += 1;
                thread::sleep(Duration::from_millis(10 * u64::from(attempt)));
            }
            Err(err) => break Err(err),
        }
    };

    let mut child = match spawn_res {
        Ok(child) => child,
        Err(source) => {
            // SAFETY: `geteuid` has no preconditions and cannot fail.
            let is_root = unsafe { libc::geteuid() == 0 };
            #[cfg(target_os = "linux")]
            if is_root && account.uid != 0 && source.kind() == ErrorKind::PermissionDenied {
                return write_user_file_via_execveat(exe, account, dest, content);
            }
            let _ = is_root;
            return Err(RuntimeError::Io {
                path: exe.to_path_buf(),
                source,
            });
        }
    };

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

/// On Linux, when root invokes a standalone `vm-init` residing under a non-traversable parent
/// directory (e.g. `0750 /home/runner` or `0700 /root`), dropping privileges before `execve(path)`
/// fails with `EACCES`. Opening `exe` read-only as root before `fork()` and executing via
/// `execveat(fd, "", argv, envp, AT_EMPTY_PATH)` after dropping privileges avoids parent-directory
/// traversal without copying the binary to `/tmp` (which may be mounted `noexec`).
#[cfg(target_os = "linux")]
fn write_user_file_via_execveat(
    exe: &Path,
    account: &TargetAccount,
    dest: &Path,
    content: &[u8],
) -> Result<(), RuntimeError> {
    let exe_file = File::open(exe).map_err(|source| RuntimeError::Io {
        path: exe.to_path_buf(),
        source,
    })?;
    let exe_fd = exe_file.as_raw_fd();

    let (stdin_r, mut stdin_w) = create_cloexec_pipe(dest)?;
    let (mut stderr_r, stderr_w) = create_cloexec_pipe(dest)?;
    let (mut err_r, err_w) = create_cloexec_pipe(dest)?;

    let c_prog =
        CString::new("vm-init").map_err(|_| RuntimeError::ExpectedFile(exe.to_path_buf()))?;
    let c_flag = CString::new("--internal-write-user-file")
        .map_err(|_| RuntimeError::ExpectedFile(exe.to_path_buf()))?;
    let c_dest = CString::new(dest.as_os_str().as_bytes())
        .map_err(|_| RuntimeError::ExpectedFile(dest.to_path_buf()))?;
    let argv: [*const libc::c_char; 4] = [
        c_prog.as_ptr(),
        c_flag.as_ptr(),
        c_dest.as_ptr(),
        std::ptr::null(),
    ];

    let mut env_cstrings: Vec<CString> = Vec::new();
    for (k, v) in std::env::vars_os() {
        let ks = k.to_string_lossy();
        if XDG_ENV_VARS.contains(&ks.as_ref()) || matches!(ks.as_ref(), "HOME" | "USER" | "LOGNAME")
        {
            continue;
        }
        let mut entry = k.as_bytes().to_vec();
        entry.push(b'=');
        entry.extend_from_slice(v.as_bytes());
        if let Ok(cs) = CString::new(entry) {
            env_cstrings.push(cs);
        }
    }
    for (k, v) in [
        ("HOME", account.home.as_os_str().as_bytes()),
        ("USER", account.name.as_bytes()),
        ("LOGNAME", account.name.as_bytes()),
    ] {
        let mut entry = k.as_bytes().to_vec();
        entry.push(b'=');
        entry.extend_from_slice(v);
        if let Ok(cs) = CString::new(entry) {
            env_cstrings.push(cs);
        }
    }
    let mut envp: Vec<*const libc::c_char> = env_cstrings.iter().map(|s| s.as_ptr()).collect();
    envp.push(std::ptr::null());

    let root_dir = c"/";
    let dev_null = c"/dev/null";
    let empty = c"";
    let target_uid = account.uid;
    let target_gid = account.gid;
    let stdin_r_fd = stdin_r.as_raw_fd();
    let stderr_w_fd = stderr_w.as_raw_fd();
    let err_w_fd = err_w.as_raw_fd();

    // SAFETY: In the child branch (`pid == 0`), only async-signal-safe POSIX/Linux syscalls are
    // invoked using pre-allocated C strings and stack values, ending unconditionally in `execveat`
    // or `_exit`.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(RuntimeError::Io {
            path: exe.to_path_buf(),
            source: io::Error::last_os_error(),
        });
    }

    if pid == 0 {
        // SAFETY: Child process after `fork()`; only async-signal-safe syscalls below.
        unsafe {
            let fail = |err_fd: RawFd| -> ! {
                let code = io::Error::last_os_error()
                    .raw_os_error()
                    .unwrap_or(libc::EIO);
                let bytes = code.to_ne_bytes();
                let _ = libc::write(err_fd, bytes.as_ptr().cast(), bytes.len());
                libc::_exit(126);
            };
            if stdin_r_fd != 0 && libc::dup2(stdin_r_fd, 0) < 0 {
                fail(err_w_fd);
            }
            let null_fd = libc::open(dev_null.as_ptr(), libc::O_WRONLY);
            if null_fd >= 0 && null_fd != 1 {
                let _ = libc::dup2(null_fd, 1);
                libc::close(null_fd);
            }
            if stderr_w_fd != 2 && libc::dup2(stderr_w_fd, 2) < 0 {
                fail(err_w_fd);
            }
            if libc::chdir(root_dir.as_ptr()) != 0 {
                fail(err_w_fd);
            }
            if libc::setgroups(0, std::ptr::null()) != 0 {
                fail(err_w_fd);
            }
            if libc::setgid(target_gid) != 0 {
                fail(err_w_fd);
            }
            if libc::setuid(target_uid) != 0 {
                fail(err_w_fd);
            }
            libc::syscall(
                libc::SYS_execveat,
                exe_fd,
                empty.as_ptr(),
                argv.as_ptr(),
                envp.as_ptr(),
                libc::AT_EMPTY_PATH,
            );
            fail(err_w_fd);
        }
    }

    drop(exe_file);
    drop(stdin_r);
    drop(stderr_w);
    drop(err_w);

    // Check whether child failed before/during execveat (EOF on err_r means execveat succeeded).
    let mut err_buf = [0u8; 4];
    let mut err_read = 0usize;
    while err_read < err_buf.len() {
        match err_r.read(&mut err_buf[err_read..]) {
            Ok(0) => break,
            Ok(n) => err_read += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    drop(err_r);

    if err_read == 4 {
        let errno = i32::from_ne_bytes(err_buf);
        drop(stdin_w);
        drop(stderr_r);
        let _ = waitpid_retry(pid);
        return Err(RuntimeError::Io {
            path: exe.to_path_buf(),
            source: io::Error::from_raw_os_error(errno),
        });
    }

    let write_res = stdin_w.write_all(content);
    drop(stdin_w);
    if let Err(source) = write_res {
        if source.kind() != ErrorKind::BrokenPipe {
            drop(stderr_r);
            let _ = waitpid_retry(pid);
            return Err(RuntimeError::Io {
                path: dest.to_path_buf(),
                source,
            });
        }
    }

    let mut stderr_bytes = Vec::new();
    let _ = stderr_r.read_to_end(&mut stderr_bytes);
    drop(stderr_r);

    let status = waitpid_retry(pid).map_err(|source| RuntimeError::Io {
        path: dest.to_path_buf(),
        source,
    })?;
    if libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0 {
        return Ok(());
    }
    let exit_code = if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else if libc::WIFSIGNALED(status) {
        128 + libc::WTERMSIG(status)
    } else {
        1
    };
    Err(RuntimeError::CommandFailed {
        command: format!("--internal-write-user-file {}", dest.display()),
        status: exit_code,
        message: String::from_utf8_lossy(&stderr_bytes).trim().to_string(),
    })
}

#[cfg(target_os = "linux")]
fn create_cloexec_pipe(context: &Path) -> Result<(File, File), RuntimeError> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `fds` is a valid 2-element buffer for `pipe2`.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(RuntimeError::Io {
            path: context.to_path_buf(),
            source: io::Error::last_os_error(),
        });
    }
    // SAFETY: Both descriptors are newly allocated and uniquely owned here.
    unsafe { Ok((File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1]))) }
}

#[cfg(target_os = "linux")]
fn waitpid_retry(pid: libc::pid_t) -> io::Result<libc::c_int> {
    let mut status: libc::c_int = 0;
    loop {
        // SAFETY: `pid` is a child created by `fork()` above and `status` is valid stack memory.
        let rc = unsafe { libc::waitpid(pid, &mut status, 0) };
        if rc >= 0 {
            return Ok(status);
        }
        let err = io::Error::last_os_error();
        if err.kind() == ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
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
