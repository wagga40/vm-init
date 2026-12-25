mod common;

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Cursor, Write};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use assert_cmd::Command as AssertCommand;
use common::MockSystem;
use crossbeam_channel::unbounded;
use tempfile::TempDir;

use vm_init::config::accounts::TargetAccount;
use vm_init::config::ModuleId;
use vm_init::events::AppEvent;
use vm_init::reconcile::service::reconcile_service;
use vm_init::reconcile::{ReconcileAction, ReconcileOptions, Reconciler};
use vm_init::runtime::apt::{
    apt_available, apt_candidates, detect_apt_failure, parse_apt_status_line, wait_apt_lock,
    AptFailureKind, AptProgress, PolicyRcGuard,
};
use vm_init::runtime::lock::FileLock;
use vm_init::runtime::preflight::{
    check_os_release, free_mb, run_preflight_with_options, PreflightOptions,
};
use vm_init::runtime::process::{
    run_supervised, run_supervised_with_options, Cancellation, EnvConfig, SpawnSpec,
};
use vm_init::runtime::redact::Redactor;
use vm_init::runtime::user_exec::{internal_write_user_file, write_user_file_as_with_exe};
use vm_init::runtime::{CommandRunner, RealSystem, RuntimeError};

fn wait_for_pid_file(path: &Path, timeout: Duration) -> libc::pid_t {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(raw) = fs::read_to_string(path) {
            if let Ok(pid) = raw.trim().parse::<libc::pid_t>() {
                return pid;
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for pid file {}",
            path.display()
        );
        thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(target_os = "linux")]
fn proc_pid_is_zombie(pid: libc::pid_t) -> bool {
    let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some(rparen) = stat.rfind(')') else {
        return false;
    };
    matches!(
        stat[rparen + 1..].split_ascii_whitespace().next(),
        Some("Z" | "X" | "x")
    )
}

#[cfg(not(target_os = "linux"))]
fn proc_pid_is_zombie(_pid: libc::pid_t) -> bool {
    false
}

fn process_alive(pid: libc::pid_t) -> bool {
    // SAFETY: `kill(pid, 0)` only probes existence without delivering a signal.
    let rc = unsafe { libc::kill(pid, 0) };
    if rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
        return false;
    }
    !proc_pid_is_zombie(pid)
}

#[test]
fn file_lock_blocks_second_holder_and_sets_cloexec() {
    let dir = TempDir::new().expect("tempdir");
    let lock_path = dir.path().join("run.lock");

    let first = FileLock::try_acquire(&lock_path).expect("first lock should succeed");

    // SAFETY: `first.as_raw_fd()` is an open descriptor owned by `first`.
    let flags = unsafe { libc::fcntl(first.as_raw_fd(), libc::F_GETFD) };
    assert!(flags >= 0, "fcntl(F_GETFD) failed");
    assert_ne!(
        flags & libc::FD_CLOEXEC,
        0,
        "lock descriptor must have FD_CLOEXEC set"
    );

    let second = FileLock::try_acquire(&lock_path);
    assert!(
        matches!(second, Err(RuntimeError::LockBusy(_))),
        "second lock must fail with LockBusy, got {second:?}"
    );

    drop(first);

    let third = FileLock::try_acquire(&lock_path).expect("lock should succeed after drop");
    drop(third);

    // Verify wrapping an already-open std::fs::File (MigrationOutcome.new_run_lock).
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .expect("open lock file");
    // SAFETY: `file` owns a valid fd for the duration of the syscall.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    assert_eq!(rc, 0, "flock setup failed");
    let wrapped = FileLock::from_file(file).expect("wrapping locked file should succeed");
    assert!(matches!(
        FileLock::try_acquire(&lock_path),
        Err(RuntimeError::LockBusy(_))
    ));
    drop(wrapped);
}

