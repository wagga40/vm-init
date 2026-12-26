use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crossbeam_channel::unbounded;
use flate2::write::GzEncoder;
use flate2::Compression;
use sha2::{Digest, Sha256};
use tar::{Builder as TarBuilder, Header as TarHeader};
use tempfile::tempdir;
use tiny_http::{Header, Response, Server, StatusCode};

use vm_init::config::accounts::TargetAccount;
use vm_init::config::{load_and_validate, Config, ModuleId, ShellConfig};
use vm_init::events::{AppEvent, LogLevel, NoteKind};
use vm_init::forge::{ForgeClient, ForgeKind};
use vm_init::inventory::{Inventory, ManagedReleaseItem, ReleaseInstallKind};
use vm_init::layout::Layout;
use vm_init::modules::github_releases::{
    apply_with_github_base, decide_release_action, render_asset_name, version_lt,
    GithubReleasesModule, ReleaseAction,
};
use vm_init::modules::shell::{
    apply_with_fisher_url, fish_plugin_fingerprint, render_shell_config, ShellModule,
};
use vm_init::modules::{registry, Module, ModuleCtx, ModuleFlags, ModuleOutcome};
use vm_init::reconcile::{
    CmdExec, CmdOutput, ReconcileError, ReconcileOptions, Reconciler, ResourceState,
};
use vm_init::runtime::{Cancellation, CommandRunner, EnvConfig, Redactor, RuntimeError};
use vm_init::state::StateStore;

#[derive(Debug, Clone)]
struct Call {
    kind: String,
    program: String,
    args: Vec<String>,
}

type ProbeFn = Box<dyn Fn(&str, &[&str]) -> Result<CmdOutput, RuntimeError>>;
type RunFn = Box<dyn Fn(&str, &[&str]) -> Result<CmdOutput, RuntimeError>>;
type RunAsUserFn = Box<dyn Fn(&TargetAccount, &str, &[&str]) -> Result<CmdOutput, RuntimeError>>;
type AptFn = Box<dyn Fn(&[&str]) -> Result<CmdOutput, RuntimeError>>;

struct FakeSystem {
    installed: Vec<String>,
    arch: String,
    calls: RefCell<Vec<Call>>,
    written_files: RefCell<Vec<(String, PathBuf, Vec<u8>)>>,
    write_user_files_to_disk: bool,
    probe_fn: ProbeFn,
    run_fn: RunFn,
    run_as_user_fn: RunAsUserFn,
    apt_fn: AptFn,
}

impl FakeSystem {
    fn new(installed: &[&str]) -> Self {
        Self {
            installed: installed.iter().map(|s| (*s).to_string()).collect(),
            arch: "amd64".to_string(),
            calls: RefCell::new(Vec::new()),
            written_files: RefCell::new(Vec::new()),
            write_user_files_to_disk: false,
            probe_fn: Box::new(|_, _| ok_out("")),
            run_fn: Box::new(|_, _| ok_out("")),
            run_as_user_fn: Box::new(|_, _, _| ok_out("")),
            apt_fn: Box::new(|_| ok_out("")),
        }
    }

    fn with_arch(mut self, arch: &str) -> Self {
        self.arch = arch.to_string();
        self
    }

    fn with_disk_user_writes(mut self) -> Self {
        self.write_user_files_to_disk = true;
        self
    }

    fn with_probe(
        mut self,
        f: impl Fn(&str, &[&str]) -> Result<CmdOutput, RuntimeError> + 'static,
    ) -> Self {
        self.probe_fn = Box::new(f);
        self
    }

    fn with_run(
        mut self,
        f: impl Fn(&str, &[&str]) -> Result<CmdOutput, RuntimeError> + 'static,
    ) -> Self {
        self.run_fn = Box::new(f);
        self
    }

    fn with_run_as_user(
        mut self,
        f: impl Fn(&TargetAccount, &str, &[&str]) -> Result<CmdOutput, RuntimeError> + 'static,
    ) -> Self {
        self.run_as_user_fn = Box::new(f);
        self
    }

    fn with_apt(
        mut self,
        f: impl Fn(&[&str]) -> Result<CmdOutput, RuntimeError> + 'static,
    ) -> Self {
        self.apt_fn = Box::new(f);
        self
    }

    fn record(&self, kind: &str, program: &str, args: &[&str]) {
        self.calls.borrow_mut().push(Call {
            kind: kind.to_string(),
            program: program.to_string(),
            args: args.iter().map(|s| (*s).to_string()).collect(),
        });
    }

    fn recorded(&self) -> Vec<Call> {
        self.calls.borrow().clone()
    }

    fn written(&self) -> Vec<(String, PathBuf, Vec<u8>)> {
        self.written_files.borrow().clone()
    }
}

impl CmdExec for FakeSystem {
    fn run_capture(&self, program: &str, args: &[&str]) -> Result<CmdOutput, ReconcileError> {
        self.probe(program, args).map_err(Into::into)
    }

    fn run_status(&self, program: &str, args: &[&str]) -> Result<i32, ReconcileError> {
        self.record("status", program, args);
        Ok(0)
    }

    fn is_installed(&self, program: &str) -> bool {
        self.installed.iter().any(|p| p == program)
    }
}

impl CommandRunner for FakeSystem {
    fn run(&self, program: &str, args: &[&str]) -> Result<CmdOutput, RuntimeError> {
        self.record("run", program, args);
        (self.run_fn)(program, args)
    }

    fn run_quiet(&self, program: &str, args: &[&str]) -> Result<CmdOutput, RuntimeError> {
        self.record("run_quiet", program, args);
        (self.run_fn)(program, args)
    }

    fn probe(&self, program: &str, args: &[&str]) -> Result<CmdOutput, RuntimeError> {
        self.record("probe", program, args);
        (self.probe_fn)(program, args)
    }

    fn run_apt(&self, args: &[&str]) -> Result<CmdOutput, RuntimeError> {
        self.record("run_apt", "apt-get", args);
        (self.apt_fn)(args)
    }

    fn write_user_file(
        &self,
        account: &TargetAccount,
        dest: &Path,
        content: &[u8],
    ) -> Result<(), RuntimeError> {
        self.record("write_user_file", &account.name, &[&dest.to_string_lossy()]);
        self.written_files.borrow_mut().push((
            account.name.clone(),
            dest.to_path_buf(),
            content.to_vec(),
        ));
        if self.write_user_files_to_disk {
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent).map_err(|source| RuntimeError::Io {
                    path: parent.to_path_buf(),
                    source,
                })?;
            }
            fs::write(dest, content).map_err(|source| RuntimeError::Io {
                path: dest.to_path_buf(),
                source,
            })?;
            fs::set_permissions(dest, fs::Permissions::from_mode(0o644)).map_err(|source| {
                RuntimeError::Io {
                    path: dest.to_path_buf(),
                    source,
                }
            })?;
        }
        Ok(())
    }

    fn run_as_user(
        &self,
        account: &TargetAccount,
        program: &str,
        args: &[&str],
    ) -> Result<CmdOutput, RuntimeError> {
        self.record(&format!("run_as_user:{}", account.name), program, args);
        (self.run_as_user_fn)(account, program, args)
    }

    fn dpkg_arch(&self) -> Result<String, RuntimeError> {
        Ok(self.arch.clone())
    }

    fn as_cmd_exec(&self) -> &dyn CmdExec {
        self
    }
}

fn ok_out(stdout: &str) -> Result<CmdOutput, RuntimeError> {
    Ok(CmdOutput {
        status: 0,
        stdout: stdout.to_string(),
        stderr: String::new(),
    })
}

fn fail_out(status: i32, stderr: &str) -> Result<CmdOutput, RuntimeError> {
    Ok(CmdOutput {
        status,
        stdout: String::new(),
        stderr: stderr.to_string(),
    })
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    hex::encode(h.finalize())
}

fn make_tar_gz(entry_path: &str, content: &[u8]) -> Vec<u8> {
    let gz = GzEncoder::new(Vec::new(), Compression::default());
    let mut tar = TarBuilder::new(gz);
    let mut header = TarHeader::new_gnu();
    header.set_size(content.len() as u64);
    header.set_mode(0o755);
    header.set_cksum();
    tar.append_data(&mut header, entry_path, content)
        .expect("append tar entry");
    let gz = tar.into_inner().expect("finish tar");
    gz.finish().expect("finish gzip")
}

fn fast_env() -> EnvConfig {
    let mut vars = BTreeMap::new();
    vars.insert("VM_INIT_RETRIES".to_string(), "1".to_string());
    vars.insert("VM_INIT_RETRY_DELAY".to_string(), "0".to_string());
    vars.insert("VM_INIT_CURL_CONNECT_TIMEOUT".to_string(), "2".to_string());
    vars.insert("VM_INIT_CURL_MAX_TIME".to_string(), "5".to_string());
    EnvConfig::from_map(&vars).expect("fast env")
}

fn make_header(name: &str, value: &str) -> Header {
    Header::from_bytes(name.as_bytes(), value.as_bytes()).expect("valid HTTP header")
}

struct MockServer {
    base_url: String,
    handle: Option<thread::JoinHandle<()>>,
    done: Arc<AtomicBool>,
}

impl MockServer {
    fn spawn<F>(handler: F) -> Self
    where
        F: Fn(tiny_http::Request) + Send + 'static,
    {
        let server = Server::http("127.0.0.1:0").expect("bind tiny_http");
        let addr = server.server_addr().to_ip().expect("tcp socket addr");
        let base_url = format!("http://{addr}");
        let done = Arc::new(AtomicBool::new(false));
        let done_flag = done.clone();
        let handle = thread::spawn(move || {
            while !done_flag.load(Ordering::Acquire) {
                match server.recv_timeout(Duration::from_millis(50)) {
                    Ok(Some(req)) => handler(req),
                    Ok(None) => continue,
                    Err(_) => break,
                }
            }
        });
        Self {
            base_url,
            handle: Some(handle),
            done,
        }
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn test_layout(root: &Path) -> Layout {
    Layout::new(
        root.join("opt/vm-init"),
        root.join("usr/local/bin"),
        false,
        None,
    )
}

fn write_fake_shell(root: &Path, name: &str) {
    let path = root.join("usr/bin").join(name);
    fs::create_dir_all(path.parent().expect("parent")).expect("create usr/bin");
    fs::write(&path, b"#!/bin/sh\nexit 0\n").expect("write shell stub");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod shell stub");
}

#[allow(clippy::too_many_arguments)]
fn make_ctx<'a>(
    config: &'a Config,
    layout: &'a Layout,
    state: &'a StateStore,
    reconciler: &'a mut Reconciler,
    inventory: &'a mut Inventory,
    runner: &'a dyn CommandRunner,
    forge: Option<&'a ForgeClient>,
    target_users: &'a [TargetAccount],
    flags: ModuleFlags,
    events: Option<&'a crossbeam_channel::Sender<AppEvent>>,
    system_root: Option<PathBuf>,
) -> ModuleCtx<'a> {
    ModuleCtx::new(
        config,
        layout,
        state,
        reconciler,
        inventory,
        runner,
        forge,
        target_users,
        flags,
        events,
        system_root,
    )
}

#[test]
fn registry_contains_all_11_modules_in_canonical_order() {
    let ids: Vec<ModuleId> = registry().into_iter().map(|m| m.id()).collect();
    assert_eq!(ids, ModuleId::ALL.to_vec());
}

