mod common;

use std::cell::RefCell;
use std::collections::VecDeque;
use std::fs;
use std::io::{self, Cursor, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, Result};
use assert_cmd::Command;
use crossbeam_channel::unbounded;
use tempfile::TempDir;

use common::MockSystem;
use vm_init::cli::{ProgressMode, VERSION};
use vm_init::config::accounts::TargetAccount;
use vm_init::config::editor::{open_in_editor_with, EditorResult};
use vm_init::config::{load_and_validate, Config, ModuleId};
use vm_init::events::{AppEvent, LogLevel, NoteKind, ProgressUpdate};
use vm_init::layout::Layout;
use vm_init::modules::{Module, ModuleCtx, ModuleFlags, ModuleOutcome};
use vm_init::orchestrator::{
    load_failed_run, run_list_modules, run_plain_setup_wizard, run_prepare,
    run_write_default_config, BufReadPrompt, FdPrompt, Orchestrator, PromptInput, PromptReader,
    RunMode, SetupWizardOutcome, SetupWizardRequest,
};
use vm_init::output::{
    strip_ansi, EventDispatcher, EventSink, JsonStatusSink, LogFileSink, PlainSink,
    PlainSinkOptions, RetryContext,
};
use vm_init::reconcile::report::ModuleStatus;
use vm_init::reconcile::{ResourceState, StatusJson};
use vm_init::runtime::{Cancellation, Redactor};
use vm_init::state::StateStore;

#[derive(Clone, Default)]
struct SharedBuf(Arc<Mutex<Vec<u8>>>);

impl SharedBuf {
    fn as_string(&self) -> String {
        let guard = self.0.lock().expect("buffer lock");
        String::from_utf8_lossy(&guard).into_owned()
    }
}

