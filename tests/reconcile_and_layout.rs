use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use crossbeam_channel::unbounded;
use serde_json::json;
use tempfile::TempDir;

use vm_init::config::ModuleId;
use vm_init::events::{AppEvent, LogLevel};
use vm_init::layout::{
    migrate_legacy_layout, select_config, validate_prefix, ConfigOrigin, Layout, LayoutError,
    ManagedMeta,
};
use vm_init::reconcile::diff::{
    compute_unified_hunks, diff_file_content, format_drift_summary_lines, observe_path_for_diff,
    short_sha256, DiffLine, DriftDetails, DriftField, FileObservation, DEFAULT_DIFF_CONTEXT,
    MAX_DIFF_BYTES, MAX_DIFF_LINES,
};
use vm_init::reconcile::file::{
    file_value, reconcile_system_file, reconcile_system_file_with_hook, FileReconcileRequest,
};
use vm_init::reconcile::report::{
    has_failure, has_failure_for_mode, ModuleReportInput, ModuleStatus, StatusMessage,
};
use vm_init::reconcile::repository::{
    reconcile_repository, remove_repository, remove_repository_with_hook, RepositoryMode,
    RepositoryRemoveSpec, RepositorySpec,
};
use vm_init::reconcile::service::{inspect_service, reconcile_service};
use vm_init::reconcile::{
    persist_accepted_drift_baseline, Baseline, CmdExec, CmdOutput, ReconcileAction, ReconcileError,
    ReconcileOptions, Reconciler, ResourceState,
};
use vm_init::state::{StateError, StateStore};

struct FakeCmd {
    installed: Vec<String>,
    calls: RefCell<Vec<String>>,
    capture_responses: RefCell<VecDeque<CmdOutput>>,
    status_responses: RefCell<VecDeque<i32>>,
    download_bytes: Option<Vec<u8>>,
    dearmor_bytes: Vec<u8>,
}

impl FakeCmd {
    fn new(installed: &[&str]) -> Self {
        Self {
            installed: installed.iter().map(|s| s.to_string()).collect(),
            calls: RefCell::new(Vec::new()),
            capture_responses: RefCell::new(VecDeque::new()),
            status_responses: RefCell::new(VecDeque::new()),
            download_bytes: None,
            dearmor_bytes: b"dearmored-key-bytes".to_vec(),
        }
    }

    fn push_capture(&self, status: i32, stdout: &str, stderr: &str) {
        self.capture_responses.borrow_mut().push_back(CmdOutput {
            status,
            stdout: stdout.to_string(),
            stderr: stderr.to_string(),
        });
    }

    fn push_status(&self, status: i32) {
        self.status_responses.borrow_mut().push_back(status);
    }

    fn recorded_calls(&self) -> Vec<String> {
        self.calls.borrow().clone()
    }
}

impl CmdExec for FakeCmd {
    fn run_capture(&self, program: &str, args: &[&str]) -> Result<CmdOutput, ReconcileError> {
        self.calls
            .borrow_mut()
            .push(format!("{program} {}", args.join(" ")));
        Ok(self
            .capture_responses
            .borrow_mut()
            .pop_front()
            .unwrap_or(CmdOutput {
                status: 0,
                stdout: String::new(),
                stderr: String::new(),
            }))
    }

    fn run_status(&self, program: &str, args: &[&str]) -> Result<i32, ReconcileError> {
        self.calls
            .borrow_mut()
            .push(format!("{program} {}", args.join(" ")));
        if program == "gpg" && args.contains(&"--dearmor") {
            if let Some(idx) = args.iter().position(|a| *a == "--output") {
                if let Some(out) = args.get(idx + 1) {
                    fs::write(out, &self.dearmor_bytes).map_err(|source| ReconcileError::Io {
                        path: PathBuf::from(out),
                        source,
                    })?;
                }
            }
        }
        Ok(self.status_responses.borrow_mut().pop_front().unwrap_or(0))
    }

    fn is_installed(&self, program: &str) -> bool {
        self.installed.iter().any(|p| p == program)
    }

    fn download_file(&self, url: &str, dest: &Path) -> Result<(), ReconcileError> {
        self.calls.borrow_mut().push(format!("download {url}"));
        let bytes =
            self.download_bytes
                .as_deref()
                .ok_or_else(|| ReconcileError::CommandFailed {
                    command: format!("download {url}"),
                    message: "no download payload configured".to_string(),
                })?;
        fs::write(dest, bytes).map_err(|source| ReconcileError::Io {
            path: dest.to_path_buf(),
            source,
        })
    }
}

