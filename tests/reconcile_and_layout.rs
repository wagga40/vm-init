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
use vm_init::reconcile::file::{
    file_value, reconcile_system_file, reconcile_system_file_with_hook, FileReconcileRequest,
};
use vm_init::reconcile::report::{has_failure, ModuleReportInput, ModuleStatus, StatusMessage};
use vm_init::reconcile::repository::{reconcile_repository, RepositoryMode, RepositorySpec};
use vm_init::reconcile::service::reconcile_service;
use vm_init::reconcile::{
    Baseline, CmdExec, CmdOutput, ReconcileAction, ReconcileError, ReconcileOptions, Reconciler,
    ResourceState,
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
        verbose: false,
        run_id: run_id.to_string(),
        config_path: Some(PathBuf::from("/opt/vm-init/config/vm-init.yml")),
        executable: "vm-init".to_string(),
        target_users: vec!["ubuntu".to_string()],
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
            true,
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
            },
            ModuleReportInput {
                module: ModuleId::Dns,
                status: ModuleStatus::NeedsAction,
                detail: "pending".to_string(),
                elapsed_seconds: 0.2,
                last_outcome: String::new(),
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
            },
            ModuleReportInput {
                module: ModuleId::Yazi,
                status: ModuleStatus::Skipped,
                detail: "disabled".to_string(),
                elapsed_seconds: 0.0,
                last_outcome: String::new(),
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