#[test]
fn github_releases_generic_supports_arch_map_forge_url_and_never_runs_binary_version() {
    // Pure-Rust Debian version semantics
    assert!(version_lt("1.0~rc1", "1.0"));
    assert!(version_lt("1.0~alpha", "1.0~beta"));
    assert!(version_lt("1.0-0~bpo1", "1.0"));
    assert!(version_lt("1.9", "1.10"));
    assert!(version_lt("1.0-1", "1.0-2"));
    assert!(version_lt("2.0", "1:0.1"));
    assert!(!version_lt("1.0", "1.0-0"));
    assert!(!version_lt("1.0-0", "1.0"));
    assert!(!version_lt("1.10", "1.9"));
    assert!(!version_lt("1.0", "1.0~rc1"));

    // decide_release_action parity
    assert_eq!(
        decide_release_action(false, Some("v1.0.0"), "v1.0.0", false, true),
        ReleaseAction::Install
    );
    assert_eq!(
        decide_release_action(true, Some("v1.0.0"), "v1.0.0", true, false),
        ReleaseAction::Install
    );
    assert_eq!(
        decide_release_action(true, None, "v1.0.0", false, true),
        ReleaseAction::Install
    );
    assert_eq!(
        decide_release_action(true, None, "v1.0.0", false, false),
        ReleaseAction::Current {
            tag: "unknown".to_string()
        }
    );
    assert_eq!(
        decide_release_action(true, Some("v1.0.0"), "v1.2.0", false, false),
        ReleaseAction::Current {
            tag: "v1.0.0".to_string()
        }
    );
    assert_eq!(
        decide_release_action(true, Some("v1.0.0"), "v1.0.0", false, true),
        ReleaseAction::Current {
            tag: "v1.0.0".to_string()
        }
    );
    assert_eq!(
        decide_release_action(true, Some("v1.0~rc1"), "v1.0", false, true),
        ReleaseAction::Upgrade {
            old: "v1.0~rc1".to_string()
        }
    );
    assert_eq!(
        decide_release_action(true, Some("v2.0.0"), "v1.9.0", false, true),
        ReleaseAction::Current {
            tag: "v2.0.0".to_string()
        }
    );

    // Asset pattern substitution including empty arch_suffix
    assert_eq!(
        render_asset_name(
            "lazydocker_{version}_Linux_{arch}.tar.gz",
            "v0.23.1",
            "x86_64"
        ),
        "lazydocker_0.23.1_Linux_x86_64.tar.gz"
    );
    assert_eq!(
        render_asset_name("xplr-linux{arch_suffix}.tar.gz", "v0.21.9", ""),
        "xplr-linux.tar.gz"
    );
    assert_eq!(
        render_asset_name("xplr-linux{arch_suffix}.tar.gz", "v0.21.9", "-aarch64"),
        "xplr-linux-aarch64.tar.gz"
    );

    // Verify config accepts custom forge_url such as codeberg.org
    let codeberg_cfg = load_and_validate(
        r#"
github_releases:
  enabled: true
  generic:
    - repo: org/tool
      asset_pattern: "tool-{version}-{arch}.tar.gz"
      binary: tool
      arch_map: { amd64: x86_64, arm64: aarch64 }
      forge_url: "https://codeberg.org"
"#,
    )
    .expect("codeberg config valid");
    assert_eq!(
        codeberg_cfg.github_releases.generic[0].forge_url.as_deref(),
        Some("https://codeberg.org")
    );

    // Mock Forgejo server for generic entries:
    // - `good`: valid .sha256 sidecar -> installs
    // - `nosha`: missing .sha256 sidecar -> warns and installs
    // - `privtool`: direct download returns 404, falls back to tag-pinned API with token
    // - `badsha`: mismatched .sha256 -> fails without blocking the rest
    let good_tar = make_tar_gz("good", b"#!/bin/sh\necho good\n");
    let good_sha = format!(
        "{}  good_1.2.3_linux_x86_64.tar.gz\n",
        sha256_hex(&good_tar)
    );
    let nosha_tar = make_tar_gz("nosha", b"#!/bin/sh\necho nosha\n");
    let priv_tar = make_tar_gz("privtool", b"#!/bin/sh\necho priv\n");
    let bad_tar = make_tar_gz("badsha", b"#!/bin/sh\necho bad\n");
    let bad_sha = format!("{}\n", "0".repeat(64));
    let xplr_tar = make_tar_gz("xplr", b"#!/bin/sh\necho xplr\n");

    let api_hits = Arc::new(AtomicUsize::new(0));
    let priv_auth_ok = Arc::new(AtomicBool::new(false));
    let api_hits_srv = api_hits.clone();
    let priv_auth_ok_srv = priv_auth_ok.clone();
    let server_url_slot: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let server_url_srv = server_url_slot.clone();

    let server = MockServer::spawn(move |req| {
        let url = req.url().to_string();
        let auth = req
            .headers()
            .iter()
            .find(|h| h.field.equiv("Authorization"))
            .map(|h| h.value.as_str().to_string());
        let base = server_url_srv.lock().expect("base lock").clone();

        if url == "/api/v1/repos/org/good/releases/latest" {
            api_hits_srv.fetch_add(1, Ordering::AcqRel);
            let body = r#"{"tag_name":"v1.2.3","assets":[]}"#;
            let _ = req.respond(
                Response::from_string(body)
                    .with_header(make_header("Content-Type", "application/json")),
            );
        } else if url == "/org/good/releases/download/v1.2.3/good_1.2.3_linux_x86_64.tar.gz" {
            let _ = req.respond(Response::from_data(good_tar.clone()));
        } else if url == "/org/good/releases/download/v1.2.3/good_1.2.3_linux_x86_64.tar.gz.sha256"
        {
            let _ = req.respond(Response::from_string(good_sha.clone()));
        } else if url == "/api/v1/repos/org/nosha/releases/latest"
            || url == "/api/v1/repos/org/nosha/releases/tags/v0.5.0"
        {
            api_hits_srv.fetch_add(1, Ordering::AcqRel);
            let body = r#"{"tag_name":"v0.5.0","assets":[]}"#;
            let _ = req.respond(
                Response::from_string(body)
                    .with_header(make_header("Content-Type", "application/json")),
            );
        } else if url == "/org/nosha/releases/download/v0.5.0/nosha-linux.tar.gz" {
            let _ = req.respond(Response::from_data(nosha_tar.clone()));
        } else if url == "/org/nosha/releases/download/v0.5.0/nosha-linux.tar.gz.sha256" {
            let _ = req.respond(Response::empty(StatusCode(404)));
        } else if url == "/api/v1/repos/org/xplr/releases/latest"
            || url == "/api/v1/repos/org/xplr/releases/tags/v0.21.9"
        {
            api_hits_srv.fetch_add(1, Ordering::AcqRel);
            let body = r#"{"tag_name":"v0.21.9","assets":[]}"#;
            let _ = req.respond(
                Response::from_string(body)
                    .with_header(make_header("Content-Type", "application/json")),
            );
        } else if url == "/org/xplr/releases/download/v0.21.9/xplr-linux.tar.gz" {
            let _ = req.respond(Response::from_data(xplr_tar.clone()));
        } else if url == "/org/xplr/releases/download/v0.21.9/xplr-linux.tar.gz.sha256" {
            let _ = req.respond(Response::empty(StatusCode(404)));
        } else if url == "/api/v1/repos/org/priv/releases/latest" {
            api_hits_srv.fetch_add(1, Ordering::AcqRel);
            let body = r#"{"tag_name":"v2.0.0","assets":[]}"#;
            let _ = req.respond(
                Response::from_string(body)
                    .with_header(make_header("Content-Type", "application/json")),
            );
        } else if url == "/org/priv/releases/download/v2.0.0/privtool_2.0.0_x86_64.tar.gz" {
            let _ = req.respond(Response::empty(StatusCode(404)));
        } else if url == "/api/v1/repos/org/priv/releases/tags/v2.0.0" {
            if auth.as_deref() == Some("token fj-secret") {
                priv_auth_ok_srv.store(true, Ordering::Release);
                let body = format!(
                    r#"{{"tag_name":"v2.0.0","assets":[{{"name":"privtool_2.0.0_x86_64.tar.gz","browser_download_url":"{base}/api-asset/privtool.tar.gz"}}]}}"#
                );
                let _ = req.respond(
                    Response::from_string(body)
                        .with_header(make_header("Content-Type", "application/json")),
                );
            } else {
                let _ = req.respond(Response::empty(StatusCode(401)));
            }
        } else if url == "/api-asset/privtool.tar.gz" {
            if auth.as_deref() == Some("token fj-secret") {
                let _ = req.respond(Response::from_data(priv_tar.clone()));
            } else {
                let _ = req.respond(Response::empty(StatusCode(401)));
            }
        } else if url == "/org/priv/releases/download/v2.0.0/privtool_2.0.0_x86_64.tar.gz.sha256" {
            let _ = req.respond(Response::empty(StatusCode(404)));
        } else if url == "/api/v1/repos/org/bad/releases/latest" {
            api_hits_srv.fetch_add(1, Ordering::AcqRel);
            let body = r#"{"tag_name":"v9.9.9","assets":[]}"#;
            let _ = req.respond(
                Response::from_string(body)
                    .with_header(make_header("Content-Type", "application/json")),
            );
        } else if url == "/org/bad/releases/download/v9.9.9/badsha_9.9.9.tar.gz" {
            let _ = req.respond(Response::from_data(bad_tar.clone()));
        } else if url == "/org/bad/releases/download/v9.9.9/badsha_9.9.9.tar.gz.sha256" {
            let _ = req.respond(Response::from_string(bad_sha.clone()));
        } else {
            let _ = req.respond(Response::empty(StatusCode(404)));
        }
    });
    *server_url_slot.lock().expect("base lock") = server.base_url.clone();

    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_dir.join("state"));
    let mut reconciler = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let runner = FakeSystem::new(&["dpkg", "good", "nosha", "xplr", "privtool", "badsha"]);
    let forge = ForgeClient::new(
        fast_env(),
        Cancellation::new(),
        Redactor::new(Vec::<String>::new()),
    )
    .with_tokens(None, Some("fj-secret".to_string()));

    let base = &server.base_url;
    let cfg = load_and_validate(&format!(
        r#"
github_releases:
  enabled: true
  generic:
    - repo: org/bad
      asset_pattern: "badsha_{{version}}.tar.gz"
      binary: badsha
      forge_url: "{base}"
    - repo: org/good
      asset_pattern: "good_{{version}}_linux_{{arch}}.tar.gz"
      binary: good
      arch_map: {{ amd64: x86_64, arm64: arm64 }}
      forge_url: "{base}"
    - repo: org/nosha
      asset_pattern: "nosha-linux{{arch_suffix}}.tar.gz"
      binary: nosha
      arch_map: {{ amd64: "", arm64: "-aarch64" }}
      forge_url: "{base}"
    - repo: org/xplr
      asset_pattern: "xplr-linux{{arch_suffix}}.tar.gz"
      binary: xplr
      arch_map: {{ amd64: "", arm64: "-aarch64" }}
      forge_url: "{base}"
    - repo: org/priv
      asset_pattern: "privtool_{{version}}_{{arch}}.tar.gz"
      binary: privtool
      arch_map: {{ amd64: x86_64, arm64: aarch64 }}
      forge_url: "{base}"
"#
    ))
    .expect("valid config");

    // 1. Run with upgrade enabled: badsha fails checksum, but all other tools install.
    let (tx, rx) = unbounded();
    let mut inv = Inventory::default();
    let mut ctx = make_ctx(
        &cfg,
        &layout,
        &state,
        &mut reconciler,
        &mut inv,
        &runner,
        Some(&forge),
        &[],
        ModuleFlags::default(),
        Some(&tx),
        Some(tmp.path().to_path_buf()),
    );
    let err = GithubReleasesModule
        .apply(&mut ctx)
        .expect_err("badsha checksum mismatch must fail module");
    assert!(
        err.to_string().to_lowercase().contains("checksum"),
        "expected checksum error, got: {err}"
    );
    assert!(priv_auth_ok.load(Ordering::Acquire));
    assert_eq!(state.get("github_release.good").as_deref(), Some("v1.2.3"));
    assert_eq!(state.get("github_release.nosha").as_deref(), Some("v0.5.0"));
    assert_eq!(state.get("github_release.xplr").as_deref(), Some("v0.21.9"));
    assert_eq!(
        state.get("github_release.privtool").as_deref(),
        Some("v2.0.0")
    );
    assert_eq!(state.get("github_release.badsha"), None);
    let good_bin = tmp.path().join("usr/local/bin/good");
    assert!(good_bin.is_file());
    assert_eq!(
        fs::metadata(&good_bin).expect("meta").permissions().mode() & 0o777,
        0o755
    );
    let events: Vec<AppEvent> = rx.try_iter().collect();
    assert!(events.iter().any(|ev| matches!(
        ev,
        AppEvent::LogLine { level: LogLevel::Warn, message, .. } if message.contains(".sha256")
    )));

    // 2. --no-upgrade skips API lookups entirely when binaries are already on PATH.
    let hits_before = api_hits.load(Ordering::Acquire);
    let mut ctx_no_up = make_ctx(
        &cfg,
        &layout,
        &state,
        &mut reconciler,
        &mut inv,
        &runner,
        Some(&forge),
        &[],
        ModuleFlags {
            no_upgrade: true,
            ..ModuleFlags::default()
        },
        None,
        Some(tmp.path().to_path_buf()),
    );
    let outcome = GithubReleasesModule
        .apply(&mut ctx_no_up)
        .expect("no-upgrade should succeed");
    assert_eq!(outcome, ModuleOutcome::Ok);
    assert_eq!(api_hits.load(Ordering::Acquire), hits_before);

    // 3. verify checks PATH presence only and NEVER invokes any installed binary.
    let calls_before_verify = runner.recorded().len();
    let mut ctx_verify = make_ctx(
        &cfg,
        &layout,
        &state,
        &mut reconciler,
        &mut inv,
        &runner,
        Some(&forge),
        &[],
        ModuleFlags {
            verify: true,
            ..ModuleFlags::default()
        },
        None,
        Some(tmp.path().to_path_buf()),
    );
    assert!(GithubReleasesModule
        .verify(&mut ctx_verify)
        .expect("verify ok"));
    let verify_calls = &runner.recorded()[calls_before_verify..];
    assert!(
        verify_calls.is_empty(),
        "verify must never execute binaries, got calls: {verify_calls:?}"
    );
}