#[test]
fn process_group_kills_descendants_on_cancel_and_timeout() {
    let dir = TempDir::new().expect("tempdir");

    // Case 1: cancellation kills shell and backgrounded descendant.
    let cancel_pid_file = dir.path().join("cancel.pid");
    let cancel_script = format!(
        "sleep 60 & echo $! > '{}' ; wait",
        cancel_pid_file.display()
    );
    let cancel = Cancellation::new();
    let cancel_clone = cancel.clone();
    let pid_file_clone = cancel_pid_file.clone();
    let cancel_thread = thread::spawn(move || {
        let pid = wait_for_pid_file(&pid_file_clone, Duration::from_secs(3));
        cancel_clone.cancel(130);
        pid
    });

    let start = Instant::now();
    let spec = SpawnSpec {
        program: "sh",
        args: &["-c", &cancel_script],
        timeout: Some(Duration::from_secs(10)),
        stop_grace: Duration::from_secs(2),
        env: &[],
        extra_env_remove: &[],
        current_dir: None,
        inherit_fd: None,
        label: "cancel-test",
        module: None,
        verbose: false,
    };
    let res = run_supervised(&spec, &cancel, &Redactor::default(), None);
    let elapsed = start.elapsed();
    let child_pid = cancel_thread.join().expect("cancel thread join");

    assert!(
        matches!(res, Err(RuntimeError::Cancelled(130))),
        "expected Cancelled(130), got {res:?}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "cancellation took too long: {elapsed:?}"
    );
    thread::sleep(Duration::from_millis(50));
    assert!(
        !process_alive(child_pid),
        "descendant pid {child_pid} should be dead after cancel"
    );

    // Case 2: timeout escalates from SIGTERM to SIGKILL when group ignores TERM.
    let timeout_pid_file = dir.path().join("timeout.pid");
    let timeout_script = format!(
        "trap '' TERM; (trap '' TERM; exec sleep 60) & echo $! > '{}' ; wait",
        timeout_pid_file.display()
    );
    let no_cancel = Cancellation::new();
    let start = Instant::now();
    let timeout_spec = SpawnSpec {
        program: "sh",
        args: &["-c", &timeout_script],
        timeout: Some(Duration::from_millis(250)),
        stop_grace: Duration::from_millis(200),
        env: &[],
        extra_env_remove: &[],
        current_dir: None,
        inherit_fd: None,
        label: "timeout-test",
        module: None,
        verbose: false,
    };
    let res = run_supervised(&timeout_spec, &no_cancel, &Redactor::default(), None);
    let elapsed = start.elapsed();
    let child_pid = wait_for_pid_file(&timeout_pid_file, Duration::from_secs(2));

    assert!(
        matches!(res, Err(RuntimeError::Timeout { .. })),
        "expected Timeout (exit 124), got {res:?}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "timeout cleanup took too long: {elapsed:?}"
    );
    thread::sleep(Duration::from_millis(50));
    assert!(
        !process_alive(child_pid),
        "descendant pid {child_pid} should be killed after stop grace"
    );
}

#[test]
#[ignore]
fn posix_lock_holder_helper() {
    let path = std::env::var("VM_INIT_TEST_LOCK_PATH").expect("lock path env");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .expect("open lock file");
    // SAFETY: `fl` is a plain C struct where zero-initialization is valid.
    let mut fl: libc::flock = unsafe { std::mem::zeroed() };
    fl.l_type = libc::F_WRLCK as libc::c_short;
    fl.l_whence = libc::SEEK_SET as libc::c_short;
    fl.l_start = 0;
    fl.l_len = 0;
    // SAFETY: `file` owns a valid fd and `fl` is a valid initialized `flock`.
    let rc = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &fl) };
    assert_eq!(rc, 0, "helper failed to acquire F_WRLCK");
    println!("LOCKED");
    std::io::stdout().flush().expect("flush");
    let mut buf = String::new();
    let _ = std::io::stdin().read_line(&mut buf);
}

#[test]
fn wait_apt_lock_uses_fcntl_without_creating_or_truncating_files() {
    let dir = TempDir::new().expect("tempdir");
    let existing = dir.path().join("lock-existing");
    let missing = dir.path().join("lock-missing");
    let sentinel = b"do-not-truncate\n";
    fs::write(&existing, sentinel).expect("seed lock file");

    let exe = std::env::current_exe().expect("current_exe");
    let mut holder = Command::new(exe)
        .args([
            "--exact",
            "posix_lock_holder_helper",
            "--ignored",
            "--nocapture",
        ])
        .env("VM_INIT_TEST_LOCK_PATH", &existing)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn lock holder");

    let stdout = holder.stdout.take().expect("holder stdout");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).expect("read helper stdout");
        assert!(n > 0, "helper exited before printing LOCKED");
        if line.trim() == "LOCKED" {
            break;
        }
    }

    let paths = vec![missing.clone(), existing.clone()];
    let cancel = Cancellation::new();
    let res = wait_apt_lock(&paths, Duration::from_millis(350), &cancel);
    assert!(
        matches!(res, Err(RuntimeError::AptLockTimeout(_))),
        "expected AptLockTimeout while POSIX lock held, got {res:?}"
    );
    assert!(
        !missing.exists(),
        "wait_apt_lock must never create missing lock files"
    );
    assert_eq!(
        fs::read(&existing).expect("read existing lock"),
        sentinel,
        "wait_apt_lock must never truncate existing lock files"
    );

    // Cancellation interrupts lock wait promptly.
    let cancel_now = Cancellation::new();
    let c_clone = cancel_now.clone();
    let t = thread::spawn(move || {
        thread::sleep(Duration::from_millis(80));
        c_clone.cancel(130);
    });
    let res = wait_apt_lock(&paths, Duration::from_secs(5), &cancel_now);
    t.join().expect("join cancel thread");
    assert!(matches!(res, Err(RuntimeError::Cancelled(130))));

    // Release the holder and confirm wait_apt_lock succeeds immediately.
    drop(holder.stdin.take());
    let status = holder.wait().expect("wait holder");
    assert!(status.success(), "holder exited unsuccessfully: {status}");

    wait_apt_lock(&paths, Duration::from_secs(2), &cancel)
        .expect("wait_apt_lock should succeed once released");
    assert!(!missing.exists());
    assert_eq!(fs::read(&existing).expect("read existing lock"), sentinel);
}

