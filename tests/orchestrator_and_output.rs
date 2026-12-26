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
use vm_init::inventory::{Inventory, InventoryLoadState};
use vm_init::layout::{Layout, ManagedMeta};
use vm_init::modules::{Module, ModuleCtx, ModuleFlags, ModuleOutcome, ToolTally};
use vm_init::orchestrator::{
    load_failed_run, resolve_forge_override, run_list_modules, run_plain_setup_wizard, run_prepare,
    run_write_default_config, BufReadPrompt, FdPrompt, Orchestrator, OrchestratorError,
    PromptInput, PromptReader, RunMode, SetupWizardOutcome, SetupWizardRequest,
};
use vm_init::output::{
    strip_ansi, EventDispatcher, EventSink, JsonStatusSink, LogFileSink, OutputError, PlainSink,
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

    fn with_outcome(mut self, outcome: ModuleOutcome) -> Self {
        self.apply_result = Some(Ok(outcome));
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

    fn inspect_remove(&self, _ctx: &mut ModuleCtx<'_>) -> Result<()> {
        Ok(())
    }

    fn plan_remove(&self, _ctx: &mut ModuleCtx<'_>) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    fn remove(&self, _ctx: &mut ModuleCtx<'_>) -> Result<ModuleOutcome> {
        Ok(ModuleOutcome::Ok)
    }

    fn verify_absent(&self, _ctx: &mut ModuleCtx<'_>) -> Result<bool> {
        Ok(true)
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

    let retry = load_failed_run(&state, false, false).expect("load_failed_run");
    assert_eq!(retry.failed_modules, vec![ModuleId::Ufw, ModuleId::Shell]);
    assert!(retry.force);
    assert!(retry.no_upgrade);
    assert!(!retry.restore_config);
    assert!(!retry.accept_drift);
    assert!(retry.config_path.is_file());

    let retry_override = load_failed_run(&state, true, false).expect("load_failed_run override");
    assert!(retry_override.restore_config);
    assert!(!retry_override.accept_drift);
}

#[test]
fn state_store_round_trips_accept_drift_and_repair_failed_overrides() {
    let temp = TempDir::new().expect("tempdir");
    let layout = make_layout(&temp);
    let state = StateStore::open(layout.state_file.clone());
    let cfg_json = serde_json::json!({"shell": {"enabled": true}});

    state
        .save_run_context(
            "run-accept-1",
            &cfg_json,
            &["alice".to_string()],
            &[ModuleId::Shell],
            false,
            false,
            true,
            true,
            false,
            false,
        )
        .expect("save_run_context with accept_drift=true");
    assert_eq!(state.get("last.accept_drift").as_deref(), Some("1"));

    let restored = load_failed_run(&state, false, false).expect("load saved run");
    assert!(restored.accept_drift);
    assert!(!restored.restore_config);
    assert!(!restored.force);

    let restore_override = load_failed_run(&state, true, false).expect("restore override");
    assert!(restore_override.restore_config);
    assert!(!restore_override.accept_drift);

    let both_err = load_failed_run(&state, true, true)
        .expect_err("both restore_config and accept_drift overrides must error");
    assert!(matches!(
        both_err,
        vm_init::state::StateError::InvalidEntry(_)
    ));

    // Saved run without accept_drift or force can be overridden with accept_drift=true.
    state
        .save_run_context(
            "run-accept-2",
            &cfg_json,
            &["alice".to_string()],
            &[ModuleId::Shell],
            false,
            true,
            false,
            false,
            false,
            false,
        )
        .expect("save_run_context with restore_config=true");
    assert_eq!(state.get("last.accept_drift").as_deref(), Some("0"));
    let accept_override = load_failed_run(&state, false, true).expect("accept_drift override");
    assert!(accept_override.accept_drift);
    assert!(!accept_override.restore_config);

    // Saved run with force=true rejects accept_drift override.
    state
        .save_run_context(
            "run-accept-3",
            &cfg_json,
            &["alice".to_string()],
            &[ModuleId::Shell],
            true,
            false,
            false,
            false,
            false,
            false,
        )
        .expect("save_run_context with force=true");
    let force_err = load_failed_run(&state, false, true)
        .expect_err("accept_drift override on force=true run must error");
    assert!(matches!(
        force_err,
        vm_init::state::StateError::InvalidEntry(_)
    ));

    // Orchestrator forwards ModuleFlags.accept_drift to save_run_context and ReconcileOptions.
    let runner = MockSystem::new(&[]);
    let cfg = config_with_enabled(&[ModuleId::Shell]);
    let ran = Arc::new(Mutex::new(Vec::new()));
    let modules: Vec<Box<dyn Module>> = vec![Box::new(
        StubModule::ok(ModuleId::Shell, Arc::clone(&ran)).with_on_apply(|ctx| {
            assert!(ctx.flags.accept_drift, "module ctx sees accept_drift");
            assert!(
                ctx.reconciler.options().accept_drift,
                "reconciler options sees accept_drift"
            );
        }),
    )];
    let mut orch = Orchestrator::new(
        &runner,
        None,
        layout.clone(),
        cfg,
        sample_accounts(),
        ModuleFlags {
            accept_drift: true,
            ..Default::default()
        },
        vec![ModuleId::Shell],
        vec![],
        false,
        Cancellation::new(),
    )
    .with_run_id("run-accept-orch")
    .with_skip_preflight(true)
    .with_modules(modules);
    let summary = orch.run_apply().expect("run_apply with accept_drift");
    assert_eq!(summary.exit_code, 0);
    assert_eq!(state.get("last.accept_drift").as_deref(), Some("1"));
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
    assert!(
        !summary_ok
            .notes
            .iter()
            .any(|n| n.module == ModuleId::Ufw && n.kind == NoteKind::Action),
        "resolved firewall confirmation action note must be removed"
    );
    assert!(
        !summary_ok
            .status_json
            .messages
            .iter()
            .any(|m| m.module == "ufw" && m.kind == "action"),
        "resolved firewall confirmation action must not remain in status_json.messages"
    );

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
    assert!(
        !summary_rb
            .notes
            .iter()
            .any(|n| n.module == ModuleId::Ufw && n.kind == NoteKind::Action),
        "rolled-back firewall confirmation action note must be removed"
    );
    assert!(
        !summary_rb
            .status_json
            .messages
            .iter()
            .any(|m| m.module == "ufw" && m.kind == "action"),
        "rolled-back firewall confirmation action must not remain in status_json.messages"
    );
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
            accept_drift: false,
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

    // 3. Valid edit returns Saved, creates timestamped .bak preserving original, and commits atomically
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
            let backups: Vec<_> = fs::read_dir(temp.path())
                .expect("read dir")
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|s| s.starts_with("vm-init.yml.") && s.ends_with(".bak"))
                })
                .collect();
            assert_eq!(
                backups.len(),
                1,
                "editor save must create one timestamped .bak backup"
            );
            assert_eq!(fs::read_to_string(&backups[0]).expect("read bak"), original);
        }
        other => panic!("expected Saved, got {other:?}"),
    }

    // 4. Saving to a brand-new parent directory creates it with 0700 permissions
    let fresh_dir = temp.path().join("new-private-cfg-dir");
    let fresh_cfg = fresh_dir.join("vm-init.yml");
    let fresh_res = open_in_editor_with(&fresh_cfg, original, valid_editor).expect("fresh editor");
    assert!(matches!(fresh_res, EditorResult::Saved { .. }));
    assert_eq!(
        fs::metadata(&fresh_dir)
            .expect("dir meta")
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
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

    // Default plan creates no log directory/file; explicit --log-file creates one (0600)
    let prefix = temp.path().join("prefix-plan");
    Command::cargo_bin("vm-init")
        .expect("bin")
        .env("VM_INIT_PREFIX", &prefix)
        .env("VM_INIT_UPDATE_CHECK", "0")
        .args(["plan", "--config", cfg_path.to_str().expect("utf8")])
        .assert()
        .success();
    assert!(!prefix.join("logs").exists());

    let explicit_plan_log = temp.path().join("plan-explicit.log");
    Command::cargo_bin("vm-init")
        .expect("bin")
        .env("VM_INIT_PREFIX", &prefix)
        .env("VM_INIT_UPDATE_CHECK", "0")
        .args([
            "plan",
            "--config",
            cfg_path.to_str().expect("utf8"),
            "--log-file",
            explicit_plan_log.to_str().expect("utf8"),
        ])
        .assert()
        .success();
    assert!(explicit_plan_log.is_file());
    assert_eq!(
        fs::metadata(&explicit_plan_log)
            .expect("plan log meta")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
}

#[test]
fn orchestrator_classifies_drift_needs_action_warned_and_unknown_accurately() {
    let temp = TempDir::new().expect("tempdir");
    let layout = make_layout(&temp);
    let runner = MockSystem::new(&[]);
    let cfg = config_with_enabled(&[ModuleId::Apt, ModuleId::Dns, ModuleId::Ufw, ModuleId::Shell]);
    let ran = Arc::new(Mutex::new(Vec::new()));
    let modules: Vec<Box<dyn Module>> = vec![
        Box::new(
            StubModule::ok(ModuleId::Apt, Arc::clone(&ran)).with_outcome(ModuleOutcome::Drift),
        ),
        Box::new(
            StubModule::ok(ModuleId::Dns, Arc::clone(&ran)).with_on_apply(|ctx| {
                ctx.reconciler.report(
                    ModuleId::Dns,
                    "dns.state",
                    None,
                    ResourceState::Drifted,
                    "expected",
                    "observed",
                    "local drift",
                    false,
                );
            }),
        ),
        Box::new(
            StubModule::ok(ModuleId::Ufw, Arc::clone(&ran))
                .with_outcome(ModuleOutcome::NeedsAction),
        ),
        Box::new(
            StubModule::ok(ModuleId::Shell, Arc::clone(&ran)).with_outcome(ModuleOutcome::Warned),
        ),
    ];

    let mut apply_orch = Orchestrator::new(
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
    .with_run_id("20261225T121000Z-outcomes")
    .with_skip_preflight(true)
    .with_modules(modules);

    let summary = apply_orch.run_apply().expect("run_apply outcomes");
    assert_eq!(summary.exit_code, 0, "drift in apply must not abort run");
    let row = |id: ModuleId| {
        summary
            .modules
            .iter()
            .find(|m| m.module == id)
            .expect("module row")
    };
    assert_eq!(row(ModuleId::Apt).status, ModuleStatus::Warned);
    assert_eq!(row(ModuleId::Apt).detail, "configuration drift preserved");
    assert_eq!(row(ModuleId::Dns).status, ModuleStatus::Warned);
    assert_eq!(row(ModuleId::Dns).detail, "configuration drift preserved");
    assert_eq!(row(ModuleId::Ufw).status, ModuleStatus::NeedsAction);
    assert_eq!(row(ModuleId::Shell).status, ModuleStatus::Warned);

    let state = StateStore::open(layout.state_file.clone());
    assert_eq!(state.get("module.apt.status").as_deref(), Some("warned"));
    assert_eq!(
        state.get("module.ufw.status").as_deref(),
        Some("needs_action")
    );
    assert_eq!(state.get("module.shell.status").as_deref(), Some("warned"));

    // Unknown baseline state in run_apply must fail with exit 1
    let mut unknown_orch = Orchestrator::new(
        &runner,
        None,
        layout.clone(),
        config_with_enabled(&[ModuleId::Dns]),
        sample_accounts(),
        ModuleFlags::default(),
        vec![],
        vec![],
        false,
        Cancellation::new(),
    )
    .with_run_id("20261225T121100Z-unknown")
    .with_skip_preflight(true)
    .with_modules(vec![Box::new(
        StubModule::ok(ModuleId::Dns, Arc::clone(&ran)).with_on_apply(|ctx| {
            ctx.reconciler.report(
                ModuleId::Dns,
                "dns.state",
                None,
                ResourceState::Unknown,
                "expected",
                "observed",
                "unreadable baseline",
                false,
            );
        }),
    )]);
    let unknown_summary = unknown_orch.run_apply().expect("run_apply unknown");
    assert_eq!(unknown_summary.exit_code, 1);
    assert_eq!(unknown_summary.modules[0].status, ModuleStatus::Failed);

    // run_status on drifted state must still fail with exit 1
    let mut status_orch = Orchestrator::new(
        &runner,
        None,
        layout,
        config_with_enabled(&[ModuleId::Dns]),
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
    .with_run_id("20261225T121200Z-drift-status")
    .with_modules(vec![Box::new(
        StubModule::ok(ModuleId::Dns, Arc::clone(&ran))
            .with_inspect_state(ResourceState::Drifted)
            .with_verify(true),
    )]);
    let status_summary = status_orch.run_status().expect("run_status drift");
    assert_eq!(status_summary.exit_code, 1);
    assert_eq!(status_summary.modules[0].status, ModuleStatus::Failed);
}

#[test]
fn orchestrator_plan_and_status_respect_signal_cancellation() {
    let temp = TempDir::new().expect("tempdir");
    let layout = make_layout(&temp);
    let runner = MockSystem::new(&[]);
    let cfg = config_with_enabled(&[ModuleId::Apt, ModuleId::Shell]);

    // Pre-cancelled plan exits 130
    let pre_cancel = Cancellation::new();
    pre_cancel.cancel(130);
    let mut pre_plan = Orchestrator::new(
        &runner,
        None,
        layout.clone(),
        cfg.clone(),
        sample_accounts(),
        ModuleFlags::default(),
        vec![],
        vec![],
        false,
        pre_cancel,
    )
    .with_modules(vec![
        Box::new(StubModule::ok(
            ModuleId::Apt,
            Arc::new(Mutex::new(Vec::new())),
        )),
        Box::new(StubModule::ok(
            ModuleId::Shell,
            Arc::new(Mutex::new(Vec::new())),
        )),
    ]);
    assert_eq!(pre_plan.run_plan().expect("cancelled plan").exit_code, 130);

    // Mid-run cancelled status exits 143 and marks remaining module NotRun
    let mid_cancel = Cancellation::new();
    let mid_cancel_hook = mid_cancel.clone();
    let ran = Arc::new(Mutex::new(Vec::new()));
    struct CancelingInspectModule {
        id: ModuleId,
        cancel: Cancellation,
    }
    impl Module for CancelingInspectModule {
        fn id(&self) -> ModuleId {
            self.id
        }
        fn description(&self) -> &'static str {
            "canceling"
        }
        fn inspect(&self, _ctx: &mut ModuleCtx<'_>) -> Result<()> {
            self.cancel.cancel(143);
            Ok(())
        }
        fn plan(&self, _ctx: &mut ModuleCtx<'_>) -> Result<Vec<String>> {
            self.cancel.cancel(143);
            Ok(vec![])
        }
        fn apply(&self, _ctx: &mut ModuleCtx<'_>) -> Result<ModuleOutcome> {
            Ok(ModuleOutcome::Ok)
        }
        fn verify(&self, _ctx: &mut ModuleCtx<'_>) -> Result<bool> {
            Ok(true)
        }
        fn inspect_remove(&self, _ctx: &mut ModuleCtx<'_>) -> Result<()> {
            Ok(())
        }
        fn plan_remove(&self, _ctx: &mut ModuleCtx<'_>) -> Result<Vec<String>> {
            Ok(vec![])
        }
        fn remove(&self, _ctx: &mut ModuleCtx<'_>) -> Result<ModuleOutcome> {
            Ok(ModuleOutcome::Ok)
        }
        fn verify_absent(&self, _ctx: &mut ModuleCtx<'_>) -> Result<bool> {
            Ok(true)
        }
    }

    let mut mid_status = Orchestrator::new(
        &runner,
        None,
        layout.clone(),
        cfg.clone(),
        sample_accounts(),
        ModuleFlags::default(),
        vec![],
        vec![],
        false,
        mid_cancel,
    )
    .with_modules(vec![
        Box::new(CancelingInspectModule {
            id: ModuleId::Apt,
            cancel: mid_cancel_hook.clone(),
        }),
        Box::new(StubModule::ok(ModuleId::Shell, Arc::clone(&ran))),
    ]);
    let st_summary = mid_status.run_status().expect("mid-cancelled status");
    assert_eq!(st_summary.exit_code, 143);
    assert_eq!(st_summary.modules[1].status, ModuleStatus::NotRun);

    let mid_plan_cancel = Cancellation::new();
    let mid_plan_hook = mid_plan_cancel.clone();
    let mut mid_plan = Orchestrator::new(
        &runner,
        None,
        layout,
        cfg,
        sample_accounts(),
        ModuleFlags::default(),
        vec![],
        vec![],
        false,
        mid_plan_cancel,
    )
    .with_modules(vec![
        Box::new(CancelingInspectModule {
            id: ModuleId::Apt,
            cancel: mid_plan_hook,
        }),
        Box::new(StubModule::ok(ModuleId::Shell, ran)),
    ]);
    let pl_summary = mid_plan.run_plan().expect("mid-cancelled plan");
    assert_eq!(pl_summary.exit_code, 143);
    assert_eq!(pl_summary.modules[1].status, ModuleStatus::NotRun);
}

#[test]
fn resolve_forge_override_preserves_saved_repo_in_managed_meta() {
    let temp = TempDir::new().expect("tempdir");
    let layout = make_layout(&temp);
    fs::create_dir_all(&layout.prefix).expect("prefix dir");
    ManagedMeta {
        bin_dir: layout.bin_dir.clone(),
        no_symlink: false,
        forge_url: "https://old.example".to_string(),
        repo: "team/custom-vm-init".to_string(),
    }
    .write_to(&layout.prefix)
    .expect("write managed meta");

    assert_eq!(
        resolve_forge_override(Some("https://new.example"), None, None, &layout)
            .expect("override ok"),
        Some((
            "https://new.example".to_string(),
            "team/custom-vm-init".to_string()
        ))
    );
    assert_eq!(
        resolve_forge_override(
            Some("https://new.example"),
            None,
            Some("other/repo"),
            &layout
        )
        .expect("override repo ok"),
        Some(("https://new.example".to_string(), "other/repo".to_string()))
    );
    assert_eq!(
        resolve_forge_override(None, None, None, &layout).expect("no override ok"),
        None
    );
}

#[test]
fn fd_prompt_reads_buffered_multiline_input_without_stalling() {
    let (read_end, mut write_end) = io::pipe().expect("pipe");
    write_end
        .write_all(b"alice\n1,docker\ny\n")
        .expect("write burst");
    drop(write_end);

    let mut prompt = FdPrompt::new(read_end);
    for expected in ["alice", "1,docker", "y"] {
        match prompt
            .read_line_with_timeout("> ", Duration::from_millis(200))
            .expect("read line")
        {
            PromptInput::Line(line) => assert_eq!(line, expected),
            PromptInput::TimedOut => panic!("unexpected timeout reading '{expected}'"),
            PromptInput::Eof => panic!("unexpected EOF reading '{expected}'"),
        }
    }
}

#[test]
fn log_file_sink_refuses_fifo_symlink_and_hardlink_without_truncating() {
    let temp = TempDir::new().expect("tempdir");

    // 1. FIFO (no reader): fails immediately with UnsafeLogPath without blocking
    let fifo_path = temp.path().join("pipe.log");
    let status = std::process::Command::new("mkfifo")
        .arg(&fifo_path)
        .status()
        .expect("mkfifo");
    assert!(status.success());
    let fifo_err = LogFileSink::create(&fifo_path, Redactor::default(), &[]);
    assert!(matches!(fifo_err, Err(OutputError::UnsafeLogPath(_))));

    // 2. Hardlink to protected file: fails without truncating sentinel content
    let protected = temp.path().join("vm-init.yml");
    let sentinel = "users: [alice]\n";
    fs::write(&protected, sentinel).expect("write protected");
    let hardlink = temp.path().join("hardlink.log");
    fs::hard_link(&protected, &hardlink).expect("hardlink");
    let hl_err = LogFileSink::create(
        &hardlink,
        Redactor::default(),
        std::slice::from_ref(&protected),
    );
    assert!(matches!(hl_err, Err(OutputError::UnsafeLogPath(_))));
    assert_eq!(fs::read_to_string(&protected).expect("intact"), sentinel);

    // 3. Symlink to regular file: fails without truncating target content
    let symlink = temp.path().join("symlink.log");
    std::os::unix::fs::symlink(&protected, &symlink).expect("symlink");
    let sl_err = LogFileSink::create(&symlink, Redactor::default(), &[]);
    assert!(matches!(sl_err, Err(OutputError::UnsafeLogPath(_))));
    assert_eq!(fs::read_to_string(&protected).expect("intact"), sentinel);

    // 4. Nonexistent literal protected path fails BEFORE creating parent dir or file
    let missing_dir = temp.path().join("never-created-dir");
    let missing_protected = missing_dir.join("vm-init.yml");
    let missing_err = LogFileSink::create(
        &missing_protected,
        Redactor::default(),
        std::slice::from_ref(&missing_protected),
    );
    assert!(matches!(missing_err, Err(OutputError::UnsafeLogPath(_))));
    assert!(!missing_protected.exists());
    assert!(!missing_dir.exists());
}

#[test]
fn plan_setup_without_features_preserves_saved_features() {
    let temp = TempDir::new().expect("tempdir");
    let prefix = temp.path().join("prefix");
    let cfg_path = temp.path().join("saved.yml");
    fs::write(
        &cfg_path,
        "users: []\napt:\n  enabled: false\npython:\n  enabled: true\ngithub_releases:\n  enabled: true\nshell:\n  enabled: false\ndocker:\n  enabled: false\n",
    )
    .expect("write saved cfg");

    let cfg = load_and_validate(&fs::read_to_string(&cfg_path).expect("read")).expect("valid");
    assert_eq!(
        vm_init::orchestrator::infer_enabled_features(&cfg),
        vec!["python".to_string(), "tools".to_string()]
    );

    let out = Command::cargo_bin("vm-init")
        .expect("bin")
        .env("VM_INIT_PREFIX", &prefix)
        .env("VM_INIT_UPDATE_CHECK", "0")
        .args([
            "plan",
            "--setup",
            "--progress",
            "plain",
            "--config",
            cfg_path.to_str().expect("utf8"),
        ])
        .output()
        .expect("run plan --setup");
    assert!(
        out.status.success(),
        "plan --setup failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("python"),
        "plan --setup without --features must preserve python:\n{stdout}"
    );
    assert!(
        stdout.contains("github_releases"),
        "plan --setup without --features must preserve github_releases:\n{stdout}"
    );
}

trait TapMut: Sized {
    fn tap_mut(mut self, f: impl FnOnce(&mut Self)) -> Self {
        f(&mut self);
        self
    }
}
impl<T> TapMut for T {}

struct RemovalStubModule {
    id: ModuleId,
    events: Arc<Mutex<Vec<(ModuleId, &'static str)>>>,
    apply_result: Result<ModuleOutcome>,
    remove_result: Result<ModuleOutcome>,
    inspect_remove_result: Result<()>,
    verify_absent_result: Result<bool>,
    on_apply: Option<ApplyHook>,
    on_remove: Option<ApplyHook>,
    plan_remove_lines: Vec<String>,
}

impl RemovalStubModule {
    fn new(id: ModuleId, events: Arc<Mutex<Vec<(ModuleId, &'static str)>>>) -> Self {
        Self {
            id,
            events,
            apply_result: Ok(ModuleOutcome::Ok),
            remove_result: Ok(ModuleOutcome::Ok),
            inspect_remove_result: Ok(()),
            verify_absent_result: Ok(true),
            on_apply: None,
            on_remove: None,
            plan_remove_lines: vec![format!("remove {}", id.as_str())],
        }
    }

    fn with_on_apply(mut self, f: impl Fn(&mut ModuleCtx<'_>) + 'static) -> Self {
        self.on_apply = Some(Box::new(f));
        self
    }

    fn with_on_remove(mut self, f: impl Fn(&mut ModuleCtx<'_>) + 'static) -> Self {
        self.on_remove = Some(Box::new(f));
        self
    }

    fn with_remove_result(mut self, res: Result<ModuleOutcome>) -> Self {
        self.remove_result = res;
        self
    }

    fn with_inspect_remove_err(mut self, msg: &str) -> Self {
        self.inspect_remove_result = Err(anyhow!("{msg}"));
        self
    }

    fn with_verify_absent(mut self, ok: bool) -> Self {
        self.verify_absent_result = Ok(ok);
        self
    }

    fn with_verify_absent_err(mut self, msg: &str) -> Self {
        self.verify_absent_result = Err(anyhow!("{msg}"));
        self
    }
}

impl Module for RemovalStubModule {
    fn id(&self) -> ModuleId {
        self.id
    }

    fn description(&self) -> &'static str {
        "removal stub"
    }

    fn inspect(&self, _ctx: &mut ModuleCtx<'_>) -> Result<()> {
        Ok(())
    }

    fn plan(&self, _ctx: &mut ModuleCtx<'_>) -> Result<Vec<String>> {
        Ok(vec![format!("apply {}", self.id.as_str())])
    }

    fn apply(&self, ctx: &mut ModuleCtx<'_>) -> Result<ModuleOutcome> {
        self.events.lock().expect("events").push((self.id, "apply"));
        if let Some(ref hook) = self.on_apply {
            hook(ctx);
        }
        match &self.apply_result {
            Ok(outcome) => Ok(*outcome),
            Err(err) => Err(anyhow!("{err}")),
        }
    }

    fn verify(&self, _ctx: &mut ModuleCtx<'_>) -> Result<bool> {
        Ok(true)
    }

    fn inspect_remove(&self, _ctx: &mut ModuleCtx<'_>) -> Result<()> {
        match &self.inspect_remove_result {
            Ok(()) => Ok(()),
            Err(err) => Err(anyhow!("{err}")),
        }
    }

    fn plan_remove(&self, _ctx: &mut ModuleCtx<'_>) -> Result<Vec<String>> {
        Ok(self.plan_remove_lines.clone())
    }

    fn remove(&self, ctx: &mut ModuleCtx<'_>) -> Result<ModuleOutcome> {
        self.events
            .lock()
            .expect("events")
            .push((self.id, "remove"));
        if let Some(ref hook) = self.on_remove {
            hook(ctx);
        }
        match &self.remove_result {
            Ok(outcome) => Ok(*outcome),
            Err(err) => Err(anyhow!("{err}")),
        }
    }

    fn verify_absent(&self, _ctx: &mut ModuleCtx<'_>) -> Result<bool> {
        match &self.verify_absent_result {
            Ok(ok) => Ok(*ok),
            Err(err) => Err(anyhow!("{err}")),
        }
    }
}

#[test]
fn orchestrator_runs_removals_first_in_reverse_order_and_emits_canonical_module_order() {
    let temp = TempDir::new().expect("tempdir");
    let layout = make_layout(&temp);
    let runner = MockSystem::new(&[]);

    let mut inv = Inventory::default();
    inv.apt.managed = true;
    inv.apt.installed_packages.insert("htop".to_string());
    inv.ufw.managed = true;
    inv.fail2ban.managed = true;
    inv.shell.managed = true;
    inv.shell.installed_packages.insert("direnv".to_string());
    inv.save(&layout.state_dir).expect("save inventory");

    let mut cfg = config_with_enabled(&[ModuleId::Ufw]);
    cfg.apt.enabled = false;
    cfg.fail2ban.enabled = false;
    cfg.shell.enabled = false;

    let events = Arc::new(Mutex::new(Vec::new()));
    // Deliberately provide stub modules out of order to ensure canonical ordering is enforced.
    let modules: Vec<Box<dyn Module>> = vec![
        Box::new(RemovalStubModule::new(ModuleId::Shell, Arc::clone(&events))),
        Box::new(RemovalStubModule::new(ModuleId::Apt, Arc::clone(&events))),
        Box::new(RemovalStubModule::new(ModuleId::Ufw, Arc::clone(&events))),
        Box::new(RemovalStubModule::new(
            ModuleId::Fail2ban,
            Arc::clone(&events),
        )),
    ];

    let mut orch = Orchestrator::new(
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
    .with_run_id("20261225T180000Z-order")
    .with_skip_preflight(true)
    .with_inventory(InventoryLoadState::Loaded(inv.clone()))
    .with_modules(modules);

    let summary = orch.run_apply().expect("run_apply");
    assert_eq!(summary.exit_code, 0);
    assert_eq!(
        *events.lock().expect("events"),
        vec![
            (ModuleId::Shell, "remove"),
            (ModuleId::Fail2ban, "remove"),
            (ModuleId::Apt, "remove"),
            (ModuleId::Ufw, "apply"),
        ]
    );
    assert_eq!(
        summary.modules.iter().map(|r| r.module).collect::<Vec<_>>(),
        vec![
            ModuleId::Apt,
            ModuleId::Ufw,
            ModuleId::Fail2ban,
            ModuleId::Shell
        ]
    );
    assert_eq!(
        summary
            .status_json
            .modules
            .iter()
            .map(|r| r.name.as_str())
            .collect::<Vec<_>>(),
        vec!["apt", "ufw", "fail2ban", "shell"]
    );

    // `--skip shell` prevents shell removal.
    let skip_events = Arc::new(Mutex::new(Vec::new()));
    let skip_modules: Vec<Box<dyn Module>> = vec![
        Box::new(RemovalStubModule::new(
            ModuleId::Shell,
            Arc::clone(&skip_events),
        )),
        Box::new(RemovalStubModule::new(
            ModuleId::Fail2ban,
            Arc::clone(&skip_events),
        )),
    ];
    let mut skip_cfg = Config::default();
    skip_cfg.apt.enabled = false;
    skip_cfg.shell.enabled = false;
    skip_cfg.fail2ban.enabled = false;
    let mut skip_orch = Orchestrator::new(
        &runner,
        None,
        layout.clone(),
        skip_cfg,
        sample_accounts(),
        ModuleFlags::default(),
        vec![],
        vec![ModuleId::Shell],
        false,
        Cancellation::new(),
    )
    .with_run_id("20261225T180001Z-skip")
    .with_skip_preflight(true)
    .with_inventory(InventoryLoadState::Loaded(inv))
    .with_modules(skip_modules);
    let skip_summary = skip_orch.run_apply().expect("skip run_apply");
    assert_eq!(
        *skip_events.lock().expect("events"),
        vec![(ModuleId::Fail2ban, "remove")]
    );
    let shell_rec = skip_summary
        .modules
        .iter()
        .find(|r| r.module == ModuleId::Shell)
        .expect("shell record");
    assert_eq!(shell_rec.status, ModuleStatus::Skipped);
    assert_eq!(shell_rec.detail, "excluded by filter");

    // Disabled apt whose only installed_packages are protected by enabled shell -> Skipped with held-packages detail.
    let mut held_inv = Inventory::default();
    held_inv.apt.managed = true;
    held_inv.apt.installed_packages.insert("fish".to_string());
    held_inv.apt.installed_packages.insert("zoxide".to_string());
    let mut held_cfg = Config::default();
    held_cfg.apt.enabled = false;
    held_cfg.shell.enabled = true;
    held_cfg.shell.default_shell = "fish".to_string();
    held_cfg.shell.zoxide = true;
    let held_events = Arc::new(Mutex::new(Vec::new()));
    let mut held_orch = Orchestrator::new(
        &runner,
        None,
        layout,
        held_cfg,
        sample_accounts(),
        ModuleFlags::default(),
        vec![],
        vec![],
        false,
        Cancellation::new(),
    )
    .with_run_id("20261225T180002Z-held")
    .with_skip_preflight(true)
    .with_inventory(InventoryLoadState::Loaded(held_inv))
    .with_modules(vec![
        Box::new(RemovalStubModule::new(
            ModuleId::Apt,
            Arc::clone(&held_events),
        )),
        Box::new(RemovalStubModule::new(
            ModuleId::Shell,
            Arc::clone(&held_events),
        )),
    ]);
    let held_summary = held_orch.run_apply().expect("held run_apply");
    let apt_rec = held_summary
        .modules
        .iter()
        .find(|r| r.module == ModuleId::Apt)
        .expect("apt record");
    assert_eq!(apt_rec.status, ModuleStatus::Skipped);
    assert_eq!(apt_rec.detail, "disabled; 2 pkg(s) held by enabled modules");
    assert_eq!(
        *held_events.lock().expect("events"),
        vec![(ModuleId::Shell, "apply")]
    );
}

#[test]
fn orchestrator_saves_inventory_incrementally_and_keeps_removed_status_with_notes() {
    let temp = TempDir::new().expect("tempdir");
    let layout = make_layout(&temp);
    let runner = MockSystem::new(&[]);

    // Review Focus #1: Shell removes cleanly (mutating inventory), Fail2ban fails ->
    // inventory.json on disk already cleared Shell, last.failed contains fail2ban, last.purge=1.
    let mut inv = Inventory::default();
    inv.shell.managed = true;
    inv.shell.installed_packages.insert("direnv".to_string());
    inv.fail2ban.managed = true;
    inv.kernel.managed = true;
    inv.kernel.mitigations_off_added = true;
    inv.ufw.managed = true;
    inv.save(&layout.state_dir).expect("save inventory");

    let mut cfg = Config::default();
    cfg.apt.enabled = false;
    cfg.shell.enabled = false;
    cfg.fail2ban.enabled = false;
    cfg.kernel.enabled = false;
    cfg.ufw.enabled = false;

    let events = Arc::new(Mutex::new(Vec::new()));
    let modules: Vec<Box<dyn Module>> = vec![
        Box::new(
            RemovalStubModule::new(ModuleId::Shell, Arc::clone(&events)).with_on_remove(|ctx| {
                ctx.inventory.shell.managed = false;
                ctx.inventory.shell.installed_packages.clear();
                ctx.record_removed(ModuleId::Shell, "direnv", Some("purged"));
            }),
        ),
        Box::new(
            RemovalStubModule::new(ModuleId::Fail2ban, Arc::clone(&events))
                .with_remove_result(Err(anyhow!("fail2ban remove boom"))),
        ),
        Box::new(
            RemovalStubModule::new(ModuleId::Kernel, Arc::clone(&events)).with_on_remove(|ctx| {
                ctx.inventory.kernel.managed = false;
                ctx.inventory.kernel.mitigations_off_added = false;
                ctx.add_note(
                    NoteKind::Action,
                    ModuleId::Kernel,
                    "reboot required",
                    "Reboot to apply removed mitigations=off parameter",
                );
            }),
        ),
        Box::new(
            RemovalStubModule::new(ModuleId::Ufw, Arc::clone(&events)).with_on_remove(|ctx| {
                ctx.inventory.ufw.managed = false;
                ctx.add_note(
                    NoteKind::Warning,
                    ModuleId::Ufw,
                    "firewall disabled",
                    "UFW firewall has been disabled",
                );
            }),
        ),
    ];

    let mut orch = Orchestrator::new(
        &runner,
        None,
        layout.clone(),
        cfg.clone(),
        sample_accounts(),
        ModuleFlags {
            purge: true,
            ..Default::default()
        },
        vec![],
        vec![],
        false,
        Cancellation::new(),
    )
    .with_run_id("20261225T180100Z-inc")
    .with_skip_preflight(true)
    .with_inventory(InventoryLoadState::Loaded(inv))
    .with_modules(modules);

    let summary = orch.run_apply().expect("run_apply");
    assert_eq!(summary.exit_code, 1);

    let state = StateStore::open(layout.state_file.clone());
    assert_eq!(state.get("last.failed").as_deref(), Some("fail2ban"));
    assert_eq!(state.get("last.purge").as_deref(), Some("1"));

    let saved = Inventory::load_or_bootstrap(&layout.state_dir, &state, None, &[], None)
        .expect("reload inventory");
    assert!(!saved.is_module_managed(ModuleId::Shell));
    assert!(saved.is_module_managed(ModuleId::Fail2ban));
    assert!(!saved.is_module_managed(ModuleId::Kernel));
    assert!(!saved.is_module_managed(ModuleId::Ufw));

    let kernel_rec = summary
        .modules
        .iter()
        .find(|r| r.module == ModuleId::Kernel)
        .expect("kernel rec");
    assert_eq!(kernel_rec.status, ModuleStatus::Removed);
    assert_eq!(kernel_rec.detail, "removed; reboot required");
    let kernel_json = summary
        .status_json
        .modules
        .iter()
        .find(|r| r.name == "kernel")
        .expect("kernel json");
    assert_eq!(kernel_json.desired_state, "absent");

    let ufw_rec = summary
        .modules
        .iter()
        .find(|r| r.module == ModuleId::Ufw)
        .expect("ufw rec");
    assert_eq!(ufw_rec.status, ModuleStatus::Removed);
    assert_eq!(ufw_rec.detail, "removed; see warnings");

    // PlainSink prints Removed, Required actions, action required banner, removed counts & tally.
    let mut clean_summary = summary.clone();
    clean_summary
        .modules
        .retain(|r| r.module != ModuleId::Fail2ban);
    clean_summary.failed_modules.clear();
    clean_summary.exit_code = 0;
    clean_summary.tally = ToolTally {
        removed: 1,
        ..Default::default()
    };
    let buf = SharedBuf::default();
    let mut plain = PlainSink::new(
        Box::new(buf.clone()),
        PlainSinkOptions {
            use_color: false,
            use_unicode: true,
            progress: ProgressMode::Plain,
            verbose: false,
            mode: RunMode::Apply,
        },
    );
    plain.handle(&AppEvent::LogLine {
        module: Some(ModuleId::Shell),
        level: LogLevel::Removed,
        message: "direnv removed".to_string(),
    });
    plain.render_summary(&clean_summary, None, &RetryContext::default());
    let rendered = buf.as_string();
    assert!(rendered.contains("- direnv removed"), "got:\n{rendered}");
    assert!(rendered.contains("Removed"), "got:\n{rendered}");
    assert!(rendered.contains("Required actions"), "got:\n{rendered}");
    assert!(rendered.contains("action required"), "got:\n{rendered}");
    assert!(rendered.contains("removed: 3"), "got:\n{rendered}");
    assert!(rendered.contains("removed: 1"), "got:\n{rendered}");

    // Review Focus #4: apply -> remove -> re-apply roundtrip succeeds with exit_code == 0.
    let rt_layout = make_layout(&TempDir::new().expect("rt temp"));
    let rt_events = Arc::new(Mutex::new(Vec::new()));
    let mut rt_apply_cfg = Config::default();
    rt_apply_cfg.apt.enabled = false;
    rt_apply_cfg.shell.enabled = false;
    rt_apply_cfg.yazi.enabled = true;
    let mut rt_orch1 = Orchestrator::new(
        &runner,
        None,
        rt_layout.clone(),
        rt_apply_cfg.clone(),
        sample_accounts(),
        ModuleFlags::default(),
        vec![],
        vec![],
        false,
        Cancellation::new(),
    )
    .with_run_id("20261225T180200Z-rt1")
    .with_skip_preflight(true)
    .with_modules(vec![Box::new(
        RemovalStubModule::new(ModuleId::Yazi, Arc::clone(&rt_events)).with_on_apply(|ctx| {
            ctx.inventory.yazi.managed = true;
            ctx.inventory.yazi.installed_package = true;
        }),
    )]);
    assert_eq!(rt_orch1.run_apply().expect("rt1").exit_code, 0);

    let mut rt_rm_cfg = rt_apply_cfg.clone();
    rt_rm_cfg.yazi.enabled = false;
    let mut rt_orch2 = Orchestrator::new(
        &runner,
        None,
        rt_layout.clone(),
        rt_rm_cfg,
        sample_accounts(),
        ModuleFlags::default(),
        vec![],
        vec![],
        false,
        Cancellation::new(),
    )
    .with_run_id("20261225T180201Z-rt2")
    .with_skip_preflight(true)
    .with_modules(vec![Box::new(
        RemovalStubModule::new(ModuleId::Yazi, Arc::clone(&rt_events)).with_on_remove(|ctx| {
            ctx.inventory.yazi.managed = false;
            ctx.inventory.yazi.installed_package = false;
        }),
    )]);
    let rt2 = rt_orch2.run_apply().expect("rt2");
    assert_eq!(rt2.exit_code, 0);
    assert_eq!(rt2.modules[0].status, ModuleStatus::Removed);

    let mut rt_orch3 = Orchestrator::new(
        &runner,
        None,
        rt_layout.clone(),
        rt_apply_cfg,
        sample_accounts(),
        ModuleFlags::default(),
        vec![],
        vec![],
        false,
        Cancellation::new(),
    )
    .with_run_id("20261225T180202Z-rt3")
    .with_skip_preflight(true)
    .with_modules(vec![Box::new(
        RemovalStubModule::new(ModuleId::Yazi, Arc::clone(&rt_events)).with_on_apply(|ctx| {
            ctx.inventory.yazi.managed = true;
            ctx.inventory.yazi.installed_package = true;
        }),
    )]);
    let rt3 = rt_orch3.run_apply().expect("rt3");
    assert_eq!(rt3.exit_code, 0);
    assert_eq!(rt3.modules[0].status, ModuleStatus::Ok);
    assert_eq!(
        *rt_events.lock().expect("rt events"),
        vec![
            (ModuleId::Yazi, "apply"),
            (ModuleId::Yazi, "remove"),
            (ModuleId::Yazi, "apply"),
        ]
    );
}

#[test]
fn status_exits_1_on_pending_removal_and_handles_unreadable_inventory_in_json_mode() {
    let temp = TempDir::new().expect("tempdir");
    let layout = make_layout(&temp);
    let runner = MockSystem::new(&[]);

    let mut inv = Inventory::default();
    inv.docker.managed = true;
    inv.docker
        .installed_packages
        .insert("docker-ce".to_string());

    let mut cfg = Config::default();
    cfg.apt.enabled = false;
    cfg.shell.enabled = false;
    cfg.docker.enabled = false;

    // run_plan exits 0 with PendingRemoval (and shows purge wording when purge=true).
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut plan_orch = Orchestrator::new(
        &runner,
        None,
        layout.clone(),
        cfg.clone(),
        sample_accounts(),
        ModuleFlags {
            purge: true,
            ..Default::default()
        },
        vec![],
        vec![],
        false,
        Cancellation::new(),
    )
    .with_run_id("20261225T180300Z-plan")
    .with_inventory(InventoryLoadState::Loaded(inv.clone()))
    .with_modules(vec![Box::new(RemovalStubModule::new(
        ModuleId::Docker,
        Arc::clone(&events),
    ))]);
    let plan_summary = plan_orch.run_plan().expect("run_plan");
    assert_eq!(plan_summary.exit_code, 0);
    assert_eq!(plan_summary.modules[0].status, ModuleStatus::PendingRemoval);
    assert_eq!(plan_summary.modules[0].detail, "pending purge; no changes");
    assert_eq!(plan_summary.status_json.modules[0].desired_state, "absent");

    // PlainSink renders PendingRemoval with "Purge" when detail contains "purge".
    let plan_buf = SharedBuf::default();
    let mut plan_plain = PlainSink::new(
        Box::new(plan_buf.clone()),
        PlainSinkOptions {
            use_color: false,
            use_unicode: false,
            progress: ProgressMode::Plain,
            verbose: false,
            mode: RunMode::Plan,
        },
    );
    plan_plain.handle(&AppEvent::LogLine {
        module: Some(ModuleId::Docker),
        level: LogLevel::Removed,
        message: "docker-ce removed".to_string(),
    });
    plan_plain.render_summary(&plan_summary, None, &RetryContext::default());
    let plan_rendered = plan_buf.as_string();
    assert!(
        plan_rendered.contains("[--] docker-ce removed"),
        "got:\n{plan_rendered}"
    );
    assert!(plan_rendered.contains("Purge"), "got:\n{plan_rendered}");

    // run_status exits 1 when verify_absent returns false.
    let mut status_orch = Orchestrator::new(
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
    .with_run_id("20261225T180301Z-status")
    .with_inventory(InventoryLoadState::Loaded(inv))
    .with_modules(vec![Box::new(
        RemovalStubModule::new(ModuleId::Docker, Arc::clone(&events)).with_verify_absent(false),
    )]);
    let status_summary = status_orch.run_status().expect("run_status");
    assert_eq!(status_summary.exit_code, 1);
    assert_eq!(
        status_summary.modules[0].status,
        ModuleStatus::PendingRemoval
    );
    assert_eq!(status_summary.modules[0].detail, "pending removal");
    assert_eq!(
        status_summary.status_json.modules[0].desired_state,
        "absent"
    );

    // Review Focus #5: Unreadable inventory on run_status -> valid schema_version 1 JSON, exit 1.
    let mut unread_status_orch = Orchestrator::new(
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
    .with_run_id("20261225T180302Z-unread-status")
    .with_inventory(InventoryLoadState::Unreadable(
        "permission denied".to_string(),
    ))
    .with_modules(vec![Box::new(RemovalStubModule::new(
        ModuleId::Docker,
        Arc::clone(&events),
    ))]);
    let unread_summary = unread_status_orch.run_status().expect("unread run_status");
    assert_eq!(unread_summary.exit_code, 1);
    assert_eq!(unread_summary.status_json.schema_version, 1);
    assert_eq!(unread_summary.modules[0].status, ModuleStatus::Failed);
    assert_eq!(
        unread_summary.status_json.modules[0]
            .configuration
            .configuration_state,
        "unknown"
    );
    assert!(!unread_summary.status_json.messages.is_empty());

    // Ensure JSON stdout serialization stays strictly valid.
    let encoded = serde_json::to_string(&unread_summary.status_json).expect("serialize status");
    let decoded: StatusJson = serde_json::from_str(&encoded).expect("deserialize status");
    assert_eq!(decoded.schema_version, 1);

    // Unreadable inventory on run_apply and run_plan returns Err(OrchestratorError::Inventory(_)).
    let mut unread_apply_orch = Orchestrator::new(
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
    .with_run_id("20261225T180303Z-unread-apply")
    .with_skip_preflight(true)
    .with_inventory(InventoryLoadState::Unreadable(
        "permission denied".to_string(),
    ))
    .with_modules(vec![Box::new(RemovalStubModule::new(
        ModuleId::Docker,
        Arc::clone(&events),
    ))]);
    assert!(matches!(
        unread_apply_orch.run_apply(),
        Err(OrchestratorError::Inventory(_))
    ));

    let mut unread_plan_orch = Orchestrator::new(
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
    .with_run_id("20261225T180304Z-unread-plan")
    .with_inventory(InventoryLoadState::Unreadable(
        "permission denied".to_string(),
    ))
    .with_modules(vec![Box::new(RemovalStubModule::new(
        ModuleId::Docker,
        Arc::clone(&events),
    ))]);
    assert!(matches!(
        unread_plan_orch.run_plan(),
        Err(OrchestratorError::Inventory(_))
    ));

    // Unreadable inventory with enabled-only `--only apt` also reports Failed + unknown.
    let mut enabled_cfg = Config::default();
    enabled_cfg.apt.enabled = true;
    let mut unread_enabled_orch = Orchestrator::new(
        &runner,
        None,
        layout.clone(),
        enabled_cfg,
        sample_accounts(),
        ModuleFlags::default(),
        vec![ModuleId::Apt],
        vec![],
        false,
        Cancellation::new(),
    )
    .with_run_id("20261225T180305Z-unread-enabled")
    .with_inventory(InventoryLoadState::Unreadable(
        "permission denied".to_string(),
    ))
    .with_modules(vec![Box::new(RemovalStubModule::new(
        ModuleId::Apt,
        Arc::clone(&events),
    ))]);
    let unread_enabled_summary = unread_enabled_orch
        .run_status()
        .expect("unread enabled status");
    assert_eq!(unread_enabled_summary.exit_code, 1);
    assert_eq!(unread_enabled_summary.status_json.schema_version, 1);
    assert_eq!(
        unread_enabled_summary.modules[0].status,
        ModuleStatus::Failed
    );
    assert_eq!(
        unread_enabled_summary.status_json.modules[0]
            .configuration
            .configuration_state,
        "unknown"
    );

    // run_status reports Failed (desired_state: absent) when inspect_remove or verify_absent errors.
    let mut err_inv = Inventory::default();
    err_inv.docker.managed = true;
    err_inv
        .docker
        .installed_packages
        .insert("docker-ce".to_string());
    let mut inspect_err_orch = Orchestrator::new(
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
    .with_run_id("20261225T180306Z-inspect-err")
    .with_inventory(InventoryLoadState::Loaded(err_inv.clone()))
    .with_modules(vec![Box::new(
        RemovalStubModule::new(ModuleId::Docker, Arc::clone(&events))
            .with_inspect_remove_err("permission denied inspecting docker"),
    )]);
    let inspect_err_summary = inspect_err_orch.run_status().expect("inspect err status");
    assert_eq!(inspect_err_summary.exit_code, 1);
    assert_eq!(inspect_err_summary.modules[0].status, ModuleStatus::Failed);
    assert_eq!(
        inspect_err_summary.modules[0].detail,
        "permission denied inspecting docker"
    );
    assert_eq!(
        inspect_err_summary.status_json.modules[0].desired_state,
        "absent"
    );

    let mut verify_err_orch = Orchestrator::new(
        &runner,
        None,
        layout,
        cfg,
        sample_accounts(),
        ModuleFlags::default(),
        vec![],
        vec![],
        false,
        Cancellation::new(),
    )
    .with_run_id("20261225T180307Z-verify-err")
    .with_inventory(InventoryLoadState::Loaded(err_inv))
    .with_modules(vec![Box::new(
        RemovalStubModule::new(ModuleId::Docker, events)
            .with_verify_absent_err("dpkg-query failed"),
    )]);
    let verify_err_summary = verify_err_orch.run_status().expect("verify err status");
    assert_eq!(verify_err_summary.exit_code, 1);
    assert_eq!(verify_err_summary.modules[0].status, ModuleStatus::Failed);
    assert_eq!(verify_err_summary.modules[0].detail, "dpkg-query failed");
    assert_eq!(
        verify_err_summary.status_json.modules[0].desired_state,
        "absent"
    );
}

#[test]
fn plain_sink_counts_distinct_modules_with_needs_action_and_removed_action_note() {
    let temp = TempDir::new().expect("tempdir");
    let layout = make_layout(&temp);
    let runner = MockSystem::new(&[]);

    let mut inv = Inventory::default();
    inv.kernel.managed = true;
    inv.kernel.mitigations_off_added = true;

    let mut cfg = Config::default();
    cfg.apt.enabled = false;
    cfg.shell.enabled = false;
    cfg.ufw.enabled = true;
    cfg.kernel.enabled = false;

    let events = Arc::new(Mutex::new(Vec::new()));
    let mut orch = Orchestrator::new(
        &runner,
        None,
        layout,
        cfg,
        sample_accounts(),
        ModuleFlags::default(),
        vec![],
        vec![],
        false,
        Cancellation::new(),
    )
    .with_run_id("20261225T180400Z-mixed-action")
    .with_skip_preflight(true)
    .with_inventory(InventoryLoadState::Loaded(inv))
    .with_modules(vec![
        Box::new(
            RemovalStubModule::new(ModuleId::Ufw, Arc::clone(&events)).with_on_apply(|ctx| {
                ctx.add_note(
                    NoteKind::Action,
                    ModuleId::Ufw,
                    "confirm firewall",
                    "Confirm firewall changes",
                );
            }),
        ),
        Box::new(
            RemovalStubModule::new(ModuleId::Kernel, events).with_on_remove(|ctx| {
                ctx.inventory.kernel.managed = false;
                ctx.inventory.kernel.mitigations_off_added = false;
                ctx.add_note(
                    NoteKind::Action,
                    ModuleId::Kernel,
                    "reboot required",
                    "Reboot to apply removed mitigations=off parameter",
                );
            }),
        ),
    ]);
    let summary = orch.run_apply().expect("run_apply");
    assert_eq!(summary.exit_code, 0);

    let buf = SharedBuf::default();
    let mut plain = PlainSink::new(
        Box::new(buf.clone()),
        PlainSinkOptions {
            use_color: false,
            use_unicode: true,
            progress: ProgressMode::Plain,
            verbose: false,
            mode: RunMode::Apply,
        },
    );
    plain.render_summary(&summary, None, &RetryContext::default());
    let rendered = buf.as_string();
    assert!(
        rendered.contains("action required for 2 modules."),
        "expected distinct union count of 2 modules, got:\n{rendered}"
    );
}

#[test]
fn orchestrator_reports_held_packages_count_for_disabled_protected_modules() {
    let temp = TempDir::new().expect("tempdir");
    let layout = make_layout(&temp);
    let runner = MockSystem::new(&[]);

    let mut inv = Inventory::default();
    inv.yazi.managed = true;
    inv.yazi.installed_package = true;
    inv.yazi.repo_managed = true;
    inv.github_tools.managed = true;
    inv.github_tools.gh_managed = true;
    inv.github_tools.gh_installed_package = true;
    inv.docker.managed = true;
    inv.docker
        .installed_packages
        .insert("docker-ce".to_string());
    inv.docker.repo_managed = true;
    inv.docker.service_managed = true;
    inv.github_releases.managed = true;
    inv.github_releases.items.insert(
        "somo".to_string(),
        vm_init::inventory::ManagedReleaseItem {
            kind: vm_init::inventory::ReleaseInstallKind::Deb {
                package: "somo".to_string(),
            },
            source: "custom:somo".to_string(),
        },
    );

    let mut cfg = Config::default();
    cfg.apt.enabled = true;
    cfg.apt.packages.insert(
        "tools".to_string(),
        vec![
            "yazi".to_string(),
            "gh".to_string(),
            "docker-ce".to_string(),
            "somo".to_string(),
        ],
    );
    cfg.shell.enabled = false;
    cfg.yazi.enabled = false;
    cfg.github_tools.enabled = false;
    cfg.docker.enabled = false;
    cfg.github_releases.enabled = false;

    let events = Arc::new(Mutex::new(Vec::new()));
    let mut orch = Orchestrator::new(
        &runner,
        None,
        layout,
        cfg,
        sample_accounts(),
        ModuleFlags::default(),
        vec![],
        vec![],
        false,
        Cancellation::new(),
    )
    .with_run_id("20261225T185500Z-held-pkgs")
    .with_inventory(InventoryLoadState::Loaded(inv))
    .with_modules(vec![
        Box::new(RemovalStubModule::new(ModuleId::Apt, Arc::clone(&events))),
        Box::new(RemovalStubModule::new(ModuleId::Yazi, Arc::clone(&events))),
        Box::new(RemovalStubModule::new(
            ModuleId::GithubTools,
            Arc::clone(&events),
        )),
        Box::new(RemovalStubModule::new(
            ModuleId::Docker,
            Arc::clone(&events),
        )),
        Box::new(RemovalStubModule::new(ModuleId::GithubReleases, events)),
    ]);

    let summary = orch.run_plan().expect("run_plan");
    for id in [
        ModuleId::Yazi,
        ModuleId::GithubTools,
        ModuleId::Docker,
        ModuleId::GithubReleases,
    ] {
        let rec = summary
            .modules
            .iter()
            .find(|m| m.module == id)
            .expect("module record");
        assert_eq!(rec.status, ModuleStatus::Skipped, "{id:?} should skip");
        assert_eq!(
            rec.detail, "disabled; 1 pkg(s) held by enabled modules",
            "{id:?} detail mismatch"
        );
    }
}

#[test]
fn status_json_schema_v1_preserves_fields_and_adds_optional_details() {
    use vm_init::reconcile::diff::{DriftDetails, DriftField};
    use vm_init::reconcile::{ReconcileOptions, Reconciler};

    let tmp = TempDir::new().expect("tempdir");
    let mut rec = Reconciler::new(tmp.path().join("state"), ReconcileOptions::default());

    // Row without details -> details field omitted from JSON
    rec.report(
        ModuleId::Dns,
        "dns.plain",
        Some("DNS plain"),
        ResourceState::Drifted,
        "exp",
        "obs",
        "local change",
        false,
    );

    // Row with details -> details and key serialized
    let details = DriftDetails {
        fields: vec![DriftField {
            name: "upstream".to_string(),
            expected: "1.1.1.1".to_string(),
            observed: "8.8.8.8".to_string(),
        }],
        files: Vec::new(),
        notes: vec!["YAML configuration changed since drift was accepted".to_string()],
    };
    rec.report_with_details(
        ModuleId::Kernel,
        "kernel.mitigations_off",
        Some("Kernel mitigations"),
        ResourceState::Drifted,
        "enabled",
        "disabled",
        "local change",
        false,
        details.clone(),
    );

    let status = rec.build_status_json(
        VERSION,
        "run-schema",
        "/opt/vm-init/config/vm-init.yml",
        "abc123",
        &[
            vm_init::reconcile::report::ModuleReportInput {
                module: ModuleId::Dns,
                status: ModuleStatus::Failed,
                detail: "drifted".to_string(),
                elapsed_seconds: 0.1,
                last_outcome: "failed".to_string(),
                desired_state_override: None,
            },
            vm_init::reconcile::report::ModuleReportInput {
                module: ModuleId::Kernel,
                status: ModuleStatus::Failed,
                detail: "drifted".to_string(),
                elapsed_seconds: 0.2,
                last_outcome: "failed".to_string(),
                desired_state_override: None,
            },
        ],
        &[],
    );

    let val = serde_json::to_value(&status).expect("serialize status");
    assert_eq!(val["schema_version"], serde_json::json!(1));

    let dns_diff = &val["modules"][0]["configuration_state"];
    assert_eq!(dns_diff, &serde_json::json!("drifted"));
    let dns_d = &val["modules"][0]["differences"][0];
    assert_eq!(dns_d["resource"], serde_json::json!("DNS plain"));
    assert_eq!(dns_d["expected"], serde_json::json!("exp"));
    assert_eq!(dns_d["observed"], serde_json::json!("obs"));
    assert_eq!(dns_d["reason"], serde_json::json!("local change"));
    assert_eq!(dns_d["key"], serde_json::json!("dns.plain"));
    assert!(dns_d.get("details").is_none());

    let kernel_d = &val["modules"][1]["differences"][0];
    assert_eq!(kernel_d["key"], serde_json::json!("kernel.mitigations_off"));
    assert_eq!(
        kernel_d["details"],
        serde_json::to_value(&details).expect("serialize details")
    );
}

#[test]
fn retry_context_and_reconcile_diff_sinks_reflect_accept_drift_and_concise_diff() {
    let retry = RetryContext {
        executable: "vm-init".to_string(),
        config_path: None,
        target_users: Vec::new(),
        force: false,
        restore_config: false,
        accept_drift: true,
        no_upgrade: true,
        verbose: false,
    };
    let apply_cmd = retry.format_command("apply", &["dns".to_string()]);
    assert!(apply_cmd.contains("--accept-drift"));
    let status_cmd = retry.format_command("status", &[]);
    assert!(!status_cmd.contains("--accept-drift"));

    let diff_event = AppEvent::ReconcileDiff {
        module: ModuleId::Dns,
        key: "dns.configuration".to_string(),
        resource: "DNS config".to_string(),
        expected: "{\"raw\":\"json\"}".to_string(),
        observed: "{\"raw\":\"other\"}".to_string(),
        reason: "local change".to_string(),
        acceptable: true,
        details: vm_init::reconcile::diff::DriftDetails::default(),
    };

    let plain_buf = SharedBuf::default();
    let mut plain = PlainSink::new(
        Box::new(plain_buf.clone()),
        PlainSinkOptions {
            use_color: false,
            use_unicode: false,
            progress: ProgressMode::Plain,
            verbose: true,
            mode: RunMode::Apply,
        },
    );
    plain.handle(&diff_event);
    assert!(
        plain_buf.as_string().is_empty(),
        "PlainSink should not dump raw JSON on ReconcileDiff"
    );

    let stderr_buf = SharedBuf::default();
    let mut json_sink = JsonStatusSink::new(Box::new(Vec::new()), Box::new(stderr_buf.clone()));
    json_sink.handle(&diff_event);
    let stderr = stderr_buf.as_string();
    assert_eq!(stderr.trim(), "[dns] [DIFF] DNS config: local change");
    assert!(!stderr.contains("{\"raw\""));
}

#[test]
fn plain_sink_and_status_json_receive_sanitized_drift_details() {
    use vm_init::reconcile::diff::{diff_file_content, DriftDetails, FileObservation};
    use vm_init::reconcile::{ReconcileOptions, Reconciler};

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

    let gh_secret = "ghp_plain_sink_secret_789";
    let github_secret = "github_pat_plain_sink_012";
    let _guard = EnvRestore {
        prev_gh: std::env::var("GH_TOKEN").ok(),
        prev_github: std::env::var("GITHUB_TOKEN").ok(),
    };
    std::env::set_var("GH_TOKEN", gh_secret);
    std::env::set_var("GITHUB_TOKEN", github_secret);

    let tmp = TempDir::new().expect("tempdir");
    let (tx, rx) = unbounded();
    let mut rec =
        Reconciler::new(tmp.path().join("state"), ReconcileOptions::default()).with_events(tx);

    let file_diff = diff_file_content(
        "/etc/app.conf",
        Some(b"key = safe\n"),
        FileObservation::Regular(
            format!("\x1b[33mGH_TOKEN={gh_secret}\x1b[0m\nGITHUB_TOKEN={github_secret}\n")
                .into_bytes(),
        ),
    );
    rec.decide_with_details(
        ModuleId::Dns,
        "dns.sanitized",
        Some("DNS sanitized"),
        "D1",
        "O1",
        true,
        DriftDetails {
            fields: Vec::new(),
            files: vec![file_diff],
            notes: Vec::new(),
        },
    )
    .expect("decide_with_details");

    let plain_buf = SharedBuf::default();
    let mut plain = PlainSink::new(
        Box::new(plain_buf.clone()),
        PlainSinkOptions {
            use_color: false,
            use_unicode: false,
            progress: ProgressMode::Plain,
            verbose: false,
            mode: RunMode::Apply,
        },
    );
    for event in rx.try_iter() {
        plain.handle(&event);
    }
    let rendered = plain_buf.as_string();
    assert!(!rendered.contains('\x1b'));
    assert!(!rendered.contains(gh_secret));
    assert!(!rendered.contains(github_secret));
    assert!(rendered.contains("[redacted]"));

    let status = rec.build_status_json(
        VERSION,
        "run-redact",
        "/opt/vm-init/config/vm-init.yml",
        "sha",
        &[vm_init::reconcile::report::ModuleReportInput {
            module: ModuleId::Dns,
            status: ModuleStatus::Failed,
            detail: "drifted".to_string(),
            elapsed_seconds: 0.1,
            last_outcome: "failed".to_string(),
            desired_state_override: None,
        }],
        &[],
    );
    let mut json_out = Vec::new();
    JsonStatusSink::emit_status_json(&mut json_out, &status).expect("emit status json");
    let json_text = String::from_utf8(json_out).expect("utf8");
    assert!(!json_text.contains("\\u001b"));
    assert!(!json_text.contains(gh_secret));
    assert!(!json_text.contains(github_secret));
    assert!(json_text.contains("[redacted]"));
}