impl Write for SharedBuf {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut guard = self.0.lock().expect("buffer lock");
        guard.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

type ApplyHook = Box<dyn Fn(&mut ModuleCtx<'_>)>;

struct StubModule {
    id: ModuleId,
    apply_result: Option<Result<ModuleOutcome>>,
    inspect_state: Option<ResourceState>,
    verify_result: bool,
    plan_lines: Vec<String>,
    on_apply: Option<ApplyHook>,
    ran: Arc<Mutex<Vec<ModuleId>>>,
}

impl StubModule {
    fn ok(id: ModuleId, ran: Arc<Mutex<Vec<ModuleId>>>) -> Self {
        Self {
            id,
            apply_result: Some(Ok(ModuleOutcome::Ok)),
            inspect_state: Some(ResourceState::InSync),
            verify_result: true,
            plan_lines: vec![format!("plan {}", id.as_str())],
            on_apply: None,
            ran,
        }
    }

    fn failing(id: ModuleId, msg: &str, ran: Arc<Mutex<Vec<ModuleId>>>) -> Self {
        Self {
            id,
            apply_result: Some(Err(anyhow!("{msg}"))),
            inspect_state: Some(ResourceState::Drifted),
            verify_result: false,
            plan_lines: vec![format!("plan {}", id.as_str())],
            on_apply: None,
            ran,
        }
    }

    fn with_on_apply(mut self, f: impl Fn(&mut ModuleCtx<'_>) + 'static) -> Self {
        self.on_apply = Some(Box::new(f));
        self
    }

    fn with_inspect_state(mut self, state: ResourceState) -> Self {
        self.inspect_state = Some(state);
        self
    }

    fn with_verify(mut self, ok: bool) -> Self {
        self.verify_result = ok;
        self
    }
}

impl Module for StubModule {
    fn id(&self) -> ModuleId {
        self.id
    }

    fn description(&self) -> &'static str {
        "stub module"
    }

    fn inspect(&self, ctx: &mut ModuleCtx<'_>) -> Result<()> {
        if let Some(state) = self.inspect_state {
            let expected = "expected";
            let observed = if state == ResourceState::InSync {
                "expected"
            } else {
                "observed"
            };
            let reason = match state {
                ResourceState::InSync => "already matches",
                ResourceState::Drifted => "local drift",
                ResourceState::Pending => "change required",
                ResourceState::Unknown => "unknown baseline",
                ResourceState::NotChecked => "not checked",
            };
            ctx.reconciler.report(
                self.id,
                &format!("{}.state", self.id.as_str()),
                None,
                state,
                expected,
                observed,
                reason,
                false,
            );
        }
        Ok(())
    }

    fn plan(&self, _ctx: &mut ModuleCtx<'_>) -> Result<Vec<String>> {
        Ok(self.plan_lines.clone())
    }

    fn apply(&self, ctx: &mut ModuleCtx<'_>) -> Result<ModuleOutcome> {
        self.ran.lock().expect("ran lock").push(self.id);
        if let Some(ref hook) = self.on_apply {
            hook(ctx);
        }
        match self.apply_result.as_ref() {
            Some(Ok(outcome)) => Ok(*outcome),
            Some(Err(err)) => Err(anyhow!("{err}")),
            None => Ok(ModuleOutcome::Ok),
        }
    }

    fn verify(&self, _ctx: &mut ModuleCtx<'_>) -> Result<bool> {
        Ok(self.verify_result)
    }
}

struct ScriptedPrompt {
    inputs: RefCell<VecDeque<PromptInput>>,
}

impl ScriptedPrompt {
    fn new(items: Vec<PromptInput>) -> Self {
        Self {
            inputs: RefCell::new(VecDeque::from(items)),
        }
    }
}

impl PromptReader for ScriptedPrompt {
    fn read_line_with_timeout(
        &mut self,
        _prompt: &str,
        _timeout: Duration,
    ) -> io::Result<PromptInput> {
        Ok(self
            .inputs
            .borrow_mut()
            .pop_front()
            .unwrap_or(PromptInput::Eof))
    }
}

fn make_layout(temp: &TempDir) -> Layout {
    let prefix = temp.path().join("opt-vm-init");
    let bin_dir = temp.path().join("bin");
    Layout::new(prefix, bin_dir, false, None)
}

fn sample_accounts() -> Vec<TargetAccount> {
    vec![
        TargetAccount {
            name: "root".to_string(),
            uid: 0,
            gid: 0,
            home: PathBuf::from("/root"),
            shell: "/bin/bash".to_string(),
        },
        TargetAccount {
            name: "alice".to_string(),
            uid: 1000,
            gid: 1000,
            home: PathBuf::from("/home/alice"),
            shell: "/bin/bash".to_string(),
        },
        TargetAccount {
            name: "bob".to_string(),
            uid: 1001,
            gid: 1001,
            home: PathBuf::from("/home/bob"),
            shell: "/bin/bash".to_string(),
        },
    ]
}

fn config_with_enabled(ids: &[ModuleId]) -> Config {
    let mut cfg = Config::default();
    for id in ids {
        cfg.set_enabled(*id, true);
    }
    cfg
}

#[test]
fn orchestrator_respects_only_skip_fail_fast_and_saves_pending_failed_modules() {
    let temp = TempDir::new().expect("tempdir");
    let layout = make_layout(&temp);
    let runner = MockSystem::new(&[]);
    let cfg = config_with_enabled(&[
        ModuleId::Apt,
        ModuleId::Ufw,
        ModuleId::Docker,
        ModuleId::Python,
        ModuleId::Shell,
    ]);

    let ran = Arc::new(Mutex::new(Vec::new()));
    let modules: Vec<Box<dyn Module>> = vec![
        Box::new(StubModule::ok(ModuleId::Apt, Arc::clone(&ran))),
        Box::new(StubModule::failing(
            ModuleId::Ufw,
            "ufw blew up",
            Arc::clone(&ran),
        )),
        Box::new(StubModule::ok(ModuleId::Docker, Arc::clone(&ran))),
        Box::new(StubModule::ok(ModuleId::Python, Arc::clone(&ran))),
        Box::new(StubModule::ok(ModuleId::Shell, Arc::clone(&ran))),
    ];

    let mut orch = Orchestrator::new(
        &runner,
        None,
        layout.clone(),
        cfg,
        sample_accounts(),
        ModuleFlags {
            force: true,
            no_upgrade: true,
            restore_config: false,
            ..Default::default()
        },
        vec![
            ModuleId::Apt,
            ModuleId::Ufw,
            ModuleId::Docker,
            ModuleId::Shell,
        ],
        vec![ModuleId::Docker],
        true,
        Cancellation::new(),
    )
    .with_run_id("20261225T120000Z-test1")
    .with_skip_preflight(true)
    .with_modules(modules);

    let summary = orch.run_apply().expect("run_apply");
    assert_eq!(summary.exit_code, 1);
    assert_eq!(
        *ran.lock().expect("ran lock"),
        vec![ModuleId::Apt, ModuleId::Ufw],
        "expected only apt and ufw to run before --fail-fast halted shell"
    );

    let status_of = |id: ModuleId| {
        summary
            .modules
            .iter()
            .find(|m| m.module == id)
            .map(|m| m.status)
            .expect("module record")
    };
    assert_eq!(status_of(ModuleId::Apt), ModuleStatus::Ok);
    assert_eq!(status_of(ModuleId::Ufw), ModuleStatus::Failed);
    assert_eq!(status_of(ModuleId::Docker), ModuleStatus::Skipped);
    assert_eq!(status_of(ModuleId::Python), ModuleStatus::Skipped);
    assert_eq!(status_of(ModuleId::Shell), ModuleStatus::NotRun);

    let state = StateStore::open(layout.state_file.clone());
    assert_eq!(state.get("module.apt.status").as_deref(), Some("ok"));
    assert_eq!(state.get("module.ufw.status").as_deref(), Some("failed"));
    assert!(state.get("module.apt.ts").is_some());
    assert_eq!(
        state.get("last.run").as_deref(),
        Some("20261225T120000Z-test1")
    );
    assert_eq!(state.get("last.failed").as_deref(), Some("ufw,shell"));

    let retry = load_failed_run(&state, false).expect("load_failed_run");
    assert_eq!(retry.failed_modules, vec![ModuleId::Ufw, ModuleId::Shell]);
    assert!(retry.force);
    assert!(retry.no_upgrade);
    assert!(!retry.restore_config);
    assert!(retry.config_path.is_file());

    let retry_override = load_failed_run(&state, true).expect("load_failed_run override");
    assert!(retry_override.restore_config);
}

#[test]
fn orchestrator_reconciles_firewall_result_after_downstream_modules_finish() {
    let temp = TempDir::new().expect("tempdir");
    let layout = make_layout(&temp);
    let runner = MockSystem::new(&[]);
    let cfg = config_with_enabled(&[ModuleId::Ufw, ModuleId::Shell]);

    // Case 1: confirmed while downstream shell runs
    let run_id_ok = "20261225T120100Z-fwok";
    let state_dir_ok = layout.state_dir.clone();
    let ran_ok = Arc::new(Mutex::new(Vec::new()));
    let modules_ok: Vec<Box<dyn Module>> = vec![
        Box::new(
            StubModule::ok(ModuleId::Ufw, Arc::clone(&ran_ok)).with_on_apply(|ctx| {
                ctx.add_note(
                    NoteKind::Action,
                    ModuleId::Ufw,
                    "confirm firewall",
                    "Confirm firewall changes from a new SSH session",
                );
            }),
        ),
        Box::new(
            StubModule::ok(ModuleId::Shell, Arc::clone(&ran_ok)).with_on_apply(move |_ctx| {
                let _ = fs::write(
                    state_dir_ok.join("firewall-result"),
                    format!("{run_id_ok} confirmed\n"),
                );
            }),
        ),
    ];

    let mut orch_ok = Orchestrator::new(
        &runner,
        None,
        layout.clone(),
        cfg.clone(),
        sample_accounts(),
        ModuleFlags::default(),
        vec![],
        vec![],
        false,
        Cancellation::new(),
    )
    .with_run_id(run_id_ok)
    .with_skip_preflight(true)
    .with_modules(modules_ok);

    let summary_ok = orch_ok.run_apply().expect("run_apply confirmed");
    assert_eq!(summary_ok.exit_code, 0);
    let ufw_ok = summary_ok
        .modules
        .iter()
        .find(|m| m.module == ModuleId::Ufw)
        .expect("ufw row");
    assert_eq!(ufw_ok.status, ModuleStatus::Ok);
    assert!(ufw_ok.detail.contains("confirmed from a new session"));
    let state = StateStore::open(layout.state_file.clone());
    assert_eq!(state.get("module.ufw.status").as_deref(), Some("ok"));
    assert_eq!(state.get("last.failed"), None);

    // Case 2: rolled_back while downstream shell runs
    let run_id_rb = "20261225T120200Z-fwrb";
    let state_dir_rb = layout.state_dir.clone();
    let ran_rb = Arc::new(Mutex::new(Vec::new()));
    let modules_rb: Vec<Box<dyn Module>> = vec![
        Box::new(
            StubModule::ok(ModuleId::Ufw, Arc::clone(&ran_rb)).with_on_apply(|ctx| {
                ctx.add_note(
                    NoteKind::Action,
                    ModuleId::Ufw,
                    "confirm firewall",
                    "Confirm firewall changes from a new SSH session",
                );
            }),
        ),
        Box::new(
            StubModule::ok(ModuleId::Shell, Arc::clone(&ran_rb)).with_on_apply(move |_ctx| {
                let _ = fs::write(
                    state_dir_rb.join("firewall-result"),
                    format!("{run_id_rb} rolled_back\n"),
                );
            }),
        ),
    ];

    let mut orch_rb = Orchestrator::new(
        &runner,
        None,
        layout.clone(),
        cfg,
        sample_accounts(),
        ModuleFlags::default(),
        vec![],
        vec![],
        false,
        Cancellation::new(),
    )
    .with_run_id(run_id_rb)
    .with_skip_preflight(true)
    .with_modules(modules_rb);

    let summary_rb = orch_rb.run_apply().expect("run_apply rolled_back");
    assert_eq!(summary_rb.exit_code, 1);
    let ufw_rb = summary_rb
        .modules
        .iter()
        .find(|m| m.module == ModuleId::Ufw)
        .expect("ufw row");
    assert_eq!(ufw_rb.status, ModuleStatus::Failed);
    assert!(ufw_rb.detail.contains("confirmation expired"));
    assert_eq!(state.get("module.ufw.status").as_deref(), Some("failed"));
    assert_eq!(state.get("last.failed").as_deref(), Some("ufw"));
}

#[test]
fn plain_setup_wizard_supports_back_quit_features_and_prompt_timeout() {
    let temp = TempDir::new().expect("tempdir");
    let dest = temp.path().join("config/vm-init.yml");
    let base = load_and_validate(vm_init::config::default_yaml()).expect("default yaml");
    let accounts = sample_accounts();

    // 1. :back from features to accounts, :back from confirm to accounts, then confirm
    let input = Cursor::new(
        "alice\n\
         :back\n\
         bob\n\
         1,docker,tools\n\
         :back\n\
         alice,bob\n\
         shell,python\n\
         y\n",
    );
    let mut reader = BufReadPrompt::new(input);
    let mut output = Vec::new();
    let outcome = run_plain_setup_wizard(
        &SetupWizardRequest {
            base_config: &base,
            is_template: true,
            dest_path: &dest,
            passwd_entries: &accounts,
            default_users: vec!["alice".to_string()],
            initial_features: vec![],
            yes: false,
            run_id: "wizard-run-1",
            timeout: Duration::from_secs(5),
            only: &[],
            skip: &[],
            force: false,
            no_upgrade: false,
        },
        &mut reader,
        &mut output,
    )
    .expect("wizard confirm");

    match outcome {
        SetupWizardOutcome::Confirmed {
            config,
            users,
            features,
            saved_path,
            ..
        } => {
            assert_eq!(saved_path, dest);
            assert_eq!(
                users.iter().map(|u| u.name.as_str()).collect::<Vec<_>>(),
                vec!["alice", "bob"]
            );
            assert_eq!(features, vec!["shell", "python"]);
            assert!(config.shell.enabled);
            assert!(config.python.enabled);
            assert!(!config.docker.enabled);
            assert!(!config.github_releases.enabled);
            assert_eq!(
                fs::metadata(&dest).expect("meta").permissions().mode() & 0o777,
                0o600
            );
        }
        other => panic!("expected Confirmed, got {other:?}"),
    }

    // 2. :quit cancels without overwriting existing config or creating backup
    let original_saved = fs::read_to_string(&dest).expect("read saved");
    let mut quit_reader = BufReadPrompt::new(Cursor::new(":quit\n"));
    let mut quit_out = Vec::new();
    let quit_outcome = run_plain_setup_wizard(
        &SetupWizardRequest {
            base_config: &base,
            is_template: true,
            dest_path: &dest,
            passwd_entries: &accounts,
            default_users: vec!["alice".to_string()],
            initial_features: vec!["shell".to_string()],
            yes: false,
            run_id: "wizard-run-2",
            timeout: Duration::from_secs(5),
            only: &[],
            skip: &[],
            force: false,
            no_upgrade: false,
        },
        &mut quit_reader,
        &mut quit_out,
    )
    .expect("wizard quit");
    assert!(matches!(quit_outcome, SetupWizardOutcome::Cancelled));
    assert_eq!(
        fs::read_to_string(&dest).expect("still intact"),
        original_saved
    );
    assert!(!temp
        .path()
        .join("config/vm-init.yml.wizard-run-2.bak")
        .exists());

    // 3. Prompt timeout via real OS pipe + poll(2) returns TimedOut and writes nothing
    let timeout_dest = temp.path().join("config/timeout.yml");
    let (read_end, _write_end) = io::pipe().expect("pipe");
    let mut timeout_reader = FdPrompt::new(read_end);
    let mut timeout_out = Vec::new();
    let timeout_outcome = run_plain_setup_wizard(
        &SetupWizardRequest {
            base_config: &base,
            is_template: true,
            dest_path: &timeout_dest,
            passwd_entries: &accounts,
            default_users: vec!["alice".to_string()],
            initial_features: vec![],
            yes: false,
            run_id: "wizard-run-3",
            timeout: Duration::from_millis(50),
            only: &[],
            skip: &[],
            force: false,
            no_upgrade: false,
        },
        &mut timeout_reader,
        &mut timeout_out,
    )
    .expect("wizard timeout");
    assert!(matches!(timeout_outcome, SetupWizardOutcome::TimedOut));
    assert!(!timeout_dest.exists());
    assert!(String::from_utf8_lossy(&timeout_out).contains("timed out"));

    // Also verify ScriptedPrompt EOF cancels without writing
    let mut eof_reader = ScriptedPrompt::new(vec![PromptInput::Eof]);
    let mut eof_out = Vec::new();
    let eof_outcome = run_plain_setup_wizard(
        &SetupWizardRequest {
            base_config: &base,
            is_template: true,
            dest_path: &timeout_dest,
            passwd_entries: &accounts,
            default_users: vec!["alice".to_string()],
            initial_features: vec![],
            yes: false,
            run_id: "wizard-run-3b",
            timeout: Duration::from_secs(5),
            only: &[],
            skip: &[],
            force: false,
            no_upgrade: false,
        },
        &mut eof_reader,
        &mut eof_out,
    )
    .expect("wizard eof");
    assert!(matches!(eof_outcome, SetupWizardOutcome::Cancelled));
    assert!(!timeout_dest.exists());

    // 4. Confirming overwrite creates timestamped .bak preserving prior content
    let mut bak_reader = BufReadPrompt::new(Cursor::new("alice\nnone\ny\n"));
    let mut bak_out = Vec::new();
    let bak_outcome = run_plain_setup_wizard(
        &SetupWizardRequest {
            base_config: &base,
            is_template: true,
            dest_path: &dest,
            passwd_entries: &accounts,
            default_users: vec!["alice".to_string()],
            initial_features: vec!["shell".to_string()],
            yes: false,
            run_id: "wizard-run-4",
            timeout: Duration::from_secs(5),
            only: &[],
            skip: &[],
            force: false,
            no_upgrade: false,
        },
        &mut bak_reader,
        &mut bak_out,
    )
    .expect("wizard overwrite");
    assert!(matches!(bak_outcome, SetupWizardOutcome::Confirmed { .. }));
    let bak_path = temp.path().join("config/vm-init.yml.wizard-run-4.bak");
    assert_eq!(fs::read_to_string(&bak_path).expect("bak"), original_saved);
}

#[test]
fn log_file_sink_strips_ansi_and_redacts_secrets() {
    let temp = TempDir::new().expect("tempdir");
    let log_path = temp.path().join("logs/vm-init-test.log");
    let redactor = Redactor::new(["super-secret-ghp-token"]);
    let sink = LogFileSink::create(&log_path, redactor, &[]).expect("create log sink");

    let (tx, rx) = unbounded();
    let plain_buf = SharedBuf::default();
    let plain_sink = PlainSink::new(
        Box::new(plain_buf.clone()),
        PlainSinkOptions {
            use_color: false,
            use_unicode: false,
            progress: ProgressMode::Plain,
            verbose: false,
            mode: RunMode::Apply,
        },
    );
    let dispatcher = EventDispatcher::new(vec![Box::new(sink), Box::new(plain_sink)]);
    let handle = dispatcher.spawn(rx);

    tx.send(AppEvent::LogLine {
        module: Some(ModuleId::GithubReleases),
        level: LogLevel::Info,
        message: "\x1b[32mFetched\x1b[0m https://user:pw@example.com/a?token=abc123 Authorization: Bearer super-secret-ghp-token".to_string(),
    })
    .expect("send log");
    tx.send(AppEvent::Progress {
        module: Some(ModuleId::Apt),
        update: ProgressUpdate {
            phase: Some("apt".to_string()),
            label: "Installing packages (3s)".to_string(),
            percent: Some(50),
            bytes_done: None,
            bytes_total: None,
            bytes_per_sec: None,
            eta_seconds: None,
        },
    })
    .expect("send progress");
    drop(tx);
    handle.join().expect("join dispatcher");

    let contents = fs::read_to_string(&log_path).expect("read log");
    assert_eq!(strip_ansi(&contents), contents, "log must contain no ANSI");
    assert!(!contents.contains("\x1b["), "no raw ESC sequences");
    assert!(!contents.contains("super-secret-ghp-token"));
    assert!(!contents.contains("user:pw@"));
    assert!(!contents.contains("abc123"));
    assert!(contents.contains("[redacted]"));
    assert!(contents.contains("Fetched"));
    assert_eq!(
        fs::metadata(&log_path).expect("meta").permissions().mode() & 0o777,
        0o600
    );

    let plain_text = plain_buf.as_string();
    assert!(plain_text.contains("Installing packages (3s)"));

    // ProgressMode::Off suppresses periodic progress lines
    let off_buf = SharedBuf::default();
    let mut off_sink = PlainSink::new(
        Box::new(off_buf.clone()),
        PlainSinkOptions {
            use_color: false,
            use_unicode: false,
            progress: ProgressMode::Off,
            verbose: false,
            mode: RunMode::Apply,
        },
    );
    off_sink.handle(&AppEvent::Progress {
        module: Some(ModuleId::Apt),
        update: ProgressUpdate {
            phase: Some("apt".to_string()),
            label: "Should stay silent".to_string(),
            percent: Some(42),
            bytes_done: None,
            bytes_total: None,
            bytes_per_sec: None,
            eta_seconds: None,
        },
    });
    assert!(!off_buf.as_string().contains("Should stay silent"));
}

#[test]
fn status_json_writes_clean_schema_v1_on_stdout_and_exits_nonzero_on_drift_or_failure() {
    let temp = TempDir::new().expect("tempdir");
    let layout = make_layout(&temp);
    let runner = MockSystem::new(&[]);
    let cfg = config_with_enabled(&[ModuleId::Apt, ModuleId::Dns]);

    let ran = Arc::new(Mutex::new(Vec::new()));
    let modules: Vec<Box<dyn Module>> = vec![
        Box::new(StubModule::ok(ModuleId::Apt, Arc::clone(&ran))),
        Box::new(
            StubModule::ok(ModuleId::Dns, Arc::clone(&ran))
                .with_inspect_state(ResourceState::Drifted)
                .with_verify(true),
        ),
    ];

    let (tx, rx) = unbounded();
    let stdout_buf = SharedBuf::default();
    let stderr_buf = SharedBuf::default();
    let json_sink = JsonStatusSink::new(Box::new(stdout_buf.clone()), Box::new(stderr_buf.clone()));
    let dispatcher = EventDispatcher::new(vec![Box::new(json_sink)]);
    let handle = dispatcher.spawn(rx);

    let mut orch = Orchestrator::new(
        &runner,
        None,
        layout,
        cfg,
        sample_accounts(),
        ModuleFlags {
            verify: true,
            ..Default::default()
        },
        vec![],
        vec![],
        false,
        Cancellation::new(),
    )
    .with_run_id("20261225T120300Z-json")
    .with_events(tx)
    .with_modules(modules);

    let summary = orch.run_status().expect("run_status");
    drop(orch);
    handle.join().expect("join json dispatcher");

    assert_eq!(summary.exit_code, 1, "drift must exit non-zero");

    let mut out = Vec::new();
    JsonStatusSink::emit_status_json(&mut out, &summary.status_json).expect("emit json");
    let json_text = String::from_utf8(out).expect("utf8 json");
    let parsed: StatusJson = serde_json::from_str(&json_text).expect("valid schema v1 json");
    assert_eq!(parsed.schema_version, 1);
    assert_eq!(parsed.version, VERSION);
    assert_eq!(parsed.run_id, "20261225T120300Z-json");
    assert_eq!(parsed.modules.len(), 2);

    let apt_row = parsed
        .modules
        .iter()
        .find(|m| m.name == "apt")
        .expect("apt");
    assert_eq!(apt_row.status, ModuleStatus::Ok);
    assert_eq!(apt_row.configuration.configuration_state, "in_sync");

    let dns_row = parsed
        .modules
        .iter()
        .find(|m| m.name == "dns")
        .expect("dns");
    assert_eq!(dns_row.status, ModuleStatus::Failed);
    assert_eq!(dns_row.configuration.configuration_state, "drifted");

    // Event diagnostics went strictly to stderr, never stdout
    assert!(stdout_buf.as_string().is_empty());
    assert!(!stderr_buf.as_string().is_empty());

    // PlainSink summary includes retry command and failure header
    let summary_buf = SharedBuf::default();
    let mut plain = PlainSink::new(
        Box::new(summary_buf.clone()),
        PlainSinkOptions {
            use_color: false,
            use_unicode: false,
            progress: ProgressMode::Plain,
            verbose: false,
            mode: RunMode::Apply,
        },
    );
    plain.render_summary(
        &summary,
        None,
        &RetryContext {
            executable: "vm-init".to_string(),
            config_path: None,
            target_users: vec!["alice".to_string()],
            force: false,
            restore_config: false,
            no_upgrade: false,
            verbose: false,
        },
    );
    let rendered = summary_buf.as_string();
    assert!(rendered.contains("dns"));
    assert!(rendered.contains("Failed"));
}

#[test]
fn write_default_config_refuses_overwrite_and_prepare_is_clean_noop() {
    let temp = TempDir::new().expect("tempdir");
    let mut out = Vec::new();
    let created = run_write_default_config(temp.path(), &mut out).expect("write default config");
    assert_eq!(created, temp.path().join("vm-init.yml"));
    assert_eq!(
        fs::read_to_string(&created).expect("read"),
        vm_init::config::default_yaml()
    );
    assert_eq!(
        fs::metadata(&created).expect("meta").permissions().mode() & 0o777,
        0o644
    );

    // Refuses overwrite
    let sentinel = "custom: true\n";
    fs::write(&created, sentinel).expect("write sentinel");
    let mut err_out = Vec::new();
    let err =
        run_write_default_config(temp.path(), &mut err_out).expect_err("must refuse overwrite");
    assert!(err.to_string().contains("already exists"));
    assert_eq!(
        fs::read_to_string(&created).expect("sentinel kept"),
        sentinel
    );

    // Prepare is a clean no-op
    let mut prep_out = Vec::new();
    run_prepare(&mut prep_out).expect("prepare noop");
    let prep_text = String::from_utf8(prep_out).expect("utf8");
    assert!(prep_text.contains("v2.0.0") || prep_text.contains("No external"));

    // List modules shows [on]/[off]/[--]
    let cfg = config_with_enabled(&[ModuleId::Apt, ModuleId::Shell]);
    let mut list_out = Vec::new();
    run_list_modules(
        &cfg,
        "embedded default",
        &[],
        &[ModuleId::Shell],
        &mut list_out,
        false,
    )
    .expect("list modules");
    let list_text = String::from_utf8(list_out).expect("utf8");
    assert!(list_text.contains("[on]"));
    assert!(list_text.contains("[off]"));
    assert!(list_text.contains("[--]"));
    assert!(list_text.contains("apt"));
    assert!(list_text.contains("shell"));
}

#[test]
fn editor_helper_validates_yaml_and_rejects_broken_edits() {
    let temp = TempDir::new().expect("tempdir");
    let cfg_path = temp.path().join("vm-init.yml");
    let original = "users: [alice]\napt:\n  enabled: true\n";
    fs::write(&cfg_path, original).expect("write original");

    // 1. Broken YAML rejected and target file left untouched
    let broken_editor = "/bin/sh -c 'printf \"apt: [broken\" > \"$1\"' _";
    let broken_res =
        open_in_editor_with(&cfg_path, original, broken_editor).expect("editor invocation");
    match broken_res {
        EditorResult::ValidationFailed { yaml, error } => {
            assert!(yaml.contains("[broken"));
            assert!(!error.to_string().is_empty());
        }
        other => panic!("expected ValidationFailed, got {other:?}"),
    }
    assert_eq!(
        fs::read_to_string(&cfg_path).expect("target untouched"),
        original
    );

    // 2. Unchanged file returns Unchanged without rewriting
    let noop_editor = "/bin/sh -c 'true' _";
    let unchanged_res = open_in_editor_with(&cfg_path, original, noop_editor).expect("noop editor");
    assert!(matches!(unchanged_res, EditorResult::Unchanged));

    // 3. Valid edit returns Saved and commits atomically
    let valid_editor =
        "/bin/sh -c 'printf \"users: [bob]\\napt:\\n  enabled: false\\n\" > \"$1\"' _";
    let saved_res = open_in_editor_with(&cfg_path, original, valid_editor).expect("valid editor");
    match saved_res {
        EditorResult::Saved { yaml, config } => {
            assert_eq!(config.users, vec!["bob"]);
            assert!(!config.apt.enabled);
            assert_eq!(fs::read_to_string(&cfg_path).expect("saved"), yaml);
            assert_eq!(
                fs::metadata(&cfg_path).expect("meta").permissions().mode() & 0o777,
                0o600
            );
        }
        other => panic!("expected Saved, got {other:?}"),
    }
}

#[test]
fn cli_non_tui_commands_work_end_to_end() {
    let temp = TempDir::new().expect("tempdir");
    let cfg_path = temp.path().join("vm-init.yml");
    fs::write(
        &cfg_path,
        "users: []\napt:\n  enabled: false\nshell:\n  enabled: false\n",
    )
    .expect("write cfg");

    Command::cargo_bin("vm-init")
        .expect("bin")
        .arg("prepare")
        .assert()
        .success();

    Command::cargo_bin("vm-init")
        .expect("bin")
        .args(["write-default-config"])
        .current_dir(temp.path().join("sub").tap_mut(|p| {
            let _ = fs::create_dir_all(p);
        }))
        .assert()
        .success();

    Command::cargo_bin("vm-init")
        .expect("bin")
        .args(["list-modules", "--config", cfg_path.to_str().expect("utf8")])
        .assert()
        .success();

    let status_out = Command::cargo_bin("vm-init")
        .expect("bin")
        .env("VM_INIT_PREFIX", temp.path().join("prefix"))
        .env("VM_INIT_UPDATE_CHECK", "0")
        .args([
            "status",
            "--json",
            "--config",
            cfg_path.to_str().expect("utf8"),
        ])
        .output()
        .expect("run status --json");
    assert!(status_out.status.success());
    let parsed: StatusJson =
        serde_json::from_slice(&status_out.stdout).expect("clean schema v1 JSON on stdout");
    assert_eq!(parsed.schema_version, 1);
    assert_eq!(parsed.modules.len(), 11);
}

trait TapMut: Sized {
    fn tap_mut(mut self, f: impl FnOnce(&mut Self)) -> Self {
        f(&mut self);
        self
    }
}
impl<T> TapMut for T {}