#[test]
fn apt_status_fd_parser_handles_dlstatus_and_pmstatus() {
    assert_eq!(
        parse_apt_status_line("dlstatus:1:42.5000:Retrieving file 1 of 3"),
        Some(AptProgress {
            kind: "dlstatus".to_string(),
            package: "1".to_string(),
            percent: 42,
            message: "Retrieving file 1 of 3".to_string(),
        })
    );
    assert_eq!(
        parse_apt_status_line("pmstatus:curl:75.0000:Unpacking curl (8.5.0)"),
        Some(AptProgress {
            kind: "pmstatus".to_string(),
            package: "curl".to_string(),
            percent: 75,
            message: "Unpacking curl (8.5.0)".to_string(),
        })
    );
    assert_eq!(
        parse_apt_status_line("pmstatus:foo:100.0000:Installed foo:amd64"),
        Some(AptProgress {
            kind: "pmstatus".to_string(),
            package: "foo".to_string(),
            percent: 100,
            message: "Installed foo:amd64".to_string(),
        })
    );
    assert_eq!(parse_apt_status_line(""), None);
    assert_eq!(parse_apt_status_line("not a status line"), None);
    assert_eq!(parse_apt_status_line("other:1:50:ignored"), None);
    assert_eq!(parse_apt_status_line("dlstatus:1:NaN:bad"), None);

    assert_eq!(
        detect_apt_failure(
            "E: dpkg was interrupted, you must manually run 'sudo dpkg --configure -a'"
        ),
        Some(AptFailureKind::DpkgInterrupted)
    );
    assert_eq!(
        detect_apt_failure("E: Could not get lock /var/lib/dpkg/lock-frontend"),
        Some(AptFailureKind::LockUnavailable)
    );
    assert_eq!(
        detect_apt_failure(
            "Unable to acquire the dpkg frontend lock (/var/lib/dpkg/lock-frontend)"
        ),
        Some(AptFailureKind::LockUnavailable)
    );
    assert_eq!(detect_apt_failure("Setting up curl..."), None);
}

#[test]
fn policy_rc_guard_creates_only_when_absent_and_cleans_up_on_drop() {
    let dir = TempDir::new().expect("tempdir");

    // Absent path -> created executable and removed on drop.
    let policy_path = dir.path().join("policy-rc.d");
    {
        let guard = PolicyRcGuard::acquire(&policy_path).expect("acquire policy guard");
        assert!(guard.created());
        let content = fs::read_to_string(&policy_path).expect("read policy");
        assert!(content.contains("# vm-init temporary policy"));
        assert!(content.contains("exit 101"));
        let mode = fs::metadata(&policy_path)
            .expect("meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o755);
    }
    assert!(
        !policy_path.exists(),
        "guard must remove temporary policy on drop"
    );

    // Pre-existing foreign file -> left untouched.
    let foreign_content = "#!/bin/sh\n# foreign policy\nexit 0\n";
    fs::write(&policy_path, foreign_content).expect("write foreign policy");
    fs::set_permissions(&policy_path, fs::Permissions::from_mode(0o750)).expect("chmod");
    {
        let guard = PolicyRcGuard::acquire(&policy_path).expect("acquire over foreign");
        assert!(!guard.created());
    }
    assert_eq!(
        fs::read_to_string(&policy_path).expect("read"),
        foreign_content
    );
    let mode = fs::metadata(&policy_path)
        .expect("meta")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o750);

    // Pre-existing dangling symlink -> left untouched.
    let link_path = dir.path().join("policy-link");
    symlink(dir.path().join("nonexistent-target"), &link_path).expect("symlink");
    {
        let guard = PolicyRcGuard::acquire(&link_path).expect("acquire over symlink");
        assert!(!guard.created());
    }
    assert!(fs::symlink_metadata(&link_path).is_ok());

    // Guard-created file overwritten with foreign content -> NOT removed on drop.
    let overwritten_path = dir.path().join("policy-overwritten");
    {
        let guard = PolicyRcGuard::acquire(&overwritten_path).expect("acquire overwritten");
        assert!(guard.created());
        fs::write(&overwritten_path, "#!/bin/sh\nexit 0\n").expect("overwrite");
    }
    assert!(
        overwritten_path.exists(),
        "must not delete foreign replacement"
    );
}