#[test]
fn github_releases_custom_handlers_dispatch_all_6_tools_and_respect_arch() {
    let bw_tar = make_tar_gz("bandwhich", b"bandwhich-bin");
    let bw_sha = format!("{}  bandwhich.tar.gz\n", sha256_hex(&bw_tar));
    let vortix_script = b"#!/bin/sh\nexit 0\n".to_vec();
    let vortix_sha = sha256_hex(&vortix_script);
    let somo_deb = b"fake-somo-deb".to_vec();
    let somo_sha = format!("{}\n", sha256_hex(&somo_deb));
    let smt_deb = b"fake-smt-deb".to_vec();
    let smt_sha = format!("{}\n", sha256_hex(&smt_deb));
    let bat_tar_amd64 = make_tar_gz("bat-v0.25.0-x86_64-unknown-linux-gnu/bat", b"bat-amd64");
    let bat_tar_arm64 = make_tar_gz("bat-v0.25.0-aarch64-unknown-linux-gnu/bat", b"bat-arm64");
    let bat_sha_amd64 = format!("{}\n", sha256_hex(&bat_tar_amd64));
    let bat_sha_arm64 = format!("{}\n", sha256_hex(&bat_tar_arm64));
    let fresh_deb = b"fake-fresh-deb".to_vec();
    let fresh_sha = format!("{}\n", sha256_hex(&fresh_deb));

    let requested_urls = Arc::new(Mutex::new(Vec::<String>::new()));
    let requested_srv = requested_urls.clone();
    let base_slot = Arc::new(Mutex::new(String::new()));
    let base_srv = base_slot.clone();

    let server = MockServer::spawn(move |req| {
        let url = req.url().to_string();
        requested_srv.lock().expect("req lock").push(url.clone());
        let base = base_srv.lock().expect("base lock").clone();

        match url.as_str() {
            "/repos/imsnif/bandwhich/releases/latest" => {
                let _ = req.respond(Response::from_string(r#"{"tag_name":"v0.23.1","assets":[]}"#));
            }
            "/imsnif/bandwhich/releases/download/v0.23.1/bandwhich-v0.23.1-x86_64-unknown-linux-musl.tar.gz"
            | "/imsnif/bandwhich/releases/download/v0.23.1/bandwhich-v0.23.1-aarch64-unknown-linux-musl.tar.gz" => {
                let _ = req.respond(Response::from_data(bw_tar.clone()));
            }
            "/imsnif/bandwhich/releases/download/v0.23.1/bandwhich-v0.23.1-x86_64-unknown-linux-musl.tar.gz.sha256"
            | "/imsnif/bandwhich/releases/download/v0.23.1/bandwhich-v0.23.1-aarch64-unknown-linux-musl.tar.gz.sha256" => {
                let _ = req.respond(Response::from_string(bw_sha.clone()));
            }
            "/repos/Harry-kp/vortix/releases/latest" => {
                let _ = req.respond(Response::from_string(r#"{"tag_name":"v0.3.0","assets":[]}"#));
            }
            "/Harry-kp/vortix/releases/download/v0.3.0/vortix-installer.sh" => {
                let _ = req.respond(Response::from_data(vortix_script.clone()));
            }
            "/repos/theopfr/somo/releases/latest" => {
                let body = format!(
                    r#"{{"tag_name":"v1.1.0","assets":[{{"name":"somo_1.1.0_amd64.deb","browser_download_url":"{base}/downloads/somo_1.1.0_amd64.deb"}}]}}"#
                );
                let _ = req.respond(Response::from_string(body));
            }
            "/downloads/somo_1.1.0_amd64.deb" => {
                let _ = req.respond(Response::from_data(somo_deb.clone()));
            }
            "/downloads/somo_1.1.0_amd64.deb.sha256" => {
                let _ = req.respond(Response::from_string(somo_sha.clone()));
            }
            "/repos/Matheus-git/systemd-manager-tui/releases/latest" => {
                let _ = req.respond(Response::from_string(r#"{"tag_name":"v0.5.0","assets":[]}"#));
            }
            "/Matheus-git/systemd-manager-tui/releases/download/v0.5.0/systemd-manager-tui_0.5.0_amd64.deb"
            | "/Matheus-git/systemd-manager-tui/releases/download/v0.5.0/systemd-manager-tui_0.5.0_arm64.deb" => {
                let _ = req.respond(Response::from_data(smt_deb.clone()));
            }
            "/Matheus-git/systemd-manager-tui/releases/download/v0.5.0/systemd-manager-tui_0.5.0_amd64.deb.sha256"
            | "/Matheus-git/systemd-manager-tui/releases/download/v0.5.0/systemd-manager-tui_0.5.0_arm64.deb.sha256" => {
                let _ = req.respond(Response::from_string(smt_sha.clone()));
            }
            "/repos/sharkdp/bat/releases/latest" => {
                let _ = req.respond(Response::from_string(r#"{"tag_name":"v0.25.0","assets":[]}"#));
            }
            "/sharkdp/bat/releases/download/v0.25.0/bat-v0.25.0-x86_64-unknown-linux-gnu.tar.gz" => {
                let _ = req.respond(Response::from_data(bat_tar_amd64.clone()));
            }
            "/sharkdp/bat/releases/download/v0.25.0/bat-v0.25.0-x86_64-unknown-linux-gnu.tar.gz.sha256" => {
                let _ = req.respond(Response::from_string(bat_sha_amd64.clone()));
            }
            "/sharkdp/bat/releases/download/v0.25.0/bat-v0.25.0-aarch64-unknown-linux-gnu.tar.gz" => {
                let _ = req.respond(Response::from_data(bat_tar_arm64.clone()));
            }
            "/sharkdp/bat/releases/download/v0.25.0/bat-v0.25.0-aarch64-unknown-linux-gnu.tar.gz.sha256" => {
                let _ = req.respond(Response::from_string(bat_sha_arm64.clone()));
            }
            "/repos/sinelaw/fresh/releases/latest" => {
                let _ = req.respond(Response::from_string(r#"{"tag_name":"v0.3.1","assets":[]}"#));
            }
            "/sinelaw/fresh/releases/download/v0.3.1/fresh-editor_0.3.1-1_amd64.deb"
            | "/sinelaw/fresh/releases/download/v0.3.1/fresh-editor_0.3.1-1_arm64.deb" => {
                let _ = req.respond(Response::from_data(fresh_deb.clone()));
            }
            "/sinelaw/fresh/releases/download/v0.3.1/fresh-editor_0.3.1-1_amd64.deb.sha256"
            | "/sinelaw/fresh/releases/download/v0.3.1/fresh-editor_0.3.1-1_arm64.deb.sha256" => {
                let _ = req.respond(Response::from_string(fresh_sha.clone()));
            }
            _ => {
                let _ = req.respond(Response::empty(StatusCode(404)));
            }
        }
    });
    *base_slot.lock().expect("base lock") = server.base_url.clone();

    let cfg = load_and_validate(
        r#"
github_releases:
  enabled: true
  custom:
    bandwhich: true
    vortix: true
    somo: true
    systemd_manager_tui: true
    bat: true
    fresh: true
"#,
    )
    .expect("valid custom config");

    let forge = ForgeClient::new(
        fast_env(),
        Cancellation::new(),
        Redactor::new(Vec::<String>::new()),
    )
    .with_github_api_base(&server.base_url)
    .with_forge_kind_override(ForgeKind::GitHub);

    // amd64 run: all 6 tools install
    let tmp_amd = tempdir().expect("amd64 tmp");
    let layout_amd = test_layout(tmp_amd.path());
    let state_amd = StateStore::open(layout_amd.state_dir.join("state"));
    let mut rec_amd = Reconciler::new(layout_amd.state_dir.clone(), ReconcileOptions::default());
    let runner_amd = FakeSystem::new(&["dpkg"]).with_arch("amd64");
    let (tx, rx) = unbounded();
    let mut inv_amd = Inventory::default();
    let mut ctx_amd = make_ctx(
        &cfg,
        &layout_amd,
        &state_amd,
        &mut rec_amd,
        &mut inv_amd,
        &runner_amd,
        Some(&forge),
        &[],
        ModuleFlags::default(),
        Some(&tx),
        Some(tmp_amd.path().to_path_buf()),
    );
    let outcome = apply_with_github_base(&mut ctx_amd, &server.base_url).expect("amd64 apply ok");
    assert_eq!(outcome, ModuleOutcome::Ok);
    assert_eq!(ctx_amd.tally.installed, 6);
    assert_eq!(
        state_amd.get("github_release.bandwhich").as_deref(),
        Some("v0.23.1")
    );
    assert_eq!(
        state_amd.get("github_release.vortix").as_deref(),
        Some("v0.3.0")
    );
    assert_eq!(
        state_amd.get("github_release.somo").as_deref(),
        Some("v1.1.0")
    );
    assert_eq!(
        state_amd
            .get("github_release.systemd-manager-tui")
            .as_deref(),
        Some("v0.5.0")
    );
    assert_eq!(
        state_amd.get("github_release.bat").as_deref(),
        Some("v0.25.0")
    );
    assert_eq!(
        state_amd.get("github_release.fresh").as_deref(),
        Some("v0.3.1")
    );
    assert_eq!(
        fs::read(tmp_amd.path().join("usr/local/bin/bandwhich")).expect("bandwhich bin"),
        b"bandwhich-bin"
    );
    assert_eq!(
        fs::read(tmp_amd.path().join("usr/local/bin/bat")).expect("bat bin"),
        b"bat-amd64"
    );
    let events: Vec<AppEvent> = rx.try_iter().collect();
    assert!(events.iter().any(|ev| matches!(
        ev,
        AppEvent::LogLine { level: LogLevel::Info, message, .. }
            if message.contains(&format!("vortix installer sha256: {vortix_sha}"))
    )));
    let amd_calls = runner_amd.recorded();
    assert!(amd_calls.iter().any(|c| {
        c.program == "env"
            && c.args.first().map(String::as_str) == Some("CARGO_DIST_FORCE_INSTALL_DIR=/usr/local")
            && c.args.get(1).map(String::as_str) == Some("sh")
    }));
    let dpkg_calls = amd_calls
        .iter()
        .filter(|c| c.program == "dpkg" && c.args.first().map(String::as_str) == Some("-i"))
        .count();
    assert_eq!(
        dpkg_calls, 3,
        "somo + systemd-manager-tui + fresh use dpkg -i"
    );

    // Verify checks all 6 binaries including hyphenated systemd-manager-tui without executing them
    let runner_verify = FakeSystem::new(&[
        "bandwhich",
        "vortix",
        "somo",
        "systemd-manager-tui",
        "bat",
        "fresh",
    ]);
    let mut ctx_verify = make_ctx(
        &cfg,
        &layout_amd,
        &state_amd,
        &mut rec_amd,
        &mut inv_amd,
        &runner_verify,
        Some(&forge),
        &[],
        ModuleFlags {
            verify: true,
            ..ModuleFlags::default()
        },
        None,
        Some(tmp_amd.path().to_path_buf()),
    );
    assert!(GithubReleasesModule
        .verify(&mut ctx_verify)
        .expect("verify ok"));
    assert!(runner_verify.recorded().is_empty());

    // arm64 run: somo is skipped with zero HTTP requests; arch-specific assets selected
    requested_urls.lock().expect("req lock").clear();
    let tmp_arm = tempdir().expect("arm64 tmp");
    let layout_arm = test_layout(tmp_arm.path());
    let state_arm = StateStore::open(layout_arm.state_dir.join("state"));
    let mut rec_arm = Reconciler::new(layout_arm.state_dir.clone(), ReconcileOptions::default());
    let runner_arm = FakeSystem::new(&["dpkg"]).with_arch("arm64");
    let mut inv_arm = Inventory::default();
    let mut ctx_arm = make_ctx(
        &cfg,
        &layout_arm,
        &state_arm,
        &mut rec_arm,
        &mut inv_arm,
        &runner_arm,
        Some(&forge),
        &[],
        ModuleFlags::default(),
        None,
        Some(tmp_arm.path().to_path_buf()),
    );
    let outcome_arm =
        apply_with_github_base(&mut ctx_arm, &server.base_url).expect("arm64 apply ok");
    assert_eq!(outcome_arm, ModuleOutcome::Ok);
    assert_eq!(ctx_arm.tally.installed, 5);
    assert_eq!(state_arm.get("github_release.somo"), None);
    assert_eq!(
        fs::read(tmp_arm.path().join("usr/local/bin/bat")).expect("bat arm64"),
        b"bat-arm64"
    );
    let arm_reqs = requested_urls.lock().expect("req lock").clone();
    assert!(!arm_reqs.iter().any(|u| u.contains("somo")));
    assert!(arm_reqs
        .iter()
        .any(|u| u.contains("bandwhich-v0.23.1-aarch64-unknown-linux-musl.tar.gz")));
    assert!(arm_reqs
        .iter()
        .any(|u| u.contains("systemd-manager-tui_0.5.0_arm64.deb")));
    assert!(arm_reqs
        .iter()
        .any(|u| u.contains("bat-v0.25.0-aarch64-unknown-linux-gnu.tar.gz")));
    assert!(arm_reqs
        .iter()
        .any(|u| u.contains("fresh-editor_0.3.1-1_arm64.deb")));
}

#[test]
fn shell_renders_fish_and_bash_configs_with_batcat_fallback_and_safe_quoting() {
    let mut aliases = BTreeMap::new();
    aliases.insert("z_last".to_string(), "bat -pp --style='plain'".to_string());
    aliases.insert(
        "a_first".to_string(),
        "ls -ahlF --group-directories-first".to_string(),
    );
    aliases.insert(
        "q_test".to_string(),
        r#"printf '%s\n' "a\b" $HOME"#.to_string(),
    );

    let shell_cfg = ShellConfig {
        enabled: true,
        default_shell: "fish".to_string(),
        fisher: false,
        tide: false,
        zoxide: true,
        aliases,
        direnv: true,
        extra: BTreeMap::new(),
    };

    // Fish with batcat fallback (bat missing, batcat installed)
    let fish_runner = FakeSystem::new(&["batcat", "ls", "printf"]);
    let fish_rendered =
        render_shell_config("fish", &shell_cfg, &fish_runner).expect("fish render ok");
    assert_eq!(
        fish_rendered,
        concat!(
            "# Managed by vm-init. Edit aliases and integrations in vm-init.yml.\n",
            "alias -- 'a_first' 'ls -ahlF --group-directories-first'\n",
            "alias -- 'q_test' 'printf \\'%s\\\\n\\' \"a\\\\b\" $HOME'\n",
            "alias -- 'z_last' 'batcat -pp --style=\\'plain\\''\n",
            "fish_add_path -g /usr/local/bin\n",
            "zoxide init fish | source\n",
            "direnv hook fish | source\n",
        )
    );

    // Bash with bat installed directly (no fallback) and POSIX single-quoting
    let bash_runner = FakeSystem::new(&["bat", "ls", "printf"]);
    let bash_rendered =
        render_shell_config("bash", &shell_cfg, &bash_runner).expect("bash render ok");
    assert_eq!(
        bash_rendered,
        concat!(
            "# Managed by vm-init. Edit aliases and integrations in vm-init.yml.\n",
            "alias a_first='ls -ahlF --group-directories-first'\n",
            "alias q_test='printf '\\''%s\\n'\\'' \"a\\b\" $HOME'\n",
            "alias z_last='bat -pp --style='\\''plain'\\'''\n",
            "eval \"$(zoxide init bash)\"\n",
            "eval \"$(direnv hook bash)\"\n",
        )
    );

    // Missing alias command returns error
    let missing_runner = FakeSystem::new(&["ls"]);
    let err = render_shell_config("fish", &shell_cfg, &missing_runner)
        .expect_err("missing alias binary must fail");
    assert!(err.to_string().contains("printf") || err.to_string().contains("bat"));
}

#[test]
fn shell_reconciles_per_account_uses_privilege_dropped_writer_and_hashes_fisher_plugins_natively() {
    let tmp = tempdir().expect("tempdir");
    let sys_root = tmp.path().join("sys");
    write_fake_shell(&sys_root, "fish");
    write_fake_shell(&sys_root, "bash");

    let alice_home = tmp.path().join("home/alice");
    let bob_home = tmp.path().join("home/bob");
    fs::create_dir_all(&alice_home).expect("alice home");
    fs::create_dir_all(&bob_home).expect("bob home");

    // 1. Pure-Rust fish_plugin_fingerprint matches exact SHA-256 over sorted rel_path\0bytes\0
    let empty_digest = fish_plugin_fingerprint(&alice_home).expect("empty fingerprint");
    assert_eq!(
        empty_digest,
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );

    let fish_dir = alice_home.join(".config/fish");
    fs::create_dir_all(fish_dir.join("functions/sub")).expect("functions/sub");
    fs::create_dir_all(fish_dir.join("completions")).expect("completions");
    fs::create_dir_all(fish_dir.join("conf.d")).expect("conf.d");
    fs::write(fish_dir.join("fish_plugins"), b"jorgebucaran/fisher\n").expect("fish_plugins");
    fs::write(
        fish_dir.join("functions/fisher.fish"),
        b"function fisher\nend\n",
    )
    .expect("fisher.fish");
    fs::write(fish_dir.join("functions/sub/bar.fish"), b"# bar").expect("bar.fish");
    fs::write(fish_dir.join("completions/foo.fish"), b"# foo").expect("foo.fish");
    fs::write(fish_dir.join("conf.d/00-init.fish"), b"# init").expect("00-init.fish");

    let mut hasher = Sha256::new();
    for (rel, bytes) in [
        ("completions/foo.fish", &b"# foo"[..]),
        ("conf.d/00-init.fish", &b"# init"[..]),
        ("fish_plugins", &b"jorgebucaran/fisher\n"[..]),
        ("functions/fisher.fish", &b"function fisher\nend\n"[..]),
        ("functions/sub/bar.fish", &b"# bar"[..]),
    ] {
        hasher.update(rel.as_bytes());
        hasher.update([0u8]);
        hasher.update(bytes);
        hasher.update([0u8]);
    }
    let expected_fp = hex::encode(hasher.finalize());
    assert_eq!(
        fish_plugin_fingerprint(&alice_home).expect("populated fingerprint"),
        expected_fp
    );
    fs::write(
        fish_dir.join("functions/fisher.fish"),
        b"function fisher\n# updated\nend\n",
    )
    .expect("update fisher.fish");
    assert_ne!(
        fish_plugin_fingerprint(&alice_home).expect("changed fingerprint"),
        expected_fp
    );

    // 2. Per-account Fish reconcile with privilege-dropped writes, chsh, Fisher/Tide, and alias drift
    let alice = TargetAccount {
        name: "alice".to_string(),
        uid: 1000,
        gid: 1000,
        home: alice_home.clone(),
        shell: "/bin/bash".to_string(),
    };
    let bob = TargetAccount {
        name: "bob".to_string(),
        uid: 1001,
        gid: 1001,
        home: bob_home.clone(),
        shell: "/bin/bash".to_string(),
    };
    let users = vec![alice.clone(), bob.clone()];

    let alice_shell = Arc::new(Mutex::new("/bin/bash".to_string()));
    let bob_shell = Arc::new(Mutex::new("/bin/bash".to_string()));
    let alice_shell_p = alice_shell.clone();
    let bob_shell_p = bob_shell.clone();
    let alice_shell_r = alice_shell.clone();
    let bob_shell_r = bob_shell.clone();
    let alice_home_s = alice_home.to_string_lossy().into_owned();
    let bob_home_s = bob_home.to_string_lossy().into_owned();
    let alice_home_p = alice_home_s.clone();
    let bob_home_p = bob_home_s.clone();
    let bob_alias_drift = Arc::new(AtomicBool::new(false));
    let bob_alias_drift_u = bob_alias_drift.clone();

    let fisher_body = b"# fisher stub".to_vec();
    let server = MockServer::spawn(move |req| {
        let _ = req.respond(Response::from_data(fisher_body.clone()));
    });

    let runner = FakeSystem::new(&["chsh", "getent", "fish", "bash", "batcat", "ls"])
        .with_disk_user_writes()
        .with_probe(move |prog, args| {
            if prog == "getent" && args.first() == Some(&"passwd") {
                return match args.get(1).copied() {
                    Some("alice") => {
                        let sh = alice_shell_p.lock().expect("sh").clone();
                        ok_out(&format!("alice:x:1000:1000::{alice_home_p}:{sh}\n"))
                    }
                    Some("bob") => {
                        let sh = bob_shell_p.lock().expect("sh").clone();
                        ok_out(&format!("bob:x:1001:1001::{bob_home_p}:{sh}\n"))
                    }
                    _ => fail_out(2, ""),
                };
            }
            if prog == "dpkg-query" {
                return ok_out("install ok installed");
            }
            ok_out("")
        })
        .with_run(move |prog, args| {
            if prog == "chsh" && args.first() == Some(&"-s") {
                let target_sh = args[1].to_string();
                match args[2] {
                    "alice" => *alice_shell_r.lock().expect("sh") = target_sh,
                    "bob" => *bob_shell_r.lock().expect("sh") = target_sh,
                    _ => {}
                }
            }
            ok_out("")
        })
        .with_run_as_user(move |account, prog, args| {
            if prog == "fish" && args.first() == Some(&"-c") {
                let script = args[1];
                if script.contains("functions -q fisher") {
                    return ok_out("");
                }
                if script.contains("functions -q tide") {
                    return ok_out("");
                }
                if account.name == "bob"
                    && bob_alias_drift_u.load(Ordering::Acquire)
                    && script.contains("does not match the configured command")
                {
                    return fail_out(1, "bob: alias cat does not match the configured command");
                }
            }
            ok_out("")
        });

    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_dir.join("state"));
    let mut reconciler = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let forge = ForgeClient::new(
        fast_env(),
        Cancellation::new(),
        Redactor::new(Vec::<String>::new()),
    );

    let cfg_fish = load_and_validate(
        r#"
shell:
  enabled: true
  default_shell: fish
  fisher: false
  tide: false
  zoxide: false
  direnv: false
  aliases:
    cat: bat
"#,
    )
    .expect("valid fish config");

    let mut inv = Inventory::default();
    let mut ctx = make_ctx(
        &cfg_fish,
        &layout,
        &state,
        &mut reconciler,
        &mut inv,
        &runner,
        Some(&forge),
        &users,
        ModuleFlags::default(),
        None,
        Some(sys_root.clone()),
    );
    let outcome = ShellModule.apply(&mut ctx).expect("fish apply ok");
    assert_eq!(outcome, ModuleOutcome::Ok);

    // Exact baseline key sha256("name:uid:home") with NO trailing newline
    let alice_key = format!(
        "shell.account.{}",
        sha256_hex(format!("alice:1000:{alice_home_s}").as_bytes())
    );
    let bob_key = format!(
        "shell.account.{}",
        sha256_hex(format!("bob:1001:{bob_home_s}").as_bytes())
    );
    assert!(ctx
        .reconciler
        .baseline_path(&alice_key)
        .expect("path")
        .is_file());
    assert!(ctx
        .reconciler
        .baseline_path(&bob_key)
        .expect("path")
        .is_file());

    // Privilege-dropped writes used for both accounts
    let writes = runner.written();
    assert_eq!(writes.len(), 2);
    assert_eq!(writes[0].0, "alice");
    assert_eq!(
        writes[0].1,
        alice_home.join(".config/fish/conf.d/90-vm-init.fish")
    );
    assert_eq!(writes[1].0, "bob");
    assert_eq!(
        writes[1].1,
        bob_home.join(".config/fish/conf.d/90-vm-init.fish")
    );

    // chsh called for both accounts
    let calls = runner.recorded();
    assert!(calls
        .iter()
        .any(|c| c.program == "chsh" && c.args == ["-s", "/usr/bin/fish", "alice"]));
    assert!(calls
        .iter()
        .any(|c| c.program == "chsh" && c.args == ["-s", "/usr/bin/fish", "bob"]));

    // fish -n syntax validation ran before writing
    let fish_check_idx = calls
        .iter()
        .position(|c| c.program == "fish" && c.args.first().map(String::as_str) == Some("-n"))
        .expect("fish -n check");
    let first_write_idx = calls
        .iter()
        .position(|c| c.kind == "write_user_file")
        .expect("first write");
    assert!(fish_check_idx < first_write_idx);

    // Session note emitted with both users
    assert!(ctx.notes.iter().any(|n| {
        n.kind == NoteKind::Session
            && n.module == ModuleId::Shell
            && n.message == "Start a new session to use fish (alice, bob)."
    }));

    // Re-apply with alias override on bob -> NeedsAction + "review alias overrides" note
    bob_alias_drift.store(true, Ordering::Release);
    let mut ctx2 = make_ctx(
        &cfg_fish,
        &layout,
        &state,
        &mut reconciler,
        &mut inv,
        &runner,
        Some(&forge),
        &users,
        ModuleFlags::default(),
        None,
        Some(sys_root.clone()),
    );
    let outcome2 = ShellModule
        .apply(&mut ctx2)
        .expect("re-apply with alias drift");
    assert_eq!(outcome2, ModuleOutcome::NeedsAction);
    assert!(ctx2
        .notes
        .iter()
        .any(|n| { n.kind == NoteKind::Action && n.summary == "review alias overrides" }));
    assert!(!ctx2.notes.iter().any(|n| n.kind == NoteKind::Session));

    // External modification of alice's managed file triggers Drift and preserves local content
    bob_alias_drift.store(false, Ordering::Release);
    let alice_managed = alice_home.join(".config/fish/conf.d/90-vm-init.fish");
    fs::write(&alice_managed, b"# local edit\n").expect("local edit");
    let alice_only = [alice.clone()];
    let mut ctx_drift = make_ctx(
        &cfg_fish,
        &layout,
        &state,
        &mut reconciler,
        &mut inv,
        &runner,
        Some(&forge),
        &alice_only,
        ModuleFlags::default(),
        None,
        Some(sys_root.clone()),
    );
    let drift_outcome = ShellModule.apply(&mut ctx_drift).expect("drift apply");
    assert_eq!(drift_outcome, ModuleOutcome::Drift);
    assert_eq!(
        fs::read_to_string(&alice_managed).expect("read"),
        "# local edit\n"
    );

    // 3. Fisher + Tide install & update path via apply_with_fisher_url
    let carol_home = tmp.path().join("home/carol");
    fs::create_dir_all(&carol_home).expect("carol home");
    let carol_home_s = carol_home.to_string_lossy().into_owned();
    let carol_home_p = carol_home_s.clone();
    let carol = TargetAccount {
        name: "carol".to_string(),
        uid: 1003,
        gid: 1003,
        home: carol_home.clone(),
        shell: "/bin/bash".to_string(),
    };
    let carol_shell = Arc::new(Mutex::new("/bin/bash".to_string()));
    let carol_shell_p = carol_shell.clone();
    let carol_shell_r = carol_shell.clone();
    let fisher_installed = Arc::new(AtomicBool::new(false));
    let fisher_installed_u = fisher_installed.clone();
    let carol_home_u = carol_home.clone();
    let fisher_runner = FakeSystem::new(&["chsh", "getent", "fish", "ls"])
        .with_disk_user_writes()
        .with_probe(move |prog, args| {
            if prog == "getent" && args == ["passwd", "carol"] {
                let sh = carol_shell_p.lock().expect("sh").clone();
                return ok_out(&format!("carol:x:1003:1003::{carol_home_p}:{sh}\n"));
            }
            if prog == "dpkg-query" {
                return ok_out("install ok installed");
            }
            ok_out("")
        })
        .with_run(move |prog, args| {
            if prog == "chsh" && args == ["-s", "/usr/bin/fish", "carol"] {
                *carol_shell_r.lock().expect("sh") = "/usr/bin/fish".to_string();
            }
            ok_out("")
        })
        .with_run_as_user(move |_, prog, args| {
            if prog == "fish" && args.first() == Some(&"-c") {
                let cmd = args[1];
                if cmd == "functions -q fisher" {
                    return if fisher_installed_u.load(Ordering::Acquire) {
                        ok_out("")
                    } else {
                        fail_out(1, "")
                    };
                }
                if cmd.contains("fisher install jorgebucaran/fisher") {
                    assert!(cmd.contains("fisher install IlanCosman/tide@v6"));
                    let fdir = carol_home_u.join(".config/fish/functions");
                    fs::create_dir_all(&fdir).expect("mkdir functions");
                    fs::write(fdir.join("fisher.fish"), b"v1").expect("write fisher");
                    fisher_installed_u.store(true, Ordering::Release);
                    return ok_out("");
                }
                if cmd == "fisher update" {
                    let fdir = carol_home_u.join(".config/fish/functions");
                    fs::write(fdir.join("fisher.fish"), b"v2").expect("update fisher");
                    return ok_out("");
                }
            }
            ok_out("")
        });

    let cfg_fisher = load_and_validate(
        r#"
shell:
  enabled: true
  default_shell: fish
  fisher: true
  tide: true
  zoxide: false
  direnv: false
  aliases:
    ll: ls -ahlF
"#,
    )
    .expect("valid fisher config");
    let fisher_url = format!("{}/fisher.fish", server.base_url);
    let carol_only = [carol.clone()];
    let mut ctx_fisher = make_ctx(
        &cfg_fisher,
        &layout,
        &state,
        &mut reconciler,
        &mut inv,
        &fisher_runner,
        Some(&forge),
        &carol_only,
        ModuleFlags::default(),
        None,
        Some(sys_root.clone()),
    );
    let fisher_outcome =
        apply_with_fisher_url(&mut ctx_fisher, &fisher_url).expect("fisher install ok");
    assert_eq!(fisher_outcome, ModuleOutcome::Ok);
    assert_eq!(ctx_fisher.tally.installed, 1);

    let mut ctx_fisher_up = make_ctx(
        &cfg_fisher,
        &layout,
        &state,
        &mut reconciler,
        &mut inv,
        &fisher_runner,
        Some(&forge),
        &carol_only,
        ModuleFlags::default(),
        None,
        Some(sys_root.clone()),
    );
    let fisher_up_outcome =
        apply_with_fisher_url(&mut ctx_fisher_up, &fisher_url).expect("fisher update ok");
    assert_eq!(fisher_up_outcome, ModuleOutcome::Ok);
    assert_eq!(ctx_fisher_up.tally.upgraded, 1);
    assert!(ctx_fisher_up.notes.iter().any(|n| {
        n.kind == NoteKind::Session && n.message == "Start a new session to use fish (carol)."
    }));

    // 4. Bash mode with spaces and single quote in home path verifies safe POSIX hook
    let special_home = tmp.path().join("home/o'brien dir");
    fs::create_dir_all(&special_home).expect("special home");
    let special_home_s = special_home.to_string_lossy().into_owned();
    let special_user = TargetAccount {
        name: "obrien".to_string(),
        uid: 1002,
        gid: 1002,
        home: special_home.clone(),
        shell: "/bin/sh".to_string(),
    };
    let obrien_shell = Arc::new(Mutex::new("/bin/sh".to_string()));
    let obrien_shell_p = obrien_shell.clone();
    let obrien_shell_r = obrien_shell.clone();
    let special_home_p = special_home_s.clone();
    let bash_runner = FakeSystem::new(&["chsh", "getent", "bash", "ls"])
        .with_disk_user_writes()
        .with_probe(move |prog, args| {
            if prog == "getent" && args == ["passwd", "obrien"] {
                let sh = obrien_shell_p.lock().expect("sh").clone();
                return ok_out(&format!("obrien:x:1002:1002::{special_home_p}:{sh}\n"));
            }
            if prog == "dpkg-query" {
                return ok_out("install ok installed");
            }
            ok_out("")
        })
        .with_run(move |prog, args| {
            if prog == "chsh" && args == ["-s", "/usr/bin/bash", "obrien"] {
                *obrien_shell_r.lock().expect("sh") = "/usr/bin/bash".to_string();
            }
            ok_out("")
        })
        .with_run_as_user(move |_, prog, args| {
            if prog == "sh" && args.first() == Some(&"-c") {
                let hook = &args[3];
                let rc = &args[4];
                let existing = fs::read_to_string(rc).unwrap_or_default();
                if !existing.lines().any(|l| l == *hook) {
                    fs::write(rc, format!("{existing}\n{hook}\n")).expect("append hook");
                }
            }
            ok_out("")
        });

    let cfg_bash = load_and_validate(
        r#"
shell:
  enabled: true
  default_shell: bash
  fisher: false
  tide: false
  zoxide: false
  direnv: false
  aliases:
    ll: ls -ahlF
"#,
    )
    .expect("valid bash config");
    let special_only = [special_user.clone()];
    let mut ctx_bash = make_ctx(
        &cfg_bash,
        &layout,
        &state,
        &mut reconciler,
        &mut inv,
        &bash_runner,
        Some(&forge),
        &special_only,
        ModuleFlags::default(),
        None,
        Some(sys_root.clone()),
    );
    let bash_outcome = ShellModule.apply(&mut ctx_bash).expect("bash apply ok");
    assert_eq!(bash_outcome, ModuleOutcome::Ok);
    let expected_managed = special_home.join(".config/vm-init/bash.sh");
    let quoted_managed = format!(
        "'{}'",
        expected_managed.to_string_lossy().replace('\'', "'\\''")
    );
    let expected_hook = format!("source {quoted_managed} # vm-init");
    let bashrc = fs::read_to_string(special_home.join(".bashrc")).expect("read bashrc");
    assert!(
        bashrc.lines().any(|l| l == expected_hook),
        "expected hook `{expected_hook}` in bashrc:\n{bashrc}"
    );
    assert!(ShellModule.verify(&mut ctx_bash).expect("bash verify ok"));

    // Keep unused mock server reference live cleanly
    let _ = server.base_url;
}

fn create_fifo(path: &Path) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create fifo parent");
    }
    let c_path = std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str()))
        .expect("valid c path");
    // SAFETY: `c_path` is a valid NUL-terminated path created immediately above.
    let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o644) };
    assert_eq!(
        rc,
        0,
        "mkfifo failed for {}: {}",
        path.display(),
        std::io::Error::last_os_error()
    );
}

#[test]
fn shell_rejects_symlinks_and_fifos_without_blocking_or_following() {
    let tmp = tempdir().expect("tempdir");
    let sys_root = tmp.path().join("sys");
    write_fake_shell(&sys_root, "fish");
    write_fake_shell(&sys_root, "bash");

    let outside_dir = tmp.path().join("outside");
    fs::create_dir_all(&outside_dir).expect("outside dir");
    let outside_file = outside_dir.join("90-vm-init.fish");
    let expected_fish = "# Managed by vm-init. Edit aliases and integrations in vm-init.yml.\nfish_add_path -g /usr/local/bin\n";
    fs::write(&outside_file, expected_fish.as_bytes()).expect("write outside fish");

    let cfg_fish = load_and_validate(
        r#"
shell:
  enabled: true
  default_shell: fish
  fisher: false
  tide: false
  zoxide: false
  direnv: false
  aliases: {}
"#,
    )
    .expect("valid fish config");

    let cfg_bash = load_and_validate(
        r#"
shell:
  enabled: true
  default_shell: bash
  fisher: false
  tide: false
  zoxide: false
  direnv: false
  aliases: {}
"#,
    )
    .expect("valid bash config");

    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_dir.join("state"));
    let mut reconciler = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());

    // (a) Symlinked managed file and symlinked conf.d directory must never be followed or hashed
    let sym_home = tmp.path().join("home/symuser");
    let sym_confd = sym_home.join(".config/fish/conf.d");
    fs::create_dir_all(&sym_confd).expect("mkdir conf.d");
    let sym_managed = sym_confd.join("90-vm-init.fish");
    std::os::unix::fs::symlink(&outside_file, &sym_managed).expect("symlink managed file");
    let sym_user = [TargetAccount {
        name: "symuser".to_string(),
        uid: 1010,
        gid: 1010,
        home: sym_home.clone(),
        shell: "/usr/bin/fish".to_string(),
    }];
    let sym_home_s = sym_home.to_string_lossy().into_owned();
    let sym_runner =
        FakeSystem::new(&["chsh", "getent", "fish", "bash"]).with_probe(move |prog, args| {
            if prog == "getent" && args == ["passwd", "symuser"] {
                return ok_out(&format!(
                    "symuser:x:1010:1010::{sym_home_s}:/usr/bin/fish\n"
                ));
            }
            if prog == "dpkg-query" {
                return ok_out("install ok installed");
            }
            ok_out("")
        });

    let empty_fp = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    assert_eq!(
        fish_plugin_fingerprint(&sym_home).expect("fp ignores file symlink"),
        empty_fp
    );
    let mut inv = Inventory::default();
    let mut ctx_sym = make_ctx(
        &cfg_fish,
        &layout,
        &state,
        &mut reconciler,
        &mut inv,
        &sym_runner,
        None,
        &sym_user,
        ModuleFlags::default(),
        None,
        Some(sys_root.clone()),
    );
    assert!(
        !ShellModule
            .verify(&mut ctx_sym)
            .expect("verify returns false on symlink"),
        "verify must reject symlinked managed file even when target matches expected content"
    );
    assert_eq!(
        ShellModule
            .apply(&mut ctx_sym)
            .expect("apply reports drift on symlink"),
        ModuleOutcome::Drift
    );
    assert!(ctx_sym.reconciler.rows().iter().any(|r| {
        r.state == vm_init::reconcile::ResourceState::Drifted && r.observed.contains("symlink:")
    }));

    // Replace conf.d with a symlink to outside_dir: intermediate dir symlink must also be rejected
    fs::remove_file(&sym_managed).expect("remove file symlink");
    fs::remove_dir(&sym_confd).expect("remove conf.d dir");
    std::os::unix::fs::symlink(&outside_dir, &sym_confd).expect("symlink conf.d dir");
    assert_eq!(
        fish_plugin_fingerprint(&sym_home).expect("fp ignores dir symlink"),
        empty_fp
    );
    let mut ctx_sym_dir = make_ctx(
        &cfg_fish,
        &layout,
        &state,
        &mut reconciler,
        &mut inv,
        &sym_runner,
        None,
        &sym_user,
        ModuleFlags::default(),
        None,
        Some(sys_root.clone()),
    );
    assert!(!ShellModule
        .verify(&mut ctx_sym_dir)
        .expect("verify rejects dir symlink"));
    assert_eq!(
        ShellModule
            .apply(&mut ctx_sym_dir)
            .expect("apply drifts on dir symlink"),
        ModuleOutcome::Drift
    );

    // (b) Symlinked .bashrc pointing to file containing the expected hook must be rejected
    let bash_sym_home = tmp.path().join("home/bashsym");
    let bash_sym_managed = bash_sym_home.join(".config/vm-init/bash.sh");
    fs::create_dir_all(bash_sym_managed.parent().expect("parent")).expect("mkdir vm-init");
    let expected_bash = "# Managed by vm-init. Edit aliases and integrations in vm-init.yml.\n";
    fs::write(&bash_sym_managed, expected_bash.as_bytes()).expect("write managed bash");
    let hook_target = outside_dir.join("bashrc");
    let hook_line = format!(
        "source '{}' # vm-init",
        bash_sym_managed.to_string_lossy().replace('\'', "'\\''")
    );
    fs::write(&hook_target, format!("{hook_line}\n")).expect("write hook target");
    std::os::unix::fs::symlink(&hook_target, bash_sym_home.join(".bashrc"))
        .expect("symlink bashrc");
    let bash_sym_user = [TargetAccount {
        name: "bashsym".to_string(),
        uid: 1011,
        gid: 1011,
        home: bash_sym_home.clone(),
        shell: "/usr/bin/bash".to_string(),
    }];
    let bash_sym_home_s = bash_sym_home.to_string_lossy().into_owned();
    let bash_sym_runner =
        FakeSystem::new(&["chsh", "getent", "bash"]).with_probe(move |prog, args| {
            if prog == "getent" && args == ["passwd", "bashsym"] {
                return ok_out(&format!(
                    "bashsym:x:1011:1011::{bash_sym_home_s}:/usr/bin/bash\n"
                ));
            }
            ok_out("")
        });
    let mut ctx_bash_sym = make_ctx(
        &cfg_bash,
        &layout,
        &state,
        &mut reconciler,
        &mut inv,
        &bash_sym_runner,
        None,
        &bash_sym_user,
        ModuleFlags::default(),
        None,
        Some(sys_root.clone()),
    );
    assert!(
        !ShellModule
            .verify(&mut ctx_bash_sym)
            .expect("verify rejects symlinked bashrc"),
        "verify must refuse to read .bashrc through a symlink"
    );
    ShellModule
        .inspect(&mut ctx_bash_sym)
        .expect("inspect handles symlinked bashrc");
    assert!(ctx_bash_sym
        .reconciler
        .rows()
        .iter()
        .any(|r| { r.observed.contains("\"hook\":\"absent\"") }));

    // (c) Real FIFOs at .bashrc, 90-vm-init.fish, and conf.d/pipe.fish must never block
    let fifo_home = tmp.path().join("home/fifouser");
    create_fifo(&fifo_home.join(".config/fish/conf.d/90-vm-init.fish"));
    create_fifo(&fifo_home.join(".config/fish/conf.d/pipe.fish"));
    create_fifo(&fifo_home.join(".bashrc"));
    create_fifo(&fifo_home.join(".config/vm-init/bash.sh"));

    assert_eq!(
        fish_plugin_fingerprint(&fifo_home).expect("fp skips fifos without blocking"),
        empty_fp
    );
    let fifo_user = [TargetAccount {
        name: "fifouser".to_string(),
        uid: 1012,
        gid: 1012,
        home: fifo_home.clone(),
        shell: "/usr/bin/fish".to_string(),
    }];
    let fifo_home_s = fifo_home.to_string_lossy().into_owned();
    let fifo_home_b = fifo_home_s.clone();
    let fifo_fish_runner =
        FakeSystem::new(&["chsh", "getent", "fish"]).with_probe(move |prog, args| {
            if prog == "getent" && args == ["passwd", "fifouser"] {
                return ok_out(&format!(
                    "fifouser:x:1012:1012::{fifo_home_s}:/usr/bin/fish\n"
                ));
            }
            if prog == "dpkg-query" {
                return ok_out("install ok installed");
            }
            ok_out("")
        });
    let mut ctx_fifo_fish = make_ctx(
        &cfg_fish,
        &layout,
        &state,
        &mut reconciler,
        &mut inv,
        &fifo_fish_runner,
        None,
        &fifo_user,
        ModuleFlags::default(),
        None,
        Some(sys_root.clone()),
    );
    ShellModule
        .inspect(&mut ctx_fifo_fish)
        .expect("fish inspect skips fifo");
    assert!(!ShellModule
        .verify(&mut ctx_fifo_fish)
        .expect("fish verify rejects fifo"));
    assert_eq!(
        ShellModule
            .apply(&mut ctx_fifo_fish)
            .expect("fish apply drifts on fifo"),
        ModuleOutcome::Drift
    );
    assert!(ctx_fifo_fish
        .reconciler
        .rows()
        .iter()
        .any(|r| { r.observed.contains("\"content\":\"not-a-file\"") }));

    let fifo_bash_runner =
        FakeSystem::new(&["chsh", "getent", "bash"]).with_probe(move |prog, args| {
            if prog == "getent" && args == ["passwd", "fifouser"] {
                return ok_out(&format!(
                    "fifouser:x:1012:1012::{fifo_home_b}:/usr/bin/bash\n"
                ));
            }
            if prog == "dpkg-query" {
                return ok_out("install ok installed");
            }
            ok_out("")
        });
    let mut ctx_fifo_bash = make_ctx(
        &cfg_bash,
        &layout,
        &state,
        &mut reconciler,
        &mut inv,
        &fifo_bash_runner,
        None,
        &fifo_user,
        ModuleFlags::default(),
        None,
        Some(sys_root.clone()),
    );
    ShellModule
        .inspect(&mut ctx_fifo_bash)
        .expect("bash inspect skips fifo");
    assert!(!ShellModule
        .verify(&mut ctx_fifo_bash)
        .expect("bash verify rejects fifo"));
    assert_eq!(
        ShellModule
            .apply(&mut ctx_fifo_bash)
            .expect("bash apply drifts on fifo"),
        ModuleOutcome::Drift
    );

    // (d) Oversized file (> 4 MiB) is rejected without unbounded memory read
    let big_home = tmp.path().join("home/biguser");
    fs::create_dir_all(big_home.join(".config/fish")).expect("mkdir big fish");
    let big_file =
        fs::File::create(big_home.join(".config/fish/fish_plugins")).expect("create big file");
    big_file
        .set_len(4 * 1024 * 1024 + 1)
        .expect("set oversized len");
    let big_err = fish_plugin_fingerprint(&big_home).expect_err("oversized file rejected");
    assert!(big_err.to_string().contains("exceeds"));
}

#[test]
fn github_releases_logs_all_custom_handler_failures_and_rejects_invalid_somo_tag() {
    let bat_tar = make_tar_gz("bat-v0.25.0-x86_64-unknown-linux-gnu/bat", b"bat-ok");
    let bat_sha = format!("{}\n", sha256_hex(&bat_tar));
    let somo_tag = Arc::new(Mutex::new(String::new()));
    let somo_tag_srv = somo_tag.clone();
    let somo_deb_hits = Arc::new(AtomicUsize::new(0));
    let somo_deb_hits_srv = somo_deb_hits.clone();
    let base_slot = Arc::new(Mutex::new(String::new()));
    let base_srv = base_slot.clone();

    let server = MockServer::spawn(move |req| {
        let url = req.url().to_string();
        let base = base_srv.lock().expect("base lock").clone();
        match url.as_str() {
            // bandwhich: valid metadata, download 404
            "/repos/imsnif/bandwhich/releases/latest" => {
                let _ = req.respond(Response::from_string(r#"{"tag_name":"v0.23.1","assets":[]}"#));
            }
            // vortix: metadata 500
            "/repos/Harry-kp/vortix/releases/latest" => {
                let _ = req.respond(Response::empty(StatusCode(500)));
            }
            // somo: malformed empty/"null" tag with a .deb asset present
            "/repos/theopfr/somo/releases/latest" => {
                let tag = somo_tag_srv.lock().expect("tag lock").clone();
                let body = format!(
                    r#"{{"tag_name":"{tag}","assets":[{{"name":"somo_1.0.0_amd64.deb","browser_download_url":"{base}/downloads/somo.deb"}}]}}"#
                );
                let _ = req.respond(Response::from_string(body));
            }
            "/downloads/somo.deb" => {
                somo_deb_hits_srv.fetch_add(1, Ordering::AcqRel);
                let _ = req.respond(Response::from_data(b"bad-deb".to_vec()));
            }
            // bat: succeeds even though earlier custom handlers failed
            "/repos/sharkdp/bat/releases/latest" => {
                let _ = req.respond(Response::from_string(r#"{"tag_name":"v0.25.0","assets":[]}"#));
            }
            "/sharkdp/bat/releases/download/v0.25.0/bat-v0.25.0-x86_64-unknown-linux-gnu.tar.gz" => {
                let _ = req.respond(Response::from_data(bat_tar.clone()));
            }
            "/sharkdp/bat/releases/download/v0.25.0/bat-v0.25.0-x86_64-unknown-linux-gnu.tar.gz.sha256" => {
                let _ = req.respond(Response::from_string(bat_sha.clone()));
            }
            _ => {
                let _ = req.respond(Response::empty(StatusCode(404)));
            }
        }
    });
    *base_slot.lock().expect("base lock") = server.base_url.clone();

    let cfg = load_and_validate(
        r#"
github_releases:
  enabled: true
  custom:
    bandwhich: true
    vortix: true
    somo: true
    bat: true
"#,
    )
    .expect("valid config");

    let forge = ForgeClient::new(
        fast_env(),
        Cancellation::new(),
        Redactor::new(Vec::<String>::new()),
    )
    .with_github_api_base(&server.base_url)
    .with_forge_kind_override(ForgeKind::GitHub);

    for bad_tag in ["", "null"] {
        *somo_tag.lock().expect("tag lock") = bad_tag.to_string();
        let tmp = tempdir().expect("tempdir");
        let layout = test_layout(tmp.path());
        let state = StateStore::open(layout.state_dir.join("state"));
        let mut reconciler = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
        let runner = FakeSystem::new(&["dpkg"]).with_arch("amd64");
        let (tx, rx) = unbounded();
        let mut inv = Inventory::default();
        let mut ctx = make_ctx(
            &cfg,
            &layout,
            &state,
            &mut reconciler,
            &mut inv,
            &runner,
            Some(&forge),
            &[],
            ModuleFlags::default(),
            Some(&tx),
            Some(tmp.path().to_path_buf()),
        );
        let _err = apply_with_github_base(&mut ctx, &server.base_url)
            .expect_err("multiple custom failures must return Err");

        let fail_messages: Vec<String> = rx
            .try_iter()
            .filter_map(|ev| match ev {
                AppEvent::LogLine {
                    level: LogLevel::Fail,
                    message,
                    ..
                } => Some(message),
                _ => None,
            })
            .collect();
        assert!(
            fail_messages.iter().any(|m| m.contains("bandwhich")),
            "expected LogLevel::Fail for bandwhich, got: {fail_messages:?}"
        );
        assert!(
            fail_messages.iter().any(|m| m.contains("vortix")),
            "expected LogLevel::Fail for vortix, got: {fail_messages:?}"
        );
        assert!(
            fail_messages
                .iter()
                .any(|m| m.contains("somo") && m.contains("No latest release")),
            "expected LogLevel::Fail for somo bad tag '{bad_tag}', got: {fail_messages:?}"
        );
        assert_eq!(state.get("github_release.somo"), None);
        assert_eq!(state.get("github_release.bat").as_deref(), Some("v0.25.0"));
        assert!(
            !runner
                .recorded()
                .iter()
                .any(|c| c.program == "dpkg" && c.args.first().map(String::as_str) == Some("-i")),
            "somo .deb must not be installed when tag_name is '{bad_tag}'"
        );
    }
    assert_eq!(somo_deb_hits.load(Ordering::Acquire), 0);
}

#[test]
fn github_releases_removes_binary_and_deb_items_and_persists_partial_progress_on_error() {
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_dir.join("state"));

    let bat_path = tmp.path().join("usr/local/bin/bat");
    fs::create_dir_all(bat_path.parent().expect("parent")).expect("mkdir bin");
    fs::write(&bat_path, b"bat-binary").expect("write bat");

    let mut inv = Inventory::default();
    inv.github_releases.managed = true;
    inv.github_releases.items.insert(
        "bat".to_string(),
        ManagedReleaseItem {
            kind: ReleaseInstallKind::Binary {
                path: "/usr/local/bin/bat".to_string(),
            },
            source: "custom:bat".to_string(),
        },
    );
    inv.github_releases.items.insert(
        "somo".to_string(),
        ManagedReleaseItem {
            kind: ReleaseInstallKind::Deb {
                package: "somo".to_string(),
            },
            source: "custom:somo".to_string(),
        },
    );
    state.set("github_release.bat", "v0.25.0").expect("set bat");
    state
        .set("github_release.somo", "v1.1.0")
        .expect("set somo");

    let somo_installed = Arc::new(AtomicBool::new(true));
    let fail_somo = Arc::new(AtomicBool::new(true));
    let probe_somo = somo_installed.clone();
    let apt_somo = somo_installed.clone();
    let apt_fail = fail_somo.clone();

    let sys = FakeSystem::new(&["apt-get", "dpkg-query"])
        .with_probe(move |prog, args| match prog {
            "dpkg-query" => {
                let pkg = args.last().copied().unwrap_or("");
                if pkg == "somo" && probe_somo.load(Ordering::Acquire) {
                    ok_out("install ok installed")
                } else {
                    fail_out(1, "not installed")
                }
            }
            "apt-get" if args.first() == Some(&"-s") => ok_out("Remv somo [1.1.0]\n"),
            _ => ok_out(""),
        })
        .with_apt(move |args| {
            if matches!(args.first(), Some(&"remove" | &"purge")) && args.contains(&"somo") {
                if apt_fail.load(Ordering::Acquire) {
                    return fail_out(100, "E: dpkg lock unavailable");
                }
                apt_somo.store(false, Ordering::Release);
            }
            ok_out("")
        });

    let cfg_off = load_and_validate("github_releases:\n  enabled: false\n").expect("cfg");
    let cfg_enabled_empty = load_and_validate("github_releases:\n  enabled: true\n").expect("cfg");

    // Forward inspect/plan/verify surface both dropped items while enabled.
    {
        let mut rec_ro = Reconciler::new(
            layout.state_dir.clone(),
            ReconcileOptions {
                readonly: true,
                ..ReconcileOptions::default()
            },
        );
        let mut ctx = make_ctx(
            &cfg_enabled_empty,
            &layout,
            &state,
            &mut rec_ro,
            &mut inv,
            &sys,
            None,
            &[],
            ModuleFlags {
                dry_run: true,
                ..ModuleFlags::default()
            },
            None,
            Some(tmp.path().to_path_buf()),
        );
        GithubReleasesModule
            .inspect(&mut ctx)
            .expect("inspect dropped releases");
        assert!(ctx.reconciler.rows().iter().any(|r| {
            r.state == ResourceState::Pending
                && r.expected == "absent"
                && r.observed == "present"
                && r.resource.contains("bat")
        }));
        assert!(ctx.reconciler.rows().iter().any(|r| {
            r.state == ResourceState::Pending
                && r.expected == "absent"
                && r.observed == "present"
                && r.resource.contains("somo")
        }));
        let plan = GithubReleasesModule.plan(&mut ctx).expect("plan");
        assert!(plan
            .iter()
            .any(|l| l.starts_with("- Remove") && l.contains("bat")));
        assert!(plan
            .iter()
            .any(|l| l.starts_with("- Remove") && l.contains("somo")));
        assert!(!GithubReleasesModule.verify(&mut ctx).expect("verify fails"));
    }

    // Review Focus #1: apt-get remove for "somo" fails after "bat" binary was already deleted ->
    // "bat" is gone from inventory and StateStore, while "somo" remains in both.
    {
        let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
        let mut ctx = make_ctx(
            &cfg_off,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &sys,
            None,
            &[],
            ModuleFlags::default(),
            None,
            Some(tmp.path().to_path_buf()),
        );
        let err = GithubReleasesModule
            .remove(&mut ctx)
            .expect_err("somo failure must error");
        assert!(err.to_string().contains("dpkg lock unavailable"));
        assert!(!GithubReleasesModule
            .verify_absent(&mut ctx)
            .expect("somo still installed"));
    }
    assert!(!bat_path.exists());
    assert!(!inv.github_releases.items.contains_key("bat"));
    assert_eq!(state.get("github_release.bat"), None);
    assert!(inv.github_releases.items.contains_key("somo"));
    assert_eq!(state.get("github_release.somo").as_deref(), Some("v1.1.0"));
    assert!(inv.github_releases.managed);

    // Retry with succeeding apt-get -> removes "somo", clears state key, verify_absent returns true.
    fail_somo.store(false, Ordering::Release);
    {
        let mut rec2 = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
        let mut ctx = make_ctx(
            &cfg_off,
            &layout,
            &state,
            &mut rec2,
            &mut inv,
            &sys,
            None,
            &[],
            ModuleFlags::default(),
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(
            GithubReleasesModule.remove(&mut ctx).expect("retry remove"),
            ModuleOutcome::Ok
        );
        assert!(GithubReleasesModule
            .verify_absent(&mut ctx)
            .expect("verify_absent true"));
    }
    assert!(!somo_installed.load(Ordering::Acquire));
    assert!(inv.github_releases.items.is_empty());
    assert_eq!(state.get("github_release.somo"), None);
    assert!(!inv.github_releases.managed);
}

#[test]
fn github_releases_propagates_dpkg_query_errors_requires_it_for_verify_and_skips_protected_deb() {
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_dir.join("state"));

    let mut inv = Inventory::default();
    inv.github_releases.managed = true;
    inv.github_releases.items.insert(
        "somo".to_string(),
        ManagedReleaseItem {
            kind: ReleaseInstallKind::Deb {
                package: "somo".to_string(),
            },
            source: "custom:somo".to_string(),
        },
    );

    let cfg_enabled_empty = load_and_validate("github_releases:\n  enabled: true\n").expect("cfg");
    let cfg_off = load_and_validate("github_releases:\n  enabled: false\n").expect("cfg");

    // 1. Missing dpkg-query fails verify() when an unprotected dropped Deb exists.
    let sys_no_dpkg = FakeSystem::new(&[]);
    {
        let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
        let mut ctx = make_ctx(
            &cfg_enabled_empty,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &sys_no_dpkg,
            None,
            &[],
            ModuleFlags {
                verify: true,
                ..ModuleFlags::default()
            },
            None,
            Some(tmp.path().to_path_buf()),
        );
        let err = GithubReleasesModule
            .verify(&mut ctx)
            .expect_err("verify must require dpkg-query for dropped deb");
        assert!(err.to_string().contains("dpkg-query"));
    }

    // 2. dpkg-query runtime errors propagate in inspect, verify, inspect_remove, and verify_absent.
    let sys_err = FakeSystem::new(&["dpkg-query"]).with_probe(|prog, _| {
        if prog == "dpkg-query" {
            return Err(RuntimeError::CommandFailed {
                command: "dpkg-query".to_string(),
                status: 127,
                message: "dpkg-query spawn failed".to_string(),
            });
        }
        ok_out("")
    });
    {
        let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
        let mut ctx = make_ctx(
            &cfg_enabled_empty,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &sys_err,
            None,
            &[],
            ModuleFlags {
                dry_run: true,
                ..ModuleFlags::default()
            },
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert!(GithubReleasesModule
            .inspect(&mut ctx)
            .expect_err("inspect must propagate dpkg-query error")
            .to_string()
            .contains("dpkg-query spawn failed"));
        assert!(GithubReleasesModule
            .verify(&mut ctx)
            .expect_err("verify must propagate dpkg-query error")
            .to_string()
            .contains("dpkg-query spawn failed"));
    }
    {
        let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
        let mut ctx = make_ctx(
            &cfg_off,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &sys_err,
            None,
            &[],
            ModuleFlags {
                dry_run: true,
                ..ModuleFlags::default()
            },
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert!(GithubReleasesModule
            .inspect_remove(&mut ctx)
            .expect_err("inspect_remove must propagate dpkg-query error")
            .to_string()
            .contains("dpkg-query spawn failed"));
        assert!(GithubReleasesModule
            .verify_absent(&mut ctx)
            .expect_err("verify_absent must propagate dpkg-query error")
            .to_string()
            .contains("dpkg-query spawn failed"));
    }

    // 3. Directly protected Deb package is skipped even without dpkg-query.
    let cfg_protected_on = load_and_validate(
        r#"
apt:
  enabled: true
  packages:
    extra: [somo]
github_releases:
  enabled: true
"#,
    )
    .expect("cfg");
    let cfg_protected_off = load_and_validate(
        r#"
apt:
  enabled: true
  packages:
    extra: [somo]
github_releases:
  enabled: false
"#,
    )
    .expect("cfg");
    {
        let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
        let mut ctx = make_ctx(
            &cfg_protected_on,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &sys_no_dpkg,
            None,
            &[],
            ModuleFlags {
                verify: true,
                ..ModuleFlags::default()
            },
            None,
            Some(tmp.path().to_path_buf()),
        );
        GithubReleasesModule
            .inspect(&mut ctx)
            .expect("inspect skips protected");
        assert!(ctx.reconciler.rows().is_empty());
        assert!(GithubReleasesModule
            .verify(&mut ctx)
            .expect("verify skips protected"));
    }
    {
        let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
        let mut ctx = make_ctx(
            &cfg_protected_off,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &sys_no_dpkg,
            None,
            &[],
            ModuleFlags {
                verify: true,
                ..ModuleFlags::default()
            },
            None,
            Some(tmp.path().to_path_buf()),
        );
        GithubReleasesModule
            .inspect_remove(&mut ctx)
            .expect("inspect_remove skips protected");
        assert!(ctx.reconciler.rows().is_empty());
        assert!(GithubReleasesModule
            .verify_absent(&mut ctx)
            .expect("verify_absent skips protected"));
    }
}

#[test]
fn shell_tracks_original_shell_and_packages_and_removes_suboptions_switches_and_whole_module() {
    let tmp = tempdir().expect("tempdir");
    let sys_root = tmp.path().join("sys");
    write_fake_shell(&sys_root, "fish");
    write_fake_shell(&sys_root, "bash");

    let alice_home = tmp.path().join("home/alice");
    let bob_home = tmp.path().join("home/bob");
    fs::create_dir_all(&alice_home).expect("alice home");
    fs::create_dir_all(&bob_home).expect("bob home");
    fs::write(alice_home.join(".bashrc"), b"export USER_KEEP=1\n").expect("seed alice bashrc");

    let alice = TargetAccount {
        name: "alice".to_string(),
        uid: 1000,
        gid: 1000,
        home: alice_home.clone(),
        shell: "/bin/bash".to_string(),
    };
    let bob = TargetAccount {
        name: "bob".to_string(),
        uid: 1001,
        gid: 1001,
        home: bob_home.clone(),
        shell: "/bin/bash".to_string(),
    };
    let users = vec![alice.clone(), bob.clone()];

    let alice_home_s = alice_home.to_string_lossy().into_owned();
    let bob_home_s = bob_home.to_string_lossy().into_owned();
    let alice_home_p = alice_home_s.clone();
    let bob_home_p = bob_home_s.clone();

    let alice_shell = Arc::new(Mutex::new("/bin/bash".to_string()));
    let bob_shell = Arc::new(Mutex::new("/bin/bash".to_string()));
    let installed_pkgs = Arc::new(Mutex::new(std::collections::BTreeSet::from([
        "fish".to_string(),
        "bash".to_string(),
    ])));
    let fisher_state = Arc::new(Mutex::new(std::collections::BTreeSet::<String>::new()));
    let tide_state = Arc::new(Mutex::new(std::collections::BTreeSet::<String>::new()));

    let p_alice_sh = alice_shell.clone();
    let p_bob_sh = bob_shell.clone();
    let r_alice_sh = alice_shell.clone();
    let r_bob_sh = bob_shell.clone();
    let p_pkgs = installed_pkgs.clone();
    let a_pkgs = installed_pkgs.clone();
    let u_fisher = fisher_state.clone();
    let u_tide = tide_state.clone();
    let removed_plugins = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let u_removed = removed_plugins.clone();

    let fisher_body = b"# fisher stub".to_vec();
    let server = MockServer::spawn(move |req| {
        let _ = req.respond(Response::from_data(fisher_body.clone()));
    });
    let fisher_url = format!("{}/fisher.fish", server.base_url);

    let runner = FakeSystem::new(&[
        "chsh",
        "getent",
        "fish",
        "bash",
        "direnv",
        "apt-get",
        "dpkg-query",
    ])
    .with_disk_user_writes()
    .with_probe(move |prog, args| match prog {
        "getent" if args.first() == Some(&"passwd") => match args.get(1).copied() {
            Some("alice") => {
                let sh = p_alice_sh.lock().expect("sh").clone();
                ok_out(&format!("alice:x:1000:1000::{alice_home_p}:{sh}\n"))
            }
            Some("bob") => {
                let sh = p_bob_sh.lock().expect("sh").clone();
                ok_out(&format!("bob:x:1001:1001::{bob_home_p}:{sh}\n"))
            }
            _ => fail_out(2, ""),
        },
        "dpkg-query" => {
            let pkg = args.last().copied().unwrap_or("");
            if p_pkgs.lock().expect("pkgs").contains(pkg) {
                ok_out("install ok installed")
            } else {
                fail_out(1, "not installed")
            }
        }
        "apt-get" if args.first() == Some(&"-s") => {
            let lines: String = args[2..]
                .iter()
                .map(|p| format!("Remv {p} [1.0]\n"))
                .collect();
            ok_out(&lines)
        }
        _ => ok_out(""),
    })
    .with_apt(move |args| {
        let mut set = a_pkgs.lock().expect("pkgs");
        match args.first().copied() {
            Some("install") => {
                for arg in args {
                    if !arg.starts_with('-') && *arg != "install" {
                        set.insert((*arg).to_string());
                    }
                }
            }
            Some("remove" | "purge") => {
                for arg in args {
                    set.remove(*arg);
                }
            }
            _ => {}
        }
        ok_out("")
    })
    .with_run(move |prog, args| {
        if prog == "chsh" && args.first() == Some(&"-s") {
            match args[2] {
                "alice" => *r_alice_sh.lock().expect("sh") = args[1].to_string(),
                "bob" => *r_bob_sh.lock().expect("sh") = args[1].to_string(),
                _ => {}
            }
        }
        ok_out("")
    })
    .with_run_as_user(move |account, prog, args| match (prog, args) {
        ("fish", ["-c", cmd]) => {
            if *cmd == "functions -q fisher" {
                return if u_fisher.lock().expect("f").contains(&account.name) {
                    ok_out("")
                } else {
                    fail_out(1, "")
                };
            }
            if *cmd == "functions -q tide" {
                return if u_tide.lock().expect("t").contains(&account.name) {
                    ok_out("")
                } else {
                    fail_out(1, "")
                };
            }
            if cmd.contains("fisher install jorgebucaran/fisher") {
                u_fisher.lock().expect("f").insert(account.name.clone());
            }
            if cmd.contains("fisher install IlanCosman/tide@v6") {
                u_tide.lock().expect("t").insert(account.name.clone());
            }
            if *cmd == "fisher remove IlanCosman/tide@v6" {
                u_tide.lock().expect("t").remove(&account.name);
                u_removed
                    .lock()
                    .expect("rm")
                    .push((account.name.clone(), "tide".to_string()));
            }
            if *cmd == "fisher remove jorgebucaran/fisher" {
                u_fisher.lock().expect("f").remove(&account.name);
                u_removed
                    .lock()
                    .expect("rm")
                    .push((account.name.clone(), "fisher".to_string()));
            }
            ok_out("")
        }
        ("rm", ["-f", "--", target]) => {
            let _ = fs::remove_file(target);
            ok_out("")
        }
        ("sh", ["-c", script, "_", hook, rc]) if script.contains("grep -vxF") => {
            let status = std::process::Command::new("sh")
                .args(["-c", script, "_", hook, rc])
                .output()
                .expect("run real posix strip script");
            Ok(CmdOutput {
                status: status.status.code().unwrap_or(1),
                stdout: String::from_utf8_lossy(&status.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&status.stderr).into_owned(),
            })
        }
        ("sh", ["-c", _, "_", hook, rc]) => {
            let existing = fs::read_to_string(rc).unwrap_or_default();
            if !existing.lines().any(|l| l == *hook) {
                let sep = if existing.is_empty() || existing.ends_with('\n') {
                    ""
                } else {
                    "\n"
                };
                fs::write(rc, format!("{existing}{sep}{hook}\n")).expect("append hook");
            }
            ok_out("")
        }
        _ => ok_out(""),
    });

    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_dir.join("state"));
    let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let forge = ForgeClient::new(
        fast_env(),
        Cancellation::new(),
        Redactor::new(Vec::<String>::new()),
    );
    let mut inv = Inventory::default();

    // 1. Apply fish + fisher + tide + direnv for alice and bob (direnv not pre-installed -> tracked; fish was pre-installed -> NOT tracked).
    let cfg_fish = load_and_validate(
        r#"
users: [alice, bob]
shell:
  enabled: true
  default_shell: fish
  fisher: true
  tide: true
  zoxide: false
  direnv: true
  aliases: {}
"#,
    )
    .expect("cfg fish");
    {
        let mut ctx = make_ctx(
            &cfg_fish,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &runner,
            Some(&forge),
            &users,
            ModuleFlags::default(),
            None,
            Some(sys_root.clone()),
        );
        assert_eq!(
            apply_with_fisher_url(&mut ctx, &fisher_url).expect("fish apply"),
            ModuleOutcome::Ok
        );
    }
    assert!(inv.shell.managed);
    assert!(inv.shell.installed_packages.contains("direnv"));
    assert!(!inv.shell.installed_packages.contains("fish"));
    assert_eq!(
        inv.shell.accounts["alice"].original_shell.as_deref(),
        Some("/bin/bash")
    );
    assert!(inv.shell.accounts["alice"].fisher_installed);
    assert!(inv.shell.accounts["alice"].tide_installed);
    assert!(alice_home
        .join(".config/fish/conf.d/90-vm-init.fish")
        .is_file());

    // 2. Flip tide=false, direnv=false -> forward inspect/plan/verify flag pending removal; apply removes tide & direnv.
    let cfg_no_tide_direnv = load_and_validate(
        r#"
users: [alice, bob]
shell:
  enabled: true
  default_shell: fish
  fisher: true
  tide: false
  zoxide: false
  direnv: false
  aliases: {}
"#,
    )
    .expect("cfg no tide direnv");
    {
        let mut rec_ro = Reconciler::new(
            layout.state_dir.clone(),
            ReconcileOptions {
                readonly: true,
                ..ReconcileOptions::default()
            },
        );
        let mut ctx_plan = make_ctx(
            &cfg_no_tide_direnv,
            &layout,
            &state,
            &mut rec_ro,
            &mut inv,
            &runner,
            Some(&forge),
            &users,
            ModuleFlags {
                dry_run: true,
                ..ModuleFlags::default()
            },
            None,
            Some(sys_root.clone()),
        );
        ShellModule
            .inspect(&mut ctx_plan)
            .expect("inspect pending suboptions");
        assert!(ctx_plan.reconciler.rows().iter().any(|r| {
            r.state == ResourceState::Pending
                && r.expected == "absent"
                && r.resource.contains("tide")
        }));
        assert!(ctx_plan.reconciler.rows().iter().any(|r| {
            r.state == ResourceState::Pending
                && r.expected == "absent"
                && r.resource.contains("direnv")
        }));
        let plan = ShellModule.plan(&mut ctx_plan).expect("plan");
        assert!(plan
            .iter()
            .any(|l| l.contains("- Remove") && l.contains("Tide")));
        assert!(plan
            .iter()
            .any(|l| l.contains("- Remove") && l.contains("direnv")));
        assert!(!ShellModule.verify(&mut ctx_plan).expect("verify fails"));
    }
    {
        let mut ctx = make_ctx(
            &cfg_no_tide_direnv,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &runner,
            Some(&forge),
            &users,
            ModuleFlags::default(),
            None,
            Some(sys_root.clone()),
        );
        assert_eq!(
            apply_with_fisher_url(&mut ctx, &fisher_url).expect("apply remove tide & direnv"),
            ModuleOutcome::Ok
        );
    }
    assert!(!inv.shell.accounts["alice"].tide_installed);
    assert!(inv.shell.accounts["alice"].fisher_installed);
    assert!(!inv.shell.installed_packages.contains("direnv"));
    assert!(!installed_pkgs.lock().expect("pkgs").contains("direnv"));
    assert!(removed_plugins
        .lock()
        .expect("rm")
        .contains(&("alice".to_string(), "tide".to_string())));

    // 3. Re-enabling/re-applying preserves original_shell == Some("/bin/bash") even though alice is now on /usr/bin/fish.
    assert_eq!(
        inv.shell.accounts["alice"].original_shell.as_deref(),
        Some("/bin/bash")
    );

    // 4. Switch fish -> bash and drop bob (config.users=[alice], cli_users_explicit=false).
    // First confirm cli_users_explicit=true does NOT drop bob.
    let cfg_bash_alice = load_and_validate(
        r#"
users: [alice]
shell:
  enabled: true
  default_shell: bash
  fisher: false
  tide: false
  zoxide: false
  direnv: false
  aliases: {}
"#,
    )
    .expect("cfg bash alice");
    let alice_only = [alice.clone()];
    {
        let mut ctx_cli = make_ctx(
            &cfg_bash_alice,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &runner,
            Some(&forge),
            &alice_only,
            ModuleFlags {
                cli_users_explicit: true,
                ..ModuleFlags::default()
            },
            None,
            Some(sys_root.clone()),
        );
        assert_eq!(
            apply_with_fisher_url(&mut ctx_cli, &fisher_url).expect("switch with cli explicit"),
            ModuleOutcome::Ok
        );
    }
    assert!(
        inv.shell.accounts.contains_key("bob"),
        "cli_users_explicit must not drop bob"
    );
    assert!(
        !alice_home
            .join(".config/fish/conf.d/90-vm-init.fish")
            .exists(),
        "switching fish->bash must remove 90-vm-init.fish"
    );
    assert!(alice_home.join(".config/vm-init/bash.sh").is_file());
    let alice_bashrc = fs::read_to_string(alice_home.join(".bashrc")).expect("read alice bashrc");
    assert!(alice_bashrc.contains("export USER_KEEP=1"));
    assert!(alice_bashrc.contains("# vm-init"));
    assert!(!inv.shell.accounts["alice"].fisher_installed);

    // Now drop bob without cli_users_explicit.
    {
        let mut ctx_drop = make_ctx(
            &cfg_bash_alice,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &runner,
            Some(&forge),
            &alice_only,
            ModuleFlags::default(),
            None,
            Some(sys_root.clone()),
        );
        assert_eq!(
            apply_with_fisher_url(&mut ctx_drop, &fisher_url).expect("drop bob"),
            ModuleOutcome::Ok
        );
    }
    assert!(!inv.shell.accounts.contains_key("bob"));
    assert!(!bob_home
        .join(".config/fish/conf.d/90-vm-init.fish")
        .exists());
    assert_eq!(bob_shell.lock().expect("sh").as_str(), "/bin/bash");

    // 5. Whole-module remove -> removes bash.sh, strips ONLY `# vm-init` line from .bashrc,
    // restores chsh /bin/bash, removes tracked shell packages, clears baseline; verify_absent returns true.
    let cfg_off = load_and_validate("shell:\n  enabled: false\n").expect("cfg off");
    inv.shell.installed_packages.insert("direnv".to_string());
    installed_pkgs
        .lock()
        .expect("pkgs")
        .insert("direnv".to_string());
    let alice_key = format!(
        "shell.account.{}",
        sha256_hex(format!("alice:1000:{alice_home_s}").as_bytes())
    );
    {
        let mut ctx_rm = make_ctx(
            &cfg_off,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &runner,
            Some(&forge),
            &alice_only,
            ModuleFlags::default(),
            None,
            Some(sys_root.clone()),
        );
        assert_eq!(
            ShellModule.remove(&mut ctx_rm).expect("shell remove"),
            ModuleOutcome::Ok
        );
        assert!(ShellModule
            .verify_absent(&mut ctx_rm)
            .expect("verify_absent"));
    }
    assert!(!alice_home.join(".config/vm-init/bash.sh").exists());
    let stripped_bashrc = fs::read_to_string(alice_home.join(".bashrc")).expect("read stripped");
    assert_eq!(stripped_bashrc, "export USER_KEEP=1\n");
    assert_eq!(alice_shell.lock().expect("sh").as_str(), "/bin/bash");
    assert!(!installed_pkgs.lock().expect("pkgs").contains("direnv"));
    assert!(!rec.baseline_path(&alice_key).expect("alice key").exists());
    assert!(!inv.shell.managed);
    assert!(inv.shell.accounts.is_empty());
    assert!(inv.shell.installed_packages.is_empty());
}

#[test]
fn shell_remove_refuses_symlinks_and_skips_deleted_os_users() {
    let tmp = tempdir().expect("tempdir");
    let sys_root = tmp.path().join("sys");
    write_fake_shell(&sys_root, "fish");
    write_fake_shell(&sys_root, "bash");

    let target_hosts = tmp.path().join("etc_hosts");
    fs::write(&target_hosts, b"127.0.0.1 localhost\n").expect("write hosts");

    // Case 1: symlink at 90-vm-init.fish pointing to target_hosts
    let sym1_home = tmp.path().join("home/sym1");
    let sym1_confd = sym1_home.join(".config/fish/conf.d");
    fs::create_dir_all(&sym1_confd).expect("mkdir conf.d");
    let sym1_file = sym1_confd.join("90-vm-init.fish");
    std::os::unix::fs::symlink(&target_hosts, &sym1_file).expect("symlink fish file");

    // Case 2: symlink at ~/.bashrc pointing to target_hosts
    let sym2_home = tmp.path().join("home/sym2");
    let sym2_bash_file = sym2_home.join(".config/vm-init/bash.sh");
    fs::create_dir_all(sym2_bash_file.parent().expect("parent")).expect("mkdir vm-init");
    fs::write(&sym2_bash_file, b"# managed\n").expect("write bash.sh");
    let sym2_bashrc = sym2_home.join(".bashrc");
    std::os::unix::fs::symlink(&target_hosts, &sym2_bashrc).expect("symlink bashrc");

    // Case 3: valid account alice + deleted OS user "deleted_user"
    let alice_home = tmp.path().join("home/alice");
    let alice_fish = alice_home.join(".config/fish/conf.d/90-vm-init.fish");
    fs::create_dir_all(alice_fish.parent().expect("parent")).expect("mkdir alice fish");
    let fish_content = "# Managed by vm-init. Edit aliases and integrations in vm-init.yml.\nfish_add_path -g /usr/local/bin\n";
    fs::write(&alice_fish, fish_content).expect("write alice fish");

    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_dir.join("state"));
    let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());

    let sym1_home_s = sym1_home.to_string_lossy().into_owned();
    let sym2_home_s = sym2_home.to_string_lossy().into_owned();
    let alice_home_s = alice_home.to_string_lossy().into_owned();
    let sym1_home_p = sym1_home_s.clone();
    let sym2_home_p = sym2_home_s.clone();
    let alice_home_p = alice_home_s.clone();
    let alice_shell = Arc::new(Mutex::new("/usr/bin/fish".to_string()));
    let p_alice_sh = alice_shell.clone();
    let r_alice_sh = alice_shell.clone();

    let runner = FakeSystem::new(&["chsh", "getent", "fish", "bash"])
        .with_disk_user_writes()
        .with_probe(move |prog, args| match prog {
            "getent" if args.first() == Some(&"passwd") => match args.get(1).copied() {
                Some("sym1") => ok_out(&format!("sym1:x:1010:1010::{sym1_home_p}:/usr/bin/fish\n")),
                Some("sym2") => ok_out(&format!("sym2:x:1011:1011::{sym2_home_p}:/usr/bin/bash\n")),
                Some("alice") => {
                    let sh = p_alice_sh.lock().expect("sh").clone();
                    ok_out(&format!("alice:x:1000:1000::{alice_home_p}:{sh}\n"))
                }
                _ => fail_out(2, ""), // deleted_user absent
            },
            _ => ok_out(""),
        })
        .with_run(move |prog, args| {
            if prog == "chsh" && args == ["-s", "/bin/bash", "alice"] {
                *r_alice_sh.lock().expect("sh") = "/bin/bash".to_string();
            }
            ok_out("")
        })
        .with_run_as_user(|_, prog, args| {
            if prog == "rm" && args.len() == 3 && args[0] == "-f" && args[1] == "--" {
                let _ = fs::remove_file(args[2]);
            }
            ok_out("")
        });

    let cfg_off = load_and_validate("shell:\n  enabled: false\n").expect("cfg off");

    // 1. Refuse symlinked managed file even with --force.
    let mut inv1 = Inventory::default();
    inv1.shell.managed = true;
    inv1.shell.accounts.insert(
        "sym1".to_string(),
        vm_init::inventory::ManagedShellAccount {
            uid: 1010,
            home: sym1_home_s.clone(),
            original_shell: Some("/bin/bash".to_string()),
            managed_shell: "fish".to_string(),
            managed_files: std::collections::BTreeSet::from([sym1_file
                .to_string_lossy()
                .into_owned()]),
            bashrc_hook: None,
            fisher_installed: false,
            tide_installed: false,
        },
    );
    {
        let mut ctx = make_ctx(
            &cfg_off,
            &layout,
            &state,
            &mut rec,
            &mut inv1,
            &runner,
            None,
            &[],
            ModuleFlags {
                force: true,
                ..ModuleFlags::default()
            },
            None,
            Some(sys_root.clone()),
        );
        let err = ShellModule
            .remove(&mut ctx)
            .expect_err("must refuse symlinked managed file");
        assert!(
            err.to_string().to_lowercase().contains("symlink"),
            "got: {err}"
        );
    }
    assert!(target_hosts.is_file());
    assert_eq!(
        fs::read_to_string(&target_hosts).expect("hosts"),
        "127.0.0.1 localhost\n"
    );
    assert!(fs::symlink_metadata(&sym1_file).is_ok());
    assert!(inv1.shell.accounts.contains_key("sym1"));

    // 2. Refuse symlinked .bashrc even with --force.
    let mut inv2 = Inventory::default();
    inv2.shell.managed = true;
    inv2.shell.accounts.insert(
        "sym2".to_string(),
        vm_init::inventory::ManagedShellAccount {
            uid: 1011,
            home: sym2_home_s.clone(),
            original_shell: Some("/bin/sh".to_string()),
            managed_shell: "bash".to_string(),
            managed_files: std::collections::BTreeSet::from([sym2_bash_file
                .to_string_lossy()
                .into_owned()]),
            bashrc_hook: Some("source 'x' # vm-init".to_string()),
            fisher_installed: false,
            tide_installed: false,
        },
    );
    {
        let mut ctx = make_ctx(
            &cfg_off,
            &layout,
            &state,
            &mut rec,
            &mut inv2,
            &runner,
            None,
            &[],
            ModuleFlags {
                force: true,
                ..ModuleFlags::default()
            },
            None,
            Some(sys_root.clone()),
        );
        let err = ShellModule
            .remove(&mut ctx)
            .expect_err("must refuse symlinked bashrc");
        assert!(
            err.to_string().to_lowercase().contains("symlink"),
            "got: {err}"
        );
    }
    assert_eq!(
        fs::read_to_string(&target_hosts).expect("hosts"),
        "127.0.0.1 localhost\n"
    );
    assert!(
        sym2_bash_file.is_file(),
        "must not mutate account when bashrc is a symlink"
    );
    assert!(inv2.shell.accounts.contains_key("sym2"));

    // 3. Deleted OS user "deleted_user" warns and clears inventory/baseline while still removing "alice".
    let deleted_key = format!(
        "shell.account.{}",
        sha256_hex(b"deleted_user:1099:/home/deleted_user")
    );
    let alice_key = format!(
        "shell.account.{}",
        sha256_hex(format!("alice:1000:{alice_home_s}").as_bytes())
    );
    rec.accept(ModuleId::Shell, &deleted_key, None, "{}", "{}", true)
        .expect("seed deleted baseline");
    let alice_spec = format!(
        r#"{{"content":"{}","file":"{}","home":"{}","hook":"","shell":"/usr/bin/fish"}}"#,
        sha256_hex(fish_content.as_bytes()),
        alice_fish.to_string_lossy(),
        alice_home_s
    );
    rec.accept(
        ModuleId::Shell,
        &alice_key,
        None,
        &alice_spec,
        &alice_spec,
        true,
    )
    .expect("seed alice baseline");

    let mut inv3 = Inventory::default();
    inv3.shell.managed = true;
    inv3.shell.accounts.insert(
        "deleted_user".to_string(),
        vm_init::inventory::ManagedShellAccount {
            uid: 1099,
            home: "/home/deleted_user".to_string(),
            original_shell: Some("/bin/bash".to_string()),
            managed_shell: "fish".to_string(),
            managed_files: std::collections::BTreeSet::from([
                "/home/deleted_user/.config/fish/conf.d/90-vm-init.fish".to_string(),
            ]),
            bashrc_hook: None,
            fisher_installed: false,
            tide_installed: false,
        },
    );
    inv3.shell.accounts.insert(
        "alice".to_string(),
        vm_init::inventory::ManagedShellAccount {
            uid: 1000,
            home: alice_home_s.clone(),
            original_shell: Some("/bin/bash".to_string()),
            managed_shell: "fish".to_string(),
            managed_files: std::collections::BTreeSet::from([alice_fish
                .to_string_lossy()
                .into_owned()]),
            bashrc_hook: None,
            fisher_installed: false,
            tide_installed: false,
        },
    );
    {
        let mut ctx = make_ctx(
            &cfg_off,
            &layout,
            &state,
            &mut rec,
            &mut inv3,
            &runner,
            None,
            &[],
            ModuleFlags::default(),
            None,
            Some(sys_root.clone()),
        );
        assert_eq!(
            ShellModule
                .remove(&mut ctx)
                .expect("remove with deleted user"),
            ModuleOutcome::Warned
        );
        assert!(ctx
            .notes
            .iter()
            .any(|n| n.kind == NoteKind::Warning && n.message.contains("deleted_user")));
        assert!(ShellModule.verify_absent(&mut ctx).expect("verify_absent"));
    }
    assert!(!rec.baseline_path(&deleted_key).expect("del key").exists());
    assert!(!rec.baseline_path(&alice_key).expect("alice key").exists());
    assert!(!alice_fish.exists());
    assert_eq!(alice_shell.lock().expect("sh").as_str(), "/bin/bash");
    assert!(inv3.shell.accounts.is_empty());
    assert!(!inv3.shell.managed);
}

#[test]
fn shell_remove_strips_bashrc_preserving_mode_and_decoys_without_bak_and_keeps_pkgs_on_account_failure(
) {
    let tmp = tempdir().expect("tempdir");
    let sys_root = tmp.path().join("sys");
    write_fake_shell(&sys_root, "fish");
    write_fake_shell(&sys_root, "bash");

    // Part A: ~/.bashrc with mode 0600, exact hook line, and decoy lines containing "# vm-init".
    let alice_home = tmp.path().join("home/alice");
    let bash_file = alice_home.join(".config/vm-init/bash.sh");
    fs::create_dir_all(bash_file.parent().expect("parent")).expect("mkdir vm-init");
    let bash_content = "# Managed by vm-init.\n";
    fs::write(&bash_file, bash_content).expect("write bash.sh");
    let hook = format!("source '{}' # vm-init", bash_file.to_string_lossy());
    let decoy1 = format!("# {hook}");
    let decoy2 = format!("{hook} # user note");
    let bashrc = alice_home.join(".bashrc");
    fs::write(
        &bashrc,
        format!("export KEEP=1\n{decoy1}\n{hook}\n{decoy2}\n"),
    )
    .expect("write bashrc");
    fs::set_permissions(&bashrc, fs::Permissions::from_mode(0o600)).expect("chmod 0600");

    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_dir.join("state"));
    let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());

    let alice_home_s = alice_home.to_string_lossy().into_owned();
    let alice_home_p = alice_home_s.clone();
    let alice_key = format!(
        "shell.account.{}",
        sha256_hex(format!("alice:1000:{alice_home_s}").as_bytes())
    );
    let alice_spec = format!(
        r#"{{"content":"{}","file":"{}","home":"{}","hook":"{}","shell":"/usr/bin/bash"}}"#,
        sha256_hex(bash_content.as_bytes()),
        bash_file.to_string_lossy(),
        alice_home_s,
        hook
    );
    rec.accept(
        ModuleId::Shell,
        &alice_key,
        None,
        &alice_spec,
        &alice_spec,
        true,
    )
    .expect("seed alice bash baseline");

    let alice_shell = Arc::new(Mutex::new("/usr/bin/bash".to_string()));
    let p_alice_sh = alice_shell.clone();
    let sym_home = tmp.path().join("home/sym");
    let sym_file = sym_home.join(".config/fish/conf.d/90-vm-init.fish");
    fs::create_dir_all(sym_file.parent().expect("parent")).expect("mkdir sym conf.d");
    let outside = tmp.path().join("outside_keep");
    fs::write(&outside, b"keep").expect("write outside");
    std::os::unix::fs::symlink(&outside, &sym_file).expect("symlink fish file");
    let sym_home_s = sym_home.to_string_lossy().into_owned();
    let sym_home_p = sym_home_s.clone();

    let runner = FakeSystem::new(&["chsh", "getent", "fish", "bash", "apt-get", "dpkg-query"])
        .with_disk_user_writes()
        .with_probe(move |prog, args| match prog {
            "getent" if args.first() == Some(&"passwd") => match args.get(1).copied() {
                Some("alice") => {
                    let sh = p_alice_sh.lock().expect("sh").clone();
                    ok_out(&format!("alice:x:1000:1000::{alice_home_p}:{sh}\n"))
                }
                Some("sym") => ok_out(&format!("sym:x:1010:1010::{sym_home_p}:/usr/bin/fish\n")),
                _ => fail_out(2, ""),
            },
            "dpkg-query" => ok_out("install ok installed"),
            "apt-get" if args.first() == Some(&"-s") => {
                let lines: String = args[2..]
                    .iter()
                    .map(|p| format!("Remv {p} [1.0]\n"))
                    .collect();
                ok_out(&lines)
            }
            _ => ok_out(""),
        })
        .with_run_as_user(|_, prog, args| match (prog, args) {
            ("rm", ["-f", "--", target]) => {
                let _ = fs::remove_file(target);
                ok_out("")
            }
            ("sh", ["-c", script, "_", hook_arg, rc]) => {
                let status = std::process::Command::new("sh")
                    .args(["-c", script, "_", hook_arg, rc])
                    .output()
                    .expect("run real posix strip script");
                Ok(CmdOutput {
                    status: status.status.code().unwrap_or(1),
                    stdout: String::from_utf8_lossy(&status.stdout).into_owned(),
                    stderr: String::from_utf8_lossy(&status.stderr).into_owned(),
                })
            }
            _ => ok_out(""),
        });

    let cfg_off = load_and_validate("shell:\n  enabled: false\n").expect("cfg off");

    // 1. Strip hook from alice's 0600 ~/.bashrc -> preserves mode 0600, keeps decoy lines, no .vm-init.bak.
    let mut inv_a = Inventory::default();
    inv_a.shell.managed = true;
    inv_a.shell.accounts.insert(
        "alice".to_string(),
        vm_init::inventory::ManagedShellAccount {
            uid: 1000,
            home: alice_home_s,
            original_shell: Some("/bin/sh".to_string()),
            managed_shell: "bash".to_string(),
            managed_files: std::collections::BTreeSet::from([bash_file
                .to_string_lossy()
                .into_owned()]),
            bashrc_hook: Some(hook),
            fisher_installed: false,
            tide_installed: false,
        },
    );
    {
        let mut ctx = make_ctx(
            &cfg_off,
            &layout,
            &state,
            &mut rec,
            &mut inv_a,
            &runner,
            None,
            &[],
            ModuleFlags::default(),
            None,
            Some(sys_root.clone()),
        );
        assert_eq!(
            ShellModule.remove(&mut ctx).expect("remove alice"),
            ModuleOutcome::Ok
        );
    }
    assert_eq!(
        fs::read_to_string(&bashrc).expect("read stripped bashrc"),
        format!("export KEEP=1\n{decoy1}\n{decoy2}\n")
    );
    assert_eq!(
        fs::metadata(&bashrc)
            .expect("bashrc meta")
            .permissions()
            .mode()
            & 0o777,
        0o600,
        "stripping hook must preserve 0600 permissions on ~/.bashrc"
    );
    assert!(
        !alice_home.join(".bashrc.vm-init.bak").exists(),
        "stripping hook must not leave ~/.bashrc.vm-init.bak"
    );

    // 2. When an account fails symlink validation, direnv and zoxide must NOT be removed.
    let mut inv_b = Inventory::default();
    inv_b.shell.managed = true;
    inv_b.shell.installed_packages.insert("direnv".to_string());
    inv_b.shell.installed_packages.insert("zoxide".to_string());
    inv_b.shell.accounts.insert(
        "sym".to_string(),
        vm_init::inventory::ManagedShellAccount {
            uid: 1010,
            home: sym_home_s,
            original_shell: Some("/bin/bash".to_string()),
            managed_shell: "fish".to_string(),
            managed_files: std::collections::BTreeSet::from([sym_file
                .to_string_lossy()
                .into_owned()]),
            bashrc_hook: None,
            fisher_installed: false,
            tide_installed: false,
        },
    );
    {
        let mut ctx = make_ctx(
            &cfg_off,
            &layout,
            &state,
            &mut rec,
            &mut inv_b,
            &runner,
            None,
            &[],
            ModuleFlags::default(),
            None,
            Some(sys_root.clone()),
        );
        let err = ShellModule
            .remove(&mut ctx)
            .expect_err("symlink account must fail");
        assert!(err.to_string().to_lowercase().contains("symlink"));
    }
    assert!(inv_b.shell.installed_packages.contains("direnv"));
    assert!(inv_b.shell.installed_packages.contains("zoxide"));
    assert!(inv_b.shell.accounts.contains_key("sym"));
    assert!(
        !runner.recorded().iter().any(|c| c.kind == "run_apt"),
        "direnv/zoxide must not be removed while an account remains configured"
    );

    // 3. When an account drifts (without --force), direnv and zoxide must also be retained.
    let drift_home = tmp.path().join("home/drift");
    let drift_file = drift_home.join(".config/fish/conf.d/90-vm-init.fish");
    fs::create_dir_all(drift_file.parent().expect("parent")).expect("mkdir drift");
    fs::write(&drift_file, b"# modified locally\n").expect("write drifted file");
    let drift_home_s = drift_home.to_string_lossy().into_owned();
    let drift_home_p = drift_home_s.clone();
    let drift_runner = FakeSystem::new(&["chsh", "getent", "fish", "apt-get", "dpkg-query"])
        .with_probe(move |prog, args| match prog {
            "getent" if args == ["passwd", "drift"] => ok_out(&format!(
                "drift:x:1012:1012::{drift_home_p}:/usr/bin/fish\n"
            )),
            "dpkg-query" => ok_out("install ok installed"),
            _ => ok_out(""),
        });
    let mut inv_c = Inventory::default();
    inv_c.shell.managed = true;
    inv_c.shell.installed_packages.insert("direnv".to_string());
    inv_c.shell.installed_packages.insert("zoxide".to_string());
    inv_c.shell.accounts.insert(
        "drift".to_string(),
        vm_init::inventory::ManagedShellAccount {
            uid: 1012,
            home: drift_home_s,
            original_shell: Some("/bin/bash".to_string()),
            managed_shell: "fish".to_string(),
            managed_files: std::collections::BTreeSet::from([drift_file
                .to_string_lossy()
                .into_owned()]),
            bashrc_hook: None,
            fisher_installed: false,
            tide_installed: false,
        },
    );
    {
        let mut ctx = make_ctx(
            &cfg_off,
            &layout,
            &state,
            &mut rec,
            &mut inv_c,
            &drift_runner,
            None,
            &[],
            ModuleFlags::default(),
            None,
            Some(sys_root),
        );
        assert_eq!(
            ShellModule.remove(&mut ctx).expect("drifted account"),
            ModuleOutcome::Drift
        );
        assert!(ctx.notes.iter().any(|n| {
            n.kind == NoteKind::Warning && n.message.contains("shell-installed packages")
        }));
    }
    assert!(inv_c.shell.installed_packages.contains("direnv"));
    assert!(inv_c.shell.installed_packages.contains("zoxide"));
    assert!(!drift_runner.recorded().iter().any(|c| c.kind == "run_apt"));
}

#[test]
fn shell_legacy_account_preserves_none_original_shell_across_apply_and_restores_bash_on_remove() {
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_file.clone());
    let sys_root = tmp.path().join("sys");

    for rel in ["usr/bin/fish", "bin/bash"] {
        let p = sys_root.join(rel);
        fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        fs::write(&p, b"#!/bin/sh\n").expect("write shell stub");
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).expect("chmod shell stub");
    }

    let alice_home = tmp.path().join("home/alice");
    let bob_home = tmp.path().join("home/bob");
    let alice_file = alice_home.join(".config/fish/conf.d/90-vm-init.fish");
    fs::create_dir_all(alice_file.parent().expect("alice fish dir")).expect("mkdir alice");
    fs::create_dir_all(&bob_home).expect("mkdir bob");

    let cfg_on = load_and_validate(
        r#"
shell:
  enabled: true
  default_shell: fish
  fisher: false
  tide: false
"#,
    )
    .expect("cfg on");
    let cfg_off = load_and_validate("shell: { enabled: false }\n").expect("cfg off");

    let alice_home_s = alice_home.to_string_lossy().into_owned();
    let bob_home_s = bob_home.to_string_lossy().into_owned();
    let alice_home_p = alice_home_s.clone();
    let bob_home_p = bob_home_s.clone();
    let runner = FakeSystem::new(&["chsh", "getent", "fish", "dpkg-query"])
        .with_disk_user_writes()
        .with_probe(move |prog, args| match (prog, args) {
            ("getent", ["passwd", "alice"]) => ok_out(&format!(
                "alice:x:1000:1000::{alice_home_p}:/usr/bin/fish\n"
            )),
            ("getent", ["passwd", "bob"]) => {
                ok_out(&format!("bob:x:1001:1001::{bob_home_p}:/usr/bin/fish\n"))
            }
            ("dpkg-query", _) => ok_out("install ok installed"),
            _ => ok_out(""),
        });

    let alice_acct = TargetAccount {
        name: "alice".to_string(),
        uid: 1000,
        gid: 1000,
        home: alice_home.clone(),
        shell: "/usr/bin/fish".to_string(),
    };
    let bob_acct = TargetAccount {
        name: "bob".to_string(),
        uid: 1001,
        gid: 1001,
        home: bob_home.clone(),
        shell: "/usr/bin/fish".to_string(),
    };

    let mut inv = Inventory::default();
    inv.shell.managed = true;
    inv.shell.accounts.insert(
        "alice".to_string(),
        vm_init::inventory::ManagedShellAccount {
            uid: 1000,
            home: alice_home_s,
            original_shell: None,
            managed_shell: "fish".to_string(),
            managed_files: std::collections::BTreeSet::from([alice_file
                .to_string_lossy()
                .into_owned()]),
            bashrc_hook: None,
            fisher_installed: false,
            tide_installed: false,
        },
    );

    let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());

    let target_users = [alice_acct, bob_acct];

    // First apply (Apply branch): alice (legacy, original_shell=None) keeps None;
    // bob (genuinely new account already on fish) records Some("/usr/bin/fish").
    {
        let mut ctx = make_ctx(
            &cfg_on,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &runner,
            None,
            &target_users,
            ModuleFlags::default(),
            None,
            Some(sys_root.clone()),
        );
        assert_eq!(
            ShellModule.apply(&mut ctx).expect("first apply"),
            ModuleOutcome::Ok
        );
    }
    assert!(
        inv.shell.accounts["alice"].original_shell.is_none(),
        "Apply branch must preserve original_shell=None for legacy account"
    );
    assert_eq!(
        inv.shell.accounts["bob"].original_shell.as_deref(),
        Some("/usr/bin/fish"),
        "new account already on fish must preserve Some(\"/usr/bin/fish\")"
    );

    // Second apply (Unchanged branch): alice still keeps original_shell=None.
    {
        let mut ctx = make_ctx(
            &cfg_on,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &runner,
            None,
            &target_users,
            ModuleFlags::default(),
            None,
            Some(sys_root.clone()),
        );
        assert_eq!(
            ShellModule.apply(&mut ctx).expect("second apply"),
            ModuleOutcome::Ok
        );
    }
    assert!(
        inv.shell.accounts["alice"].original_shell.is_none(),
        "Unchanged branch must preserve original_shell=None for legacy account"
    );

    // Remove: alice falls back to /bin/bash while bob keeps /usr/bin/fish.
    let before_remove = runner.recorded().len();
    {
        let mut ctx = make_ctx(
            &cfg_off,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &runner,
            None,
            &[],
            ModuleFlags::default(),
            None,
            Some(sys_root),
        );
        assert_eq!(
            ShellModule.remove(&mut ctx).expect("remove"),
            ModuleOutcome::Ok
        );
    }
    let chsh_calls: Vec<_> = runner.recorded()[before_remove..]
        .iter()
        .filter(|c| c.program == "chsh")
        .cloned()
        .collect();
    assert!(
        chsh_calls
            .iter()
            .any(|c| c.args == ["-s", "/bin/bash", "alice"]),
        "expected chsh -s /bin/bash alice, got: {chsh_calls:?}"
    );
    assert!(
        !chsh_calls.iter().any(|c| c.args.iter().any(|a| a == "bob")),
        "new account bob whose original shell was fish must not be chsh'd: {chsh_calls:?}"
    );
}