fn default_reconcile_opts(run_id: &str) -> ReconcileOptions {
    ReconcileOptions {
        readonly: false,
        verify: false,
        force: false,
        restore_config: false,
        accept_drift: false,
        verbose: false,
        run_id: run_id.to_string(),
        config_path: Some(PathBuf::from("/opt/vm-init/config/vm-init.yml")),
        executable: "vm-init".to_string(),
        target_users: vec!["ubuntu".to_string()],
        cli_users_explicit: false,
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

#[test]
fn layout_rejects_unsafe_prefixes_and_symlinks() {
    let bad_prefixes = [
        "",
        "/",
        "/.",
        "//etc",
        "/etc",
        "/etc/.",
        "/./opt",
        "/usr",
        "/usr/local",
        "/usr/./local",
        "/opt",
        "/root",
        "/home",
        "/opt/vm-init/../other",
        "/opt/a..b",
        "relative/path",
        "./vm-init",
    ];
    for prefix in bad_prefixes {
        let res = validate_prefix(Path::new(prefix));
        assert!(
            matches!(res, Err(LayoutError::InvalidPrefix(_))),
            "expected InvalidPrefix for '{prefix}', got {res:?}"
        );
    }

    let tmp = TempDir::new().unwrap();
    let real_dir = tmp.path().join("real-vm-init");
    let link_dir = tmp.path().join("linked-vm-init");
    fs::create_dir_all(&real_dir).unwrap();
    symlink(&real_dir, &link_dir).unwrap();

    let res = validate_prefix(&link_dir);
    assert!(
        matches!(res, Err(LayoutError::InvalidPrefix(_))),
        "expected InvalidPrefix for symlink prefix, got {res:?}"
    );

    assert!(validate_prefix(&real_dir).is_ok());
    assert!(validate_prefix(&tmp.path().join("not-created-yet")).is_ok());
}

#[test]
fn layout_config_precedence_and_legacy_v1_managed_meta_read() {
    let tmp = TempDir::new().unwrap();
    let prefix = tmp.path().join("prefix");
    let legacy_root = tmp.path().join("legacy-root");
    let cwd = tmp.path().join("cwd");
    fs::create_dir_all(&prefix).unwrap();
    fs::create_dir_all(&cwd).unwrap();

    // v1 legacy 2-line .vm-init-managed format
    let v1_meta_path = prefix.join(".vm-init-managed");
    fs::write(&v1_meta_path, "/custom/bin\n1\n").unwrap();
    let v1_meta = ManagedMeta::read_from(&prefix).unwrap().unwrap();
    assert_eq!(v1_meta.bin_dir, PathBuf::from("/custom/bin"));
    assert!(v1_meta.no_symlink);
    assert_eq!(v1_meta.forge_url, "https://github.com");
    assert_eq!(v1_meta.repo, "wagga40/vm-init");

    // v2 key=value .vm-init-managed format
    let v2_meta = ManagedMeta {
        bin_dir: PathBuf::from("/opt/bin"),
        no_symlink: false,
        forge_url: "https://git.example.com".to_string(),
        repo: "acme/vm-init".to_string(),
    };
    v2_meta.write_to(&prefix).unwrap();
    let raw_v2 = fs::read_to_string(&v1_meta_path).unwrap();
    assert!(raw_v2.contains("bin_dir=/opt/bin\n"));
    assert!(raw_v2.contains("no_symlink=0\n"));
    assert!(raw_v2.contains("forge_url=https://git.example.com\n"));
    assert!(raw_v2.contains("repo=acme/vm-init\n"));
    let parsed_v2 = ManagedMeta::read_from(&prefix).unwrap().unwrap();
    assert_eq!(parsed_v2, v2_meta);

    let layout = Layout::new(
        prefix.clone(),
        PathBuf::from("/usr/local/bin"),
        false,
        Some(legacy_root.clone()),
    );

    // 5. Embedded default when nothing exists
    let selected = select_config(&layout, None, &cwd).unwrap();
    assert_eq!(selected.path, None);
    assert_eq!(selected.origin, ConfigOrigin::EmbeddedDefault);

    // 4. ./vm-init.yml
    let cwd_cfg = cwd.join("vm-init.yml");
    fs::write(&cwd_cfg, "users: []\n").unwrap();
    let selected = select_config(&layout, None, &cwd).unwrap();
    assert_eq!(selected.path.as_deref(), Some(cwd_cfg.as_path()));
    assert_eq!(selected.origin, ConfigOrigin::CurrentDirectory);

    // 3. legacy /etc/vm-init/vm-init.yml beats ./vm-init.yml
    let legacy_cfg = legacy_root.join("etc/vm-init/vm-init.yml");
    fs::create_dir_all(legacy_cfg.parent().unwrap()).unwrap();
    fs::write(&legacy_cfg, "users: []\n").unwrap();
    let selected = select_config(&layout, None, &cwd).unwrap();
    assert_eq!(selected.path.as_deref(), Some(legacy_cfg.as_path()));
    assert_eq!(selected.origin, ConfigOrigin::LegacyConfiguration);

    // 2. <prefix>/config/vm-init.yml beats legacy
    let saved_cfg = layout.config_dir.join("vm-init.yml");
    fs::create_dir_all(&layout.config_dir).unwrap();
    fs::write(&saved_cfg, "users: []\n").unwrap();
    let selected = select_config(&layout, None, &cwd).unwrap();
    assert_eq!(selected.path.as_deref(), Some(saved_cfg.as_path()));
    assert_eq!(selected.origin, ConfigOrigin::SavedConfiguration);

    // 1. --config beats everything
    let explicit_cfg = tmp.path().join("explicit.yml");
    fs::write(&explicit_cfg, "users: []\n").unwrap();
    let selected = select_config(&layout, Some(&explicit_cfg), &cwd).unwrap();
    assert_eq!(selected.path.as_deref(), Some(explicit_cfg.as_path()));
    assert_eq!(selected.origin, ConfigOrigin::Explicit);
}

#[test]
fn layout_legacy_migration_refuses_conflicts_and_pending_firewall() {
    // Pending firewall blocks migration
    {
        let tmp = TempDir::new().unwrap();
        let prefix = tmp.path().join("vm-init");
        let legacy_root = tmp.path().join("root");
        let legacy_state = legacy_root.join("var/lib/vm-init");
        fs::create_dir_all(&legacy_state).unwrap();
        fs::write(legacy_state.join("firewall-pending"), "1").unwrap();

        let mut layout = Layout::new(
            prefix,
            PathBuf::from("/usr/local/bin"),
            false,
            Some(legacy_root),
        );
        let err = migrate_legacy_layout(&mut layout).unwrap_err();
        assert!(
            matches!(err, LayoutError::PendingFirewall),
            "expected PendingFirewall, got {err:?}"
        );
        assert!(legacy_state.join("firewall-pending").is_file());
    }

    // Conflict between legacy state and canonical state blocks migration
    {
        let tmp = TempDir::new().unwrap();
        let prefix = tmp.path().join("vm-init");
        let legacy_root = tmp.path().join("root");
        let legacy_state = legacy_root.join("var/lib/vm-init");
        let canonical_state = prefix.join("state");
        fs::create_dir_all(&legacy_state).unwrap();
        fs::create_dir_all(&canonical_state).unwrap();
        fs::write(legacy_state.join("state"), "a=1\n").unwrap();
        fs::write(canonical_state.join("state"), "b=2\n").unwrap();

        let mut layout = Layout::new(
            prefix,
            PathBuf::from("/usr/local/bin"),
            false,
            Some(legacy_root),
        );
        let err = migrate_legacy_layout(&mut layout).unwrap_err();
        assert!(
            matches!(err, LayoutError::Conflict { .. }),
            "expected Conflict, got {err:?}"
        );
        assert_eq!(
            fs::read_to_string(legacy_state.join("state")).unwrap(),
            "a=1\n"
        );
        assert_eq!(
            fs::read_to_string(canonical_state.join("state")).unwrap(),
            "b=2\n"
        );
    }

    // Conflict between legacy config and prefix config blocks migration
    {
        let tmp = TempDir::new().unwrap();
        let prefix = tmp.path().join("vm-init");
        let legacy_root = tmp.path().join("root");
        let legacy_cfg_dir = legacy_root.join("etc/vm-init");
        let prefix_cfg_dir = prefix.join("config");
        fs::create_dir_all(&legacy_cfg_dir).unwrap();
        fs::create_dir_all(&prefix_cfg_dir).unwrap();

        let mut layout = Layout::new(
            prefix,
            PathBuf::from("/usr/local/bin"),
            false,
            Some(legacy_root),
        );
        let err = migrate_legacy_layout(&mut layout).unwrap_err();
        assert!(matches!(err, LayoutError::Conflict { .. }));
    }

    // Symlink legacy_config is left untouched whether config_dir exists or not
    for create_dest in [false, true] {
        let tmp = TempDir::new().unwrap();
        let prefix = tmp.path().join("vm-init");
        let legacy_root = tmp.path().join("root");
        let external_cfg = tmp.path().join("external-cfg");
        let legacy_cfg = legacy_root.join("etc/vm-init");
        fs::create_dir_all(&external_cfg).unwrap();
        fs::create_dir_all(legacy_cfg.parent().unwrap()).unwrap();
        symlink(&external_cfg, &legacy_cfg).unwrap();
        if create_dest {
            fs::create_dir_all(prefix.join("config")).unwrap();
            fs::write(prefix.join("config/vm-init.yml"), "users: []\n").unwrap();
        }

        let mut layout = Layout::new(
            prefix.clone(),
            PathBuf::from("/usr/local/bin"),
            false,
            Some(legacy_root),
        );
        let outcome = migrate_legacy_layout(&mut layout).unwrap();
        assert!(outcome.new_run_lock.is_none());
        assert!(legacy_cfg
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read_link(&legacy_cfg).unwrap(), external_cfg);
        if create_dest {
            assert_eq!(
                fs::read_to_string(prefix.join("config/vm-init.yml")).unwrap(),
                "users: []\n"
            );
        } else {
            assert!(!prefix.join("config").exists());
        }
    }

    // Clean migration moves state, config, logs, leaves symlinks, updates layout, holds lock, sets 0700
    {
        let tmp = TempDir::new().unwrap();
        let prefix = tmp.path().join("vm-init");
        let legacy_root = tmp.path().join("root");
        let legacy_state = legacy_root.join("var/lib/vm-init");
        let legacy_cfg = legacy_root.join("etc/vm-init");
        let legacy_logs = legacy_root.join("var/log");
        fs::create_dir_all(&legacy_state).unwrap();
        fs::create_dir_all(&legacy_cfg).unwrap();
        fs::create_dir_all(&legacy_logs).unwrap();
        fs::write(legacy_state.join("state"), "module.apt.status=ok\n").unwrap();
        fs::write(legacy_cfg.join("vm-init.yml"), "users: [ubuntu]\n").unwrap();
        fs::write(legacy_logs.join("vm-init-2026.log"), "hello\n").unwrap();
        fs::write(legacy_logs.join("other.log"), "untouched\n").unwrap();

        let mut layout = Layout::new(
            prefix.clone(),
            PathBuf::from("/usr/local/bin"),
            false,
            Some(legacy_root),
        );
        let outcome = migrate_legacy_layout(&mut layout).unwrap();

        let canonical_state = prefix.join("state");
        let canonical_cfg = prefix.join("config");
        let canonical_logs = prefix.join("logs");

        assert_eq!(layout.state_dir, canonical_state);
        assert_eq!(layout.state_file, canonical_state.join("state"));
        assert!(outcome.new_run_lock.is_some());

        // Second open cannot acquire exclusive flock while MigrationOutcome holds new_run_lock
        let probe = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(canonical_state.join("run.lock"))
            .unwrap();
        // SAFETY: `probe` owns a valid open file descriptor.
        let rc = unsafe { libc::flock(probe.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        assert_ne!(rc, 0, "expected canonical run.lock to remain held");
        let err = std::io::Error::last_os_error();
        assert!(
            err.raw_os_error() == Some(libc::EWOULDBLOCK)
                || err.raw_os_error() == Some(libc::EAGAIN)
        );
        drop(outcome);
        // SAFETY: `probe` owns a valid open file descriptor.
        let rc_after = unsafe { libc::flock(probe.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        assert_eq!(
            rc_after, 0,
            "expected canonical run.lock to release on drop"
        );
        drop(probe);

        assert!(legacy_state
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read_link(&legacy_state).unwrap(), canonical_state);
        assert!(legacy_cfg
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read_link(&legacy_cfg).unwrap(), canonical_cfg);
        assert!(legacy_logs
            .join("vm-init-2026.log")
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(legacy_logs.join("other.log").is_file());
        assert!(!legacy_logs
            .join("other.log")
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink());

        assert_eq!(
            fs::read_to_string(canonical_state.join("state")).unwrap(),
            "module.apt.status=ok\n"
        );
        assert_eq!(
            fs::read_to_string(canonical_cfg.join("vm-init.yml")).unwrap(),
            "users: [ubuntu]\n"
        );
        assert_eq!(
            fs::read_to_string(canonical_logs.join("vm-init-2026.log")).unwrap(),
            "hello\n"
        );

        for dir in [&canonical_state, &canonical_cfg, &canonical_logs] {
            let mode = fs::metadata(dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "expected 0700 for {}", dir.display());
        }
    }
}

#[test]
fn state_store_atomic_key_value_roundtrip_and_retry_context() {
    let tmp = TempDir::new().unwrap();
    let state_path = tmp.path().join("state/state");
    let store = StateStore::open(state_path.clone());

    assert_eq!(store.get("missing"), None);
    assert!(matches!(
        store.load_failed_run(),
        Err(StateError::NoSavedRun)
    ));

    store
        .set_many(&[
            ("module.apt.status", "ok"),
            ("github_release.fd", "v10.2.0"),
        ])
        .unwrap();
    assert_eq!(store.get("module.apt.status").as_deref(), Some("ok"));
    assert_eq!(store.get("github_release.fd").as_deref(), Some("v10.2.0"));

    // Updating one key preserves others and retains v1 key=value format
    store.set("module.apt.status", "failed").unwrap();
    let raw = fs::read_to_string(&state_path).unwrap();
    assert!(raw.lines().any(|l| l == "github_release.fd=v10.2.0"));
    assert!(raw.lines().any(|l| l == "module.apt.status=failed"));
    assert_eq!(
        raw.lines()
            .filter(|l| l.starts_with("module.apt.status="))
            .count(),
        1
    );

    // Invalid keys/values rejected
    assert!(store.set("bad key", "v").is_err());
    assert!(store.set("bad=key", "v").is_err());
    assert!(store.set("k", "line1\nline2").is_err());

    let cfg_json = json!({"apt": {"enabled": true}, "dns": {"enabled": true}});
    let snap = store
        .save_run_context(
            "run-20261225",
            &cfg_json,
            &["ubuntu".to_string()],
            &[ModuleId::Apt, ModuleId::Dns],
            true,
            false,
            false,
            true,
            false,
            false,
        )
        .unwrap();
    assert!(snap.config_path.is_file());
    let run_dir_mode = fs::metadata(snap.config_path.parent().unwrap())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    let cfg_mode = fs::metadata(&snap.config_path)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(run_dir_mode, 0o700);
    assert_eq!(cfg_mode, 0o600);
    let saved_bytes = fs::read(&snap.config_path).unwrap();
    assert_eq!(snap.config_sha256, sha256_hex(&saved_bytes));
    let saved_val: serde_json::Value = serde_json::from_slice(&saved_bytes).unwrap();
    assert_eq!(saved_val["users"], json!(["ubuntu"]));

    let failed = store.load_failed_run().unwrap();
    assert_eq!(failed.config_path, snap.config_path);
    assert_eq!(failed.failed_modules, vec![ModuleId::Apt, ModuleId::Dns]);
    assert!(failed.force);
    assert!(!failed.restore_config);
    assert!(!failed.accept_drift);
    assert!(failed.no_upgrade);

    // Missing saved config error
    fs::remove_file(&snap.config_path).unwrap();
    assert!(matches!(
        store.load_failed_run(),
        Err(StateError::MissingSavedConfig(_))
    ));
}

#[test]
fn reconcile_three_way_decisions() {
    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");
    let mut rec = Reconciler::new(state_dir.clone(), default_reconcile_opts("run-1"));

    // Fresh resource -> Apply
    let action = rec
        .decide(ModuleId::Dns, "dns.conf", None, "v1", "absent", false)
        .unwrap();
    assert_eq!(action, ReconcileAction::Apply);

    // Accept writes v1 schema baseline with 0600 inside 0700 baselines dir
    rec.accept(ModuleId::Dns, "dns.conf", None, "v1", "v1", true)
        .unwrap();
    let baseline_path = state_dir.join("baselines/dns.conf.json");
    let dir_mode = fs::metadata(state_dir.join("baselines"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    let file_mode = fs::metadata(&baseline_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(dir_mode, 0o700);
    assert_eq!(file_mode, 0o600);
    let saved: Baseline =
        serde_json::from_str(&fs::read_to_string(&baseline_path).unwrap()).unwrap();
    assert_eq!(
        saved,
        Baseline {
            schema_version: 1,
            desired: "v1".to_string(),
            observed: "v1".to_string(),
            run_id: "run-1".to_string(),
            accepted_drift: false,
            accepted_at: None,
        }
    );

    // Matching desired == observed -> Unchanged
    let action = rec
        .decide(ModuleId::Dns, "dns.conf", None, "v1", "v1", false)
        .unwrap();
    assert_eq!(action, ReconcileAction::Unchanged);

    // YAML updated while observed == baseline -> Apply
    let action = rec
        .decide(ModuleId::Dns, "dns.conf", None, "v2", "v1", false)
        .unwrap();
    assert_eq!(action, ReconcileAction::Apply);

    // External edit while desired updated -> Drift
    let action = rec
        .decide(ModuleId::Dns, "dns.conf", None, "v2", "manual", false)
        .unwrap();
    assert_eq!(action, ReconcileAction::Drift);

    // --restore-config overrides Drift -> Apply
    let mut restore_opts = default_reconcile_opts("run-2");
    restore_opts.restore_config = true;
    let mut restore_rec = Reconciler::new(state_dir.clone(), restore_opts);
    assert_eq!(
        restore_rec
            .decide(ModuleId::Dns, "dns.conf", None, "v2", "manual", false)
            .unwrap(),
        ReconcileAction::Apply
    );

    // --force overrides Drift -> Apply
    let mut force_opts = default_reconcile_opts("run-3");
    force_opts.force = true;
    let mut force_rec = Reconciler::new(state_dir.clone(), force_opts);
    assert_eq!(
        force_rec
            .decide(ModuleId::Dns, "dns.conf", None, "v2", "manual", false)
            .unwrap(),
        ReconcileAction::Apply
    );

    // Legacy without baseline -> Drift
    let action = rec
        .decide(
            ModuleId::Fail2ban,
            "fail2ban.jail",
            None,
            "new",
            "existing",
            true,
        )
        .unwrap();
    assert_eq!(action, ReconcileAction::Drift);

    // Pending journal rescues matching before or after, rejects third edit
    rec.begin("fail2ban.jail", "new", "existing").unwrap();
    assert_eq!(
        rec.decide(
            ModuleId::Fail2ban,
            "fail2ban.jail",
            None,
            "new",
            "existing",
            true,
        )
        .unwrap(),
        ReconcileAction::Apply
    );
    rec.checkpoint("fail2ban.jail", "intermediate").unwrap();
    assert_eq!(
        rec.decide(
            ModuleId::Fail2ban,
            "fail2ban.jail",
            None,
            "new",
            "intermediate",
            true,
        )
        .unwrap(),
        ReconcileAction::Apply
    );
    assert_eq!(
        rec.decide(
            ModuleId::Fail2ban,
            "fail2ban.jail",
            None,
            "new",
            "third-party-edit",
            true,
        )
        .unwrap(),
        ReconcileAction::Drift
    );

    // Corrupt baseline JSON -> error and summary state unknown
    let corrupt_path = state_dir.join("baselines/kernel.sysctl.json");
    fs::write(&corrupt_path, "{not valid json").unwrap();
    let err = rec
        .decide(ModuleId::Kernel, "kernel.sysctl", None, "d", "o", false)
        .unwrap_err();
    assert!(matches!(err, ReconcileError::InvalidBaseline { .. }));
    assert_eq!(
        rec.module_summary(ModuleId::Kernel).configuration_state,
        "unknown"
    );
}

#[test]
fn reconcile_system_file_detects_toctou_and_writes_backup() {
    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");
    let source = tmp.path().join("src.conf");
    let dest = tmp.path().join("etc/test.conf");
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    fs::write(&source, "new-content\n").unwrap();
    fs::write(&dest, "old-content\n").unwrap();

    // File value formats: absent, regular sha256, symlink, not-a-file
    assert_eq!(file_value(&tmp.path().join("missing")).unwrap(), "absent");
    assert_eq!(file_value(&source).unwrap(), sha256_hex(b"new-content\n"));
    let link = tmp.path().join("link.conf");
    symlink(&source, &link).unwrap();
    assert_eq!(
        file_value(&link).unwrap(),
        format!("symlink:{}", source.display())
    );
    assert_eq!(file_value(dest.parent().unwrap()).unwrap(), "not-a-file");

    // Apply writes backup and updates destination atomically
    let mut rec = Reconciler::new(state_dir.clone(), default_reconcile_opts("run-42"));
    let req = FileReconcileRequest {
        module: ModuleId::Dns,
        key: "dns.test_conf",
        label: Some("DNS config"),
        source: &source,
        destination: &dest,
        mode: 0o644,
        legacy: false,
    };
    let action = reconcile_system_file(&mut rec, &req).unwrap();
    assert_eq!(action, ReconcileAction::Apply);
    assert_eq!(fs::read_to_string(&dest).unwrap(), "new-content\n");
    let backup_path = state_dir.join("baselines/dns.test_conf.run-42.bak");
    assert_eq!(fs::read_to_string(&backup_path).unwrap(), "old-content\n");

    // TOCTOU: concurrent edit during inspection aborts without overwriting
    fs::write(&source, "v3-content\n").unwrap();
    let dest_clone = dest.clone();
    let err = reconcile_system_file_with_hook(&mut rec, &req, move || {
        fs::write(&dest_clone, "concurrent-admin-edit\n").unwrap();
        Ok(())
    })
    .unwrap_err();
    assert!(matches!(err, ReconcileError::Toctou(_)));
    assert_eq!(
        fs::read_to_string(&dest).unwrap(),
        "concurrent-admin-edit\n"
    );
}

#[test]
fn status_json_matches_schema_v1_exact_shape() {
    let tmp = TempDir::new().unwrap();
    let mut rec = Reconciler::new(tmp.path().join("state"), default_reconcile_opts("run-99"));

    // unknown > drifted > pending > in_sync > not_checked
    rec.report(
        ModuleId::Apt,
        "apt.a",
        Some("APT source"),
        ResourceState::InSync,
        "a",
        "a",
        "ok",
        true,
    );
    rec.report(
        ModuleId::Apt,
        "apt.b",
        Some("APT pin"),
        ResourceState::Pending,
        "x",
        "y",
        "needs update",
        false,
    );
    rec.report(
        ModuleId::Apt,
        "apt.c",
        Some("APT hold"),
        ResourceState::Drifted,
        "e",
        "o",
        "edited locally",
        false,
    );
    rec.report(
        ModuleId::Apt,
        "apt.d",
        Some("APT key"),
        ResourceState::Unknown,
        "k",
        "?",
        "corrupt",
        false,
    );
    rec.report(
        ModuleId::Dns,
        "dns.a",
        None,
        ResourceState::InSync,
        "1",
        "1",
        "ok",
        false,
    );
    rec.report(
        ModuleId::Dns,
        "dns.b",
        None,
        ResourceState::Pending,
        "2",
        "1",
        "pending",
        false,
    );
    rec.report(
        ModuleId::Shell,
        "shell.rc",
        None,
        ResourceState::InSync,
        "s",
        "s",
        "verified",
        false,
    );

    let mut last_outcomes = BTreeMap::new();
    last_outcomes.insert(ModuleId::Apt, "failed".to_string());
    last_outcomes.insert(ModuleId::Shell, "ok".to_string());

    let status = rec.build_status_json(
        "2.0.0",
        "run-99",
        "/opt/vm-init/config/vm-init.yml",
        "deadbeef",
        &[
            ModuleReportInput {
                module: ModuleId::Apt,
                status: ModuleStatus::Failed,
                detail: "drift".to_string(),
                elapsed_seconds: 1.5,
                last_outcome: last_outcomes
                    .get(&ModuleId::Apt)
                    .cloned()
                    .unwrap_or_default(),
                desired_state_override: None,
            },
            ModuleReportInput {
                module: ModuleId::Dns,
                status: ModuleStatus::NeedsAction,
                detail: "pending".to_string(),
                elapsed_seconds: 0.2,
                last_outcome: String::new(),
                desired_state_override: None,
            },
            ModuleReportInput {
                module: ModuleId::Shell,
                status: ModuleStatus::Ok,
                detail: "healthy".to_string(),
                elapsed_seconds: 0.4,
                last_outcome: last_outcomes
                    .get(&ModuleId::Shell)
                    .cloned()
                    .unwrap_or_default(),
                desired_state_override: None,
            },
            ModuleReportInput {
                module: ModuleId::Yazi,
                status: ModuleStatus::Skipped,
                detail: "disabled".to_string(),
                elapsed_seconds: 0.0,
                last_outcome: String::new(),
                desired_state_override: None,
            },
        ],
        &[StatusMessage {
            kind: "warning".to_string(),
            module: "apt".to_string(),
            summary: "check apt".to_string(),
            message: "re-run with --restore-config".to_string(),
        }],
    );

    assert!(has_failure(&status));
    let val = serde_json::to_value(&status).unwrap();
    assert_eq!(val["schema_version"], json!(1));
    assert_eq!(val["version"], json!("2.0.0"));
    assert_eq!(val["run_id"], json!("run-99"));
    assert_eq!(val["config"], json!("/opt/vm-init/config/vm-init.yml"));
    assert_eq!(val["config_sha256"], json!("deadbeef"));
    assert_eq!(val["messages"].as_array().unwrap().len(), 1);

    let apt = &val["modules"][0];
    assert_eq!(apt["name"], json!("apt"));
    assert_eq!(apt["status"], json!("failed"));
    assert_eq!(apt["desired_state"], json!("managed"));
    assert_eq!(apt["observed_state"], json!("drifted"));
    assert_eq!(apt["configuration_state"], json!("unknown"));
    assert_eq!(apt["changed"], json!(true));
    assert_eq!(apt["differences"].as_array().unwrap().len(), 3);

    let dns = &val["modules"][1];
    assert_eq!(dns["configuration_state"], json!("pending"));
    assert_eq!(dns["observed_state"], json!("needs_action"));

    let shell = &val["modules"][2];
    assert_eq!(shell["configuration_state"], json!("in_sync"));
    assert_eq!(shell["observed_state"], json!("healthy"));

    let yazi = &val["modules"][3];
    assert_eq!(yazi["configuration_state"], json!("not_checked"));
    assert_eq!(yazi["desired_state"], json!("not_managed"));
    assert_eq!(yazi["observed_state"], json!("not_checked"));
}

#[test]
fn reconcile_service_and_repository_use_cmd_exec() {
    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");

    // Service: masked -> unmask -> enable -> start
    {
        let mut rec = Reconciler::new(state_dir.clone(), default_reconcile_opts("svc-1"));
        let cmd = FakeCmd::new(&["systemctl"]);
        cmd.push_capture(1, "masked\n", ""); // initial is-enabled
        cmd.push_status(0); // unmask
        cmd.push_capture(1, "disabled\n", ""); // is-enabled after unmask
        cmd.push_status(0); // enable
        cmd.push_status(0); // is-enabled --quiet
        cmd.push_status(3); // is-active --quiet (stopped)
        cmd.push_status(0); // start
        cmd.push_status(0); // is-active --quiet (active)

        let action =
            reconcile_service(&mut rec, &cmd, ModuleId::Fail2ban, "fail2ban", false).unwrap();
        assert_eq!(action, ReconcileAction::Apply);
        let calls = cmd.recorded_calls();
        assert!(calls.contains(&"systemctl unmask fail2ban".to_string()));
        assert!(calls.contains(&"systemctl enable fail2ban".to_string()));
        assert!(calls.contains(&"systemctl start fail2ban".to_string()));
    }

    // Repository: missing gpg returns MissingCommand on Apply
    {
        let mut rec = Reconciler::new(state_dir.clone(), default_reconcile_opts("repo-0"));
        let cmd = FakeCmd::new(&[]);
        let spec = RepositorySpec {
            module: ModuleId::Docker,
            list_path: &tmp.path().join("docker.list"),
            keyring_path: &tmp.path().join("docker.gpg"),
            key_url: "https://example.invalid/docker.asc",
            source_line:
                "deb [signed-by=/etc/apt/keyrings/docker.gpg] https://example.invalid noble stable",
            legacy: false,
            mode: RepositoryMode::Apply,
        };
        let err = reconcile_repository(&mut rec, &cmd, &spec).unwrap_err();
        assert!(matches!(err, ReconcileError::MissingCommand(c) if c == "gpg"));
    }

    // Repository: downloads armored PGP key, dearmors, writes keyring & list, runs apt-get update -q
    {
        let mut rec = Reconciler::new(state_dir.clone(), default_reconcile_opts("repo-1"));
        let mut cmd = FakeCmd::new(&["gpg"]);
        cmd.download_bytes = Some(b"-----BEGIN PGP PUBLIC KEY BLOCK-----\nfake\n".to_vec());
        cmd.dearmor_bytes = b"binary-keyring-data".to_vec();
        cmd.push_status(0); // show-keys on download
        cmd.push_status(0); // dearmor
        cmd.push_status(0); // show-keys on installed keyring
        cmd.push_status(0); // apt-get update -q

        let list_path = tmp.path().join("apt/docker.list");
        let keyring_path = tmp.path().join("keyrings/docker.gpg");
        let source_line =
            "deb [signed-by=/etc/apt/keyrings/docker.gpg] https://example.invalid noble stable";
        let spec = RepositorySpec {
            module: ModuleId::Docker,
            list_path: &list_path,
            keyring_path: &keyring_path,
            key_url: "https://example.invalid/docker.asc",
            source_line,
            legacy: false,
            mode: RepositoryMode::Apply,
        };
        let action = reconcile_repository(&mut rec, &cmd, &spec).unwrap();
        assert_eq!(action, ReconcileAction::Apply);
        assert_eq!(fs::read(&keyring_path).unwrap(), b"binary-keyring-data");
        assert_eq!(
            fs::read_to_string(&list_path).unwrap(),
            format!("{source_line}\n")
        );
        assert!(cmd
            .recorded_calls()
            .contains(&"apt-get update -q".to_string()));
    }

    // Repository: corrupt baseline JSON reports Unknown and emits LogLevel::Fail
    {
        let corrupt_state = tmp.path().join("corrupt-repo-state");
        let baselines = corrupt_state.join("baselines");
        fs::create_dir_all(&baselines).unwrap();
        fs::write(baselines.join("docker.repository.json"), "{corrupt").unwrap();
        let (tx, rx) = unbounded();
        let mut rec =
            Reconciler::new(corrupt_state, default_reconcile_opts("repo-corrupt")).with_events(tx);
        let cmd = FakeCmd::new(&["gpg"]);
        let spec = RepositorySpec {
            module: ModuleId::Docker,
            list_path: &tmp.path().join("missing.list"),
            keyring_path: &tmp.path().join("missing.gpg"),
            key_url: "https://example.invalid/docker.asc",
            source_line: "deb https://example.invalid noble stable",
            legacy: false,
            mode: RepositoryMode::Apply,
        };
        let err = reconcile_repository(&mut rec, &cmd, &spec).unwrap_err();
        assert!(matches!(err, ReconcileError::InvalidBaseline { .. }));
        assert_eq!(
            rec.module_summary(ModuleId::Docker).configuration_state,
            "unknown"
        );
        let events: Vec<AppEvent> = rx.try_iter().collect();
        assert!(events.iter().any(|ev| matches!(
            ev,
            AppEvent::LogLine {
                module: Some(ModuleId::Docker),
                level: LogLevel::Fail,
                ..
            }
        )));
    }

    // Repository: valid baseline envelope with malformed desired JSON reports Unknown and fails
    {
        let bad_desired_state = tmp.path().join("bad-desired-repo-state");
        let baselines = bad_desired_state.join("baselines");
        fs::create_dir_all(&baselines).unwrap();
        fs::write(
            baselines.join("docker.repository.json"),
            r#"{"schema_version":1,"desired":"not-json","observed":"{}","run_id":"r0"}"#,
        )
        .unwrap();
        let (tx, rx) = unbounded();
        let mut rec = Reconciler::new(
            bad_desired_state,
            default_reconcile_opts("repo-bad-desired"),
        )
        .with_events(tx);
        let cmd = FakeCmd::new(&["gpg"]);
        let spec = RepositorySpec {
            module: ModuleId::Docker,
            list_path: &tmp.path().join("missing.list"),
            keyring_path: &tmp.path().join("missing.gpg"),
            key_url: "https://example.invalid/docker.asc",
            source_line: "deb https://example.invalid noble stable",
            legacy: false,
            mode: RepositoryMode::Apply,
        };
        let err = reconcile_repository(&mut rec, &cmd, &spec).unwrap_err();
        assert!(matches!(err, ReconcileError::InvalidBaseline { .. }));
        assert_eq!(
            rec.module_summary(ModuleId::Docker).configuration_state,
            "unknown"
        );
        let events: Vec<AppEvent> = rx.try_iter().collect();
        assert!(events.iter().any(|ev| matches!(
            ev,
            AppEvent::LogLine {
                module: Some(ModuleId::Docker),
                level: LogLevel::Fail,
                ..
            }
        )));
    }
}

#[test]
fn layout_honors_custom_state_dir_and_state_file_and_skips_legacy_state_migration() {
    let tmp = TempDir::new().unwrap();
    let prefix = tmp.path().join("vm-init");
    let legacy_root = tmp.path().join("legacy-root");
    let custom_state_dir = tmp.path().join("custom-state");
    let custom_state_file = tmp.path().join("custom-state-file");

    let legacy_state = legacy_root.join("var/lib/vm-init");
    let legacy_cfg = legacy_root.join("etc/vm-init");
    fs::create_dir_all(&legacy_state).unwrap();
    fs::create_dir_all(&legacy_cfg).unwrap();
    // Put firewall-pending in legacy state: custom VM_INIT_STATE_DIR must skip legacy state
    // migration entirely instead of blocking on or moving /var/lib/vm-init.
    fs::write(legacy_state.join("firewall-pending"), "1").unwrap();
    fs::write(legacy_state.join("state"), "legacy=1\n").unwrap();
    fs::write(legacy_cfg.join("vm-init.yml"), "users: [ubuntu]\n").unwrap();

    let mut env: BTreeMap<String, String> = BTreeMap::new();
    env.insert(
        "VM_INIT_PREFIX".to_string(),
        prefix.to_string_lossy().into_owned(),
    );
    env.insert(
        "VM_INIT_LEGACY_ROOT".to_string(),
        legacy_root.to_string_lossy().into_owned(),
    );
    env.insert(
        "VM_INIT_STATE_DIR".to_string(),
        custom_state_dir.to_string_lossy().into_owned(),
    );
    env.insert(
        "VM_INIT_STATE_FILE".to_string(),
        custom_state_file.to_string_lossy().into_owned(),
    );

    let mut layout = Layout::from_env_lookup(|k| env.get(k).map(std::ffi::OsString::from)).unwrap();
    assert_eq!(layout.state_dir, custom_state_dir);
    assert_eq!(layout.state_file, custom_state_file);

    let outcome = migrate_legacy_layout(&mut layout).unwrap();
    assert!(outcome.new_run_lock.is_none());
    // Legacy state left untouched and NOT migrated to <prefix>/state.
    assert!(legacy_state.is_dir());
    assert!(!legacy_state
        .symlink_metadata()
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(!prefix.join("state").exists());
    assert_eq!(layout.state_dir, custom_state_dir);
    assert_eq!(layout.state_file, custom_state_file);
    // Legacy config WAS still migrated cleanly.
    assert_eq!(
        fs::read_to_string(prefix.join("config/vm-init.yml")).unwrap(),
        "users: [ubuntu]\n"
    );

    // When VM_INIT_STATE_DIR is unset (default) and VM_INIT_STATE_FILE is custom, state_dir
    // migrates cleanly while preserving custom state_file.
    let tmp2 = TempDir::new().unwrap();
    let prefix2 = tmp2.path().join("vm-init");
    let legacy_root2 = tmp2.path().join("legacy-root");
    let legacy_state2 = legacy_root2.join("var/lib/vm-init");
    let custom_file2 = tmp2.path().join("my-custom-state");
    fs::create_dir_all(&legacy_state2).unwrap();
    fs::write(legacy_state2.join("state"), "k=v\n").unwrap();

    let mut env2: BTreeMap<String, String> = BTreeMap::new();
    env2.insert(
        "VM_INIT_PREFIX".to_string(),
        prefix2.to_string_lossy().into_owned(),
    );
    env2.insert(
        "VM_INIT_LEGACY_ROOT".to_string(),
        legacy_root2.to_string_lossy().into_owned(),
    );
    env2.insert(
        "VM_INIT_STATE_FILE".to_string(),
        custom_file2.to_string_lossy().into_owned(),
    );
    let mut layout2 =
        Layout::from_env_lookup(|k| env2.get(k).map(std::ffi::OsString::from)).unwrap();
    assert_eq!(layout2.state_dir, legacy_state2);
    assert_eq!(layout2.state_file, custom_file2);
    let outcome2 = migrate_legacy_layout(&mut layout2).unwrap();
    assert!(outcome2.new_run_lock.is_some());
    assert_eq!(layout2.state_dir, prefix2.join("state"));
    assert_eq!(layout2.state_file, custom_file2);
}

#[test]
fn state_store_persists_purge_and_cli_users_explicit_and_defaults_legacy_false() {
    let tmp = TempDir::new().unwrap();
    let state_path = tmp.path().join("state/state");
    let store = StateStore::open(state_path.clone());
    let cfg_json = json!({"apt": {"enabled": false}});

    let snap = store
        .save_run_context(
            "run-purge-1",
            &cfg_json,
            &["alice".to_string()],
            &[ModuleId::Apt],
            false,
            false,
            false,
            false,
            true,
            true,
        )
        .unwrap();
    assert_eq!(store.get("last.purge").as_deref(), Some("1"));
    assert_eq!(store.get("last.cli_users_explicit").as_deref(), Some("1"));
    assert_eq!(store.get("last.accept_drift").as_deref(), Some("0"));

    let failed = store.load_failed_run().unwrap();
    assert!(failed.purge);
    assert!(failed.cli_users_explicit);
    assert!(!failed.accept_drift);

    // Legacy state file without last.purge, last.cli_users_explicit, or last.accept_drift defaults to false.
    let legacy_path = tmp.path().join("legacy/state");
    let legacy_store = StateStore::open(legacy_path);
    legacy_store
        .set_many(&[
            ("last.config", &snap.config_path.to_string_lossy()),
            ("last.failed", "apt"),
        ])
        .unwrap();
    let legacy_failed = legacy_store.load_failed_run().unwrap();
    assert!(!legacy_failed.purge);
    assert!(!legacy_failed.cli_users_explicit);
    assert!(!legacy_failed.accept_drift);
}

#[test]
fn remove_repository_preserves_drifted_repo_and_removes_clean_repo_and_baseline() {
    let tmp = TempDir::new().unwrap();
    let source_line =
        "deb [signed-by=/etc/apt/keyrings/docker.gpg] https://example.invalid noble stable";

    // Helper: seed clean repo + baseline via reconcile_repository
    let seed = |name: &str| {
        let root = tmp.path().join(name);
        let state_dir = root.join("state");
        let list_path = root.join("apt/docker.list");
        let keyring_path = root.join("keyrings/docker.gpg");
        let mut rec = Reconciler::new(state_dir.clone(), default_reconcile_opts("seed-1"));
        let mut cmd = FakeCmd::new(&["gpg"]);
        cmd.download_bytes = Some(b"-----BEGIN PGP PUBLIC KEY BLOCK-----\nfake\n".to_vec());
        cmd.dearmor_bytes = b"binary-keyring-data".to_vec();
        let spec = RepositorySpec {
            module: ModuleId::Docker,
            list_path: &list_path,
            keyring_path: &keyring_path,
            key_url: "https://example.invalid/docker.asc",
            source_line,
            legacy: false,
            mode: RepositoryMode::Apply,
        };
        reconcile_repository(&mut rec, &cmd, &spec).unwrap();
        (state_dir, list_path, keyring_path)
    };

    // 1. Inspect leaves files, baseline, and skips apt-get update -q
    {
        let (state_dir, list_path, keyring_path) = seed("inspect");
        let mut rec = Reconciler::new(state_dir.clone(), default_reconcile_opts("insp-1"));
        let cmd = FakeCmd::new(&["gpg"]);
        let spec = RepositoryRemoveSpec {
            module: ModuleId::Docker,
            list_path: &list_path,
            keyring_path: &keyring_path,
            legacy: false,
            mode: RepositoryMode::Inspect,
        };
        let action = remove_repository(&mut rec, &cmd, &spec).unwrap();
        assert_eq!(action, ReconcileAction::Apply);
        assert!(list_path.is_file());
        assert!(keyring_path.is_file());
        assert!(state_dir.join("baselines/docker.repository.json").is_file());
        assert!(!cmd
            .recorded_calls()
            .contains(&"apt-get update -q".to_string()));
    }

    // 2. Clean Apply deletes list, keyring, baseline, pending journal, creates backups, and runs apt-get update -q
    {
        let (state_dir, list_path, keyring_path) = seed("clean");
        let pending = state_dir.join("baselines/docker.repository.json.pending");
        fs::write(
            &pending,
            r#"{"schema_version":1,"desired":"d","before":"b","after":"a"}"#,
        )
        .unwrap();
        let mut rec = Reconciler::new(state_dir.clone(), default_reconcile_opts("rm-1"));
        let cmd = FakeCmd::new(&["gpg"]);
        let spec = RepositoryRemoveSpec {
            module: ModuleId::Docker,
            list_path: &list_path,
            keyring_path: &keyring_path,
            legacy: false,
            mode: RepositoryMode::Apply,
        };
        let action = remove_repository(&mut rec, &cmd, &spec).unwrap();
        assert_eq!(action, ReconcileAction::Apply);
        assert!(!list_path.exists());
        assert!(!keyring_path.exists());
        assert!(!state_dir.join("baselines/docker.repository.json").exists());
        assert!(!pending.exists());
        assert!(state_dir
            .join("baselines/docker.repository.docker.list.rm-1.bak")
            .is_file());
        assert!(state_dir
            .join("baselines/docker.repository.docker.gpg.rm-1.bak")
            .is_file());
        assert!(cmd
            .recorded_calls()
            .contains(&"apt-get update -q".to_string()));
        let summary = rec.module_summary(ModuleId::Docker);
        assert_eq!(summary.configuration_state, "in_sync");
        assert!(summary.changed);
    }

    // 3. Drifted list returns Err(Drift) without deleting; restore_config=true removes cleanly
    {
        let (state_dir, list_path, keyring_path) = seed("drift");
        fs::write(&list_path, "deb https://custom.example noble main\n").unwrap();
        let mut rec = Reconciler::new(state_dir.clone(), default_reconcile_opts("rm-drift"));
        let cmd = FakeCmd::new(&["gpg"]);
        let spec = RepositoryRemoveSpec {
            module: ModuleId::Docker,
            list_path: &list_path,
            keyring_path: &keyring_path,
            legacy: false,
            mode: RepositoryMode::Apply,
        };
        let err = remove_repository(&mut rec, &cmd, &spec).unwrap_err();
        assert!(matches!(err, ReconcileError::Drift { .. }));
        assert!(list_path.is_file());
        assert!(keyring_path.is_file());
        assert!(state_dir.join("baselines/docker.repository.json").is_file());
        assert!(!cmd
            .recorded_calls()
            .contains(&"apt-get update -q".to_string()));

        let mut restore_opts = default_reconcile_opts("rm-restore");
        restore_opts.restore_config = true;
        let mut restore_rec = Reconciler::new(state_dir.clone(), restore_opts);
        let restore_cmd = FakeCmd::new(&["gpg"]);
        let action = remove_repository(&mut restore_rec, &restore_cmd, &spec).unwrap();
        assert_eq!(action, ReconcileAction::Apply);
        assert!(!list_path.exists());
        assert!(!keyring_path.exists());
        assert!(!state_dir.join("baselines/docker.repository.json").exists());
        assert!(restore_cmd
            .recorded_calls()
            .contains(&"apt-get update -q".to_string()));
    }

    // 4. Already absent skips apt-get update -q unless pending journal exists
    {
        let (state_dir, list_path, keyring_path) = seed("absent");
        fs::remove_file(&list_path).unwrap();
        fs::remove_file(&keyring_path).unwrap();
        let mut rec = Reconciler::new(state_dir.clone(), default_reconcile_opts("rm-absent"));
        let cmd = FakeCmd::new(&["gpg"]);
        let spec = RepositoryRemoveSpec {
            module: ModuleId::Docker,
            list_path: &list_path,
            keyring_path: &keyring_path,
            legacy: false,
            mode: RepositoryMode::Apply,
        };
        let action = remove_repository(&mut rec, &cmd, &spec).unwrap();
        assert_eq!(action, ReconcileAction::Unchanged);
        assert!(!state_dir.join("baselines/docker.repository.json").exists());
        assert!(!cmd
            .recorded_calls()
            .contains(&"apt-get update -q".to_string()));

        // Pending journal present with files already absent -> runs apt-get update -q and clears both
        let pending = state_dir.join("baselines/docker.repository.json.pending");
        fs::write(
            &pending,
            r#"{"schema_version":1,"desired":"d","before":"b","after":"a"}"#,
        )
        .unwrap();
        let mut rec2 = Reconciler::new(state_dir.clone(), default_reconcile_opts("rm-absent-2"));
        let cmd2 = FakeCmd::new(&["gpg"]);
        let action2 = remove_repository(&mut rec2, &cmd2, &spec).unwrap();
        assert_eq!(action2, ReconcileAction::Unchanged);
        assert!(!pending.exists());
        assert!(cmd2
            .recorded_calls()
            .contains(&"apt-get update -q".to_string()));
    }

    // 5. remove_baseline respects readonly mode and ignores missing files
    {
        let state_dir = tmp.path().join("rm-baseline");
        let baselines = state_dir.join("baselines");
        fs::create_dir_all(&baselines).unwrap();
        let bpath = baselines.join("yazi.repository.json");
        let ppath = baselines.join("yazi.repository.json.pending");
        fs::write(&bpath, "{}").unwrap();
        fs::write(&ppath, "{}").unwrap();

        let mut ro_opts = default_reconcile_opts("ro-1");
        ro_opts.readonly = true;
        let ro_rec = Reconciler::new(state_dir.clone(), ro_opts);
        ro_rec.remove_baseline("yazi.repository").unwrap();
        assert!(bpath.exists());
        assert!(ppath.exists());

        let rw_rec = Reconciler::new(state_dir, default_reconcile_opts("rw-1"));
        rw_rec.remove_baseline("yazi.repository").unwrap();
        assert!(!bpath.exists());
        assert!(!ppath.exists());
        rw_rec.remove_baseline("yazi.repository").unwrap();
    }
}

#[test]
fn status_json_serializes_pending_removal_and_removed_with_desired_absent() {
    let tmp = TempDir::new().unwrap();
    let rec = Reconciler::new(tmp.path().join("state"), default_reconcile_opts("run-rm"));

    let status = rec.build_status_json(
        "2.1.0",
        "run-rm",
        "/opt/vm-init/config/vm-init.yml",
        "cafebabe",
        &[
            ModuleReportInput {
                module: ModuleId::Docker,
                status: ModuleStatus::PendingRemoval,
                detail: "pending removal".to_string(),
                elapsed_seconds: 0.1,
                last_outcome: String::new(),
                desired_state_override: None,
            },
            ModuleReportInput {
                module: ModuleId::Yazi,
                status: ModuleStatus::Removed,
                detail: "removed".to_string(),
                elapsed_seconds: 0.2,
                last_outcome: "removed".to_string(),
                desired_state_override: None,
            },
            ModuleReportInput {
                module: ModuleId::Dns,
                status: ModuleStatus::Warned,
                detail: "drift during removal".to_string(),
                elapsed_seconds: 0.3,
                last_outcome: "warned".to_string(),
                desired_state_override: Some("absent".to_string()),
            },
        ],
        &[],
    );

    assert!(has_failure_for_mode(&status, true));
    assert!(!has_failure_for_mode(&status, false));
    assert!(!has_failure(&status));

    let val = serde_json::to_value(&status).unwrap();
    let docker = &val["modules"][0];
    assert_eq!(docker["status"], json!("pending_removal"));
    assert_eq!(docker["desired_state"], json!("absent"));
    assert_eq!(docker["observed_state"], json!("present"));

    let yazi = &val["modules"][1];
    assert_eq!(yazi["status"], json!("removed"));
    assert_eq!(yazi["desired_state"], json!("absent"));
    assert_eq!(yazi["observed_state"], json!("absent"));

    let dns = &val["modules"][2];
    assert_eq!(dns["status"], json!("warned"));
    assert_eq!(dns["desired_state"], json!("absent"));
    assert_eq!(dns["observed_state"], json!("warnings"));

    assert_eq!(
        serde_json::to_value(LogLevel::Removed).unwrap(),
        json!("removed")
    );
}

#[test]
fn format_restore_command_omits_user_when_cli_users_not_explicit() {
    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");

    // cli_users_explicit = false -> restore command omits --user
    let (tx1, rx1) = unbounded();
    let mut opts1 = default_reconcile_opts("fmt-1");
    opts1.target_users = vec!["alice".to_string()];
    opts1.cli_users_explicit = false;
    let mut rec1 = Reconciler::new(state_dir.clone(), opts1).with_events(tx1);
    let action1 = rec1
        .decide(
            ModuleId::Shell,
            "shell.account.alice",
            None,
            "v2",
            "manual",
            true,
        )
        .unwrap();
    assert_eq!(action1, ReconcileAction::Drift);
    let restore1 = rx1
        .try_iter()
        .find_map(|ev| match ev {
            AppEvent::LogLine { message, .. } if message.starts_with("Restore with:") => {
                Some(message)
            }
            _ => None,
        })
        .expect("expected restore command log line");
    assert!(
        !restore1.contains("--user"),
        "unexpected --user in: {restore1}"
    );

    // cli_users_explicit = true -> restore command includes --user alice
    let (tx2, rx2) = unbounded();
    let mut opts2 = default_reconcile_opts("fmt-2");
    opts2.target_users = vec!["alice".to_string()];
    opts2.cli_users_explicit = true;
    let mut rec2 = Reconciler::new(state_dir, opts2).with_events(tx2);
    let action2 = rec2
        .decide(
            ModuleId::Shell,
            "shell.account.alice",
            None,
            "v2",
            "manual",
            true,
        )
        .unwrap();
    assert_eq!(action2, ReconcileAction::Drift);
    let restore2 = rx2
        .try_iter()
        .find_map(|ev| match ev {
            AppEvent::LogLine { message, .. } if message.starts_with("Restore with:") => {
                Some(message)
            }
            _ => None,
        })
        .expect("expected restore command log line");
    assert!(
        restore2.contains("--user alice"),
        "expected --user alice in: {restore2}"
    );
}

#[cfg(target_os = "linux")]
#[repr(C)]
struct CapUserHeader {
    version: u32,
    pid: i32,
}

#[cfg(target_os = "linux")]
#[repr(C)]
#[derive(Clone, Copy)]
struct CapUserData {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

#[cfg(target_os = "linux")]
const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;
#[cfg(target_os = "linux")]
const CAP_DAC_OVERRIDE_BIT: u32 = 1 << 1;

/// Blocks unlinking `file` inside `dir` even when tests run as `root` (e.g. CI
/// containers with `CAP_DAC_OVERRIDE`), restoring state automatically on drop.
struct BlockUnlinkGuard {
    dir: PathBuf,
    dir_locked: bool,
    #[cfg(target_os = "linux")]
    saved_caps: Option<[CapUserData; 2]>,
    #[cfg(target_os = "macos")]
    immutable_file: Option<PathBuf>,
}

impl BlockUnlinkGuard {
    fn new(dir: &Path, file: &Path) -> Self {
        let _ = file;
        let mut guard = Self {
            dir: dir.to_path_buf(),
            dir_locked: false,
            #[cfg(target_os = "linux")]
            saved_caps: None,
            #[cfg(target_os = "macos")]
            immutable_file: None,
        };

        #[cfg(target_os = "linux")]
        {
            let mut header = CapUserHeader {
                version: LINUX_CAPABILITY_VERSION_3,
                pid: 0,
            };
            let mut data = [CapUserData {
                effective: 0,
                permitted: 0,
                inheritable: 0,
            }; 2];
            // SAFETY: `capget` with version 3 and pid 0 reads the calling
            // thread's capability sets into two `CapUserData` structs.
            let rc = unsafe {
                libc::syscall(
                    libc::SYS_capget,
                    std::ptr::addr_of_mut!(header),
                    data.as_mut_ptr(),
                )
            };
            assert_eq!(rc, 0, "capget failed: {}", std::io::Error::last_os_error());
            if (data[0].effective & CAP_DAC_OVERRIDE_BIT) != 0 {
                let saved = data;
                data[0].effective &= !CAP_DAC_OVERRIDE_BIT;
                let set_header = CapUserHeader {
                    version: LINUX_CAPABILITY_VERSION_3,
                    pid: 0,
                };
                // SAFETY: `capset` with pid 0 drops `CAP_DAC_OVERRIDE` from the
                // calling thread's effective set (retaining it in permitted) so
                // `0555` directory mode is enforced on this thread only.
                let set_rc = unsafe {
                    libc::syscall(
                        libc::SYS_capset,
                        std::ptr::addr_of!(set_header),
                        data.as_ptr(),
                    )
                };
                assert_eq!(
                    set_rc,
                    0,
                    "capset failed to drop CAP_DAC_OVERRIDE: {}",
                    std::io::Error::last_os_error()
                );
                guard.saved_caps = Some(saved);
            }
        }

        #[cfg(target_os = "macos")]
        {
            use std::os::unix::ffi::OsStrExt;
            // SAFETY: `geteuid` has no preconditions and cannot fail.
            if unsafe { libc::geteuid() } == 0 {
                let c_path =
                    std::ffi::CString::new(file.as_os_str().as_bytes()).expect("valid file path");
                // SAFETY: `c_path` is NUL-terminated; `UF_IMMUTABLE` blocks
                // `unlink(2)` even as root on macOS.
                let rc = unsafe { libc::chflags(c_path.as_ptr(), libc::UF_IMMUTABLE) };
                assert_eq!(
                    rc,
                    0,
                    "chflags UF_IMMUTABLE failed: {}",
                    std::io::Error::last_os_error()
                );
                guard.immutable_file = Some(file.to_path_buf());
            }
        }

        fs::set_permissions(dir, fs::Permissions::from_mode(0o555)).unwrap();
        guard.dir_locked = true;
        guard
    }
}

impl Drop for BlockUnlinkGuard {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        if let Some(saved) = self.saved_caps {
            let header = CapUserHeader {
                version: LINUX_CAPABILITY_VERSION_3,
                pid: 0,
            };
            // SAFETY: Restores the calling thread's saved effective capabilities
            // (still present in permitted).
            let _ = unsafe {
                libc::syscall(libc::SYS_capset, std::ptr::addr_of!(header), saved.as_ptr())
            };
        }

        #[cfg(target_os = "macos")]
        if let Some(ref file) = self.immutable_file {
            use std::os::unix::ffi::OsStrExt;
            if let Ok(c_path) = std::ffi::CString::new(file.as_os_str().as_bytes()) {
                // SAFETY: `c_path` is NUL-terminated; clears `UF_IMMUTABLE`.
                let _ = unsafe { libc::chflags(c_path.as_ptr(), 0) };
            }
        }

        if self.dir_locked {
            let _ = fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o755));
        }
    }
}

#[test]
fn remove_repository_recovers_lingering_comment_list_and_mid_step_failures_and_checks_raw_toctou() {
    let tmp = TempDir::new().unwrap();
    let source_line =
        "deb [signed-by=/etc/apt/keyrings/docker.gpg] https://example.invalid noble stable";

    let seed = |name: &str| {
        let root = tmp.path().join(name);
        let state_dir = root.join("state");
        let list_path = root.join("apt/docker.list");
        let keyring_path = root.join("keyrings/docker.gpg");
        let mut rec = Reconciler::new(state_dir.clone(), default_reconcile_opts("seed-1"));
        let mut cmd = FakeCmd::new(&["gpg"]);
        cmd.download_bytes = Some(b"-----BEGIN PGP PUBLIC KEY BLOCK-----\nfake\n".to_vec());
        cmd.dearmor_bytes = b"binary-keyring-data".to_vec();
        let spec = RepositorySpec {
            module: ModuleId::Docker,
            list_path: &list_path,
            keyring_path: &keyring_path,
            key_url: "https://example.invalid/docker.asc",
            source_line,
            legacy: false,
            mode: RepositoryMode::Apply,
        };
        reconcile_repository(&mut rec, &cmd, &spec).unwrap();
        (state_dir, list_path, keyring_path)
    };

    // 1. Lingering comment-only .list file: apt-get update failure keeps .pending journal so next run reruns apt-get update.
    {
        let (state_dir, list_path, keyring_path) = seed("comment-only");
        fs::remove_file(&keyring_path).unwrap();
        fs::write(&list_path, "# disabled repo comment\n").unwrap();

        let pending = state_dir.join("baselines/docker.repository.json.pending");
        let spec = RepositoryRemoveSpec {
            module: ModuleId::Docker,
            list_path: &list_path,
            keyring_path: &keyring_path,
            legacy: false,
            mode: RepositoryMode::Apply,
        };

        let mut rec1 = Reconciler::new(state_dir.clone(), default_reconcile_opts("c-1"));
        let cmd1 = FakeCmd::new(&["gpg"]);
        cmd1.push_status(1); // apt-get update -q fails
        let err = remove_repository(&mut rec1, &cmd1, &spec).unwrap_err();
        assert!(matches!(err, ReconcileError::CommandFailed { .. }));
        assert!(!list_path.exists());
        assert!(
            pending.is_file(),
            "expected .pending journal to survive apt-get update failure"
        );
        assert!(cmd1
            .recorded_calls()
            .contains(&"apt-get update -q".to_string()));
        assert!(state_dir
            .join("baselines/docker.repository.docker.list.c-1.bak")
            .is_file());

        let mut rec2 = Reconciler::new(state_dir.clone(), default_reconcile_opts("c-2"));
        let cmd2 = FakeCmd::new(&["gpg"]);
        let action = remove_repository(&mut rec2, &cmd2, &spec).unwrap();
        assert_eq!(action, ReconcileAction::Unchanged);
        assert!(cmd2
            .recorded_calls()
            .contains(&"apt-get update -q".to_string()));
        assert!(!pending.exists());
        assert!(!state_dir.join("baselines/docker.repository.json").exists());
    }

    // 2. Partial failure after keyring unlink (list unlink fails): mid-step checkpoint lets retry resume without Drift.
    {
        let (state_dir, list_path, keyring_path) = seed("mid-step");
        let apt_dir = list_path.parent().unwrap();
        let pending = state_dir.join("baselines/docker.repository.json.pending");
        let spec = RepositoryRemoveSpec {
            module: ModuleId::Docker,
            list_path: &list_path,
            keyring_path: &keyring_path,
            legacy: false,
            mode: RepositoryMode::Apply,
        };

        // Block unlink in apt_dir while keeping keyrings/ writable (root-independent).
        let block_unlink = BlockUnlinkGuard::new(apt_dir, &list_path);
        let mut rec1 = Reconciler::new(state_dir.clone(), default_reconcile_opts("m-1"));
        let cmd1 = FakeCmd::new(&["gpg"]);
        let res1 = remove_repository(&mut rec1, &cmd1, &spec);
        drop(block_unlink);

        let err = res1.expect_err("expected list unlink failure");
        assert!(
            matches!(err, ReconcileError::Io { ref path, .. } if path == &list_path),
            "unexpected error: {err:?}"
        );
        assert!(!keyring_path.exists());
        assert!(list_path.is_file());
        assert!(pending.is_file());
        let journal: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&pending).unwrap()).unwrap();
        assert_eq!(
            journal["after"],
            json!(format!(r#"{{"key":"absent","source":"{source_line}"}}"#))
        );

        let mut rec2 = Reconciler::new(state_dir.clone(), default_reconcile_opts("m-2"));
        let cmd2 = FakeCmd::new(&["gpg"]);
        let action = remove_repository(&mut rec2, &cmd2, &spec).unwrap();
        assert_eq!(action, ReconcileAction::Apply);
        assert!(!list_path.exists());
        assert!(!pending.exists());
        assert!(!state_dir.join("baselines/docker.repository.json").exists());
        assert!(cmd2
            .recorded_calls()
            .contains(&"apt-get update -q".to_string()));
    }

    // 3a. list_path TOCTOU: comment-only change (# comment A -> # comment B) still triggers Toctou.
    {
        let (state_dir, list_path, keyring_path) = seed("toctou-comment");
        fs::remove_file(&keyring_path).unwrap();
        fs::write(&list_path, "# comment A\n").unwrap();
        let mut rec = Reconciler::new(state_dir, default_reconcile_opts("t-1"));
        let cmd = FakeCmd::new(&["gpg"]);
        let spec = RepositoryRemoveSpec {
            module: ModuleId::Docker,
            list_path: &list_path,
            keyring_path: &keyring_path,
            legacy: false,
            mode: RepositoryMode::Apply,
        };
        let list_clone = list_path.clone();
        let err = remove_repository_with_hook(&mut rec, &cmd, &spec, move || {
            fs::write(&list_clone, "# comment B\n").unwrap();
            Ok(())
        })
        .unwrap_err();
        assert!(matches!(err, ReconcileError::Toctou(ref p) if p == &list_path));
        assert_eq!(fs::read_to_string(&list_path).unwrap(), "# comment B\n");
    }

    // 3b. list_path TOCTOU: absent -> dangling symlink triggers Toctou.
    {
        let (state_dir, list_path, keyring_path) = seed("toctou-dangling");
        fs::remove_file(&list_path).unwrap();
        let mut opts = default_reconcile_opts("t-2");
        opts.restore_config = true;
        let mut rec = Reconciler::new(state_dir, opts);
        let cmd = FakeCmd::new(&["gpg"]);
        let spec = RepositoryRemoveSpec {
            module: ModuleId::Docker,
            list_path: &list_path,
            keyring_path: &keyring_path,
            legacy: false,
            mode: RepositoryMode::Apply,
        };
        let list_clone = list_path.clone();
        let dangling_target = tmp.path().join("does-not-exist.list");
        let err = remove_repository_with_hook(&mut rec, &cmd, &spec, move || {
            symlink(&dangling_target, &list_clone).unwrap();
            Ok(())
        })
        .unwrap_err();
        assert!(matches!(err, ReconcileError::Toctou(ref p) if p == &list_path));
        assert!(list_path
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(keyring_path.is_file());
    }

    // 3c. list_path TOCTOU: symlink swapped between two identical-content targets triggers Toctou.
    {
        let (state_dir, list_path, keyring_path) = seed("toctou-symlink");
        let root = list_path.parent().unwrap().parent().unwrap();
        let target_a = root.join("target-a.list");
        let target_b = root.join("target-b.list");
        fs::write(&target_a, "# same comment\n").unwrap();
        fs::write(&target_b, "# same comment\n").unwrap();
        fs::remove_file(&keyring_path).unwrap();
        fs::remove_file(&list_path).unwrap();
        symlink(&target_a, &list_path).unwrap();

        let mut rec = Reconciler::new(state_dir, default_reconcile_opts("t-3"));
        let cmd = FakeCmd::new(&["gpg"]);
        let spec = RepositoryRemoveSpec {
            module: ModuleId::Docker,
            list_path: &list_path,
            keyring_path: &keyring_path,
            legacy: false,
            mode: RepositoryMode::Apply,
        };
        let list_clone = list_path.clone();
        let target_b_clone = target_b.clone();
        let err = remove_repository_with_hook(&mut rec, &cmd, &spec, move || {
            fs::remove_file(&list_clone).unwrap();
            symlink(&target_b_clone, &list_clone).unwrap();
            Ok(())
        })
        .unwrap_err();
        assert!(matches!(err, ReconcileError::Toctou(ref p) if p == &list_path));
        assert_eq!(fs::read_link(&list_path).unwrap(), target_b);
    }
}

#[test]
fn diff_hunks_single_insertion_does_not_shift_rest() {
    let expected = (1..=12)
        .map(|i| format!("line-{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let observed = format!("inserted-top\n{expected}");

    let (hunks, truncated) = compute_unified_hunks(&expected, &observed, DEFAULT_DIFF_CONTEXT);
    assert!(!truncated);
    assert_eq!(hunks.len(), 1);
    assert_eq!(hunks[0].header, "@@ -1,3 +1,4 @@");
    assert_eq!(
        hunks[0].lines,
        vec![
            DiffLine::Added("inserted-top".to_string()),
            DiffLine::Context("line-1".to_string()),
            DiffLine::Context("line-2".to_string()),
            DiffLine::Context("line-3".to_string()),
        ]
    );
}

#[test]
fn diff_hunks_multiple_separated_hunks() {
    let expected_lines: Vec<String> = (1..=20).map(|i| format!("line-{i}")).collect();
    let mut observed_lines = expected_lines.clone();
    observed_lines[1] = "line-2-edited".to_string();
    observed_lines[17] = "line-18-edited".to_string();

    let expected = expected_lines.join("\n");
    let observed = observed_lines.join("\n");

    let (hunks, truncated) = compute_unified_hunks(&expected, &observed, DEFAULT_DIFF_CONTEXT);
    assert!(!truncated);
    assert_eq!(hunks.len(), 2);
    assert_eq!(hunks[0].header, "@@ -1,5 +1,5 @@");
    assert_eq!(hunks[1].header, "@@ -15,6 +15,6 @@");
    assert!(hunks[0]
        .lines
        .contains(&DiffLine::Removed("line-2".to_string())));
    assert!(hunks[0]
        .lines
        .contains(&DiffLine::Added("line-2-edited".to_string())));
    assert!(hunks[1]
        .lines
        .contains(&DiffLine::Removed("line-18".to_string())));
    assert!(hunks[1]
        .lines
        .contains(&DiffLine::Added("line-18-edited".to_string())));
}

#[test]
fn diff_file_content_handles_absent_symlink_binary_oversized_and_large_lines() {
    // 1. Absent observed vs expected text
    let absent_diff = diff_file_content(
        "/etc/test.conf",
        Some(b"alpha\nbeta\n"),
        FileObservation::Absent,
    );
    assert_eq!(absent_diff.observed_status, "absent");
    assert!(!absent_diff.truncated);
    assert_eq!(absent_diff.hunks.len(), 1);
    assert_eq!(absent_diff.hunks[0].header, "@@ -1,2 +0,0 @@");
    assert_eq!(
        absent_diff.hunks[0].lines,
        vec![
            DiffLine::Removed("alpha".to_string()),
            DiffLine::Removed("beta".to_string()),
        ]
    );

    // 2. Symlink observed without dereferencing
    let tmp = TempDir::new().unwrap();
    let link_path = tmp.path().join("dangling-link");
    symlink("/etc/shadow", &link_path).unwrap();
    let obs_link = observe_path_for_diff(&link_path);
    assert_eq!(
        obs_link,
        FileObservation::Symlink("/etc/shadow".to_string())
    );
    let link_diff = diff_file_content("/etc/test.conf", Some(b"alpha\n"), obs_link);
    assert_eq!(link_diff.observed_status, "symlink -> /etc/shadow");
    assert!(link_diff.hunks.is_empty());

    // 3. Binary bytes (NUL + invalid UTF-8)
    let bin_bytes = b"\x00\xff\xfe";
    let expected_prefix = short_sha256(bin_bytes);
    assert_eq!(expected_prefix.len(), 12);
    let bin_diff = diff_file_content(
        "/etc/bin.dat",
        Some(b"text"),
        FileObservation::Regular(bin_bytes.to_vec()),
    );
    assert!(
        bin_diff
            .observed_status
            .starts_with(&format!("binary (sha256: {expected_prefix}")),
        "unexpected observed_status: {}",
        bin_diff.observed_status
    );
    assert!(bin_diff.hunks.is_empty());

    // 4. Oversized file (> MAX_DIFF_BYTES)
    let big_path = tmp.path().join("oversized.bin");
    let big_bytes = vec![b'A'; MAX_DIFF_BYTES + 10];
    fs::write(&big_path, &big_bytes).unwrap();
    let obs_big = observe_path_for_diff(&big_path);
    assert_eq!(
        obs_big,
        FileObservation::TooLarge {
            sha256_prefix: short_sha256(&big_bytes),
        }
    );
    let big_diff = diff_file_content("/etc/big.conf", Some(b"small"), obs_big);
    assert!(
        big_diff.observed_status.contains(">256 KiB"),
        "unexpected observed_status: {}",
        big_diff.observed_status
    );
    assert!(big_diff.hunks.is_empty());

    // 5. Huge line count (> MAX_DIFF_LINES)
    let large_old = (0..(MAX_DIFF_LINES + 100))
        .map(|i| format!("old-{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let large_new = (0..(MAX_DIFF_LINES + 100))
        .map(|i| format!("new-{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let (large_hunks, truncated) =
        compute_unified_hunks(&large_old, &large_new, DEFAULT_DIFF_CONTEXT);
    assert!(truncated);
    assert!(!large_hunks.is_empty());
}

#[test]
fn format_drift_summary_lines_respects_cap_and_shows_fields_and_headers() {
    let file_diff = diff_file_content(
        "/etc/example.conf",
        Some(b"a\nb\nc\nd\ne\nf\ng\n"),
        FileObservation::Regular(b"a\nb\nX\nd\ne\nf\nY\n".to_vec()),
    );
    let details = DriftDetails {
        fields: vec![DriftField {
            name: "mode".to_string(),
            expected: "0644".to_string(),
            observed: "0600".to_string(),
        }],
        files: vec![file_diff],
        notes: vec!["file permissions drifted".to_string()],
    };
    assert!(!details.is_empty());

    let full = format_drift_summary_lines(&details, None);
    assert!(full
        .iter()
        .any(|l| l == "mode: expected 0644 | observed 0600"));
    assert!(full.iter().any(|l| l == "--- expected (/etc/example.conf)"));
    assert!(full.iter().any(|l| l == "+++ observed (/etc/example.conf)"));
    assert!(full.iter().any(|l| l.starts_with("@@ ")));
    assert!(full.iter().any(|l| l == "-c"));
    assert!(full.iter().any(|l| l == "+X"));

    let capped = format_drift_summary_lines(&details, Some(5));
    assert!(capped.len() <= 5);
    assert!(
        capped.iter().any(|l| l.contains("truncated")),
        "expected truncation notice in capped output: {capped:?}"
    );
}

#[test]
fn diff_edge_cases_empty_and_nul_bytes() {
    // Both empty -> no hunks
    let (hunks, truncated) = compute_unified_hunks("", "", DEFAULT_DIFF_CONTEXT);
    assert!(hunks.is_empty());
    assert!(!truncated);

    // Expected absent -> observed text gives 0,0 old header
    let added_diff = diff_file_content(
        "/etc/new.conf",
        None,
        FileObservation::Regular(b"first\nsecond\n".to_vec()),
    );
    assert_eq!(added_diff.expected_status, "absent");
    assert_eq!(added_diff.hunks.len(), 1);
    assert_eq!(added_diff.hunks[0].header, "@@ -0,0 +1,2 @@");
    assert_eq!(
        added_diff.hunks[0].lines,
        vec![
            DiffLine::Added("first".to_string()),
            DiffLine::Added("second".to_string()),
        ]
    );

    // Valid UTF-8 containing a NUL byte is still treated as binary
    let nul_bytes = b"hello\x00world";
    let nul_diff = diff_file_content(
        "/etc/nul.bin",
        Some(b"hello"),
        FileObservation::Regular(nul_bytes.to_vec()),
    );
    assert_eq!(
        nul_diff.observed_status,
        format!("binary (sha256: {})", short_sha256(nul_bytes))
    );
    assert!(nul_diff.hunks.is_empty());
}

#[test]
fn baseline_v21_without_accepted_drift_deserializes_and_normal_accept_omits_fields() {
    let raw_v21 = r#"{"schema_version":1,"desired":"a","observed":"a","run_id":"r1"}"#;
    let parsed: Baseline = serde_json::from_str(raw_v21).expect("deserialize v2.1 baseline");
    assert!(!parsed.accepted_drift);
    assert_eq!(parsed.accepted_at, None);

    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");
    let mut rec = Reconciler::new(state_dir.clone(), default_reconcile_opts("run-norm"));
    rec.accept(ModuleId::Dns, "dns.norm", None, "a", "a", true)
        .unwrap();

    let encoded = fs::read_to_string(state_dir.join("baselines/dns.norm.json")).unwrap();
    assert!(!encoded.contains("accepted_drift"));
    assert!(!encoded.contains("accepted_at"));
}

#[test]
fn reconciler_accepted_drift_stays_quiet_and_retriggers_on_local_or_yaml_change() {
    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");
    let baselines_dir = state_dir.join("baselines");
    fs::create_dir_all(&baselines_dir).unwrap();
    fs::write(
        baselines_dir.join("k1.json.pending"),
        r#"{"schema_version":1,"desired":"D1","before":"O0","after":"O1"}"#,
    )
    .unwrap();

    persist_accepted_drift_baseline(&state_dir, "r1", "k1", "D1", "O1").unwrap();
    let dir_mode = fs::metadata(&baselines_dir).unwrap().permissions().mode() & 0o777;
    let baseline_path = baselines_dir.join("k1.json");
    let file_mode = fs::metadata(&baseline_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(dir_mode, 0o700);
    assert_eq!(file_mode, 0o600);
    assert!(!baselines_dir.join("k1.json.pending").exists());

    let saved: Baseline =
        serde_json::from_str(&fs::read_to_string(&baseline_path).unwrap()).unwrap();
    assert!(saved.accepted_drift);
    assert!(saved.accepted_at.is_some());
    assert_eq!(saved.desired, "D1");
    assert_eq!(saved.observed, "O1");
    assert_eq!(saved.run_id, "r1");

    // Matching (D1, O1) stays quiet and reports in_sync
    let (tx, rx) = unbounded();
    let mut rec = Reconciler::new(state_dir.clone(), default_reconcile_opts("r2")).with_events(tx);
    let action = rec
        .decide_with_details(
            ModuleId::Dns,
            "k1",
            Some("DNS cfg"),
            "D1",
            "O1",
            false,
            DriftDetails::default(),
        )
        .unwrap();
    assert_eq!(action, ReconcileAction::AcceptedDrift);
    assert!(rec.is_accepted_drift("k1"));
    assert_eq!(
        rec.module_summary(ModuleId::Dns).configuration_state,
        "in_sync"
    );
    let events: Vec<_> = rx.try_iter().collect();
    assert!(!events
        .iter()
        .any(|e| matches!(e, AppEvent::ReconcileDiff { .. })));
    assert!(!events.iter().any(|e| matches!(
        e,
        AppEvent::LogLine {
            level: LogLevel::Warn,
            ..
        }
    )));

    // Further local change (D1, O2) re-triggers Drift with distinguishing note
    let (tx, rx) = unbounded();
    let mut rec_local =
        Reconciler::new(state_dir.clone(), default_reconcile_opts("r3")).with_events(tx);
    let action = rec_local
        .decide_with_details(
            ModuleId::Dns,
            "k1",
            Some("DNS cfg"),
            "D1",
            "O2",
            false,
            DriftDetails::default(),
        )
        .unwrap();
    assert_eq!(action, ReconcileAction::Drift);
    assert!(!rec_local.is_accepted_drift("k1"));
    let local_diff = rx
        .try_iter()
        .find_map(|e| match e {
            AppEvent::ReconcileDiff { details, .. } => Some(details),
            _ => None,
        })
        .expect("ReconcileDiff emitted on local change");
    assert!(local_diff
        .notes
        .iter()
        .any(|n| n.contains("local state changed")));

    // Subsequent YAML change (D2, O1) re-triggers Drift with distinguishing note
    let (tx, rx) = unbounded();
    let mut rec_yaml =
        Reconciler::new(state_dir.clone(), default_reconcile_opts("r4")).with_events(tx);
    let action = rec_yaml
        .decide_with_details(
            ModuleId::Dns,
            "k1",
            Some("DNS cfg"),
            "D2",
            "O1",
            false,
            DriftDetails::default(),
        )
        .unwrap();
    assert_eq!(action, ReconcileAction::Drift);
    let yaml_diff = rx
        .try_iter()
        .find_map(|e| match e {
            AppEvent::ReconcileDiff { details, .. } => Some(details),
            _ => None,
        })
        .expect("ReconcileDiff emitted on YAML change");
    assert!(yaml_diff
        .notes
        .iter()
        .any(|n| n.contains("YAML configuration changed")));

    // restore_config = true overrides AcceptedDrift -> Apply and accept clears accepted_drift
    let mut restore_opts = default_reconcile_opts("r5");
    restore_opts.restore_config = true;
    let mut rec_restore = Reconciler::new(state_dir.clone(), restore_opts);
    assert_eq!(
        rec_restore
            .decide_with_details(
                ModuleId::Dns,
                "k1",
                Some("DNS cfg"),
                "D1",
                "O1",
                false,
                DriftDetails::default(),
            )
            .unwrap(),
        ReconcileAction::Apply
    );
    rec_restore
        .accept(ModuleId::Dns, "k1", Some("DNS cfg"), "D1", "D1", true)
        .unwrap();
    let cleared_raw = fs::read_to_string(&baseline_path).unwrap();
    assert!(!cleared_raw.contains("accepted_drift"));
    assert!(!cleared_raw.contains("accepted_at"));
    let cleared: Baseline = serde_json::from_str(&cleared_raw).unwrap();
    assert!(!cleared.accepted_drift);
    assert_eq!(cleared.accepted_at, None);

    // force = true also overrides AcceptedDrift -> Apply
    persist_accepted_drift_baseline(&state_dir, "r6", "k1", "D1", "O1").unwrap();
    let mut force_opts = default_reconcile_opts("r7");
    force_opts.force = true;
    let mut rec_force = Reconciler::new(state_dir, force_opts);
    assert_eq!(
        rec_force
            .decide_with_details(
                ModuleId::Dns,
                "k1",
                Some("DNS cfg"),
                "D1",
                "O1",
                false,
                DriftDetails::default(),
            )
            .unwrap(),
        ReconcileAction::Apply
    );
}

#[test]
fn reconciler_accept_drift_flag_persists_in_mutable_and_previews_in_readonly() {
    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");
    let baselines_dir = state_dir.join("baselines");
    fs::create_dir_all(&baselines_dir).unwrap();
    fs::write(
        baselines_dir.join("k2.json.pending"),
        r#"{"schema_version":1,"desired":"D0","before":"O0","after":"O0"}"#,
    )
    .unwrap();

    let details = DriftDetails {
        fields: vec![DriftField {
            name: "setting".to_string(),
            expected: "D1".to_string(),
            observed: "O1".to_string(),
        }],
        files: Vec::new(),
        notes: Vec::new(),
    };

    // Mutable mode: persists accepted_drift, clears .pending, emits Ok log, no ReconcileDiff
    let (tx, rx) = unbounded();
    let mut opts = default_reconcile_opts("r1");
    opts.accept_drift = true;
    let mut rec = Reconciler::new(state_dir.clone(), opts).with_events(tx);
    let action = rec
        .decide_with_details(
            ModuleId::Fail2ban,
            "k2",
            Some("fail2ban"),
            "D1",
            "O1",
            true,
            details.clone(),
        )
        .unwrap();
    assert_eq!(action, ReconcileAction::AcceptedDrift);
    assert!(rec.is_accepted_drift("k2"));
    assert!(!baselines_dir.join("k2.json.pending").exists());
    let saved: Baseline =
        serde_json::from_str(&fs::read_to_string(baselines_dir.join("k2.json")).unwrap()).unwrap();
    assert!(saved.accepted_drift);
    assert!(saved.accepted_at.is_some());
    assert_eq!(
        rec.module_summary(ModuleId::Fail2ban).configuration_state,
        "in_sync"
    );
    let events: Vec<_> = rx.try_iter().collect();
    assert!(events.iter().any(|e| matches!(
        e,
        AppEvent::LogLine {
            level: LogLevel::Ok,
            ..
        }
    )));
    assert!(!events
        .iter()
        .any(|e| matches!(e, AppEvent::ReconcileDiff { .. })));

    // Readonly mode (plan --accept-drift): returns AcceptedDrift, reports Pending, no disk write
    let (tx, rx) = unbounded();
    let mut ro_opts = default_reconcile_opts("r2");
    ro_opts.accept_drift = true;
    ro_opts.readonly = true;
    let mut ro_rec = Reconciler::new(state_dir, ro_opts).with_events(tx);
    let ro_action = ro_rec
        .decide_with_details(
            ModuleId::Fail2ban,
            "k3",
            Some("fail2ban"),
            "D1",
            "O1",
            true,
            details,
        )
        .unwrap();
    assert_eq!(ro_action, ReconcileAction::AcceptedDrift);
    assert!(ro_rec.is_accepted_drift("k3"));
    assert!(!baselines_dir.join("k3.json").exists());
    assert_eq!(
        ro_rec
            .module_summary(ModuleId::Fail2ban)
            .configuration_state,
        "pending"
    );
    assert_eq!(ro_rec.rows().last().unwrap().state, ResourceState::Pending);
    let ro_events: Vec<_> = rx.try_iter().collect();
    assert!(!ro_events
        .iter()
        .any(|e| matches!(e, AppEvent::ReconcileDiff { .. })));
}

#[test]
fn reconciler_removal_drift_is_never_accepted_even_after_enabled_acceptance() {
    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");
    persist_accepted_drift_baseline(&state_dir, "r1", "k4", "D1", "O1").unwrap();

    let (tx, rx) = unbounded();
    let mut opts = default_reconcile_opts("r2");
    opts.accept_drift = true;
    let mut rec = Reconciler::new(state_dir, opts).with_events(tx);

    let action = rec
        .decide_removal_with_details(
            ModuleId::Fail2ban,
            "k4",
            Some("fail2ban"),
            "absent",
            "O1",
            false,
            DriftDetails {
                fields: vec![DriftField {
                    name: "state".to_string(),
                    expected: "absent".to_string(),
                    observed: "O1".to_string(),
                }],
                files: Vec::new(),
                notes: Vec::new(),
            },
        )
        .unwrap();
    assert_eq!(action, ReconcileAction::Drift);
    assert!(!rec.is_accepted_drift("k4"));

    let events: Vec<_> = rx.try_iter().collect();
    let (key, acceptable, details) = events
        .iter()
        .find_map(|e| match e {
            AppEvent::ReconcileDiff {
                key,
                acceptable,
                details,
                ..
            } => Some((key.clone(), *acceptable, details.clone())),
            _ => None,
        })
        .expect("ReconcileDiff must be emitted for removal drift");
    assert_eq!(key, "k4");
    assert!(!acceptable);
    assert!(details
        .notes
        .iter()
        .any(|n| n.contains("disabled") && n.contains("accepted")));

    let logs: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            AppEvent::LogLine { message, .. } => Some(message.clone()),
            _ => None,
        })
        .collect();
    assert!(logs.iter().any(|m| m.contains("Restore with:")));
    assert!(!logs.iter().any(|m| m.contains("Accept with:")));
    assert!(logs
        .iter()
        .any(|m| m.contains("Removal drift cannot be accepted")));
}

#[test]
fn reconcile_helpers_emit_details_and_respect_accepted_drift() {
    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");

    // 1. reconcile_system_file
    let src = tmp.path().join("src.conf");
    let dest = tmp.path().join("dest.conf");
    fs::write(&src, "line1\nexpected_line\nline3\n").unwrap();
    fs::write(&dest, "line1\nobserved_line\nline3\n").unwrap();
    let req = FileReconcileRequest {
        module: ModuleId::Dns,
        key: "dns.helper_file",
        label: Some("helper file"),
        source: &src,
        destination: &dest,
        mode: 0o644,
        legacy: true,
    };
    let (tx, rx) = unbounded();
    let mut rec = Reconciler::new(state_dir.clone(), default_reconcile_opts("f1")).with_events(tx);
    let err = reconcile_system_file(&mut rec, &req).unwrap_err();
    assert!(matches!(err, ReconcileError::Drift { .. }));
    let (exp, obs, details) = rx
        .try_iter()
        .find_map(|e| match e {
            AppEvent::ReconcileDiff {
                expected,
                observed,
                details,
                ..
            } => Some((expected, observed, details)),
            _ => None,
        })
        .expect("file drift diff");
    assert_eq!(details.files.len(), 1);
    assert!(!details.files[0].hunks.is_empty());

    persist_accepted_drift_baseline(&state_dir, "f2", "dns.helper_file", &exp, &obs).unwrap();
    let mut rec_acc = Reconciler::new(state_dir.clone(), default_reconcile_opts("f3"));
    assert_eq!(
        reconcile_system_file(&mut rec_acc, &req).unwrap(),
        ReconcileAction::AcceptedDrift
    );
    assert_eq!(
        fs::read_to_string(&dest).unwrap(),
        "line1\nobserved_line\nline3\n"
    );

    // 2. reconcile_repository & remove_repository
    let list_path = tmp.path().join("docker.list");
    let keyring_path = tmp.path().join("docker.gpg");
    let desired_source =
        "deb [signed-by=/etc/apt/keyrings/docker.gpg] https://example.com stable main";
    fs::write(&list_path, "deb https://local.example.com stable main\n").unwrap();
    fs::write(&keyring_path, b"invalid-key-bytes").unwrap();
    let cmd = FakeCmd::new(&["gpg"]);
    cmd.push_status(2); // gpg --show-keys invalid

    let (tx, rx) = unbounded();
    let mut rec_repo =
        Reconciler::new(state_dir.clone(), default_reconcile_opts("repo1")).with_events(tx);
    let repo_spec = RepositorySpec {
        module: ModuleId::Docker,
        list_path: &list_path,
        keyring_path: &keyring_path,
        key_url: "https://example.com/gpg",
        source_line: desired_source,
        legacy: true,
        mode: RepositoryMode::Apply,
    };
    let err = reconcile_repository(&mut rec_repo, &cmd, &repo_spec).unwrap_err();
    assert!(matches!(err, ReconcileError::Drift { .. }));
    let (repo_exp, repo_obs, repo_details) = rx
        .try_iter()
        .find_map(|e| match e {
            AppEvent::ReconcileDiff {
                expected,
                observed,
                details,
                ..
            } => Some((expected, observed, details)),
            _ => None,
        })
        .expect("repo drift diff");
    assert!(repo_details
        .fields
        .iter()
        .any(|f| f.name == "signing_keyring"));
    assert_eq!(repo_details.files.len(), 1);
    assert!(repo_details.files[0].path.ends_with("docker.list"));

    persist_accepted_drift_baseline(
        &state_dir,
        "repo2",
        "docker.repository",
        &repo_exp,
        &repo_obs,
    )
    .unwrap();
    cmd.push_status(2); // gpg --show-keys invalid
    let mut rec_repo_acc = Reconciler::new(state_dir.clone(), default_reconcile_opts("repo3"));
    assert_eq!(
        reconcile_repository(&mut rec_repo_acc, &cmd, &repo_spec).unwrap(),
        ReconcileAction::AcceptedDrift
    );
    assert_eq!(
        fs::read_to_string(&list_path).unwrap(),
        "deb https://local.example.com stable main\n"
    );

    // remove_repository rejects acceptance even when accept_drift = true
    let (tx, rx) = unbounded();
    let mut rm_opts = default_reconcile_opts("repo4");
    rm_opts.accept_drift = true;
    let mut rec_rm = Reconciler::new(state_dir.clone(), rm_opts).with_events(tx);
    cmd.push_status(2); // gpg --show-keys invalid
    let rm_err = remove_repository(
        &mut rec_rm,
        &cmd,
        &RepositoryRemoveSpec {
            module: ModuleId::Docker,
            list_path: &list_path,
            keyring_path: &keyring_path,
            legacy: false,
            mode: RepositoryMode::Apply,
        },
    )
    .unwrap_err();
    assert!(matches!(rm_err, ReconcileError::Drift { .. }));
    let rm_acceptable = rx
        .try_iter()
        .find_map(|e| match e {
            AppEvent::ReconcileDiff { acceptable, .. } => Some(acceptable),
            _ => None,
        })
        .expect("repo remove drift diff");
    assert!(!rm_acceptable);
    assert!(list_path.exists());

    // 3. inspect_service & reconcile_service
    let (tx, rx) = unbounded();
    let mut rec_svc =
        Reconciler::new(state_dir.clone(), default_reconcile_opts("svc1")).with_events(tx);
    let svc_cmd = FakeCmd::new(&["systemctl"]);
    svc_cmd.push_capture(1, "disabled\n", "");
    svc_cmd.push_status(3); // inactive
    let svc_action =
        inspect_service(&mut rec_svc, &svc_cmd, ModuleId::Fail2ban, "fail2ban", true).unwrap();
    assert_eq!(svc_action, ReconcileAction::Drift);
    let svc_details = rx
        .try_iter()
        .find_map(|e| match e {
            AppEvent::ReconcileDiff { details, .. } => Some(details),
            _ => None,
        })
        .expect("service drift diff");
    assert!(svc_details
        .fields
        .iter()
        .any(|f| f.name == "systemd unit fail2ban"));

    persist_accepted_drift_baseline(
        &state_dir,
        "svc2",
        "fail2ban.service.fail2ban",
        "enabled",
        "disabled",
    )
    .unwrap();
    let mut rec_svc_acc = Reconciler::new(state_dir, default_reconcile_opts("svc3"));
    let svc_cmd2 = FakeCmd::new(&["systemctl"]);
    svc_cmd2.push_capture(1, "disabled\n", "");
    svc_cmd2.push_status(3); // inactive
    assert_eq!(
        inspect_service(
            &mut rec_svc_acc,
            &svc_cmd2,
            ModuleId::Fail2ban,
            "fail2ban",
            true
        )
        .unwrap(),
        ReconcileAction::AcceptedDrift
    );
    assert!(!rec_svc_acc
        .rows()
        .iter()
        .any(|r| r.resource == "fail2ban.service.fail2ban.runtime"));

    svc_cmd2.calls.borrow_mut().clear();
    svc_cmd2.push_capture(1, "disabled\n", "");
    assert_eq!(
        reconcile_service(
            &mut rec_svc_acc,
            &svc_cmd2,
            ModuleId::Fail2ban,
            "fail2ban",
            true
        )
        .unwrap(),
        ReconcileAction::AcceptedDrift
    );
    assert!(!svc_cmd2
        .recorded_calls()
        .iter()
        .any(|c| c.starts_with("systemctl enable") || c.starts_with("systemctl start")));
}

#[test]
fn format_drift_summary_lines_keeps_notes_before_truncation_on_long_file_diff() {
    let expected: String = (1..=50).map(|i| format!("old_line_{i}\n")).collect();
    let observed: String = (1..=50).map(|i| format!("new_line_{i}\n")).collect();
    let file_diff = diff_file_content(
        "/etc/long.conf",
        Some(expected.as_bytes()),
        FileObservation::Regular(observed.into_bytes()),
    );
    let note = "YAML configuration changed since drift was accepted".to_string();
    let details = DriftDetails {
        fields: vec![DriftField {
            name: "setting".to_string(),
            expected: "v2".to_string(),
            observed: "v1".to_string(),
        }],
        files: vec![file_diff],
        notes: vec![note.clone()],
    };

    let capped = format_drift_summary_lines(&details, Some(40));
    assert_eq!(capped.len(), 40);
    assert!(capped
        .iter()
        .any(|l| l == "setting: expected v2 | observed v1"));
    assert!(
        capped.iter().any(|l| l == &note),
        "expected re-trigger note to survive Some(40) truncation: {capped:?}"
    );
    assert!(capped.last().is_some_and(|l| l.contains("truncated")));

    // End-to-end through Reconciler::decide_with_details (non-verbose)
    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");
    persist_accepted_drift_baseline(&state_dir, "r1", "dns.long", "D1", "O1").unwrap();

    let (tx, rx) = unbounded();
    let mut rec = Reconciler::new(state_dir, default_reconcile_opts("r2")).with_events(tx);
    let action = rec
        .decide_with_details(
            ModuleId::Dns,
            "dns.long",
            Some("long DNS config"),
            "D2",
            "O1",
            false,
            DriftDetails {
                fields: Vec::new(),
                files: details.files,
                notes: Vec::new(),
            },
        )
        .unwrap();
    assert_eq!(action, ReconcileAction::Drift);
    let logs: Vec<String> = rx
        .try_iter()
        .filter_map(|e| match e {
            AppEvent::LogLine {
                level: LogLevel::Info,
                message,
                ..
            } => Some(message),
            _ => None,
        })
        .collect();
    assert!(
        logs.iter().any(|m| m == &note),
        "re-trigger note must remain visible in non-verbose LogLines: {logs:?}"
    );
    assert!(logs.iter().any(|m| m.contains("truncated")));
}

#[test]
fn reconciler_sanitizes_ansi_and_secrets_in_drift_details_and_logs() {
    struct EnvRestore {
        prev_gh: Option<String>,
        prev_github: Option<String>,
    }
    impl Drop for EnvRestore {
        fn drop(&mut self) {
            match self.prev_gh.take() {
                Some(v) => std::env::set_var("GH_TOKEN", v),
                None => std::env::remove_var("GH_TOKEN"),
            }
            match self.prev_github.take() {
                Some(v) => std::env::set_var("GITHUB_TOKEN", v),
                None => std::env::remove_var("GITHUB_TOKEN"),
            }
        }
    }

    let gh_secret = "ghp_drift_secret_token_alpha_123";
    let github_secret = "github_pat_drift_secret_beta_456";
    let _guard = EnvRestore {
        prev_gh: std::env::var("GH_TOKEN").ok(),
        prev_github: std::env::var("GITHUB_TOKEN").ok(),
    };
    std::env::set_var("GH_TOKEN", gh_secret);
    std::env::set_var("GITHUB_TOKEN", github_secret);

    let file_diff = diff_file_content(
        "/etc/service.conf",
        Some(b"token = expected\n"),
        FileObservation::Regular(
            format!("\x1b[31mGH_TOKEN={gh_secret}\x1b[0m\nGITHUB_TOKEN={github_secret}\n")
                .into_bytes(),
        ),
    );
    let details = DriftDetails {
        fields: vec![DriftField {
            name: "\x1b[1mauth\x1b[0m".to_string(),
            expected: "clean".to_string(),
            observed: format!("Bearer {gh_secret}"),
        }],
        files: vec![file_diff],
        notes: vec![format!("\x1b]0;title\x07leak {github_secret}")],
    };

    let tmp = TempDir::new().unwrap();
    let (tx, rx) = unbounded();
    let mut rec =
        Reconciler::new(tmp.path().join("state"), default_reconcile_opts("r-sec")).with_events(tx);
    let action = rec
        .decide_with_details(
            ModuleId::Dns,
            "dns.secret",
            Some("DNS secret"),
            "D1",
            "O1",
            true,
            details,
        )
        .unwrap();
    assert_eq!(action, ReconcileAction::Drift);

    let events: Vec<_> = rx.try_iter().collect();
    let log_blob = events
        .iter()
        .filter_map(|e| match e {
            AppEvent::LogLine { message, .. } => Some(message.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!log_blob.contains('\x1b'));
    assert!(!log_blob.contains(gh_secret));
    assert!(!log_blob.contains(github_secret));
    assert!(log_blob.contains("[redacted]"));

    let diff_details = events
        .iter()
        .find_map(|e| match e {
            AppEvent::ReconcileDiff { details, .. } => Some(details),
            _ => None,
        })
        .expect("ReconcileDiff emitted");
    let diff_json = serde_json::to_string(diff_details).unwrap();
    assert!(!diff_json.contains("\\u001b"));
    assert!(!diff_json.contains(gh_secret));
    assert!(!diff_json.contains(github_secret));
    assert!(diff_json.contains("[redacted]"));

    let status = rec.build_status_json(
        "2.1.3",
        "r-sec",
        "/opt/vm-init/config/vm-init.yml",
        "abc",
        &[ModuleReportInput {
            module: ModuleId::Dns,
            status: ModuleStatus::Failed,
            detail: "drifted".to_string(),
            elapsed_seconds: 0.1,
            last_outcome: "failed".to_string(),
            desired_state_override: None,
        }],
        &[],
    );
    let status_json = serde_json::to_string(&status).unwrap();
    assert!(!status_json.contains("\\u001b"));
    assert!(!status_json.contains(gh_secret));
    assert!(!status_json.contains(github_secret));
    assert!(status_json.contains("[redacted]"));
}