#[test]
fn redactor_strips_tokens_auth_headers_userinfo_and_query_params() {
    let redactor = Redactor::new(["ghp_short", "ghp_short_and_longer", "forgejo_secret_123"]);
    let line = concat!(
        "GH=ghp_short_and_longer ",
        "OTHER=ghp_short ",
        "FJ=forgejo_secret_123 ",
        "Authorization: Bearer super_secret_token ",
        "https://alice:s3cr3t@github.com/org/repo ",
        "https://example.com/@profile ",
        "https://api.example.com/v1?access_token=qsecret&token=t2&key=k3&ok=1"
    );
    let redacted = redactor.redact_line(line);

    for secret in [
        "ghp_short",
        "ghp_short_and_longer",
        "forgejo_secret_123",
        "super_secret_token",
        "alice:s3cr3t",
        "qsecret",
        "t2",
        "k3",
    ] {
        assert!(
            !redacted.contains(secret),
            "secret '{secret}' leaked in: {redacted}"
        );
    }
    assert!(redacted.contains("Authorization: Bearer [redacted]"));
    assert!(redacted.contains("https://[redacted]@github.com/org/repo"));
    assert!(redacted.contains("https://example.com/@profile"));
    assert!(redacted.contains("?access_token=[redacted]&token=[redacted]&key=[redacted]&ok=1"));

    // Multi-line text: Authorization header must not swallow the next line.
    let multi = "Authorization:\nnext-line-kept\n";
    let multi_redacted = redactor.redact_text(multi);
    assert!(
        multi_redacted.contains("next-line-kept"),
        "got: {multi_redacted:?}"
    );
}

#[test]
fn internal_write_user_file_refuses_directory_and_preserves_backup_and_symlink_safety() {
    let dir = TempDir::new().expect("tempdir");

    // Refuse directory targets.
    let subdir = dir.path().join("adir");
    fs::create_dir(&subdir).expect("mkdir");
    let res = internal_write_user_file(&subdir, Cursor::new(b"hello"));
    assert!(
        matches!(res, Err(RuntimeError::ExpectedFile(_))),
        "expected ExpectedFile for directory, got {res:?}"
    );

    // Refuse symlink pointing to a directory.
    let link_to_dir = dir.path().join("dir-link");
    symlink(&subdir, &link_to_dir).expect("symlink dir");
    let res = internal_write_user_file(&link_to_dir, Cursor::new(b"hello"));
    assert!(
        matches!(res, Err(RuntimeError::ExpectedFile(_))),
        "expected ExpectedFile for symlink to dir, got {res:?}"
    );

    // Atomic write creating missing parent dirs with mode 0644.
    let dest = dir.path().join("nested/conf.d/90-vm-init.fish");
    internal_write_user_file(&dest, Cursor::new(b"v1\n")).expect("write v1");
    assert_eq!(fs::read_to_string(&dest).expect("read v1"), "v1\n");
    assert_eq!(
        fs::metadata(&dest).expect("meta").permissions().mode() & 0o777,
        0o644
    );
    let backup = PathBuf::from(format!("{}.vm-init.bak", dest.display()));
    assert!(!backup.exists(), "no backup on initial create");

    // Identical rewrite does not create a backup.
    internal_write_user_file(&dest, Cursor::new(b"v1\n")).expect("rewrite identical");
    assert!(!backup.exists(), "identical write must not create backup");

    // Changed content saves previous content to .vm-init.bak and updates atomically.
    internal_write_user_file(&dest, Cursor::new(b"v2\n")).expect("write v2");
    assert_eq!(fs::read_to_string(&dest).expect("read v2"), "v2\n");
    assert_eq!(fs::read_to_string(&backup).expect("read backup"), "v1\n");
    assert_eq!(
        fs::metadata(&dest).expect("meta").permissions().mode() & 0o777,
        0o644
    );

    // Symlink into a non-writable directory must fail with PermissionDenied (non-root).
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    if unsafe { libc::geteuid() } != 0 {
        let ro_dir = dir.path().join("ro");
        fs::create_dir(&ro_dir).expect("mkdir ro");
        let ro_target = ro_dir.join("target.txt");
        fs::write(&ro_target, "protected").expect("seed ro target");
        fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o555)).expect("chmod ro");

        let link = dir.path().join("link-to-ro");
        symlink(&ro_target, &link).expect("symlink ro");

        let err = internal_write_user_file(&link, Cursor::new(b"attacker"))
            .expect_err("symlink into read-only dir must fail");
        match err {
            RuntimeError::Io { source, .. } => {
                assert_eq!(source.kind(), std::io::ErrorKind::PermissionDenied);
            }
            other => panic!("expected PermissionDenied Io error, got {other:?}"),
        }
        assert_eq!(
            fs::read_to_string(&ro_target).expect("read ro"),
            "protected"
        );
        assert!(fs::symlink_metadata(&link)
            .expect("symlink meta")
            .file_type()
            .is_symlink());

        // Restore write permission so TempDir cleans up cleanly.
        fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o755)).expect("restore ro");
    }

    // Wire-up check: `vm-init --internal-write-user-file <dest>` writes stdin cleanly.
    let cli_dest = dir.path().join("cli/file.txt");
    AssertCommand::cargo_bin("vm-init")
        .expect("vm-init binary")
        .args(["--internal-write-user-file", &cli_dest.to_string_lossy()])
        .write_stdin("from-cli\n")
        .assert()
        .success();
    assert_eq!(
        fs::read_to_string(&cli_dest).expect("read cli file"),
        "from-cli\n"
    );
}