#[test]
fn shell_fish_alias_check_accepts_both_space_and_equals_forms_and_surfaces_mismatch() {
    let tmp = tempdir().expect("tempdir");
    let sys_root = tmp.path().join("sys");
    let alice_home = sys_root.join("home/alice");
    fs::create_dir_all(&alice_home).expect("mkdir alice");
    fs::create_dir_all(sys_root.join("usr/bin")).expect("mkdir usr/bin");
    let fake_fish = sys_root.join("usr/bin/fish");
    fs::write(&fake_fish, "#!/bin/sh\nexit 0\n").expect("write fish stub");
    fs::set_permissions(&fake_fish, fs::Permissions::from_mode(0o755)).expect("chmod fish");

    let alice_home_s = alice_home.to_string_lossy().into_owned();
    let alice_home_p = alice_home_s.clone();
    let alice = TargetAccount {
        name: "alice".to_string(),
        uid: 1000,
        gid: 1000,
        home: alice_home.clone(),
        shell: "/usr/bin/fish".to_string(),
    };
    let captured_scripts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_scripts_u = captured_scripts.clone();
    let fail_alias = Arc::new(AtomicBool::new(false));
    let fail_alias_u = fail_alias.clone();

    let runner = FakeSystem::new(&["chsh", "getent", "fish", "lsd", "bat"])
        .with_disk_user_writes()
        .with_probe(move |prog, args| {
            if prog == "getent" && args == ["passwd", "alice"] {
                return ok_out(&format!(
                    "alice:x:1000:1000::{alice_home_p}:/usr/bin/fish\n"
                ));
            }
            if prog == "dpkg-query" {
                return ok_out("install ok installed");
            }
            ok_out("")
        })
        .with_run_as_user(move |_, prog, args| {
            if prog == "fish" && args.first() == Some(&"-c") {
                let script = args[1];
                if script.contains("does not match the configured command") {
                    captured_scripts_u
                        .lock()
                        .expect("scripts")
                        .push(script.to_string());
                    if fail_alias_u.load(Ordering::Acquire) {
                        return fail_out(
                            1,
                            "alice: alias ll does not match the configured command",
                        );
                    }
                }
            }
            ok_out("")
        });

    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_dir.join("state"));
    let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let mut inv = Inventory::default();
    let cfg = load_and_validate(
        r#"
shell:
  enabled: true
  default_shell: fish
  fisher: false
  tide: false
  zoxide: false
  direnv: false
  aliases:
    ll: lsd -ahlF --header --group-dirs first
    cat: bat
"#,
    )
    .expect("valid cfg");
    let users = [alice.clone()];

    // Apply seeds the managed file cleanly and runs the Fish alias check script.
    {
        let mut ctx = make_ctx(
            &cfg,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &runner,
            None,
            &users,
            ModuleFlags::default(),
            None,
            Some(sys_root.clone()),
        );
        assert_eq!(
            ShellModule.apply(&mut ctx).expect("apply"),
            ModuleOutcome::Ok
        );
    }

    let scripts = captured_scripts.lock().expect("scripts");
    let last_script = scripts
        .last()
        .expect("fish alias check script must have run");
    // Must check BOTH `alias -- 'll' 'cmd'` and `alias -- 'll=cmd'` so user config.fish
    // using `alias ll="cmd"` does not false-positive on `--description 'alias ll=...'`.
    assert!(
        last_script.contains("alias -- 'll' 'lsd -ahlF --header --group-dirs first'")
            && last_script.contains("alias -- 'll=lsd -ahlF --header --group-dirs first'"),
        "expected fish alias check to accept both space and equals forms, got:\n{last_script}"
    );
    drop(scripts);

    // When a real alias mismatch happens, verify() must surface the specific alias detail
    // from stderr (not discard it) and inspect() must include it in the drift reason.
    fail_alias.store(true, Ordering::Release);
    let (tx, rx) = unbounded();
    {
        let mut ctx = make_ctx(
            &cfg,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &runner,
            None,
            &users,
            ModuleFlags::default(),
            Some(&tx),
            Some(sys_root.clone()),
        );
        assert!(
            !ShellModule.verify(&mut ctx).expect("verify"),
            "verify must fail when alias mismatches"
        );
    }
    drop(tx);
    let logs: Vec<String> = rx
        .iter()
        .filter_map(|ev| match ev {
            AppEvent::LogLine { message, .. } => Some(message),
            _ => None,
        })
        .collect();
    assert!(
        logs.iter()
            .any(|m| m.contains("alice: alias ll does not match the configured command")),
        "verify must surface specific mismatched alias detail, got: {logs:#?}"
    );

    let mut rec_inspect = Reconciler::new(
        layout.state_dir.clone(),
        ReconcileOptions {
            readonly: true,
            ..ReconcileOptions::default()
        },
    );
    {
        let mut ctx = make_ctx(
            &cfg,
            &layout,
            &state,
            &mut rec_inspect,
            &mut inv,
            &runner,
            None,
            &users,
            ModuleFlags::default(),
            None,
            Some(sys_root),
        );
        ShellModule.inspect(&mut ctx).expect("inspect");
    }
    let alias_entry = rec_inspect
        .rows()
        .iter()
        .find(|e| e.resource.ends_with(".aliases"))
        .expect("expected drifted alias entry");
    assert!(
        alias_entry
            .reason
            .contains("alice: alias ll does not match the configured command"),
        "inspect reason must include specific mismatched alias, got: {:?}",
        alias_entry.reason
    );
}