#[test]
fn env_config_validates_timeouts_retries_and_min_disk_mb() {
    let empty: BTreeMap<String, String> = BTreeMap::new();
    let defaults = EnvConfig::from_map(&empty).expect("defaults valid");
    assert_eq!(defaults.cmd_timeout, Some(Duration::from_secs(900)));
    assert_eq!(defaults.stop_grace, Duration::from_secs(15));
    assert_eq!(defaults.prompt_timeout, Duration::from_secs(600));
    assert_eq!(defaults.progress_interval, Duration::from_secs(15));
    assert_eq!(defaults.curl_connect_timeout, Duration::from_secs(15));
    assert_eq!(defaults.curl_max_time, Duration::from_secs(300));
    assert_eq!(defaults.min_disk_mb, 2048);
    assert_eq!(defaults.apt_lock_timeout, Duration::from_secs(1800));
    assert_eq!(defaults.firewall_confirm_seconds, 120);
    assert_eq!(defaults.retries, 3);
    assert_eq!(defaults.retry_delay, Duration::from_secs(2));

    let valid = BTreeMap::from([
        ("VM_INIT_CMD_TIMEOUT".to_string(), "0".to_string()),
        ("VM_INIT_STOP_GRACE".to_string(), "1.250".to_string()),
        ("VM_INIT_MIN_DISK_MB".to_string(), "0".to_string()),
        ("VM_INIT_RETRIES".to_string(), "10".to_string()),
        ("VM_INIT_RETRY_DELAY".to_string(), "99".to_string()),
        ("VM_INIT_APT_LOCK_TIMEOUT".to_string(), "60".to_string()),
        (
            "VM_INIT_FIREWALL_CONFIRM_SECONDS".to_string(),
            "30".to_string(),
        ),
    ]);
    let cfg = EnvConfig::from_map(&valid).expect("valid overrides");
    assert_eq!(cfg.cmd_timeout, None);
    assert_eq!(cfg.stop_grace, Duration::from_millis(1250));
    assert_eq!(cfg.min_disk_mb, 0);
    assert_eq!(cfg.retries, 10);
    assert_eq!(cfg.retry_delay, Duration::from_secs(99));

    for (key, bad_val) in [
        ("VM_INIT_CMD_TIMEOUT", "0.0"),
        ("VM_INIT_CMD_TIMEOUT", "-1"),
        ("VM_INIT_CMD_TIMEOUT", "1.2345"),
        ("VM_INIT_STOP_GRACE", "0"),
        ("VM_INIT_PROMPT_TIMEOUT", "abc"),
        ("VM_INIT_PROGRESS_INTERVAL", "0"),
        ("VM_INIT_CURL_CONNECT_TIMEOUT", "0"),
        ("VM_INIT_CURL_MAX_TIME", "0"),
        ("VM_INIT_MIN_DISK_MB", "-5"),
        ("VM_INIT_MIN_DISK_MB", "1000000000"),
        ("VM_INIT_APT_LOCK_TIMEOUT", "0"),
        ("VM_INIT_FIREWALL_CONFIRM_SECONDS", "0"),
        ("VM_INIT_RETRIES", "0"),
        ("VM_INIT_RETRIES", "11"),
        ("VM_INIT_RETRY_DELAY", "100"),
        ("VM_INIT_RETRY_DELAY", "-1"),
        ("VM_INIT_PROGRESS", "fancy"),
    ] {
        let map = BTreeMap::from([(key.to_string(), bad_val.to_string())]);
        let res = EnvConfig::from_map(&map);
        assert!(
            res.is_err(),
            "expected error for {key}={bad_val}, got {res:?}"
        );
    }
}

#[test]
fn mock_system_bridges_cmd_exec_and_apt_helpers_and_preflight() {
    let dir = TempDir::new().expect("tempdir");
    let mock = MockSystem::new(&["systemctl", "apt-cache"]);
    mock.push_capture(
        0,
        "curl:\n  Installed: (none)\n  Candidate: 8.5.0-2ubuntu10\nfake-virtual:\n  Installed: (none)\n  Candidate: (none)\n",
        "",
    );
    let candidates = apt_candidates(&mock, &["curl", "fake-virtual"]).expect("candidates");
    assert_eq!(
        candidates.get("curl").map(String::as_str),
        Some("8.5.0-2ubuntu10")
    );
    assert_eq!(
        candidates.get("fake-virtual").map(String::as_str),
        Some("(none)")
    );

    assert!(apt_available(&mock, "curl", Some("8.5.0-2ubuntu10")).expect("curl available"));
    mock.push_capture(
        0,
        "Package: fake-virtual\nReverse Provides:\nreal-pkg 1.0 (= 1.0)\n",
        "",
    );
    assert!(apt_available(&mock, "fake-virtual", Some("(none)")).expect("virtual available"));

    // Bridge MockSystem -> reconcile_service via CommandRunner::as_cmd_exec().
    mock.push_capture(0, "enabled\n", "");
    mock.push_status(0);
    let mut reconciler = Reconciler::new(dir.path().to_path_buf(), ReconcileOptions::default());
    let action = reconcile_service(
        &mut reconciler,
        mock.as_cmd_exec(),
        ModuleId::Fail2ban,
        "fail2ban",
        false,
    )
    .expect("reconcile_service");
    assert_eq!(action, ReconcileAction::Unchanged);
    assert_eq!(mock.dpkg_arch().expect("arch"), "amd64");

    // Preflight checks: os-release + free_mb + disk threshold.
    let os_ok = dir.path().join("os-ubuntu");
    fs::write(&os_ok, "NAME=\"Ubuntu\"\nVERSION_ID=\"24.04\"\n").expect("write os-ok");
    check_os_release(&os_ok).expect("ubuntu accepted");

    let os_bad = dir.path().join("os-debian");
    fs::write(&os_bad, "NAME=\"Debian GNU/Linux\"\n").expect("write os-bad");
    assert!(matches!(
        check_os_release(&os_bad),
        Err(RuntimeError::UnsupportedOs(_))
    ));

    let avail = free_mb(dir.path()).expect("free_mb");
    assert!(avail > 0, "expected positive free space on temp dir");

    let (tx, _rx) = unbounded();
    let paths = [dir.path()];
    run_preflight_with_options(
        &mock,
        &PreflightOptions {
            check_root: false,
            os_release_path: &os_ok,
            disk_paths: &paths,
            min_disk_mb: 1,
            events: Some(&tx),
        },
    )
    .expect("preflight passes with 1MB threshold");

    let low = run_preflight_with_options(
        &mock,
        &PreflightOptions {
            check_root: false,
            os_release_path: &os_ok,
            disk_paths: &paths,
            min_disk_mb: u64::MAX / 2,
            events: Some(&tx),
        },
    );
    assert!(matches!(low, Err(RuntimeError::LowDiskSpace { .. })));
}

#[test]
fn inherit_fd_clears_cloexec_only_for_child_status_pipe() {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `fds` is a writable 2-element array for `pipe(2)`.
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    // SAFETY: both descriptors are newly created and uniquely owned here.
    let read_file = unsafe { fs::File::from_raw_fd(fds[0]) };
    // Duplicate the write end to fd >= 12 with FD_CLOEXEC to verify multi-digit fds work
    // reliably even on Linux systems where /bin/sh is dash (which rejects >&10+).
    // SAFETY: `fds[1]` is a valid open descriptor owned by this test.
    let high_fd = unsafe { libc::fcntl(fds[1], libc::F_DUPFD_CLOEXEC, 12) };
    assert!(high_fd >= 12, "expected duplicated fd >= 12, got {high_fd}");
    // SAFETY: `fds[1]` is no longer needed after duplication.
    unsafe { libc::close(fds[1]) };
    // SAFETY: `high_fd` is newly created and uniquely owned by `write_file`.
    let write_file = unsafe { fs::File::from_raw_fd(high_fd) };
    let write_fd = write_file.as_raw_fd();
    // Set FD_CLOEXEC on read end too like `create_cloexec_pipe`.
    for fd in [read_file.as_raw_fd(), write_fd] {
        // SAFETY: `fd` is a valid open descriptor owned by this test.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        assert!(flags >= 0);
        // SAFETY: `fd` is valid and `flags` came from `F_GETFD`.
        assert_eq!(
            unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) },
            0
        );
    }

    let script = format!("printf 'pmstatus:curl:50.0:Installing curl\\n' >&{write_fd}");
    let out = run_supervised_with_options(
        &SpawnSpec {
            program: "bash",
            args: &["-c", &script],
            timeout: Some(Duration::from_secs(5)),
            stop_grace: Duration::from_secs(1),
            env: &[],
            extra_env_remove: &[],
            current_dir: None,
            inherit_fd: Some(write_fd),
            label: "pipe-test",
            module: None,
            verbose: false,
        },
        &Cancellation::new(),
        &Redactor::default(),
        None,
        Duration::from_secs(15),
        vm_init::cli::ProgressMode::Off,
        || drop(write_file),
    )
    .expect("pipe child succeeds");
    assert!(out.success(), "stderr: {}", out.stderr);

    let mut line = String::new();
    BufReader::new(read_file)
        .read_line(&mut line)
        .expect("read status line");
    assert_eq!(
        parse_apt_status_line(&line),
        Some(AptProgress {
            kind: "pmstatus".to_string(),
            package: "curl".to_string(),
            percent: 50,
            message: "Installing curl".to_string(),
        })
    );
}