#[test]
fn shell_drift_emits_safe_file_diff_and_accept_drift_verifies() {
    let tmp = tempdir().expect("tempdir");
    let sys_root = tmp.path().join("sys");
    let alice_home = sys_root.join("home/alice");
    let bob_home = sys_root.join("home/bob");
    fs::create_dir_all(&alice_home).expect("mkdir alice");
    fs::create_dir_all(&bob_home).expect("mkdir bob");
    write_fake_shell(&sys_root, "fish");
    write_fake_shell(&sys_root, "bash");

    let alice_shell = Arc::new(Mutex::new("/usr/bin/fish".to_string()));
    let bob_shell = Arc::new(Mutex::new("/usr/bin/fish".to_string()));
    let fisher_updates = Arc::new(Mutex::new(Vec::<String>::new()));

    let alice_home_s = alice_home.to_string_lossy().into_owned();
    let bob_home_s = bob_home.to_string_lossy().into_owned();
    let alice = TargetAccount {
        name: "alice".to_string(),
        uid: 1000,
        gid: 1000,
        home: alice_home.clone(),
        shell: "/usr/bin/fish".to_string(),
    };
    let bob = TargetAccount {
        name: "bob".to_string(),
        uid: 1001,
        gid: 1001,
        home: bob_home.clone(),
        shell: "/usr/bin/fish".to_string(),
    };
    let users = vec![alice.clone(), bob.clone()];

    let make_runner = || {
        let as_p = alice_shell.clone();
        let bs_p = bob_shell.clone();
        let ah = alice_home_s.clone();
        let bh = bob_home_s.clone();
        let fu = fisher_updates.clone();
        FakeSystem::new(&["chsh", "getent", "fish", "bat"])
            .with_disk_user_writes()
            .with_probe(move |prog, args| {
                if prog == "getent" && args == ["passwd", "alice"] {
                    let sh = as_p.lock().expect("alice shell").clone();
                    return ok_out(&format!("alice:x:1000:1000::{ah}:{sh}\n"));
                }
                if prog == "getent" && args == ["passwd", "bob"] {
                    let sh = bs_p.lock().expect("bob shell").clone();
                    return ok_out(&format!("bob:x:1001:1001::{bh}:{sh}\n"));
                }
                if prog == "dpkg-query" {
                    return ok_out("install ok installed");
                }
                ok_out("")
            })
            .with_run_as_user(move |acct, prog, args| {
                if prog == "fish" && args.first() == Some(&"-c") && args[1] == "fisher update" {
                    fu.lock().expect("fisher updates").push(acct.name.clone());
                }
                ok_out("")
            })
    };

    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_dir.join("state"));
    let cfg = load_and_validate(
        r#"
shell:
  enabled: true
  default_shell: fish
  fisher: true
  tide: false
  zoxide: false
  direnv: false
  aliases:
    cat: bat
"#,
    )
    .expect("cfg");
    let cfg_off = load_and_validate("shell:\n  enabled: false\n").expect("cfg off");
    let mut inv = Inventory::default();

    // Seed clean baselines for both alice and bob.
    {
        let runner = make_runner();
        let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
        let mut ctx = make_ctx(
            &cfg,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &runner,
            None,
            &users,
            ModuleFlags::default(),
            None,
            Some(sys_root.clone()),
        );
        assert_eq!(
            ShellModule.apply(&mut ctx).expect("seed apply"),
            ModuleOutcome::Ok
        );
    }

    // Locally edit alice's 90-vm-init.fish and change alice's login shell.
    let alice_file = alice_home.join(".config/fish/conf.d/90-vm-init.fish");
    let original_alice_file = fs::read_to_string(&alice_file).expect("read alice fish");
    let edited_alice_file = format!("{original_alice_file}# local tweak\n");
    fs::write(&alice_file, &edited_alice_file).expect("write edited alice fish");
    *alice_shell.lock().expect("alice shell") = "/bin/bash".to_string();

    // Inspect emits login_shell DriftField and unified DriftFileDiff.
    let (tx, rx) = unbounded();
    {
        let runner = make_runner();
        let mut rec = Reconciler::new(
            layout.state_dir.clone(),
            ReconcileOptions {
                readonly: true,
                ..ReconcileOptions::default()
            },
        )
        .with_events(tx.clone());
        let mut ctx = make_ctx(
            &cfg,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &runner,
            None,
            &users,
            ModuleFlags::default(),
            Some(&tx),
            Some(sys_root.clone()),
        );
        ShellModule.inspect(&mut ctx).expect("inspect edited");
    }
    drop(tx);
    let diff = rx
        .iter()
        .find_map(|ev| match ev {
            AppEvent::ReconcileDiff {
                key,
                acceptable,
                details,
                ..
            } if key.starts_with("shell.account.") => Some((key, acceptable, details)),
            _ => None,
        })
        .expect("alice shell ReconcileDiff");
    let alice_key = diff.0.clone();
    assert!(diff.1, "enabled shell drift must be acceptable");
    assert!(
        diff.2.fields.iter().any(|f| {
            f.name == "login_shell" && f.expected == "/usr/bin/fish" && f.observed == "/bin/bash"
        }),
        "expected login_shell field diff, got: {:?}",
        diff.2
    );
    assert!(
        diff.2.files.iter().any(|f| {
            f.path.ends_with("90-vm-init.fish")
                && f.hunks.iter().any(|h| {
                    h.lines.iter().any(|l| {
                        matches!(l, vm_init::reconcile::DiffLine::Added(s) if s == "# local tweak")
                    })
                })
        }),
        "expected unified diff with '# local tweak', got: {:?}",
        diff.2
    );

    // Replace 90-vm-init.fish with symlink -> /etc/shadow; must report symlink without dereferencing.
    fs::remove_file(&alice_file).expect("remove alice file");
    std::os::unix::fs::symlink("/etc/shadow", &alice_file).expect("symlink /etc/shadow");
    let (stx, srx) = unbounded();
    {
        let runner = make_runner();
        let mut rec = Reconciler::new(
            layout.state_dir.clone(),
            ReconcileOptions {
                readonly: true,
                ..ReconcileOptions::default()
            },
        )
        .with_events(stx.clone());
        let mut ctx = make_ctx(
            &cfg,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &runner,
            None,
            &users,
            ModuleFlags::default(),
            Some(&stx),
            Some(sys_root.clone()),
        );
        ShellModule.inspect(&mut ctx).expect("inspect symlink");
    }
    drop(stx);
    let sym_diff = srx
        .iter()
        .find_map(|ev| match ev {
            AppEvent::ReconcileDiff { details, .. } => Some(details),
            _ => None,
        })
        .expect("symlink ReconcileDiff");
    assert!(
        sym_diff
            .files
            .iter()
            .any(|f| f.observed_status == "symlink -> /etc/shadow" && f.hunks.is_empty()),
        "expected safe symlink observation without dereferencing, got: {:?}",
        sym_diff
    );

    // Restore edited regular file and apply with accept_drift=true.
    fs::remove_file(&alice_file).expect("remove symlink");
    fs::write(&alice_file, &edited_alice_file).expect("restore edited file");
    fisher_updates.lock().expect("fisher updates").clear();
    inv.shell.accounts.remove("alice");
    let accept_runner = make_runner();
    {
        let mut rec = Reconciler::new(
            layout.state_dir.clone(),
            ReconcileOptions {
                accept_drift: true,
                ..ReconcileOptions::default()
            },
        );
        let mut ctx = make_ctx(
            &cfg,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &accept_runner,
            None,
            &users,
            ModuleFlags {
                accept_drift: true,
                ..ModuleFlags::default()
            },
            None,
            Some(sys_root.clone()),
        );
        assert_eq!(
            ShellModule.apply(&mut ctx).expect("apply accept_drift"),
            ModuleOutcome::Ok
        );
    }
    assert_eq!(
        fs::read_to_string(&alice_file).expect("read preserved"),
        edited_alice_file
    );
    assert!(
        !accept_runner
            .written()
            .iter()
            .any(|(user, _, _)| user == "alice"),
        "must not overwrite alice's managed file on accept_drift"
    );
    assert!(
        !accept_runner
            .recorded()
            .iter()
            .any(|c| c.program == "chsh" && c.args.iter().any(|a| a == "alice")),
        "must not run chsh for alice on accept_drift"
    );
    assert!(inv.shell.accounts.contains_key("alice"));
    assert!(inv.shell.managed);
    {
        let fu = fisher_updates.lock().expect("fisher updates");
        assert!(
            fu.contains(&"alice".to_string()),
            "fisher must still run for accepted user alice: {fu:?}"
        );
        assert!(
            fu.contains(&"bob".to_string()),
            "fisher must still run for bob: {fu:?}"
        );
    }

    // Subsequent apply, inspect, and verify pass cleanly for alice while bob is still verified.
    {
        let runner = make_runner();
        let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
        let mut ctx = make_ctx(
            &cfg,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &runner,
            None,
            &users,
            ModuleFlags::default(),
            None,
            Some(sys_root.clone()),
        );
        assert_eq!(
            ShellModule.apply(&mut ctx).expect("re-apply"),
            ModuleOutcome::Ok
        );
        assert!(ShellModule.verify(&mut ctx).expect("verify accepted"));
    }
    let (vtx, vrx) = unbounded();
    {
        let runner = make_runner();
        let mut rec = Reconciler::new(
            layout.state_dir.clone(),
            ReconcileOptions {
                readonly: true,
                verify: true,
                ..ReconcileOptions::default()
            },
        )
        .with_events(vtx.clone());
        let mut ctx = make_ctx(
            &cfg,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &runner,
            None,
            &users,
            ModuleFlags {
                verify: true,
                ..ModuleFlags::default()
            },
            Some(&vtx),
            Some(sys_root.clone()),
        );
        ShellModule.inspect(&mut ctx).expect("re-inspect");
        assert!(ShellModule.verify(&mut ctx).expect("status verify"));
    }
    drop(vtx);
    assert!(
        !vrx.iter()
            .any(|ev| matches!(ev, AppEvent::ReconcileDiff { .. })),
        "accepted shell drift must stay quiet"
    );

    // Non-accepted user bob is still verified.
    *bob_shell.lock().expect("bob shell") = "/bin/bash".to_string();
    {
        let runner = make_runner();
        let mut rec = Reconciler::new(
            layout.state_dir.clone(),
            ReconcileOptions {
                readonly: true,
                verify: true,
                ..ReconcileOptions::default()
            },
        );
        let mut ctx = make_ctx(
            &cfg,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &runner,
            None,
            &users,
            ModuleFlags {
                verify: true,
                ..ModuleFlags::default()
            },
            None,
            Some(sys_root.clone()),
        );
        ShellModule.inspect(&mut ctx).expect("inspect bob drift");
        assert!(
            !ShellModule
                .verify(&mut ctx)
                .expect("verify must fail for bob"),
            "non-accepted user bob must still fail verify"
        );
    }
    *bob_shell.lock().expect("bob shell") = "/usr/bin/fish".to_string();

    // Further edit to alice's file re-triggers Drift.
    let second_edit = format!("{edited_alice_file}# second edit\n");
    fs::write(&alice_file, &second_edit).expect("write second edit");
    let (dtx, drx) = unbounded();
    {
        let runner = make_runner();
        let mut rec = Reconciler::new(
            layout.state_dir.clone(),
            ReconcileOptions {
                readonly: true,
                ..ReconcileOptions::default()
            },
        )
        .with_events(dtx.clone());
        let mut ctx = make_ctx(
            &cfg,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &runner,
            None,
            &users,
            ModuleFlags::default(),
            Some(&dtx),
            Some(sys_root.clone()),
        );
        ShellModule.inspect(&mut ctx).expect("inspect second edit");
    }
    drop(dtx);
    let re_diff = drx
        .iter()
        .find_map(|ev| match ev {
            AppEvent::ReconcileDiff { key, details, .. } if key == alice_key => Some(details),
            _ => None,
        })
        .expect("further edit must re-trigger ReconcileDiff");
    assert!(
        re_diff.notes.iter().any(|n| n.contains("changed again")),
        "expected note explaining re-drift, got: {:?}",
        re_diff
    );
    assert!(
        re_diff.files.iter().any(|f| {
            f.hunks.iter().any(|h| {
                h.lines.iter().any(
                    |l| matches!(l, vm_init::reconcile::DiffLine::Added(s) if s == "# second edit"),
                )
            })
        }),
        "expected '# second edit' in diff, got: {:?}",
        re_diff
    );

    // Removal drift emits readable details with acceptable=false even under accept_drift=true.
    let (rtx, rrx) = unbounded();
    {
        let runner = make_runner();
        let mut rec = Reconciler::new(
            layout.state_dir.clone(),
            ReconcileOptions {
                readonly: true,
                accept_drift: true,
                ..ReconcileOptions::default()
            },
        )
        .with_events(rtx.clone());
        let mut ctx = make_ctx(
            &cfg_off,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &runner,
            None,
            &[],
            ModuleFlags {
                accept_drift: true,
                ..ModuleFlags::default()
            },
            Some(&rtx),
            Some(sys_root),
        );
        ShellModule
            .inspect_remove(&mut ctx)
            .expect("inspect_remove");
    }
    drop(rtx);
    let rm_diff = rrx
        .iter()
        .find_map(|ev| match ev {
            AppEvent::ReconcileDiff {
                key,
                acceptable,
                details,
                ..
            } if key == alice_key => Some((acceptable, details)),
            _ => None,
        })
        .expect("alice removal ReconcileDiff");
    assert!(!rm_diff.0, "shell removal drift must not be acceptable");
    assert!(
        rm_diff.1.files.iter().any(|f| {
            f.expected_status == "absent"
                && f.hunks.iter().any(|h| {
                    h.lines.iter().any(|l| {
                        matches!(l, vm_init::reconcile::DiffLine::Added(s) if s == "# second edit")
                    })
                })
        }),
        "expected removal file diff with '# second edit', got: {:?}",
        rm_diff.1
    );
}