#[test]
#[ignore]
fn run_apt_cancel_helper() {
    let ready_path = PathBuf::from(std::env::var("VM_INIT_TEST_READY").expect("ready env"));
    let cancel = Cancellation::new();
    let cancel_clone = cancel.clone();
    let (tx, rx) = unbounded();

    let sys = RealSystem::new(EnvConfig::default(), cancel, Redactor::default())
        .with_events(tx)
        .with_apt_lock_paths(Vec::new());

    let cancel_thread = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !ready_path.exists() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for fake apt-get"
            );
            thread::sleep(Duration::from_millis(15));
        }
        cancel_clone.cancel(130);
    });

    let err = sys
        .run_apt(&["install", "-y", "curl"])
        .expect_err("run_apt should return Cancelled(130)");
    cancel_thread.join().expect("join cancel thread");
    assert!(
        matches!(err, RuntimeError::Cancelled(130)),
        "expected Cancelled(130), got {err:?}"
    );
    assert!(sys.is_apt_blocked(), "apt_blocked must be set after cancel");

    // Subsequent call returns AptBlocked and does not duplicate recovery guidance.
    let second = sys.run_apt(&["install", "-y", "git"]);
    assert!(matches!(second, Err(RuntimeError::AptBlocked)));

    let audit_msgs: Vec<String> = rx
        .try_iter()
        .filter_map(|ev| match ev {
            AppEvent::LogLine { message, .. } if message.contains("dpkg --audit") => Some(message),
            _ => None,
        })
        .collect();
    assert_eq!(
        audit_msgs.len(),
        1,
        "expected dpkg --audit guidance exactly once, got {audit_msgs:?}"
    );
    assert!(audit_msgs[0].contains("dpkg --configure -a"));
    println!("APT_CANCEL_OK");
}

#[test]
fn run_apt_emits_dpkg_audit_guidance_once_on_cancel() {
    let dir = TempDir::new().expect("tempdir");
    let fake_apt = dir.path().join("apt-get");
    let ready = dir.path().join("ready");
    let script = "#!/bin/sh\n: > \"$VM_INIT_TEST_READY\"\nsleep 60\n";
    fs::write(&fake_apt, script).expect("write fake apt-get");
    fs::set_permissions(&fake_apt, fs::Permissions::from_mode(0o755)).expect("chmod");

    let exe = std::env::current_exe().expect("current_exe");
    let path_env = format!("{}:/usr/bin:/bin", dir.path().display());
    let output = Command::new(exe)
        .args([
            "--exact",
            "run_apt_cancel_helper",
            "--ignored",
            "--nocapture",
        ])
        .env("PATH", path_env)
        .env("VM_INIT_TEST_READY", &ready)
        .output()
        .expect("spawn run_apt_cancel_helper");
    assert!(
        output.status.success(),
        "helper failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("APT_CANCEL_OK"));
}

#[test]
#[ignore]
fn signal_survival_helper() {
    let cancel = Cancellation::new();
    let handle = cancel.register_signals().expect("register signals");

    // SAFETY: sending SIGINT to ourselves tests the installed signal-hook handler.
    assert_eq!(unsafe { libc::kill(libc::getpid(), libc::SIGINT) }, 0);
    let deadline = Instant::now() + Duration::from_secs(2);
    while cancel.exit_code().is_none() {
        assert!(Instant::now() < deadline, "first SIGINT was not observed");
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(cancel.exit_code(), Some(130));

    // If the handler unregistered after the first signal, SIGTERM/SIGINT would kill us immediately.
    // SAFETY: sending SIGTERM and a second SIGINT verifies the handler stays registered.
    assert_eq!(unsafe { libc::kill(libc::getpid(), libc::SIGTERM) }, 0);
    thread::sleep(Duration::from_millis(100));
    // SAFETY: second SIGINT to our own pid.
    assert_eq!(unsafe { libc::kill(libc::getpid(), libc::SIGINT) }, 0);
    thread::sleep(Duration::from_millis(100));
    assert_eq!(cancel.exit_code(), Some(130), "first signal must win");
    drop(handle);
    println!("SURVIVED");
}

#[test]
fn cancellation_signal_handler_survives_multiple_signals() {
    let exe = std::env::current_exe().expect("current_exe");
    let output = Command::new(exe)
        .args([
            "--exact",
            "signal_survival_helper",
            "--ignored",
            "--nocapture",
        ])
        .output()
        .expect("spawn signal_survival_helper");
    assert!(
        output.status.success(),
        "helper terminated unexpectedly (status {:?}): stdout={} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("SURVIVED"));
}

#[test]
fn write_user_file_as_reaps_child_and_surfaces_stderr_on_early_exit() {
    let dir = TempDir::new().expect("tempdir");
    let bin = assert_cmd::cargo::cargo_bin("vm-init");
    let account = TargetAccount {
        name: "self".to_string(),
        // SAFETY: `geteuid` and `getegid` have no preconditions and cannot fail.
        uid: unsafe { libc::geteuid() },
        // SAFETY: `getegid` has no preconditions and cannot fail.
        gid: unsafe { libc::getegid() },
        home: dir.path().to_path_buf(),
        shell: "/bin/sh".to_string(),
    };

    // Write a payload far larger than the OS pipe buffer to a directory target so the child
    // exits before reading stdin, triggering EPIPE on write_all.
    let target_dir = dir.path().join("rejected-dir");
    fs::create_dir(&target_dir).expect("mkdir");
    let large_payload = vec![b'x'; 2 * 1024 * 1024];

    let err = write_user_file_as_with_exe(&bin, &account, &target_dir, &large_payload)
        .expect_err("writing to directory must fail");
    match err {
        RuntimeError::CommandFailed {
            status, message, ..
        } => {
            assert_eq!(status, 1);
            assert!(
                message.contains("Expected a file:"),
                "expected child stderr message, got: {message:?}"
            );
        }
        other => panic!("expected CommandFailed with child stderr, got {other:?}"),
    }

    // Normal write still succeeds.
    let ok_dest = dir.path().join("ok/file.txt");
    write_user_file_as_with_exe(&bin, &account, &ok_dest, b"hello\n").expect("normal write");
    assert_eq!(fs::read_to_string(&ok_dest).expect("read"), "hello\n");
}

#[test]
fn run_supervised_retries_transient_etxtbsy() {
    let dir = TempDir::new().expect("tempdir");
    let script = dir.path().join("transient-busy.sh");
    fs::write(&script, "#!/bin/sh\necho busy-recovered\n").expect("write script");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod");

    // Hold a writable fd open briefly (simulating another thread's fork-before-exec window
    // on Linux, which causes execve to return ETXTBSY until the fd closes).
    let writer = OpenOptions::new()
        .write(true)
        .open(&script)
        .expect("open writable fd");
    let releaser = thread::spawn(move || {
        thread::sleep(Duration::from_millis(35));
        drop(writer);
    });

    let program = script.to_string_lossy().into_owned();
    let out = run_supervised(
        &SpawnSpec {
            program: &program,
            args: &[],
            timeout: Some(Duration::from_secs(5)),
            stop_grace: Duration::from_secs(1),
            env: &[],
            extra_env_remove: &[],
            current_dir: None,
            inherit_fd: None,
            label: "etxtbsy-test",
            module: None,
            verbose: false,
        },
        &Cancellation::new(),
        &Redactor::default(),
        None,
    )
    .expect("run_supervised must retry transient ETXTBSY");
    releaser.join().expect("join releaser");
    assert!(out.success());
    assert_eq!(out.stdout.trim(), "busy-recovered");
}

#[cfg(target_os = "linux")]
#[test]
fn write_user_file_as_works_when_exe_lives_under_untraversable_parent_dir() {
    use std::os::unix::fs::MetadataExt;

    // SAFETY: `geteuid` has no preconditions and cannot fail.
    if unsafe { libc::geteuid() != 0 } {
        return;
    }

    let dir = TempDir::new().expect("tempdir");
    // Make tempdir world-traversable so `nobody` can reach `user_home`, while `private_dir` is
    // strictly 0700 root:root (reproducing 0750 /home/runner or 0700 /root).
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).expect("chmod dir");

    let private_dir = dir.path().join("private-root-dir");
    fs::create_dir(&private_dir).expect("mkdir private");
    fs::set_permissions(&private_dir, fs::Permissions::from_mode(0o700)).expect("chmod 0700");

    let copied_bin = private_dir.join("vm-init");
    fs::copy(assert_cmd::cargo::cargo_bin("vm-init"), &copied_bin).expect("copy vm-init");
    fs::set_permissions(&copied_bin, fs::Permissions::from_mode(0o755)).expect("chmod 0755");

    let user_home = dir.path().join("nobody-home");
    fs::create_dir(&user_home).expect("mkdir user_home");
    fs::set_permissions(&user_home, fs::Permissions::from_mode(0o777)).expect("chmod 0777");

    let account = TargetAccount {
        name: "nobody".to_string(),
        uid: 65534,
        gid: 65534,
        home: user_home.clone(),
        shell: "/bin/sh".to_string(),
    };
    let dest = user_home.join("nested/config.fish");
    write_user_file_as_with_exe(&copied_bin, &account, &dest, b"set -gx FOO bar\n")
        .expect("execveat fallback must write user file from 0700 parent dir");

    assert_eq!(
        fs::read_to_string(&dest).expect("read written file"),
        "set -gx FOO bar\n"
    );
    let meta = fs::metadata(&dest).expect("stat written file");
    assert_eq!(
        meta.uid(),
        65534,
        "written file must be owned by target uid"
    );
    assert_eq!(
        meta.gid(),
        65534,
        "written file must be owned by target gid"
    );
}
