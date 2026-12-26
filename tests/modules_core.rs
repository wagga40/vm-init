use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use crossbeam_channel::unbounded;
use sha2::{Digest, Sha256};
use tempfile::tempdir;

use vm_init::config::accounts::TargetAccount;
use vm_init::config::{load_and_validate, Config, ModuleId};
use vm_init::events::{AppEvent, LogLevel, NoteKind};
use vm_init::inventory::Inventory;
use vm_init::layout::Layout;
use vm_init::modules::{
    apt_remove_packages, blocked_reason, parse_apt_simulated_removals, protected_apt_packages,
    registry, ModuleCtx, ModuleFlags, ModuleOutcome,
};
use vm_init::reconcile::{CmdExec, CmdOutput, ReconcileOptions, Reconciler, ResourceState};
use vm_init::runtime::{CommandRunner, RuntimeError};
use vm_init::state::StateStore;

#[derive(Debug, Clone)]
struct Call {
    kind: String,
    program: String,
    args: Vec<String>,
}

type ProbeFn = Box<dyn Fn(&str, &[&str]) -> Result<CmdOutput, RuntimeError>>;
type RunFn = Box<dyn Fn(&str, &[&str]) -> Result<CmdOutput, RuntimeError>>;
type StatusFn = Box<dyn Fn(&str, &[&str]) -> i32>;
type AptFn = Box<dyn Fn(&[&str]) -> Result<CmdOutput, RuntimeError>>;
type DownloadFn = Box<dyn Fn(&str, &Path) -> Result<(), vm_init::reconcile::ReconcileError>>;

struct FakeSystem {
    installed: Vec<String>,
    arch: String,
    calls: RefCell<Vec<Call>>,
    probe_fn: ProbeFn,
    run_fn: RunFn,
    status_fn: StatusFn,
    apt_fn: AptFn,
    download_fn: DownloadFn,
}

impl FakeSystem {
    fn new(installed: &[&str]) -> Self {
        Self {
            installed: installed.iter().map(|s| (*s).to_string()).collect(),
            arch: "amd64".to_string(),
            calls: RefCell::new(Vec::new()),
            probe_fn: Box::new(|_, _| {
                Ok(CmdOutput {
                    status: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                })
            }),
            run_fn: Box::new(|_, _| {
                Ok(CmdOutput {
                    status: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                })
            }),
            status_fn: Box::new(|_, _| 0),
            apt_fn: Box::new(|_| {
                Ok(CmdOutput {
                    status: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                })
            }),
            download_fn: Box::new(|url, _| {
                Err(vm_init::reconcile::ReconcileError::CommandFailed {
                    command: format!("download {url}"),
                    message: "no handler configured".to_string(),
                })
            }),
        }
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

    fn with_status(mut self, f: impl Fn(&str, &[&str]) -> i32 + 'static) -> Self {
        self.status_fn = Box::new(f);
        self
    }

    fn with_apt(
        mut self,
        f: impl Fn(&[&str]) -> Result<CmdOutput, RuntimeError> + 'static,
    ) -> Self {
        self.apt_fn = Box::new(f);
        self
    }

    fn with_download(
        mut self,
        f: impl Fn(&str, &Path) -> Result<(), vm_init::reconcile::ReconcileError> + 'static,
    ) -> Self {
        self.download_fn = Box::new(f);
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
}

impl CmdExec for FakeSystem {
    fn run_capture(
        &self,
        program: &str,
        args: &[&str],
    ) -> Result<CmdOutput, vm_init::reconcile::ReconcileError> {
        self.probe(program, args).map_err(Into::into)
    }

    fn run_status(
        &self,
        program: &str,
        args: &[&str],
    ) -> Result<i32, vm_init::reconcile::ReconcileError> {
        self.record("status", program, args);
        Ok((self.status_fn)(program, args))
    }

    fn is_installed(&self, program: &str) -> bool {
        self.installed.iter().any(|p| p == program)
    }

    fn download_file(
        &self,
        url: &str,
        dest: &Path,
    ) -> Result<(), vm_init::reconcile::ReconcileError> {
        self.record("download", url, &[&dest.to_string_lossy()]);
        (self.download_fn)(url, dest)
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
        _content: &[u8],
    ) -> Result<(), RuntimeError> {
        self.record("write_user_file", &account.name, &[&dest.to_string_lossy()]);
        Ok(())
    }

    fn run_as_user(
        &self,
        account: &TargetAccount,
        program: &str,
        args: &[&str],
    ) -> Result<CmdOutput, RuntimeError> {
        self.record(&format!("run_as_user:{}", account.name), program, args);
        (self.run_fn)(program, args)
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

fn test_layout(root: &Path) -> Layout {
    Layout::new(
        root.join("opt/vm-init"),
        root.join("usr/local/bin"),
        false,
        None,
    )
}

fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    hex::encode(h.finalize())
}

#[allow(clippy::too_many_arguments)]
fn make_ctx<'a>(
    config: &'a Config,
    layout: &'a Layout,
    state: &'a StateStore,
    reconciler: &'a mut Reconciler,
    inventory: &'a mut Inventory,
    runner: &'a dyn CommandRunner,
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
        None,
        target_users,
        flags,
        events,
        system_root,
    )
}

fn module_by_id(id: ModuleId) -> Box<dyn vm_init::modules::Module> {
    registry()
        .into_iter()
        .find(|m| m.id() == id)
        .expect("module should be registered")
}

#[test]
fn registry_contains_implemented_modules_in_canonical_order() {
    let ids: Vec<ModuleId> = registry().into_iter().map(|m| m.id()).collect();
    assert_eq!(
        ids,
        vec![
            ModuleId::Apt,
            ModuleId::Ufw,
            ModuleId::Fail2ban,
            ModuleId::Kernel,
            ModuleId::Dns,
            ModuleId::Docker,
            ModuleId::Python,
            ModuleId::GithubTools,
            ModuleId::GithubReleases,
            ModuleId::Yazi,
            ModuleId::Shell,
        ]
    );
}

#[test]
fn apt_partitions_unavailable_packages_and_tracks_installed_upgraded_current() {
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_file.clone());
    let config = load_and_validate(
        r#"
apt:
  enabled: true
  packages:
    core: [curl, git]
    extra: [jq, curl, ghostpkg, virtpkg]
"#,
    )
    .expect("config");

    // Use Rc<RefCell<...>> so apt install actually mutates dpkg-query results.
    let v_state = std::rc::Rc::new(RefCell::new(BTreeMap::from([
        ("git".to_string(), "2.34.0".to_string()),
        ("jq".to_string(), "1.6".to_string()),
    ])));
    let v_probe = v_state.clone();
    let v_apt = v_state.clone();
    let sys = FakeSystem::new(&["apt-get", "dpkg-query", "apt-cache"])
        .with_probe(move |prog, args| match prog {
            "apt-cache" if args.first() == Some(&"policy") => ok_out(
                "\
curl:
  Candidate: 8.5.0
ghostpkg:
  Candidate: (none)
git:
  Candidate: 2.43.0
jq:
  Candidate: 1.6
virtpkg:
  Candidate: (none)
",
            ),
            "apt-cache" if args.first() == Some(&"showpkg") => {
                if args.last() == Some(&"virtpkg") {
                    ok_out("Package: virtpkg\nReverse Provides:\nreal-provider 1.0\n")
                } else {
                    ok_out("Package: ghostpkg\nReverse Provides:\n")
                }
            }
            "dpkg-query" => {
                let pkg = args.last().copied().unwrap_or("");
                let fmt = args.get(1).copied().unwrap_or("");
                if let Some(v) = v_probe.borrow().get(pkg) {
                    if fmt.contains("Version") {
                        ok_out(&format!("install ok installed\t{v}\n"))
                    } else {
                        ok_out("install ok installed")
                    }
                } else {
                    fail_out(1, "not installed")
                }
            }
            _ => ok_out(""),
        })
        .with_apt(move |args| {
            if args.first() == Some(&"install") {
                assert!(!args.contains(&"ghostpkg"));
                assert!(args.contains(&"virtpkg"));
                let mut m = v_apt.borrow_mut();
                m.insert("curl".to_string(), "8.5.0".to_string());
                m.insert("virtpkg".to_string(), "1.0".to_string());
                m.insert("git".to_string(), "2.43.0".to_string());
            }
            ok_out("")
        });

    let mut reconciler = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let mut inv = Inventory::default();
    let (tx, _rx) = unbounded();
    let mut ctx = make_ctx(
        &config,
        &layout,
        &state,
        &mut reconciler,
        &mut inv,
        &sys,
        &[],
        ModuleFlags::default(),
        Some(&tx),
        Some(tmp.path().to_path_buf()),
    );

    let apt_mod = module_by_id(ModuleId::Apt);
    let outcome = apt_mod.apply(&mut ctx).expect("apt apply");
    assert_eq!(outcome, ModuleOutcome::Warned);
    assert_eq!(ctx.tally.installed, 2); // curl, virtpkg
    assert_eq!(ctx.tally.upgraded, 1); // git
    assert_eq!(ctx.tally.current, 1); // jq
    assert!(ctx
        .notes
        .iter()
        .any(|n| n.kind == NoteKind::Warning && n.message.contains("ghostpkg")));

    // Verify ignores ghostpkg (unavailable) and passes because curl/git/jq/virtpkg are installed.
    assert!(apt_mod.verify(&mut ctx).expect("apt verify"));

    // --no-upgrade skips apt-get update and installs only missing packages.
    v_state.borrow_mut().remove("curl");
    let no_upg_sys = FakeSystem::new(&["apt-get", "dpkg-query", "apt-cache"])
        .with_probe(move |prog, args| match prog {
            "apt-cache" if args.first() == Some(&"policy") => {
                ok_out("curl:\n  Candidate: 8.5.0\ngit:\n  Candidate: 2.43.0\njq:\n  Candidate: 1.6\nghostpkg:\n  Candidate: (none)\nvirtpkg:\n  Candidate: (none)\n")
            }
            "apt-cache" if args.first() == Some(&"showpkg") => {
                if args.last() == Some(&"virtpkg") {
                    ok_out("Reverse Provides:\nreal-provider 1.0\n")
                } else {
                    ok_out("Reverse Provides:\n")
                }
            }
            "dpkg-query" => {
                let pkg = args.last().copied().unwrap_or("");
                if let Some(v) = v_state.borrow().get(pkg) {
                    ok_out(&format!("install ok installed\t{v}\n"))
                } else {
                    fail_out(1, "not installed")
                }
            }
            _ => ok_out(""),
        });
    let mut reconciler2 = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let mut ctx2 = make_ctx(
        &config,
        &layout,
        &state,
        &mut reconciler2,
        &mut inv,
        &no_upg_sys,
        &[],
        ModuleFlags {
            no_upgrade: true,
            ..ModuleFlags::default()
        },
        None,
        Some(tmp.path().to_path_buf()),
    );
    let _ = apt_mod.apply(&mut ctx2).expect("apt no-upgrade");
    let apt_calls: Vec<_> = no_upg_sys
        .recorded()
        .into_iter()
        .filter(|c| c.kind == "run_apt")
        .collect();
    assert_eq!(apt_calls.len(), 1);
    assert_eq!(apt_calls[0].args, vec!["install", "-y", "-q", "curl"]);

    // --force passes --reinstall.
    let mut reconciler3 = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let force_sys = FakeSystem::new(&["apt-get", "dpkg-query", "apt-cache"]).with_probe(
        |prog, args| match prog {
            "apt-cache" if args.first() == Some(&"policy") => {
                ok_out("curl:\n  Candidate: 8.5.0\ngit:\n  Candidate: 2.43.0\njq:\n  Candidate: 1.6\nghostpkg:\n  Candidate: (none)\nvirtpkg:\n  Candidate: (none)\n")
            }
            "apt-cache" if args.first() == Some(&"showpkg") => ok_out("Reverse Provides:\n"),
            "dpkg-query" => ok_out("install ok installed\t1.0\n"),
            _ => ok_out(""),
        },
    );
    let mut ctx3 = make_ctx(
        &config,
        &layout,
        &state,
        &mut reconciler3,
        &mut inv,
        &force_sys,
        &[],
        ModuleFlags {
            force: true,
            ..ModuleFlags::default()
        },
        None,
        Some(tmp.path().to_path_buf()),
    );
    let _ = apt_mod.apply(&mut ctx3).expect("apt force");
    let force_apt: Vec<_> = force_sys
        .recorded()
        .into_iter()
        .filter(|c| c.kind == "run_apt")
        .collect();
    assert!(force_apt
        .iter()
        .any(|c| c.args.first().map(String::as_str) == Some("update")));
    assert!(force_apt
        .iter()
        .any(|c| c.args.contains(&"--reinstall".to_string())));
}

#[test]
fn kernel_adds_removes_mitigations_off_backs_up_grub_once_and_detects_pending_reboot() {
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_file.clone());
    let grub_path = tmp.path().join("etc/default/grub");
    let cmdline_path = tmp.path().join("proc/cmdline");
    fs::create_dir_all(grub_path.parent().expect("grub parent")).expect("mkdir");
    fs::create_dir_all(cmdline_path.parent().expect("cmdline parent")).expect("mkdir");

    let original_grub = "GRUB_TIMEOUT=5\nGRUB_CMDLINE_LINUX_DEFAULT=\"quiet splash\"\n";
    fs::write(&grub_path, original_grub).expect("write grub");
    fs::write(&cmdline_path, "BOOT_IMAGE=/vmlinuz quiet splash\n").expect("write cmdline");

    let sys = FakeSystem::new(&["update-grub"]);
    let cfg_on =
        load_and_validate("kernel:\n  enabled: true\n  mitigations_off: true\n").expect("cfg");
    let mut reconciler = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let mut inv = Inventory::default();
    let kernel_mod = module_by_id(ModuleId::Kernel);

    {
        let mut ctx = make_ctx(
            &cfg_on,
            &layout,
            &state,
            &mut reconciler,
            &mut inv,
            &sys,
            &[],
            ModuleFlags::default(),
            None,
            Some(tmp.path().to_path_buf()),
        );
        let outcome = kernel_mod.apply(&mut ctx).expect("kernel apply on");
        assert_eq!(outcome, ModuleOutcome::NeedsAction);
        assert!(ctx
            .notes
            .iter()
            .any(|n| { n.kind == NoteKind::Action && n.summary.contains("reboot required") }));
    }

    let updated = fs::read_to_string(&grub_path).expect("read grub");
    assert!(updated.contains("GRUB_CMDLINE_LINUX_DEFAULT=\"quiet splash mitigations=off\""));
    let backup_path = PathBuf::from(format!("{}.vm-init.bak", grub_path.display()));
    assert_eq!(
        fs::read_to_string(&backup_path).expect("read bak"),
        original_grub
    );
    assert!(sys.recorded().iter().any(|c| c.program == "update-grub"));

    // Verify detects running kernel disagrees with grub and emits reboot required action note.
    {
        let mut ctx = make_ctx(
            &cfg_on,
            &layout,
            &state,
            &mut reconciler,
            &mut inv,
            &sys,
            &[],
            ModuleFlags {
                verify: true,
                ..ModuleFlags::default()
            },
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert!(kernel_mod.verify(&mut ctx).expect("kernel verify"));
        assert!(ctx
            .notes
            .iter()
            .any(|n| { n.kind == NoteKind::Action && n.summary.contains("reboot required") }));
    }

    // Now disable mitigations_off: removes parameter and does NOT overwrite original backup.
    let cfg_off =
        load_and_validate("kernel:\n  enabled: true\n  mitigations_off: false\n").expect("cfg");
    {
        let mut ctx = make_ctx(
            &cfg_off,
            &layout,
            &state,
            &mut reconciler,
            &mut inv,
            &sys,
            &[],
            ModuleFlags::default(),
            None,
            Some(tmp.path().to_path_buf()),
        );
        let outcome = kernel_mod.apply(&mut ctx).expect("kernel apply off");
        assert_eq!(outcome, ModuleOutcome::NeedsAction);
    }
    let reverted = fs::read_to_string(&grub_path).expect("read reverted grub");
    assert!(reverted.contains("GRUB_CMDLINE_LINUX_DEFAULT=\"quiet splash\""));
    assert!(!reverted.contains("mitigations=off"));
    assert_eq!(
        fs::read_to_string(&backup_path).expect("read bak"),
        original_grub
    );

    // Embedded double quotes in GRUB_CMDLINE_LINUX_DEFAULT must be rejected cleanly.
    let bad_tmp = tempdir().expect("bad tmp");
    let bad_layout = test_layout(bad_tmp.path());
    let bad_state = StateStore::open(bad_layout.state_file.clone());
    let bad_grub = bad_tmp.path().join("etc/default/grub");
    fs::create_dir_all(bad_grub.parent().expect("parent")).expect("mkdir");
    fs::write(
        &bad_grub,
        "GRUB_CMDLINE_LINUX_DEFAULT=\"quiet \"bad\" splash\"\n",
    )
    .expect("write");
    let mut bad_rec = Reconciler::new(bad_layout.state_dir.clone(), ReconcileOptions::default());
    let mut bad_inv = Inventory::default();
    let mut bad_ctx = make_ctx(
        &cfg_on,
        &bad_layout,
        &bad_state,
        &mut bad_rec,
        &mut bad_inv,
        &sys,
        &[],
        ModuleFlags::default(),
        None,
        Some(bad_tmp.path().to_path_buf()),
    );
    let err = kernel_mod
        .apply(&mut bad_ctx)
        .expect_err("double quotes must be rejected");
    assert!(
        err.to_string().contains("double quotes"),
        "unexpected error: {err}"
    );
    assert!(!PathBuf::from(format!("{}.vm-init.bak", bad_grub.display())).exists());

    // Pending journal crash recovery runs update-grub even when grub already matches config.
    let pending_sys = FakeSystem::new(&["update-grub"]);
    reconciler
        .begin("kernel.mitigations_off", "false", "true")
        .expect("write pending journal");
    {
        let mut ctx = make_ctx(
            &cfg_off,
            &layout,
            &state,
            &mut reconciler,
            &mut inv,
            &pending_sys,
            &[],
            ModuleFlags::default(),
            None,
            Some(tmp.path().to_path_buf()),
        );
        let outcome = kernel_mod.apply(&mut ctx).expect("kernel pending recovery");
        assert_eq!(outcome, ModuleOutcome::Ok);
    }
    assert!(pending_sys
        .recorded()
        .iter()
        .any(|c| c.program == "update-grub"));
    assert!(!reconciler
        .pending_path("kernel.mitigations_off")
        .expect("pending path")
        .exists());
}

#[test]
fn docker_reconciles_repo_service_and_per_user_group_excluding_root() {
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_file.clone());
    let config = load_and_validate("docker:\n  enabled: true\n").expect("cfg");

    let root_user = TargetAccount {
        name: "root".to_string(),
        uid: 0,
        gid: 0,
        home: PathBuf::from("/root"),
        shell: "/bin/bash".to_string(),
    };
    let alice = TargetAccount {
        name: "alice".to_string(),
        uid: 1000,
        gid: 1000,
        home: PathBuf::from("/home/alice"),
        shell: "/bin/bash".to_string(),
    };
    let bob = TargetAccount {
        name: "bob".to_string(),
        uid: 1001,
        gid: 1001,
        home: PathBuf::from("/home/bob"),
        shell: "/bin/bash".to_string(),
    };
    let users = vec![root_user, alice.clone(), bob.clone()];

    let alice_in_docker = std::rc::Rc::new(RefCell::new(false));
    let bob_in_docker = std::rc::Rc::new(RefCell::new(false));
    let docker_active = std::rc::Rc::new(RefCell::new(false));
    let docker_enabled = std::rc::Rc::new(RefCell::new(false));

    let a_probe = alice_in_docker.clone();
    let b_probe = bob_in_docker.clone();
    let en_probe = docker_enabled.clone();
    let a_run = alice_in_docker.clone();
    let b_run = bob_in_docker.clone();
    let act_status = docker_active.clone();
    let en_status = docker_enabled.clone();

    let sys = FakeSystem::new(&["apt-get", "dpkg", "systemctl", "gpg", "docker"])
        .with_probe(move |prog, args| match (prog, args.first().copied()) {
            ("lsb_release", Some("-cs")) => ok_out("noble\n"),
            ("dpkg-query", _) => ok_out("install ok installed\t27.0.0\n"),
            ("id", Some("-nG")) => {
                let user = args.get(1).copied().unwrap_or("");
                if user == "alice" && *a_probe.borrow() {
                    ok_out("alice docker\n")
                } else if user == "bob" && *b_probe.borrow() {
                    ok_out("bob docker\n")
                } else {
                    ok_out(&format!("{user}\n"))
                }
            }
            ("systemctl", Some("is-enabled")) => {
                if *en_probe.borrow() {
                    ok_out("enabled\n")
                } else {
                    ok_out("disabled\n")
                }
            }
            _ => ok_out(""),
        })
        .with_run(move |prog, args| match (prog, args) {
            ("usermod", ["-aG", "docker", user]) => {
                if *user == "alice" {
                    *a_run.borrow_mut() = true;
                } else if *user == "bob" {
                    *b_run.borrow_mut() = true;
                }
                ok_out("")
            }
            _ => ok_out(""),
        })
        .with_status(move |prog, args| match (prog, args) {
            ("systemctl", ["enable", "docker"]) => {
                *en_status.borrow_mut() = true;
                0
            }
            ("systemctl", ["start", "docker"]) => {
                *act_status.borrow_mut() = true;
                0
            }
            ("systemctl", ["is-active", "--quiet", "docker"]) => {
                if *act_status.borrow() {
                    0
                } else {
                    3
                }
            }
            ("systemctl", ["is-enabled", "--quiet", "docker"]) => {
                if *en_status.borrow() {
                    0
                } else {
                    1
                }
            }
            _ => 0,
        })
        .with_download(|url, dest| {
            assert_eq!(url, "https://download.docker.com/linux/ubuntu/gpg");
            fs::write(dest, b"FAKE-DOCKER-BINARY-GPG-KEY").expect("write key");
            Ok(())
        });

    let docker_mod = module_by_id(ModuleId::Docker);
    let mut reconciler = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let mut inv = Inventory::default();
    {
        let mut ctx = make_ctx(
            &config,
            &layout,
            &state,
            &mut reconciler,
            &mut inv,
            &sys,
            &users,
            ModuleFlags::default(),
            None,
            Some(tmp.path().to_path_buf()),
        );
        let outcome = docker_mod.apply(&mut ctx).expect("docker apply");
        assert_eq!(outcome, ModuleOutcome::Ok);
        assert!(ctx
            .notes
            .iter()
            .any(|n| n.kind == NoteKind::Session && n.message.contains("alice")));
        assert!(ctx
            .notes
            .iter()
            .any(|n| n.kind == NoteKind::Session && n.message.contains("bob")));
    }

    // Verify repo files written under system_root with canonical signed-by path.
    let list_content = fs::read_to_string(tmp.path().join("etc/apt/sources.list.d/docker.list"))
        .expect("docker.list");
    assert_eq!(
        list_content.trim(),
        "deb [arch=amd64 signed-by=/etc/apt/keyrings/docker.gpg] https://download.docker.com/linux/ubuntu noble stable"
    );
    assert!(tmp.path().join("etc/apt/keyrings/docker.gpg").is_file());

    // Verify exact v1-compatible baseline keys (with trailing `\n` from `awk`) for alice and bob, and NO key for root.
    let alice_key = format!("docker.group.{}", sha256_hex(b"alice:1000:/home/alice\n"));
    let bob_key = format!("docker.group.{}", sha256_hex(b"bob:1001:/home/bob\n"));
    let root_key = format!("docker.group.{}", sha256_hex(b"root:0:/root\n"));
    assert!(reconciler
        .baseline_path(&alice_key)
        .expect("path")
        .is_file());
    assert!(reconciler.baseline_path(&bob_key).expect("path").is_file());
    assert!(!reconciler.baseline_path(&root_key).expect("path").exists());

    // Verify checks systemctl is-active, docker info, docker compose version, and group membership.
    {
        let mut ctx = make_ctx(
            &config,
            &layout,
            &state,
            &mut reconciler,
            &mut inv,
            &sys,
            &users,
            ModuleFlags {
                verify: true,
                ..ModuleFlags::default()
            },
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert!(docker_mod.verify(&mut ctx).expect("docker verify"));
    }
    let calls = sys.recorded();
    assert!(calls
        .iter()
        .any(|c| c.program == "docker" && c.args == vec!["info"]));
    assert!(calls
        .iter()
        .any(|c| c.program == "docker" && c.args == vec!["compose", "version"]));
    assert!(!calls
        .iter()
        .any(|c| c.program == "usermod" && c.args.contains(&"root".to_string())));

    // Simulate administrator removing alice from docker group -> drift preserved!
    *alice_in_docker.borrow_mut() = false;
    let mut rec_drift = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    {
        let mut ctx = make_ctx(
            &config,
            &layout,
            &state,
            &mut rec_drift,
            &mut inv,
            &sys,
            &users,
            ModuleFlags::default(),
            None,
            Some(tmp.path().to_path_buf()),
        );
        let outcome = docker_mod.apply(&mut ctx).expect("docker drift");
        assert_eq!(outcome, ModuleOutcome::Drift);
    }
    assert!(
        !*alice_in_docker.borrow(),
        "drift must preserve admin removal"
    );
}

#[test]
fn python_manages_shared_opt_pipx_respecting_no_upgrade_and_force() {
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_file.clone());
    let config = load_and_validate(
        r#"
python:
  enabled: true
  tools: [ruff, httpie]
"#,
    )
    .expect("cfg");
    let python_mod = module_by_id(ModuleId::Python);

    // 1. Default upgrade mode: ruff already installed (upgraded), httpie missing (installed).
    let pipx_list = std::rc::Rc::new(RefCell::new("ruff 0.5.0\n".to_string()));
    let list_probe = pipx_list.clone();
    let list_run = pipx_list.clone();
    let sys = FakeSystem::new(&["pipx", "ruff", "httpie"])
        .with_probe(move |prog, args| {
            if prog == "env" && args.contains(&"list") {
                assert!(args.contains(&"PIPX_HOME=/opt/pipx"));
                assert!(args.contains(&"PIPX_BIN_DIR=/usr/local/bin"));
                return ok_out(&list_probe.borrow());
            }
            ok_out("")
        })
        .with_run(move |prog, args| {
            assert_eq!(prog, "env");
            assert!(args.contains(&"PIPX_HOME=/opt/pipx"));
            assert!(args.contains(&"PIPX_BIN_DIR=/usr/local/bin"));
            if args.contains(&"upgrade") && args.contains(&"ruff") {
                *list_run.borrow_mut() = "ruff 0.6.0\n".to_string();
            } else if args.contains(&"install") && args.contains(&"httpie") {
                let mut cur = list_run.borrow().clone();
                cur.push_str("httpie 3.2.0\n");
                *list_run.borrow_mut() = cur;
            }
            ok_out("")
        });

    let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let mut inv = Inventory::default();
    let mut ctx = make_ctx(
        &config,
        &layout,
        &state,
        &mut rec,
        &mut inv,
        &sys,
        &[],
        ModuleFlags::default(),
        None,
        Some(tmp.path().to_path_buf()),
    );
    assert_eq!(
        python_mod.apply(&mut ctx).expect("apply"),
        ModuleOutcome::Ok
    );
    assert!(tmp.path().join("opt/pipx").is_dir());
    assert_eq!(ctx.tally.installed, 1);
    assert_eq!(ctx.tally.upgraded, 1);
    assert_eq!(ctx.tally.current, 0);
    assert!(python_mod.verify(&mut ctx).expect("verify"));

    // 2. --no-upgrade skips already installed tools.
    let no_upg_sys = FakeSystem::new(&["pipx", "ruff", "httpie"]).with_probe(|_, args| {
        if args.contains(&"list") {
            ok_out("ruff 0.6.0\nhttpie 3.2.0\n")
        } else {
            ok_out("")
        }
    });
    let mut rec2 = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let mut ctx2 = make_ctx(
        &config,
        &layout,
        &state,
        &mut rec2,
        &mut inv,
        &no_upg_sys,
        &[],
        ModuleFlags {
            no_upgrade: true,
            ..ModuleFlags::default()
        },
        None,
        Some(tmp.path().to_path_buf()),
    );
    assert_eq!(
        python_mod.apply(&mut ctx2).expect("no-upgrade"),
        ModuleOutcome::Ok
    );
    assert!(!no_upg_sys.recorded().iter().any(|c| c.kind == "run_quiet"));
    assert_eq!(ctx2.tally.current, 2);

    // 3. --force runs reinstall for installed tools (even when --no-upgrade is set).
    let force_sys = FakeSystem::new(&["pipx", "ruff", "httpie"]).with_probe(|_, args| {
        if args.contains(&"list") {
            ok_out("ruff 0.6.0\nhttpie 3.2.0\n")
        } else {
            ok_out("")
        }
    });
    let mut rec3 = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let mut ctx3 = make_ctx(
        &config,
        &layout,
        &state,
        &mut rec3,
        &mut inv,
        &force_sys,
        &[],
        ModuleFlags {
            force: true,
            no_upgrade: true,
            ..ModuleFlags::default()
        },
        None,
        Some(tmp.path().to_path_buf()),
    );
    assert_eq!(
        python_mod.apply(&mut ctx3).expect("force"),
        ModuleOutcome::Ok
    );
    let runs: Vec<_> = force_sys
        .recorded()
        .into_iter()
        .filter(|c| c.kind == "run_quiet")
        .collect();
    assert_eq!(runs.len(), 2);
    assert!(runs
        .iter()
        .all(|c| c.args.contains(&"reinstall".to_string())));
}

#[test]
fn yazi_and_github_tools_reconcile_apt_repos_and_verify_gh_and_act() {
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_file.clone());
    let config = load_and_validate(
        r#"
yazi:
  enabled: true
github_tools:
  enabled: true
  gh: true
  act: true
"#,
    )
    .expect("cfg");

    let act_script = b"#!/usr/bin/env bash\necho installing act\n";
    let expected_act_sha = sha256_hex(act_script);
    let act_script_copy = act_script.to_vec();

    let sys = FakeSystem::new(&["apt-get", "dpkg", "dpkg-query", "gpg", "bash", "gh", "act"])
        .with_probe(|prog, args| match (prog, args.first().copied()) {
            ("dpkg-query", _) => ok_out("install ok installed\t1.0.0\n"),
            ("gh", Some("--version")) => ok_out("gh version 2.60.0 (2025-01-01)\n"),
            ("act", Some("--version")) => ok_out("act version 0.2.68\n"),
            _ => ok_out(""),
        })
        .with_download(move |url, dest| match url {
            "https://yazi-rs.github.io/builds/yazi-keyring.gpg" => {
                fs::write(dest, b"FAKE-YAZI-KEY").expect("write yazi key");
                Ok(())
            }
            "https://cli.github.com/packages/githubcli-archive-keyring.gpg" => {
                fs::write(dest, b"FAKE-GH-KEY").expect("write gh key");
                Ok(())
            }
            "https://raw.githubusercontent.com/nektos/act/master/install.sh" => {
                fs::write(dest, &act_script_copy).expect("write act script");
                Ok(())
            }
            other => panic!("unexpected download url: {other}"),
        });

    let (tx, rx) = unbounded();
    let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let mut inv = Inventory::default();
    let yazi_mod = module_by_id(ModuleId::Yazi);
    let gh_mod = module_by_id(ModuleId::GithubTools);

    {
        let mut ctx = make_ctx(
            &config,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &sys,
            &[],
            ModuleFlags::default(),
            Some(&tx),
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(
            yazi_mod.apply(&mut ctx).expect("yazi apply"),
            ModuleOutcome::Ok
        );
        assert!(yazi_mod.verify(&mut ctx).expect("yazi verify"));
        assert_eq!(gh_mod.apply(&mut ctx).expect("gh apply"), ModuleOutcome::Ok);
        assert!(gh_mod.verify(&mut ctx).expect("gh verify"));
    }

    let yazi_list =
        fs::read_to_string(tmp.path().join("etc/apt/sources.list.d/yazi.list")).expect("yazi.list");
    assert_eq!(
        yazi_list.trim(),
        "deb [arch=amd64 signed-by=/usr/share/keyrings/yazi-keyring.gpg] https://yazi-rs.github.io/builds/ stable main"
    );
    assert!(tmp
        .path()
        .join("usr/share/keyrings/yazi-keyring.gpg")
        .is_file());

    let gh_list = fs::read_to_string(tmp.path().join("etc/apt/sources.list.d/github-cli.list"))
        .expect("github-cli.list");
    assert_eq!(
        gh_list.trim(),
        "deb [arch=amd64 signed-by=/usr/share/keyrings/githubcli-archive-keyring.gpg] https://cli.github.com/packages stable main"
    );
    assert!(tmp
        .path()
        .join("usr/share/keyrings/githubcli-archive-keyring.gpg")
        .is_file());

    let events: Vec<_> = rx.try_iter().collect();
    assert!(
        events.iter().any(|ev| matches!(
            ev,
            AppEvent::LogLine {
                module: Some(ModuleId::GithubTools),
                level: LogLevel::Info,
                message,
            } if message.contains(&expected_act_sha)
        )),
        "expected act installer sha256 ({expected_act_sha}) to be logged"
    );

    let bash_call = sys
        .recorded()
        .into_iter()
        .find(|c| c.program == "bash")
        .expect("bash should execute act installer");
    assert_eq!(&bash_call.args[1..], &["-d", "-b", "/usr/local/bin"]);

    // --no-upgrade skips downloading act when already installed.
    let no_upg_cfg =
        load_and_validate("github_tools:\n  enabled: true\n  gh: false\n  act: true\n")
            .expect("cfg");
    let no_upg_sys =
        FakeSystem::new(&["bash", "act"]).with_probe(|prog, args| match (prog, args) {
            ("act", ["--version"]) => ok_out("act version 0.2.68\n"),
            _ => ok_out(""),
        });
    let mut rec_no_upg = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    {
        let mut ctx = make_ctx(
            &no_upg_cfg,
            &layout,
            &state,
            &mut rec_no_upg,
            &mut inv,
            &no_upg_sys,
            &[],
            ModuleFlags {
                no_upgrade: true,
                ..ModuleFlags::default()
            },
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(
            gh_mod.apply(&mut ctx).expect("act no-upgrade"),
            ModuleOutcome::Ok
        );
        assert_eq!(ctx.tally.current, 1);
    }
    assert!(!no_upg_sys.recorded().iter().any(|c| c.kind == "download"));
    assert!(!no_upg_sys.recorded().iter().any(|c| c.program == "bash"));
}

#[test]
fn dependency_blocker_blocks_only_apt_dependent_modules_when_apt_blocked() {
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_file.clone());
    let cfg = load_and_validate("github_tools:\n  enabled: true\n  gh: true\n  act: true\n")
        .expect("cfg");
    let sys_none = FakeSystem::new(&[]);
    let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let mut inv = Inventory::default();
    let mut ctx = make_ctx(
        &cfg,
        &layout,
        &state,
        &mut rec,
        &mut inv,
        &sys_none,
        &[],
        ModuleFlags::default(),
        None,
        None,
    );

    ctx.apt_blocked = true;
    assert_eq!(
        blocked_reason(ModuleId::Docker, &ctx).as_deref(),
        Some("package manager unavailable")
    );
    assert_eq!(
        blocked_reason(ModuleId::Yazi, &ctx).as_deref(),
        Some("package manager unavailable")
    );
    assert_eq!(
        blocked_reason(ModuleId::Shell, &ctx).as_deref(),
        Some("package manager unavailable")
    );
    assert_eq!(
        blocked_reason(ModuleId::Ufw, &ctx).as_deref(),
        Some("ufw needs APT")
    );
    assert_eq!(
        blocked_reason(ModuleId::Fail2ban, &ctx).as_deref(),
        Some("fail2ban needs APT")
    );
    assert_eq!(
        blocked_reason(ModuleId::Dns, &ctx).as_deref(),
        Some("DNS tools need APT")
    );
    assert_eq!(
        blocked_reason(ModuleId::GithubTools, &ctx).as_deref(),
        Some("GitHub CLI needs APT")
    );
    assert_eq!(blocked_reason(ModuleId::Kernel, &ctx), None);
    assert_eq!(blocked_reason(ModuleId::GithubReleases, &ctx), None);
    assert_eq!(blocked_reason(ModuleId::Python, &ctx), None);

    // apt_failed blocks python only when pipx is absent.
    ctx.apt_blocked = false;
    ctx.apt_failed = true;
    assert_eq!(
        blocked_reason(ModuleId::Python, &ctx).as_deref(),
        Some("pipx missing after APT failure")
    );

    // With ufw, fail2ban-client, dig, pipx installed and gh disabled, none are blocked.
    let sys_present = FakeSystem::new(&["ufw", "fail2ban-client", "dig", "pipx"]);
    let cfg_no_gh = load_and_validate("github_tools:\n  enabled: true\n  gh: false\n  act: true\n")
        .expect("cfg");
    let mut rec2 = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let mut inv2 = Inventory::default();
    let mut ctx2 = make_ctx(
        &cfg_no_gh,
        &layout,
        &state,
        &mut rec2,
        &mut inv2,
        &sys_present,
        &[],
        ModuleFlags::default(),
        None,
        None,
    );
    ctx2.apt_blocked = true;
    ctx2.apt_failed = true;
    assert_eq!(blocked_reason(ModuleId::Ufw, &ctx2), None);
    assert_eq!(blocked_reason(ModuleId::Fail2ban, &ctx2), None);
    assert_eq!(blocked_reason(ModuleId::Dns, &ctx2), None);
    assert_eq!(blocked_reason(ModuleId::GithubTools, &ctx2), None);
    assert_eq!(blocked_reason(ModuleId::Python, &ctx2), None);

    // --force forces fail2ban to need APT even when fail2ban-client is installed.
    ctx2.flags.force = true;
    assert_eq!(
        blocked_reason(ModuleId::Fail2ban, &ctx2).as_deref(),
        Some("fail2ban needs APT")
    );
}

#[test]
fn protected_apt_packages_includes_essentials_and_enabled_module_deps() {
    let cfg = load_and_validate(
        r#"
apt:
  enabled: false
  packages:
    core: [btop]
ufw:
  enabled: false
fail2ban:
  enabled: true
dns:
  enabled: true
docker:
  enabled: true
python:
  enabled: true
github_tools:
  enabled: true
  gh: true
yazi:
  enabled: false
shell:
  enabled: true
  default_shell: fish
  zoxide: false
  direnv: true
  aliases:
    cat: "bat --paging=never"
"#,
    )
    .expect("cfg");

    let protected = protected_apt_packages(&cfg);
    for expected in [
        "apt",
        "dpkg",
        "bash",
        "sudo",
        "openssh-server",
        "systemd",
        "libc6",
        "coreutils",
        "fish",
        "direnv",
        "bat",
        "pipx",
        "docker-ce",
        "curl",
        "gh",
        "fail2ban",
        "dnsutils",
        "systemd-resolved",
    ] {
        assert!(
            protected.contains(expected),
            "expected {expected} in protected set: {protected:?}"
        );
    }
    assert!(!protected.contains("yazi"));
    assert!(!protected.contains("ufw"));
    assert!(!protected.contains("zoxide"));
    assert!(!protected.contains("btop"));

    let cfg_apt_on_no_gh = load_and_validate(
        r#"
apt:
  enabled: true
  packages:
    core: [btop]
github_tools:
  enabled: true
  gh: false
"#,
    )
    .expect("cfg2");
    let protected2 = protected_apt_packages(&cfg_apt_on_no_gh);
    assert!(protected2.contains("btop"));
    assert!(!protected2.contains("gh"));
}

#[test]
fn parse_apt_simulated_removals_parses_remv_and_purg_lines() {
    let stdout = "\
Reading package lists...
Building dependency tree...
Inst foo [1.0] (1.1 Ubuntu)
Remv btop [1.2.13-1]
  Remv python3-venv [3.12.3-0ubuntu2]
Purg pipx [1.4.3-1]
Remv btop [1.2.13-1]
Conf foo (1.1 Ubuntu)
";
    assert_eq!(
        parse_apt_simulated_removals(stdout),
        vec!["btop", "python3-venv", "pipx"]
    );
}

#[test]
fn apt_remove_packages_blocks_reverse_dep_cascade_onto_protected_package() {
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_file.clone());
    let cfg = load_and_validate("python:\n  enabled: true\n").expect("cfg");
    let protected = protected_apt_packages(&cfg);
    assert!(protected.contains("pipx"));

    let sys = FakeSystem::new(&["apt-get", "dpkg-query"]).with_probe(|prog, args| match prog {
        "dpkg-query" => ok_out("install ok installed"),
        "apt-get" => {
            assert_eq!(args.first(), Some(&"-s"));
            assert_eq!(args.get(1), Some(&"remove"));
            let pkgs = &args[2..];
            match pkgs {
                ["btop", "python3-venv"] => {
                    ok_out("Remv btop [1.2.13]\nRemv python3-venv [3.12.3]\nRemv pipx [1.4.3]\n")
                }
                ["btop"] => ok_out("Remv btop [1.2.13]\n"),
                ["python3-venv"] => ok_out("Remv python3-venv [3.12.3]\nRemv pipx [1.4.3]\n"),
                other => panic!("unexpected simulation args: {other:?}"),
            }
        }
        _ => ok_out(""),
    });

    let (tx, rx) = unbounded();
    let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let mut inventory = Inventory::default();
    let mut ctx = ModuleCtx::new(
        &cfg,
        &layout,
        &state,
        &mut rec,
        &mut inventory,
        &sys,
        None,
        &[],
        ModuleFlags::default(),
        Some(&tx),
        None,
    );

    let report = apt_remove_packages(
        &mut ctx,
        ModuleId::Apt,
        &["btop".to_string(), "python3-venv".to_string()],
        &protected,
    )
    .expect("apt_remove_packages");

    assert_eq!(report.removed, vec!["btop"]);
    assert!(report.protected_blocked.is_empty());
    assert_eq!(
        report.cascade_blocked,
        vec![("python3-venv".to_string(), vec!["pipx".to_string()])]
    );
    assert_eq!(ctx.tally.removed, 1);

    let apt_calls: Vec<_> = sys
        .recorded()
        .into_iter()
        .filter(|c| c.kind == "run_apt")
        .collect();
    assert_eq!(apt_calls.len(), 1);
    assert_eq!(apt_calls[0].args, vec!["remove", "-y", "-q", "btop"]);

    let events: Vec<_> = rx.try_iter().collect();
    assert!(events.iter().any(|ev| matches!(
        ev,
        AppEvent::LogLine {
            module: Some(ModuleId::Apt),
            level: LogLevel::Warn,
            message,
        } if message.contains("python3-venv") && message.contains("pipx")
    )));
    assert!(events.iter().any(|ev| matches!(
        ev,
        AppEvent::LogLine {
            module: Some(ModuleId::Apt),
            level: LogLevel::Removed,
            message,
        } if message.contains("btop")
    )));
}

#[test]
fn apt_remove_packages_uses_purge_and_autoremove_when_purge_flag_set() {
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_file.clone());
    let cfg = load_and_validate("python:\n  enabled: true\n").expect("cfg");
    let protected = protected_apt_packages(&cfg);

    let sys = FakeSystem::new(&["apt-get", "dpkg-query"]).with_probe(|prog, args| match prog {
        "dpkg-query" => ok_out("install ok installed"),
        "apt-get" => {
            assert_eq!(args, &["-s", "purge", "--auto-remove", "btop"]);
            ok_out("Purg btop [1.2.13]\n")
        }
        _ => ok_out(""),
    });

    let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let mut inventory = Inventory::default();
    let mut ctx = ModuleCtx::new(
        &cfg,
        &layout,
        &state,
        &mut rec,
        &mut inventory,
        &sys,
        None,
        &[],
        ModuleFlags {
            purge: true,
            ..ModuleFlags::default()
        },
        None,
        None,
    );

    let report = apt_remove_packages(&mut ctx, ModuleId::Apt, &["btop".to_string()], &protected)
        .expect("apt_remove_packages purge");
    assert_eq!(report.removed, vec!["btop"]);

    let sim_calls: Vec<_> = sys
        .recorded()
        .into_iter()
        .filter(|c| c.kind == "probe" && c.program == "apt-get")
        .collect();
    assert_eq!(sim_calls.len(), 1);
    assert_eq!(
        sim_calls[0].args,
        vec!["-s", "purge", "--auto-remove", "btop"]
    );

    let apt_calls: Vec<_> = sys
        .recorded()
        .into_iter()
        .filter(|c| c.kind == "run_apt")
        .collect();
    assert_eq!(apt_calls.len(), 1);
    assert_eq!(
        apt_calls[0].args,
        vec!["purge", "-y", "-q", "--auto-remove", "btop"]
    );

    // Also verify `Purg` cascade lines block removal under --purge.
    let cascade_sys =
        FakeSystem::new(&["apt-get", "dpkg-query"]).with_probe(|prog, args| match prog {
            "dpkg-query" => ok_out("install ok installed"),
            "apt-get" => {
                assert_eq!(args, &["-s", "purge", "--auto-remove", "helper"]);
                ok_out("Purg helper [1.0]\nPurg pipx [1.4.3]\n")
            }
            _ => ok_out(""),
        });
    let mut rec2 = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let mut inventory2 = Inventory::default();
    let mut ctx2 = ModuleCtx::new(
        &cfg,
        &layout,
        &state,
        &mut rec2,
        &mut inventory2,
        &cascade_sys,
        None,
        &[],
        ModuleFlags {
            purge: true,
            ..ModuleFlags::default()
        },
        None,
        None,
    );
    let report2 = apt_remove_packages(
        &mut ctx2,
        ModuleId::Apt,
        &["helper".to_string()],
        &protected,
    )
    .expect("apt_remove_packages purg cascade");
    assert!(report2.removed.is_empty());
    assert_eq!(
        report2.cascade_blocked,
        vec![("helper".to_string(), vec!["pipx".to_string()])]
    );
    assert_eq!(
        cascade_sys
            .recorded()
            .iter()
            .filter(|c| c.kind == "probe" && c.program == "apt-get")
            .count(),
        1,
        "single-candidate cascade must not re-simulate identically"
    );
    assert!(!cascade_sys.recorded().iter().any(|c| c.kind == "run_apt"));
}

#[test]
fn apt_remove_packages_skips_uninstalled_and_blocks_directly_protected() {
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_file.clone());
    let cfg = load_and_validate("python:\n  enabled: true\n").expect("cfg");
    let protected = protected_apt_packages(&cfg);

    let sys = FakeSystem::new(&["apt-get", "dpkg-query"]).with_probe(|prog, args| match prog {
        "dpkg-query" => {
            if args.last() == Some(&"missing-pkg") {
                fail_out(1, "not installed")
            } else {
                ok_out("install ok installed")
            }
        }
        "apt-get" => ok_out("Remv btop [1.2.13]\n"),
        _ => ok_out(""),
    });

    let (tx, rx) = unbounded();
    let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let mut inventory = Inventory::default();
    let mut ctx = ModuleCtx::new(
        &cfg,
        &layout,
        &state,
        &mut rec,
        &mut inventory,
        &sys,
        None,
        &[],
        ModuleFlags::default(),
        Some(&tx),
        None,
    );

    let report = apt_remove_packages(
        &mut ctx,
        ModuleId::Apt,
        &[
            "missing-pkg".to_string(),
            "pipx".to_string(),
            "btop".to_string(),
        ],
        &protected,
    )
    .expect("apt_remove_packages");
    assert_eq!(report.removed, vec!["btop"]);
    assert_eq!(report.protected_blocked, vec!["pipx"]);
    assert!(report.cascade_blocked.is_empty());

    let apt_calls: Vec<_> = sys
        .recorded()
        .into_iter()
        .filter(|c| c.kind == "run_apt")
        .collect();
    assert_eq!(apt_calls.len(), 1);
    assert_eq!(apt_calls[0].args, vec!["remove", "-y", "-q", "btop"]);

    let events: Vec<_> = rx.try_iter().collect();
    assert!(events.iter().any(|ev| matches!(
        ev,
        AppEvent::LogLine {
            module: Some(ModuleId::Apt),
            level: LogLevel::Warn,
            message,
        } if message.contains("pipx")
    )));
    assert!(!events.iter().any(|ev| matches!(
        ev,
        AppEvent::LogLine { message, .. } if message.contains("missing-pkg")
    )));
}

#[test]
fn apt_remove_packages_fails_when_simulation_fails_and_blocks_combined_cascade() {
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_file.clone());
    let cfg = load_and_validate("docker:\n  enabled: true\n").expect("cfg");
    let protected = protected_apt_packages(&cfg);
    assert!(protected.contains("curl"));

    let fail_sys = FakeSystem::new(&["apt-get", "dpkg-query"]).with_probe(|prog, _| match prog {
        "dpkg-query" => ok_out("install ok installed"),
        "apt-get" => fail_out(100, "E: dpkg was interrupted"),
        _ => ok_out(""),
    });
    let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let mut inventory = Inventory::default();
    let mut ctx = ModuleCtx::new(
        &cfg,
        &layout,
        &state,
        &mut rec,
        &mut inventory,
        &fail_sys,
        None,
        &[],
        ModuleFlags::default(),
        None,
        None,
    );
    let err = apt_remove_packages(&mut ctx, ModuleId::Apt, &["btop".to_string()], &protected)
        .expect_err("simulation failure must error");
    assert!(err.to_string().contains("dpkg was interrupted"));
    assert!(!fail_sys.recorded().iter().any(|c| c.kind == "run_apt"));

    let combo_sys =
        FakeSystem::new(&["apt-get", "dpkg-query"]).with_probe(|prog, args| match prog {
            "dpkg-query" => ok_out("install ok installed"),
            "apt-get" => match &args[3..] {
                ["pkg-a", "pkg-b"] => ok_out("Purg pkg-a [1]\nPurg pkg-b [1]\nPurg curl [8]\n"),
                ["pkg-a"] => ok_out("Purg pkg-a [1]\n"),
                ["pkg-b"] => ok_out("Purg pkg-b [1]\n"),
                other => panic!("unexpected combo sim args: {other:?}"),
            },
            _ => ok_out(""),
        });
    let mut rec2 = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let mut inventory2 = Inventory::default();
    let mut ctx2 = ModuleCtx::new(
        &cfg,
        &layout,
        &state,
        &mut rec2,
        &mut inventory2,
        &combo_sys,
        None,
        &[],
        ModuleFlags {
            purge: true,
            ..ModuleFlags::default()
        },
        None,
        None,
    );
    let report = apt_remove_packages(
        &mut ctx2,
        ModuleId::Apt,
        &["pkg-a".to_string(), "pkg-b".to_string()],
        &protected,
    )
    .expect("combo cascade");
    assert!(report.removed.is_empty());
    assert_eq!(
        report.cascade_blocked,
        vec![
            ("pkg-a".to_string(), vec!["curl".to_string()]),
            ("pkg-b".to_string(), vec!["curl".to_string()]),
        ]
    );
    assert!(!combo_sys.recorded().iter().any(|c| c.kind == "run_apt"));
}

#[test]
fn module_ctx_record_removed_increments_tally_and_emits_removed_event() {
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_file.clone());
    let cfg = load_and_validate("apt:\n  enabled: true\n").expect("cfg");
    let sys = FakeSystem::new(&[]);
    let (tx, rx) = unbounded();
    let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let mut inventory = Inventory::default();
    let mut ctx = ModuleCtx::new(
        &cfg,
        &layout,
        &state,
        &mut rec,
        &mut inventory,
        &sys,
        None,
        &[],
        ModuleFlags::default(),
        Some(&tx),
        None,
    );
    ctx.record_removed(ModuleId::Apt, "btop", Some("purged"));
    assert_eq!(ctx.tally.removed, 1);
    let events: Vec<_> = rx.try_iter().collect();
    assert!(events.iter().any(|ev| matches!(
        ev,
        AppEvent::LogLine {
            module: Some(ModuleId::Apt),
            level: LogLevel::Removed,
            message,
        } if message == "btop removed (purged)"
    )));
}

#[test]
fn apt_records_newly_installed_and_removes_dropped_or_disabled_without_touching_preexisting() {
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_file.clone());
    let apt_mod = module_by_id(ModuleId::Apt);

    //curl is pre-installed; btop is absent.
    let installed = std::rc::Rc::new(RefCell::new(BTreeMap::from([(
        "curl".to_string(),
        "8.5.0".to_string(),
    )])));
    let probe_map = installed.clone();
    let apt_map = installed.clone();
    let sys = FakeSystem::new(&["apt-get", "dpkg-query", "apt-cache"])
        .with_probe(move |prog, args| match prog {
            "apt-cache" if args.first() == Some(&"policy") => ok_out(
                "\
btop:
  Candidate: 1.3.0
curl:
  Candidate: 8.5.0
",
            ),
            "apt-cache" if args.first() == Some(&"showpkg") => ok_out("Reverse Provides:\n"),
            "dpkg-query" => {
                let pkg = args.last().copied().unwrap_or("");
                let fmt = args.get(1).copied().unwrap_or("");
                if let Some(ver) = probe_map.borrow().get(pkg) {
                    if fmt.contains("Version") {
                        ok_out(&format!("install ok installed\t{ver}\n"))
                    } else {
                        ok_out("install ok installed")
                    }
                } else {
                    fail_out(1, "not installed")
                }
            }
            "apt-get" if args.first() == Some(&"-s") => {
                let mut out = String::new();
                for pkg in args.iter().skip(2) {
                    if !pkg.starts_with('-') {
                        out.push_str(&format!("Remv {pkg} [1.3.0]\n"));
                    }
                }
                ok_out(&out)
            }
            _ => ok_out(""),
        })
        .with_apt(move |args| {
            if args.first() == Some(&"install") {
                let mut map = apt_map.borrow_mut();
                for pkg in args {
                    if *pkg == "btop" {
                        map.insert("btop".to_string(), "1.3.0".to_string());
                    }
                }
            } else if matches!(args.first(), Some(&"remove" | &"purge")) {
                let mut map = apt_map.borrow_mut();
                for pkg in args {
                    if *pkg == "btop" || *pkg == "curl" {
                        map.remove(*pkg);
                    }
                }
            }
            ok_out("")
        });

    let cfg_install = load_and_validate(
        r#"
apt:
  enabled: true
  packages:
    core: [curl, btop]
"#,
    )
    .expect("cfg");
    let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let mut inv = Inventory::default();
    {
        let mut ctx = make_ctx(
            &cfg_install,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &sys,
            &[],
            ModuleFlags::default(),
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(
            apt_mod.apply(&mut ctx).expect("apt apply"),
            ModuleOutcome::Ok
        );
    }
    assert!(inv.apt.managed);
    assert_eq!(
        inv.apt.installed_packages,
        BTreeSet::from(["btop".to_string()])
    );

    // Drop both curl and btop while enabled -> inspect/plan/verify flag btop pending removal.
    let cfg_empty = load_and_validate("apt:\n  enabled: true\n  packages: {}\n").expect("cfg");
    {
        let mut rec_ro = Reconciler::new(
            layout.state_dir.clone(),
            ReconcileOptions {
                readonly: true,
                ..ReconcileOptions::default()
            },
        );
        let mut ctx = make_ctx(
            &cfg_empty,
            &layout,
            &state,
            &mut rec_ro,
            &mut inv,
            &sys,
            &[],
            ModuleFlags {
                dry_run: true,
                ..ModuleFlags::default()
            },
            None,
            Some(tmp.path().to_path_buf()),
        );
        apt_mod.inspect(&mut ctx).expect("apt inspect");
        assert!(ctx.reconciler.rows().iter().any(|r| {
            r.state == ResourceState::Pending
                && r.expected == "absent"
                && r.observed == "present"
                && r.reason == "pending removal"
                && r.resource.contains("btop")
        }));
        let plan = apt_mod.plan(&mut ctx).expect("apt plan");
        assert!(
            plan.iter()
                .any(|l| l.starts_with("- Remove") && l.contains("btop")),
            "expected Remove line for btop, got: {plan:?}"
        );
        assert!(!plan.iter().any(|l| l.contains("curl")));
        assert!(!apt_mod.verify(&mut ctx).expect("apt verify must fail"));
    }

    // Apply with empty packages removes btop only (never curl) and clears installed_packages.
    {
        let mut rec2 = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
        let mut ctx = make_ctx(
            &cfg_empty,
            &layout,
            &state,
            &mut rec2,
            &mut inv,
            &sys,
            &[],
            ModuleFlags::default(),
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(
            apt_mod.apply(&mut ctx).expect("apt drop apply"),
            ModuleOutcome::Ok
        );
        assert_eq!(ctx.tally.removed, 1);
    }
    assert!(installed.borrow().contains_key("curl"));
    assert!(!installed.borrow().contains_key("btop"));
    assert!(inv.apt.installed_packages.is_empty());
    assert!(!inv.apt.managed);

    // Whole-module removal keeps protected and cascade-blocked packages in inventory.
    installed
        .borrow_mut()
        .insert("pipx".to_string(), "1.4.3".to_string());
    installed
        .borrow_mut()
        .insert("helper".to_string(), "1.0.0".to_string());
    inv.apt.managed = true;
    inv.apt.installed_packages = BTreeSet::from(["pipx".to_string(), "helper".to_string()]);
    let cfg_disabled_py_on = load_and_validate(
        r#"
apt:
  enabled: false
python:
  enabled: true
"#,
    )
    .expect("cfg");
    let cascade_map = installed.clone();
    let cascade_sys =
        FakeSystem::new(&["apt-get", "dpkg-query"]).with_probe(move |prog, args| match prog {
            "dpkg-query" => {
                let pkg = args.last().copied().unwrap_or("");
                if cascade_map.borrow().contains_key(pkg) {
                    ok_out("install ok installed")
                } else {
                    fail_out(1, "not installed")
                }
            }
            "apt-get" if args.first() == Some(&"-s") => {
                ok_out("Remv helper [1.0.0]\nRemv pipx [1.4.3]\n")
            }
            _ => ok_out(""),
        });
    {
        let mut rec_block = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
        let mut ctx = make_ctx(
            &cfg_disabled_py_on,
            &layout,
            &state,
            &mut rec_block,
            &mut inv,
            &cascade_sys,
            &[],
            ModuleFlags::default(),
            None,
            Some(tmp.path().to_path_buf()),
        );
        let outcome = apt_mod.remove(&mut ctx).expect("apt remove blocked");
        assert_eq!(outcome, ModuleOutcome::Warned);
        assert!(
            !apt_mod
                .verify_absent(&mut ctx)
                .expect("cascade-blocked helper is still non-protected and installed"),
            "verify_absent reports non-protected cascade-blocked package still present"
        );
    }
    assert_eq!(
        inv.apt.installed_packages,
        BTreeSet::from(["pipx".to_string(), "helper".to_string()])
    );
    assert!(inv.apt.managed);
    assert!(!cascade_sys.recorded().iter().any(|c| c.kind == "run_apt"));

    // When only directly-protected pipx remains, verify_absent returns true.
    inv.apt.installed_packages.remove("helper");
    {
        let mut rec_prot = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
        let mut ctx = make_ctx(
            &cfg_disabled_py_on,
            &layout,
            &state,
            &mut rec_prot,
            &mut inv,
            &cascade_sys,
            &[],
            ModuleFlags::default(),
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert!(apt_mod
            .verify_absent(&mut ctx)
            .expect("verify_absent skips directly protected package"));
    }

    // Legacy untracked APT with apt.enabled=false warns and clears managed without apt-get remove.
    let legacy_sys = FakeSystem::new(&["apt-get", "dpkg-query"]);
    let mut legacy_inv = Inventory::default();
    legacy_inv.apt.managed = true;
    legacy_inv.apt.legacy_untracked = true;
    let cfg_disabled = load_and_validate("apt:\n  enabled: false\n").expect("cfg");
    let mut rec_legacy = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    {
        let mut ctx = make_ctx(
            &cfg_disabled,
            &layout,
            &state,
            &mut rec_legacy,
            &mut legacy_inv,
            &legacy_sys,
            &[],
            ModuleFlags::default(),
            None,
            Some(tmp.path().to_path_buf()),
        );
        let outcome = apt_mod.remove(&mut ctx).expect("legacy apt remove");
        assert_eq!(outcome, ModuleOutcome::Warned);
        assert!(ctx
            .notes
            .iter()
            .any(|n| n.kind == NoteKind::Warning && n.message.contains("not tracked")));
        assert!(apt_mod
            .verify_absent(&mut ctx)
            .expect("legacy verify_absent"));
    }
    assert!(!legacy_inv.apt.managed);
    assert!(!legacy_inv.apt.legacy_untracked);
    assert!(!legacy_sys.recorded().iter().any(|c| c.kind == "run_apt"));
}

#[test]
fn python_removes_dropped_pipx_tool_and_whole_module_cleans_opt_pipx() {
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_file.clone());
    let python_mod = module_by_id(ModuleId::Python);

    let pipx_dir = tmp.path().join("opt/pipx/venvs");
    let bin_dir = tmp.path().join("usr/local/bin");
    fs::create_dir_all(&pipx_dir).expect("mkdir venvs");
    fs::create_dir_all(&bin_dir).expect("mkdir bin");
    fs::write(bin_dir.join("uv"), b"uv").expect("write uv");
    fs::write(bin_dir.join("pre-commit"), b"pc").expect("write pre-commit");

    let tools_state = std::rc::Rc::new(RefCell::new(BTreeMap::from([
        ("uv".to_string(), "0.5.0".to_string()),
        ("pre-commit".to_string(), "3.7.0".to_string()),
    ])));
    let probe_tools = tools_state.clone();
    let run_tools = tools_state.clone();
    let bin_dir_run = bin_dir.clone();
    let sys = FakeSystem::new(&["pipx", "uv", "pre-commit"])
        .with_probe(move |prog, args| {
            if prog == "env" && args.contains(&"list") {
                let mut out = String::new();
                for (name, ver) in probe_tools.borrow().iter() {
                    out.push_str(&format!("{name} {ver}\n"));
                }
                return ok_out(&out);
            }
            ok_out("")
        })
        .with_run(move |prog, args| {
            if prog == "env" && args.contains(&"uninstall") {
                if let Some(tool) = args.last() {
                    run_tools.borrow_mut().remove(*tool);
                    let _ = fs::remove_file(bin_dir_run.join(tool));
                }
            }
            ok_out("")
        });

    let mut inv = Inventory::default();
    inv.python.managed = true;
    inv.python.tools = BTreeSet::from(["uv".to_string(), "pre-commit".to_string()]);
    let cfg_uv_only = load_and_validate(
        r#"
python:
  enabled: true
  tools: [uv]
"#,
    )
    .expect("cfg");

    // Forward inspect/plan/verify report pre-commit pending removal.
    {
        let mut rec_ro = Reconciler::new(
            layout.state_dir.clone(),
            ReconcileOptions {
                readonly: true,
                ..ReconcileOptions::default()
            },
        );
        let mut ctx = make_ctx(
            &cfg_uv_only,
            &layout,
            &state,
            &mut rec_ro,
            &mut inv,
            &sys,
            &[],
            ModuleFlags {
                dry_run: true,
                ..ModuleFlags::default()
            },
            None,
            Some(tmp.path().to_path_buf()),
        );
        python_mod.inspect(&mut ctx).expect("python inspect");
        assert!(ctx.reconciler.rows().iter().any(|r| {
            r.state == ResourceState::Pending
                && r.expected == "absent"
                && r.observed == "present"
                && r.resource.contains("pre-commit")
        }));
        let plan = python_mod.plan(&mut ctx).expect("python plan");
        assert!(
            plan.iter()
                .any(|l| l.starts_with("- Remove") && l.contains("pre-commit")),
            "expected Remove line for pre-commit, got: {plan:?}"
        );
        assert!(!python_mod.verify(&mut ctx).expect("python verify fails"));
    }

    // Apply uninstalls pre-commit while keeping uv.
    {
        let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
        let mut ctx = make_ctx(
            &cfg_uv_only,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &sys,
            &[],
            ModuleFlags {
                no_upgrade: true,
                ..ModuleFlags::default()
            },
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(
            python_mod.apply(&mut ctx).expect("python apply"),
            ModuleOutcome::Ok
        );
        assert_eq!(ctx.tally.removed, 1);
    }
    assert!(sys.recorded().iter().any(|c| {
        c.kind == "run_quiet"
            && c.program == "env"
            && c.args
                == vec![
                    "PIPX_HOME=/opt/pipx",
                    "PIPX_BIN_DIR=/usr/local/bin",
                    "pipx",
                    "uninstall",
                    "pre-commit",
                ]
    }));
    assert_eq!(inv.python.tools, BTreeSet::from(["uv".to_string()]));
    assert!(inv.python.managed);

    // Whole-module remove uninstalls uv and removes empty /opt/pipx.
    let cfg_off = load_and_validate("python:\n  enabled: false\n").expect("cfg");
    {
        let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
        let mut ctx = make_ctx(
            &cfg_off,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &sys,
            &[],
            ModuleFlags::default(),
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(
            python_mod.remove(&mut ctx).expect("python remove"),
            ModuleOutcome::Ok
        );
        assert_eq!(ctx.tally.removed, 1);
        assert!(python_mod.verify_absent(&mut ctx).expect("verify_absent"));
    }
    assert!(!tmp.path().join("opt/pipx").exists());
    assert!(inv.python.tools.is_empty());
    assert!(!inv.python.managed);

    // When pipx is absent and venvs is non-empty, remove warns and preserves /opt/pipx unless --purge.
    fs::create_dir_all(pipx_dir.join("black")).expect("mkdir black venv");
    let no_pipx_sys = FakeSystem::new(&[]);
    let mut inv2 = Inventory::default();
    inv2.python.managed = true;
    inv2.python.tools = BTreeSet::from(["black".to_string()]);
    {
        let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
        let mut ctx = make_ctx(
            &cfg_off,
            &layout,
            &state,
            &mut rec,
            &mut inv2,
            &no_pipx_sys,
            &[],
            ModuleFlags::default(),
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(
            python_mod
                .remove(&mut ctx)
                .expect("python remove without pipx"),
            ModuleOutcome::Warned
        );
    }
    assert!(tmp.path().join("opt/pipx").exists());
    assert!(!inv2.python.managed);

    // With --purge, /opt/pipx is deleted even when venvs is non-empty.
    inv2.python.managed = true;
    inv2.python.tools = BTreeSet::from(["black".to_string()]);
    {
        let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
        let mut ctx = make_ctx(
            &cfg_off,
            &layout,
            &state,
            &mut rec,
            &mut inv2,
            &no_pipx_sys,
            &[],
            ModuleFlags {
                purge: true,
                ..ModuleFlags::default()
            },
            None,
            Some(tmp.path().to_path_buf()),
        );
        let _ = python_mod
            .remove(&mut ctx)
            .expect("python purge without pipx");
    }
    assert!(!tmp.path().join("opt/pipx").exists());
}

#[test]
fn yazi_remove_respects_repo_drift_and_cleans_package_repo_and_baseline() {
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_file.clone());
    let yazi_mod = module_by_id(ModuleId::Yazi);
    let cfg_on = load_and_validate("yazi:\n  enabled: true\n").expect("cfg");
    let cfg_off = load_and_validate("yazi:\n  enabled: false\n").expect("cfg");

    let yazi_installed = std::rc::Rc::new(RefCell::new(false));
    let probe_inst = yazi_installed.clone();
    let apt_inst = yazi_installed.clone();
    let sys = FakeSystem::new(&["apt-get", "dpkg", "dpkg-query", "gpg"])
        .with_probe(move |prog, args| match prog {
            "dpkg-query" => {
                let pkg = args.last().copied().unwrap_or("");
                let fmt = args.get(1).copied().unwrap_or("");
                if pkg == "yazi" && !*probe_inst.borrow() {
                    return fail_out(1, "not installed");
                }
                if fmt.contains("Version") {
                    ok_out("install ok installed\t0.4.0\n")
                } else {
                    ok_out("install ok installed")
                }
            }
            "apt-get" if args.first() == Some(&"-s") => ok_out("Remv yazi [0.4.0]\n"),
            _ => ok_out(""),
        })
        .with_apt(move |args| {
            if args.first() == Some(&"install") && args.contains(&"yazi") {
                *apt_inst.borrow_mut() = true;
            } else if matches!(args.first(), Some(&"remove" | &"purge")) && args.contains(&"yazi") {
                *apt_inst.borrow_mut() = false;
            }
            ok_out("")
        })
        .with_download(|url, dest| {
            assert_eq!(url, "https://yazi-rs.github.io/builds/yazi-keyring.gpg");
            fs::write(dest, b"FAKE-YAZI-KEY").expect("write yazi key");
            Ok(())
        });

    let mut inv = Inventory::default();
    let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    {
        let mut ctx = make_ctx(
            &cfg_on,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &sys,
            &[],
            ModuleFlags::default(),
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(
            yazi_mod.apply(&mut ctx).expect("yazi apply"),
            ModuleOutcome::Ok
        );
    }
    assert!(inv.yazi.managed);
    assert!(inv.yazi.installed_package);
    assert!(inv.yazi.repo_managed);

    // Re-running apply when yazi is now installed must preserve installed_package = true.
    {
        let mut ctx = make_ctx(
            &cfg_on,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &sys,
            &[],
            ModuleFlags::default(),
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(
            yazi_mod.apply(&mut ctx).expect("yazi re-apply"),
            ModuleOutcome::Ok
        );
    }
    assert!(inv.yazi.installed_package);

    let list_path = tmp.path().join("etc/apt/sources.list.d/yazi.list");
    let keyring_path = tmp.path().join("usr/share/keyrings/yazi-keyring.gpg");
    let saved_list = fs::read_to_string(&list_path).expect("read list");

    // Drifted yazi.list without --restore-config returns Drift and leaves package & repo intact.
    fs::write(&list_path, "deb https://example.invalid/ custom main\n").expect("drift list");
    {
        let mut rec_drift = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
        let mut ctx = make_ctx(
            &cfg_off,
            &layout,
            &state,
            &mut rec_drift,
            &mut inv,
            &sys,
            &[],
            ModuleFlags::default(),
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(
            yazi_mod.remove(&mut ctx).expect("yazi remove drift"),
            ModuleOutcome::Drift
        );
        assert!(!yazi_mod.verify_absent(&mut ctx).expect("still present"));
    }
    assert!(
        *yazi_installed.borrow(),
        "yazi package must remain on drift"
    );
    assert!(list_path.is_file());
    assert!(keyring_path.is_file());
    assert!(inv.yazi.managed);

    // Restore clean yazi.list -> remove deletes package, repo files, and baseline.
    fs::write(&list_path, saved_list).expect("restore list");
    {
        let mut rec_clean = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
        let mut ctx = make_ctx(
            &cfg_off,
            &layout,
            &state,
            &mut rec_clean,
            &mut inv,
            &sys,
            &[],
            ModuleFlags::default(),
            None,
            Some(tmp.path().to_path_buf()),
        );
        let plan = yazi_mod.plan_remove(&mut ctx).expect("yazi plan_remove");
        assert!(plan.iter().any(|l| l.contains("yazi")));
        assert_eq!(
            yazi_mod.remove(&mut ctx).expect("yazi remove"),
            ModuleOutcome::Ok
        );
        assert!(yazi_mod
            .verify_absent(&mut ctx)
            .expect("yazi verify_absent"));
    }
    assert!(!*yazi_installed.borrow());
    assert!(!list_path.exists());
    assert!(!keyring_path.exists());
    assert!(!rec
        .baseline_path("yazi.repository")
        .expect("baseline path")
        .exists());
    assert!(!inv.yazi.managed);
    assert!(!inv.yazi.installed_package);
    assert!(!inv.yazi.repo_managed);
}

#[test]
fn github_tools_removes_gh_and_act_individually_and_on_module_disable() {
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_file.clone());
    let gh_mod = module_by_id(ModuleId::GithubTools);

    let act_path = tmp.path().join("usr/local/bin/act");
    fs::create_dir_all(act_path.parent().expect("parent")).expect("mkdir bin");
    let gh_installed = std::rc::Rc::new(RefCell::new(false));
    let probe_gh = gh_installed.clone();
    let apt_gh = gh_installed.clone();
    let act_path_run = act_path.clone();

    let sys = FakeSystem::new(&["apt-get", "dpkg", "dpkg-query", "gpg", "bash", "gh", "act"])
        .with_probe(move |prog, args| match (prog, args.first().copied()) {
            ("dpkg-query", _) => {
                let pkg = args.last().copied().unwrap_or("");
                let fmt = args.get(1).copied().unwrap_or("");
                if pkg == "gh" && !*probe_gh.borrow() {
                    return fail_out(1, "not installed");
                }
                if fmt.contains("Version") {
                    ok_out("install ok installed\t2.60.0\n")
                } else {
                    ok_out("install ok installed")
                }
            }
            ("apt-get", Some("-s")) => ok_out("Remv gh [2.60.0]\n"),
            ("gh", Some("--version")) => ok_out("gh version 2.60.0\n"),
            ("act", Some("--version")) => ok_out("act version 0.2.68\n"),
            _ => ok_out(""),
        })
        .with_run(move |prog, _| {
            if prog == "bash" {
                fs::write(&act_path_run, b"act-bin").expect("write act");
            }
            ok_out("")
        })
        .with_apt(move |args| {
            if args.first() == Some(&"install") && args.contains(&"gh") {
                *apt_gh.borrow_mut() = true;
            } else if matches!(args.first(), Some(&"remove" | &"purge")) && args.contains(&"gh") {
                *apt_gh.borrow_mut() = false;
            }
            ok_out("")
        })
        .with_download(|url, dest| match url {
            "https://cli.github.com/packages/githubcli-archive-keyring.gpg" => {
                fs::write(dest, b"FAKE-GH-KEY").expect("write gh key");
                Ok(())
            }
            "https://raw.githubusercontent.com/nektos/act/master/install.sh" => {
                fs::write(dest, b"#!/usr/bin/env bash\n").expect("write act script");
                Ok(())
            }
            other => panic!("unexpected download url: {other}"),
        });

    let cfg_both = load_and_validate(
        r#"
github_tools:
  enabled: true
  gh: true
  act: true
"#,
    )
    .expect("cfg");
    let mut inv = Inventory::default();
    let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    {
        let mut ctx = make_ctx(
            &cfg_both,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &sys,
            &[],
            ModuleFlags::default(),
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(
            gh_mod.apply(&mut ctx).expect("apply both"),
            ModuleOutcome::Ok
        );
    }
    assert!(inv.github_tools.managed);
    assert!(inv.github_tools.gh_managed);
    assert!(inv.github_tools.gh_installed_package);
    assert!(inv.github_tools.act_managed);
    assert_eq!(
        inv.github_tools.act_path.as_deref(),
        Some("/usr/local/bin/act")
    );
    assert!(act_path.is_file());

    let list_path = tmp.path().join("etc/apt/sources.list.d/github-cli.list");
    let keyring_path = tmp
        .path()
        .join("usr/share/keyrings/githubcli-archive-keyring.gpg");
    assert!(list_path.is_file());
    assert!(keyring_path.is_file());

    // gh: true -> false: inspect/plan/verify detect dropped gh before apply removes only gh.
    let cfg_act_only = load_and_validate(
        r#"
github_tools:
  enabled: true
  gh: false
  act: true
"#,
    )
    .expect("cfg");
    {
        let mut rec_ro = Reconciler::new(
            layout.state_dir.clone(),
            ReconcileOptions {
                readonly: true,
                ..ReconcileOptions::default()
            },
        );
        let mut ctx = make_ctx(
            &cfg_act_only,
            &layout,
            &state,
            &mut rec_ro,
            &mut inv,
            &sys,
            &[],
            ModuleFlags {
                dry_run: true,
                ..ModuleFlags::default()
            },
            None,
            Some(tmp.path().to_path_buf()),
        );
        gh_mod.inspect(&mut ctx).expect("inspect dropped gh");
        assert!(ctx.reconciler.rows().iter().any(|r| {
            r.state == ResourceState::Pending && r.expected == "absent" && r.observed == "present"
        }));
        let plan = gh_mod.plan(&mut ctx).expect("plan dropped gh");
        assert!(plan
            .iter()
            .any(|l| l.starts_with("- Remove") && l.contains("gh")));
        assert!(!gh_mod
            .verify(&mut ctx)
            .expect("verify fails for dropped gh"));
    }
    {
        let mut rec2 = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
        let mut ctx = make_ctx(
            &cfg_act_only,
            &layout,
            &state,
            &mut rec2,
            &mut inv,
            &sys,
            &[],
            ModuleFlags {
                no_upgrade: true,
                ..ModuleFlags::default()
            },
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(
            gh_mod.apply(&mut ctx).expect("apply drop gh"),
            ModuleOutcome::Ok
        );
    }
    assert!(!*gh_installed.borrow());
    assert!(!list_path.exists());
    assert!(!keyring_path.exists());
    assert!(!rec
        .baseline_path("github_tools.repository")
        .expect("path")
        .exists());
    assert!(!inv.github_tools.gh_managed);
    assert!(!inv.github_tools.gh_installed_package);
    assert!(inv.github_tools.act_managed);
    assert!(inv.github_tools.managed);
    assert!(
        act_path.is_file(),
        "act must stay intact when only gh disabled"
    );

    // act: true -> false: verify fails while binary exists, then apply removes /usr/local/bin/act.
    let cfg_none = load_and_validate(
        r#"
github_tools:
  enabled: true
  gh: false
  act: false
"#,
    )
    .expect("cfg");
    {
        let mut rec_ro = Reconciler::new(
            layout.state_dir.clone(),
            ReconcileOptions {
                readonly: true,
                ..ReconcileOptions::default()
            },
        );
        let mut ctx = make_ctx(
            &cfg_none,
            &layout,
            &state,
            &mut rec_ro,
            &mut inv,
            &sys,
            &[],
            ModuleFlags {
                dry_run: true,
                ..ModuleFlags::default()
            },
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert!(!gh_mod
            .verify(&mut ctx)
            .expect("verify fails for dropped act"));
    }
    {
        let mut rec3 = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
        let mut ctx = make_ctx(
            &cfg_none,
            &layout,
            &state,
            &mut rec3,
            &mut inv,
            &sys,
            &[],
            ModuleFlags::default(),
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(
            gh_mod.apply(&mut ctx).expect("apply drop act"),
            ModuleOutcome::Ok
        );
        assert_eq!(ctx.tally.removed, 1);
    }
    assert!(!act_path.exists());
    assert!(!inv.github_tools.act_managed);
    assert!(!inv.github_tools.managed);

    // Whole-module disable cleans up both gh and act and passes verify_absent.
    fs::write(&act_path, b"act-bin").expect("recreate act");
    inv.github_tools.managed = true;
    inv.github_tools.act_managed = true;
    inv.github_tools.act_path = Some("/usr/local/bin/act".to_string());
    let cfg_off = load_and_validate("github_tools:\n  enabled: false\n").expect("cfg");
    {
        let mut rec4 = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
        let mut ctx = make_ctx(
            &cfg_off,
            &layout,
            &state,
            &mut rec4,
            &mut inv,
            &sys,
            &[],
            ModuleFlags::default(),
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert!(!gh_mod
            .verify_absent(&mut ctx)
            .expect("absent false before remove"));
        assert_eq!(
            gh_mod.remove(&mut ctx).expect("module remove"),
            ModuleOutcome::Ok
        );
        assert!(gh_mod
            .verify_absent(&mut ctx)
            .expect("absent true after remove"));
    }
    assert!(!act_path.exists());
    assert!(!inv.github_tools.managed);
}

#[test]
fn apt_plan_and_plan_remove_propagate_dpkg_query_errors() {
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_file.clone());
    let apt_mod = module_by_id(ModuleId::Apt);

    let sys = FakeSystem::new(&["dpkg-query"]).with_probe(|prog, _| {
        if prog == "dpkg-query" {
            return Err(RuntimeError::CommandFailed {
                command: "dpkg-query".to_string(),
                status: 127,
                message: "dpkg-query spawn failed".to_string(),
            });
        }
        ok_out("")
    });

    let mut inv = Inventory::default();
    inv.apt.managed = true;
    inv.apt.installed_packages = BTreeSet::from(["btop".to_string()]);
    let cfg_on = load_and_validate("apt:\n  enabled: true\n  packages: {}\n").expect("cfg");
    let cfg_off = load_and_validate("apt:\n  enabled: false\n").expect("cfg");
    let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());

    {
        let mut ctx = make_ctx(
            &cfg_on,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &sys,
            &[],
            ModuleFlags {
                dry_run: true,
                ..ModuleFlags::default()
            },
            None,
            Some(tmp.path().to_path_buf()),
        );
        let err = apt_mod
            .plan(&mut ctx)
            .expect_err("apt plan must propagate dpkg-query error");
        assert!(err.to_string().contains("dpkg-query spawn failed"));
    }
    {
        let mut ctx = make_ctx(
            &cfg_off,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &sys,
            &[],
            ModuleFlags {
                dry_run: true,
                ..ModuleFlags::default()
            },
            None,
            Some(tmp.path().to_path_buf()),
        );
        let err = apt_mod
            .plan_remove(&mut ctx)
            .expect_err("apt plan_remove must propagate dpkg-query error");
        assert!(err.to_string().contains("dpkg-query spawn failed"));
    }
}

#[test]
fn python_plan_remove_omits_opt_pipx_when_directory_absent() {
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_file.clone());
    let python_mod = module_by_id(ModuleId::Python);
    let sys = FakeSystem::new(&[]);
    let cfg_off = load_and_validate("python:\n  enabled: false\n").expect("cfg");
    let mut inv = Inventory::default();
    inv.python.managed = true;

    for purge in [false, true] {
        let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
        let mut ctx = make_ctx(
            &cfg_off,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &sys,
            &[],
            ModuleFlags {
                dry_run: true,
                purge,
                ..ModuleFlags::default()
            },
            None,
            Some(tmp.path().to_path_buf()),
        );
        let lines = python_mod.plan_remove(&mut ctx).expect("plan_remove");
        assert_eq!(lines, vec!["No tracked pipx tools to remove".to_string()]);
    }
}

#[test]
fn yazi_and_github_tools_skip_protected_packages_and_preserve_repo_when_kept() {
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_file.clone());
    let yazi_mod = module_by_id(ModuleId::Yazi);
    let gh_mod = module_by_id(ModuleId::GithubTools);

    let yazi_list = tmp.path().join("etc/apt/sources.list.d/yazi.list");
    let yazi_key = tmp.path().join("usr/share/keyrings/yazi-keyring.gpg");
    let gh_list = tmp.path().join("etc/apt/sources.list.d/github-cli.list");
    let gh_key = tmp
        .path()
        .join("usr/share/keyrings/githubcli-archive-keyring.gpg");
    fs::create_dir_all(yazi_list.parent().expect("parent")).expect("mkdir list");
    fs::create_dir_all(yazi_key.parent().expect("parent")).expect("mkdir key");
    fs::write(
        &yazi_list,
        "deb https://yazi-rs.github.io/builds/ stable main\n",
    )
    .expect("yazi list");
    fs::write(&yazi_key, b"FAKE-YAZI-KEY").expect("yazi key");
    fs::write(
        &gh_list,
        "deb https://cli.github.com/packages stable main\n",
    )
    .expect("gh list");
    fs::write(&gh_key, b"FAKE-GH-KEY").expect("gh key");

    // Seed clean baselines matching the repo files so drift does not fire.
    let mut seed_rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let yazi_key_hash = sha256_hex(b"FAKE-YAZI-KEY");
    let gh_key_hash = sha256_hex(b"FAKE-GH-KEY");
    let yazi_obs = format!(
        r#"{{"key":"{yazi_key_hash}","source":"deb https://yazi-rs.github.io/builds/ stable main"}}"#
    );
    let gh_obs = format!(
        r#"{{"key":"{gh_key_hash}","source":"deb https://cli.github.com/packages stable main"}}"#
    );
    seed_rec
        .accept(
            ModuleId::Yazi,
            "yazi.repository",
            None,
            &yazi_obs,
            &yazi_obs,
            true,
        )
        .expect("seed yazi baseline");
    seed_rec
        .accept(
            ModuleId::GithubTools,
            "github_tools.repository",
            None,
            &gh_obs,
            &gh_obs,
            true,
        )
        .expect("seed gh baseline");

    let mut inv = Inventory::default();
    inv.yazi.managed = true;
    inv.yazi.installed_package = true;
    inv.yazi.repo_managed = true;
    inv.github_tools.managed = true;
    inv.github_tools.gh_managed = true;
    inv.github_tools.gh_installed_package = true;

    let sys_installed =
        FakeSystem::new(&["apt-get", "dpkg-query", "gpg"]).with_probe(|prog, args| match prog {
            "dpkg-query" => ok_out("install ok installed"),
            "apt-get" if args.first() == Some(&"-s") => {
                ok_out("Remv yazi [0.4.0]\nRemv gh [2.60.0]\n")
            }
            _ => ok_out(""),
        });

    // 1. Directly protected via enabled apt.packages: [yazi, gh].
    let cfg_protected = load_and_validate(
        r#"
apt:
  enabled: true
  packages:
    extra: [yazi, gh]
yazi:
  enabled: false
github_tools:
  enabled: false
"#,
    )
    .expect("cfg");
    {
        let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
        let mut ctx = make_ctx(
            &cfg_protected,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &sys_installed,
            &[],
            ModuleFlags::default(),
            None,
            Some(tmp.path().to_path_buf()),
        );
        yazi_mod
            .inspect_remove(&mut ctx)
            .expect("yazi inspect_remove");
        gh_mod.inspect_remove(&mut ctx).expect("gh inspect_remove");
        assert!(
            ctx.reconciler.rows().is_empty(),
            "protected yazi/gh should not emit pending or drifted rows: {:?}",
            ctx.reconciler.rows()
        );
        assert!(yazi_mod
            .verify_absent(&mut ctx)
            .expect("yazi verify_absent"));
        assert!(gh_mod.verify_absent(&mut ctx).expect("gh verify_absent"));
        assert_eq!(
            yazi_mod.remove(&mut ctx).expect("yazi remove"),
            ModuleOutcome::Warned
        );
        assert_eq!(
            gh_mod.remove(&mut ctx).expect("gh remove"),
            ModuleOutcome::Warned
        );
    }
    assert!(yazi_list.is_file());
    assert!(yazi_key.is_file());
    assert!(gh_list.is_file());
    assert!(gh_key.is_file());
    assert!(inv.yazi.installed_package && inv.yazi.repo_managed && inv.yazi.managed);
    assert!(
        inv.github_tools.gh_installed_package
            && inv.github_tools.gh_managed
            && inv.github_tools.managed
    );
    assert!(!sys_installed.recorded().iter().any(|c| c.kind == "run_apt"));

    // Forward verify on github_tools with gh disabled but directly protected returns true.
    let cfg_gh_forward = load_and_validate(
        r#"
apt:
  enabled: true
  packages:
    extra: [gh]
github_tools:
  enabled: true
  gh: false
  act: false
"#,
    )
    .expect("cfg");
    {
        let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
        let mut ctx = make_ctx(
            &cfg_gh_forward,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &sys_installed,
            &[],
            ModuleFlags {
                verify: true,
                ..ModuleFlags::default()
            },
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert!(gh_mod
            .verify(&mut ctx)
            .expect("gh forward verify skips protected"));
    }

    // 2. Cascade-blocked (not directly protected) also preserves both repos and inventory flags.
    let cfg_cascade = load_and_validate(
        r#"
python:
  enabled: true
yazi:
  enabled: false
github_tools:
  enabled: false
"#,
    )
    .expect("cfg");
    let sys_cascade =
        FakeSystem::new(&["apt-get", "dpkg-query", "gpg"]).with_probe(|prog, args| match prog {
            "dpkg-query" => ok_out("install ok installed"),
            "apt-get" if args.first() == Some(&"-s") => {
                let pkg = args.last().copied().unwrap_or("");
                ok_out(&format!("Remv {pkg} [1.0]\nRemv pipx [1.4.3]\n"))
            }
            _ => ok_out(""),
        });
    {
        let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
        let mut ctx = make_ctx(
            &cfg_cascade,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &sys_cascade,
            &[],
            ModuleFlags::default(),
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(
            yazi_mod.remove(&mut ctx).expect("yazi cascade remove"),
            ModuleOutcome::Warned
        );
        assert_eq!(
            gh_mod.remove(&mut ctx).expect("gh cascade remove"),
            ModuleOutcome::Warned
        );
    }
    assert!(yazi_list.is_file());
    assert!(yazi_key.is_file());
    assert!(gh_list.is_file());
    assert!(gh_key.is_file());
    assert!(inv.yazi.installed_package && inv.yazi.repo_managed && inv.yazi.managed);
    assert!(
        inv.github_tools.gh_installed_package
            && inv.github_tools.gh_managed
            && inv.github_tools.managed
    );
    assert!(!sys_cascade.recorded().iter().any(|c| c.kind == "run_apt"));
}

#[test]
fn module_ctx_is_legacy_returns_false_for_removed_and_skipped() {
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_file.clone());
    state.set("module.docker.status", "removed").expect("set");
    state.set("module.shell.status", "skipped").expect("set");
    state.set("module.yazi.status", "ok").expect("set");

    let cfg = Config::default();
    let sys = FakeSystem::new(&[]);
    let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let mut inv = Inventory::default();
    let ctx = make_ctx(
        &cfg,
        &layout,
        &state,
        &mut rec,
        &mut inv,
        &sys,
        &[],
        ModuleFlags::default(),
        None,
        None,
    );

    assert!(!ctx.is_legacy(ModuleId::Docker));
    assert!(!ctx.is_legacy(ModuleId::Shell));
    assert!(ctx.is_legacy(ModuleId::Yazi));
    assert!(!ctx.is_legacy(ModuleId::Apt));
}

#[test]
fn docker_remove_preserves_data_by_default_deletes_on_purge_and_handles_dropped_and_deleted_users()
{
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_file.clone());
    let docker_mod = module_by_id(ModuleId::Docker);

    let alice = TargetAccount {
        name: "alice".to_string(),
        uid: 1000,
        gid: 1000,
        home: PathBuf::from("/home/alice"),
        shell: "/bin/bash".to_string(),
    };
    let bob = TargetAccount {
        name: "bob".to_string(),
        uid: 1001,
        gid: 1001,
        home: PathBuf::from("/home/bob"),
        shell: "/bin/bash".to_string(),
    };
    let alice_key = format!("docker.group.{}", sha256_hex(b"alice:1000:/home/alice\n"));
    let bob_key = format!("docker.group.{}", sha256_hex(b"bob:1001:/home/bob\n"));

    let docker_pkgs = [
        "docker-ce",
        "docker-ce-cli",
        "containerd.io",
        "docker-buildx-plugin",
        "docker-compose-plugin",
    ];
    let installed_pkgs = Arc::new(std::sync::Mutex::new(
        BTreeSet::from(["containerd.io".to_string()]), // pre-existing package
    ));
    let alice_in_docker = Arc::new(AtomicBool::new(false));
    let bob_in_docker = Arc::new(AtomicBool::new(false));
    let docker_active = Arc::new(AtomicBool::new(false));
    let docker_enabled = Arc::new(AtomicBool::new(false));

    let p_pkgs = installed_pkgs.clone();
    let a_pkgs = installed_pkgs.clone();
    let p_alice = alice_in_docker.clone();
    let p_bob = bob_in_docker.clone();
    let p_en = docker_enabled.clone();
    let r_alice = alice_in_docker.clone();
    let r_bob = bob_in_docker.clone();
    let r_act = docker_active.clone();
    let r_en = docker_enabled.clone();
    let s_act = docker_active.clone();
    let s_en = docker_enabled.clone();

    let sys = FakeSystem::new(&[
        "apt-get",
        "dpkg",
        "dpkg-query",
        "systemctl",
        "gpg",
        "docker",
        "getent",
        "gpasswd",
    ])
    .with_probe(move |prog, args| match (prog, args.first().copied()) {
        ("lsb_release", Some("-cs")) => ok_out("noble\n"),
        ("getent", Some("passwd")) => match args.get(1).copied() {
            Some("alice") => ok_out("alice:x:1000:1000::/home/alice:/bin/bash\n"),
            Some("bob") => ok_out("bob:x:1001:1001::/home/bob:/bin/bash\n"),
            _ => fail_out(2, ""),
        },
        ("dpkg-query", _) => {
            let pkg = args.last().copied().unwrap_or("");
            let fmt = args.get(1).copied().unwrap_or("");
            if p_pkgs.lock().expect("pkgs").contains(pkg) {
                if fmt.contains("Version") {
                    ok_out("install ok installed\t27.0.0\n")
                } else {
                    ok_out("install ok installed")
                }
            } else {
                fail_out(1, "not installed")
            }
        }
        ("id", Some("-nG")) => match args.get(1).copied() {
            Some("alice") if p_alice.load(Ordering::Acquire) => ok_out("alice docker\n"),
            Some("bob") if p_bob.load(Ordering::Acquire) => ok_out("bob docker\n"),
            Some(user) => ok_out(&format!("{user}\n")),
            None => fail_out(1, "missing user"),
        },
        ("systemctl", Some("is-enabled")) => {
            if p_en.load(Ordering::Acquire) {
                ok_out("enabled\n")
            } else {
                ok_out("disabled\n")
            }
        }
        ("apt-get", Some("-s")) => {
            let lines: String = args[2..]
                .iter()
                .map(|p| format!("Remv {p} [27.0.0]\n"))
                .collect();
            ok_out(&lines)
        }
        _ => ok_out(""),
    })
    .with_run(move |prog, args| match (prog, args) {
        ("usermod", ["-aG", "docker", "alice"]) => {
            r_alice.store(true, Ordering::Release);
            ok_out("")
        }
        ("usermod", ["-aG", "docker", "bob"]) => {
            r_bob.store(true, Ordering::Release);
            ok_out("")
        }
        ("gpasswd", ["-d", "alice", "docker"]) => {
            r_alice.store(false, Ordering::Release);
            ok_out("")
        }
        ("gpasswd", ["-d", "bob", "docker"]) => {
            r_bob.store(false, Ordering::Release);
            ok_out("")
        }
        ("systemctl", ["disable", "--now", "docker.service"]) => {
            r_en.store(false, Ordering::Release);
            r_act.store(false, Ordering::Release);
            ok_out("")
        }
        _ => ok_out(""),
    })
    .with_status(move |prog, args| match (prog, args) {
        ("systemctl", ["enable", "docker"]) => {
            s_en.store(true, Ordering::Release);
            0
        }
        ("systemctl", ["start", "docker"]) => {
            s_act.store(true, Ordering::Release);
            0
        }
        ("systemctl", ["is-active", "--quiet", "docker"]) => {
            if s_act.load(Ordering::Acquire) {
                0
            } else {
                3
            }
        }
        ("systemctl", ["is-enabled", "--quiet", "docker"]) => {
            if s_en.load(Ordering::Acquire) {
                0
            } else {
                1
            }
        }
        _ => 0,
    })
    .with_apt(move |args| {
        match args.first().copied() {
            Some("install") => {
                let mut set = a_pkgs.lock().expect("pkgs");
                for arg in args {
                    if docker_pkgs.contains(arg) {
                        set.insert((*arg).to_string());
                    }
                }
            }
            Some("remove" | "purge") => {
                let mut set = a_pkgs.lock().expect("pkgs");
                for arg in args {
                    set.remove(*arg);
                }
            }
            _ => {}
        }
        ok_out("")
    })
    .with_download(|_, dest| {
        fs::write(dest, b"FAKE-DOCKER-GPG-KEY").expect("write key");
        Ok(())
    });

    let cfg_both =
        load_and_validate("users: [alice, bob]\ndocker:\n  enabled: true\n").expect("cfg");
    let both_users = vec![alice.clone(), bob.clone()];
    let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let mut inv = Inventory::default();

    // 1. Apply with alice + bob: records newly installed packages (excluding pre-existing containerd.io).
    {
        let mut ctx = make_ctx(
            &cfg_both,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &sys,
            &both_users,
            ModuleFlags::default(),
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(
            docker_mod.apply(&mut ctx).expect("docker apply"),
            ModuleOutcome::Ok
        );
    }
    assert!(inv.docker.managed);
    assert!(inv.docker.repo_managed);
    assert!(inv.docker.service_managed);
    assert!(!inv.docker.installed_packages.contains("containerd.io"));
    assert!(inv.docker.installed_packages.contains("docker-ce"));
    assert!(inv.docker.installed_packages.contains("docker-ce-cli"));
    assert!(inv
        .docker
        .installed_packages
        .contains("docker-buildx-plugin"));
    assert!(inv
        .docker
        .installed_packages
        .contains("docker-compose-plugin"));
    assert_eq!(
        inv.docker.group_users,
        BTreeSet::from(["alice".to_string(), "bob".to_string()])
    );

    // 2. Same config with users=[] OR cli_users_explicit=true must NOT drop bob.
    let cfg_empty_users = load_and_validate("users: []\ndocker:\n  enabled: true\n").expect("cfg");
    let cfg_alice_only =
        load_and_validate("users: [alice]\ndocker:\n  enabled: true\n").expect("cfg");
    let alice_only = vec![alice.clone()];
    {
        let mut rec_ro = Reconciler::new(
            layout.state_dir.clone(),
            ReconcileOptions {
                readonly: true,
                ..ReconcileOptions::default()
            },
        );
        let mut ctx_empty = make_ctx(
            &cfg_empty_users,
            &layout,
            &state,
            &mut rec_ro,
            &mut inv,
            &sys,
            &alice_only,
            ModuleFlags {
                dry_run: true,
                ..ModuleFlags::default()
            },
            None,
            Some(tmp.path().to_path_buf()),
        );
        docker_mod
            .inspect(&mut ctx_empty)
            .expect("inspect empty users");
        assert!(!ctx_empty
            .reconciler
            .rows()
            .iter()
            .any(|r| r.resource == bob_key));
        assert!(docker_mod
            .verify(&mut ctx_empty)
            .expect("verify empty users"));
        assert_eq!(
            docker_mod.apply(&mut ctx_empty).expect("apply empty users"),
            ModuleOutcome::Ok
        );
    }
    assert!(bob_in_docker.load(Ordering::Acquire));
    assert!(inv.docker.group_users.contains("bob"));

    {
        let mut ctx_cli = make_ctx(
            &cfg_alice_only,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &sys,
            &alice_only,
            ModuleFlags {
                cli_users_explicit: true,
                ..ModuleFlags::default()
            },
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(
            docker_mod
                .apply(&mut ctx_cli)
                .expect("apply cli_users_explicit"),
            ModuleOutcome::Ok
        );
        assert!(docker_mod
            .verify(&mut ctx_cli)
            .expect("verify cli_users_explicit"));
    }
    assert!(bob_in_docker.load(Ordering::Acquire));
    assert!(inv.docker.group_users.contains("bob"));

    // 3. Dropped user bob when config.users=["alice"], cli_users_explicit=false:
    // forward inspect/plan/verify flag bob; apply removes bob via gpasswd -d and clears bob baseline.
    {
        let mut rec_ro = Reconciler::new(
            layout.state_dir.clone(),
            ReconcileOptions {
                readonly: true,
                ..ReconcileOptions::default()
            },
        );
        let mut ctx_plan = make_ctx(
            &cfg_alice_only,
            &layout,
            &state,
            &mut rec_ro,
            &mut inv,
            &sys,
            &alice_only,
            ModuleFlags {
                dry_run: true,
                ..ModuleFlags::default()
            },
            None,
            Some(tmp.path().to_path_buf()),
        );
        docker_mod
            .inspect(&mut ctx_plan)
            .expect("inspect dropped bob");
        assert!(ctx_plan.reconciler.rows().iter().any(|r| {
            r.resource == bob_key
                && r.state == ResourceState::Pending
                && r.expected == "absent"
                && r.observed == "present"
        }));
        let plan = docker_mod.plan(&mut ctx_plan).expect("plan dropped bob");
        assert!(plan
            .iter()
            .any(|l| l.contains("- Remove bob from docker group")));
        assert!(!docker_mod.verify(&mut ctx_plan).expect("verify flags bob"));
    }
    {
        let mut ctx_drop = make_ctx(
            &cfg_alice_only,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &sys,
            &alice_only,
            ModuleFlags::default(),
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(
            docker_mod.apply(&mut ctx_drop).expect("drop bob"),
            ModuleOutcome::Ok
        );
        assert!(ctx_drop
            .notes
            .iter()
            .any(|n| n.kind == NoteKind::Session && n.message.contains("bob")));
        assert_eq!(ctx_drop.tally.removed, 1);
    }
    assert!(!bob_in_docker.load(Ordering::Acquire));
    assert!(!inv.docker.group_users.contains("bob"));
    assert!(!rec.baseline_path(&bob_key).expect("bob key").exists());
    assert!(alice_in_docker.load(Ordering::Acquire));
    assert!(rec.baseline_path(&alice_key).expect("alice key").is_file());

    // 4. Review Focus #3: deleted OS user "ghost" in inventory.docker.group_users -> warns, removes from inventory, continues.
    inv.docker.group_users.insert("ghost".to_string());
    let data_dir = tmp.path().join("var/lib/docker");
    let containerd_dir = tmp.path().join("var/lib/containerd");
    let etc_docker_dir = tmp.path().join("etc/docker");
    fs::create_dir_all(&data_dir).expect("mkdir docker data");
    fs::write(data_dir.join("sentinel"), b"keep-me").expect("write sentinel");
    fs::create_dir_all(&containerd_dir).expect("mkdir containerd");
    fs::create_dir_all(&etc_docker_dir).expect("mkdir etc/docker");

    // First verify drift check aborts BEFORE mutating when docker.list was modified locally.
    let cfg_off = load_and_validate("docker:\n  enabled: false\n").expect("cfg off");
    let list_path = tmp.path().join("etc/apt/sources.list.d/docker.list");
    let orig_list = fs::read_to_string(&list_path).expect("read docker.list");
    fs::write(&list_path, "deb https://example.com/custom stable main\n").expect("drift list");
    {
        let mut ctx_drift = make_ctx(
            &cfg_off,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &sys,
            &alice_only,
            ModuleFlags::default(),
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(
            docker_mod.remove(&mut ctx_drift).expect("drift on remove"),
            ModuleOutcome::Drift
        );
    }
    assert!(docker_active.load(Ordering::Acquire));
    assert!(alice_in_docker.load(Ordering::Acquire));
    assert!(inv.docker.managed);
    fs::write(&list_path, orig_list).expect("restore docker.list");

    // 5. Whole-module remove without --purge: stops docker, removes owned pkgs (leaving pre-existing containerd.io),
    // removes repo/groups, skips ghost with warning, preserves /var/lib/docker + emits Info note.
    {
        let mut rec_ro = Reconciler::new(
            layout.state_dir.clone(),
            ReconcileOptions {
                readonly: true,
                ..ReconcileOptions::default()
            },
        );
        let mut ctx_plan_rm = make_ctx(
            &cfg_off,
            &layout,
            &state,
            &mut rec_ro,
            &mut inv,
            &sys,
            &alice_only,
            ModuleFlags {
                dry_run: true,
                ..ModuleFlags::default()
            },
            None,
            Some(tmp.path().to_path_buf()),
        );
        docker_mod
            .inspect_remove(&mut ctx_plan_rm)
            .expect("inspect_remove");
        assert!(
            ctx_plan_rm
                .reconciler
                .rows()
                .iter()
                .any(|r| r.state == ResourceState::Pending
                    && r.resource == "docker.package.docker-ce")
        );
        let rm_plan = docker_mod
            .plan_remove(&mut ctx_plan_rm)
            .expect("plan_remove");
        assert!(rm_plan.iter().any(|l| l.contains("preserved")));
    }
    {
        let mut ctx_rm = make_ctx(
            &cfg_off,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &sys,
            &alice_only,
            ModuleFlags::default(),
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(
            docker_mod.remove(&mut ctx_rm).expect("docker remove"),
            ModuleOutcome::Warned
        );
        assert!(ctx_rm
            .notes
            .iter()
            .any(|n| n.kind == NoteKind::Warning && n.message.contains("ghost")));
        assert!(ctx_rm.notes.iter().any(|n| n.kind == NoteKind::Info
            && n.message.contains("/var/lib/docker")
            && n.message.contains("--purge")));
        assert!(ctx_rm
            .notes
            .iter()
            .any(|n| n.kind == NoteKind::Session && n.message.contains("alice")));
        assert!(docker_mod
            .verify_absent(&mut ctx_rm)
            .expect("verify_absent"));
    }
    assert!(!docker_active.load(Ordering::Acquire));
    assert!(!docker_enabled.load(Ordering::Acquire));
    assert!(!alice_in_docker.load(Ordering::Acquire));
    assert!(installed_pkgs
        .lock()
        .expect("pkgs")
        .contains("containerd.io"));
    assert!(!installed_pkgs.lock().expect("pkgs").contains("docker-ce"));
    assert!(!list_path.exists());
    assert!(!tmp.path().join("etc/apt/keyrings/docker.gpg").exists());
    assert!(!rec.baseline_path(&alice_key).expect("alice key").exists());
    assert!(!rec
        .baseline_path("docker.service.docker")
        .expect("svc key")
        .exists());
    assert!(!inv.docker.managed);
    assert!(inv.docker.group_users.is_empty());
    assert!(inv.docker.installed_packages.is_empty());
    assert!(
        data_dir.join("sentinel").is_file(),
        "/var/lib/docker must be preserved without --purge"
    );
    assert!(containerd_dir.is_dir());
    assert!(etc_docker_dir.is_dir());

    // 6. Whole-module remove with --purge deletes /var/lib/docker, /var/lib/containerd, /etc/docker.
    inv.docker.managed = true;
    // Also verify symlink at /var/lib/containerd is unlinked rather than following into target dir!
    let outside = tmp.path().join("outside-keep");
    fs::create_dir_all(&outside).expect("mkdir outside");
    fs::write(outside.join("secret"), b"do-not-delete").expect("write secret");
    fs::remove_dir_all(&containerd_dir).expect("rm dir");
    std::os::unix::fs::symlink(&outside, &containerd_dir).expect("symlink containerd");
    {
        let mut ctx_purge = make_ctx(
            &cfg_off,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &sys,
            &alice_only,
            ModuleFlags {
                purge: true,
                ..ModuleFlags::default()
            },
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(
            docker_mod.remove(&mut ctx_purge).expect("docker purge"),
            ModuleOutcome::Ok
        );
    }
    assert!(!data_dir.exists());
    assert!(fs::symlink_metadata(&containerd_dir).is_err());
    assert!(
        outside.join("secret").is_file(),
        "purge must unlink symlink without deleting target"
    );
    assert!(!etc_docker_dir.exists());
    assert!(!inv.docker.managed);
}

#[test]
fn docker_remove_keeps_repo_and_service_when_owned_package_protected() {
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_file.clone());
    let docker_mod = module_by_id(ModuleId::Docker);

    let list_path = tmp.path().join("etc/apt/sources.list.d/docker.list");
    let key_path = tmp.path().join("etc/apt/keyrings/docker.gpg");
    fs::create_dir_all(list_path.parent().expect("parent")).expect("mkdir");
    fs::create_dir_all(key_path.parent().expect("parent")).expect("mkdir");
    fs::write(
        &list_path,
        "deb https://download.docker.com/linux/ubuntu noble stable\n",
    )
    .expect("write list");
    fs::write(&key_path, b"FAKE-KEY").expect("write key");

    let mut inv = Inventory::default();
    inv.docker.managed = true;
    inv.docker.repo_managed = true;
    inv.docker.service_managed = true;
    inv.docker
        .installed_packages
        .insert("docker-ce".to_string());

    let cfg = load_and_validate(
        r#"
apt:
  enabled: true
  packages:
    core: [docker-ce]
docker:
  enabled: false
"#,
    )
    .expect("cfg");
    let sys =
        FakeSystem::new(&["apt-get", "dpkg-query", "systemctl", "gpg"]).with_probe(|prog, args| {
            match (prog, args.first().copied()) {
                ("dpkg-query", _) => ok_out("install ok installed"),
                ("systemctl", Some("is-enabled")) => ok_out("enabled\n"),
                _ => ok_out(""),
            }
        });
    let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    {
        let mut ctx = make_ctx(
            &cfg,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &sys,
            &[],
            ModuleFlags::default(),
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(
            docker_mod
                .remove(&mut ctx)
                .expect("docker remove protected"),
            ModuleOutcome::Warned
        );
        assert!(docker_mod
            .verify_absent(&mut ctx)
            .expect("verify_absent skips protected"));
    }
    assert!(list_path.is_file());
    assert!(key_path.is_file());
    assert!(inv.docker.installed_packages.contains("docker-ce"));
    assert!(inv.docker.repo_managed);
    assert!(inv.docker.service_managed);
    assert!(inv.docker.managed);
    assert!(!sys.recorded().iter().any(|c| c.kind == "run_apt"));
}

#[test]
fn docker_remove_keeps_services_groups_and_repo_when_owned_package_cascade_blocked() {
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_file.clone());
    let docker_mod = module_by_id(ModuleId::Docker);

    let list_path = tmp.path().join("etc/apt/sources.list.d/docker.list");
    let key_path = tmp.path().join("etc/apt/keyrings/docker.gpg");
    fs::create_dir_all(list_path.parent().expect("parent")).expect("mkdir");
    fs::create_dir_all(key_path.parent().expect("parent")).expect("mkdir");
    let list_content = "deb https://download.docker.com/linux/ubuntu noble stable\n";
    let key_content = b"FAKE-DOCKER-KEY";
    fs::write(&list_path, list_content).expect("write list");
    fs::write(&key_path, key_content).expect("write key");

    let alice_key = format!("docker.group.{}", sha256_hex(b"alice:1000:/home/alice\n"));
    let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let repo_json = format!(
        r#"{{"key":"{}","source":"{}"}}"#,
        sha256_hex(key_content),
        list_content.trim()
    );
    rec.accept(
        ModuleId::Docker,
        "docker.repository",
        None,
        &repo_json,
        &repo_json,
        true,
    )
    .expect("seed repo baseline");
    rec.accept(
        ModuleId::Docker,
        "docker.service.docker",
        None,
        "enabled",
        "enabled",
        true,
    )
    .expect("seed service baseline");
    rec.accept(
        ModuleId::Docker,
        &alice_key,
        None,
        "present",
        "present",
        true,
    )
    .expect("seed alice baseline");

    let mut inv = Inventory::default();
    inv.docker.managed = true;
    inv.docker.repo_managed = true;
    inv.docker.service_managed = true;
    inv.docker
        .installed_packages
        .insert("docker-ce".to_string());
    inv.docker.group_users.insert("alice".to_string());

    // docker-ce is NOT directly protected, but removing it cascades into protected `pipx`.
    let cfg = load_and_validate(
        r#"
python:
  enabled: true
docker:
  enabled: false
"#,
    )
    .expect("cfg");
    let sys = FakeSystem::new(&[
        "apt-get",
        "dpkg-query",
        "systemctl",
        "gpg",
        "getent",
        "gpasswd",
    ])
    .with_probe(|prog, args| match (prog, args.first().copied()) {
        ("dpkg-query", _) => ok_out("install ok installed"),
        ("apt-get", Some("-s")) => ok_out("Remv docker-ce [27.0.0]\nRemv pipx [1.4.3]\n"),
        ("systemctl", Some("is-enabled")) => ok_out("enabled\n"),
        ("getent", Some("passwd")) => ok_out("alice:x:1000:1000::/home/alice:/bin/bash\n"),
        ("id", Some("-nG")) => ok_out("alice docker\n"),
        _ => ok_out(""),
    });

    {
        let mut ctx = make_ctx(
            &cfg,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &sys,
            &[],
            ModuleFlags::default(),
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(
            docker_mod
                .remove(&mut ctx)
                .expect("docker remove cascade-blocked"),
            ModuleOutcome::Warned
        );
        assert!(ctx.notes.iter().any(|n| {
            n.kind == NoteKind::Warning
                && n.message.contains("docker-ce")
                && n.message.contains("pipx")
        }));
    }

    let calls = sys.recorded();
    assert!(!calls.iter().any(|c| c.kind == "run_apt"));
    assert!(
        !calls
            .iter()
            .any(|c| c.program == "systemctl"
                && c.args.first().map(String::as_str) == Some("disable")),
        "services must stay enabled/running when docker-ce is cascade-blocked"
    );
    assert!(
        !calls.iter().any(|c| c.program == "gpasswd"),
        "group memberships must stay intact when docker-ce is cascade-blocked"
    );
    assert!(list_path.is_file());
    assert!(key_path.is_file());
    assert!(rec.baseline_path(&alice_key).expect("alice key").is_file());
    assert!(rec
        .baseline_path("docker.service.docker")
        .expect("service key")
        .is_file());
    assert!(inv.docker.installed_packages.contains("docker-ce"));
    assert!(inv.docker.group_users.contains("alice"));
    assert!(inv.docker.repo_managed);
    assert!(inv.docker.service_managed);
    assert!(inv.docker.managed);
}

#[test]
fn github_tools_act_no_upgrade_does_not_claim_preexisting_act() {
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_file.clone());
    let act_bin = tmp.path().join("usr/local/bin/act");
    fs::create_dir_all(act_bin.parent().expect("bin")).expect("mkdir bin");
    fs::write(&act_bin, b"preexisting-act").expect("write act");

    let cfg_on = load_and_validate("github_tools:\n  enabled: true\n  gh: false\n  act: true\n")
        .expect("cfg on");
    let cfg_off = load_and_validate("github_tools:\n  enabled: false\n").expect("cfg off");

    let sys = FakeSystem::new(&["bash", "act"]).with_probe(|prog, args| match (prog, args) {
        ("act", ["--version"]) => ok_out("act version 0.2.68\n"),
        _ => ok_out(""),
    });

    let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let mut inv = Inventory::default();
    let gh_mod = module_by_id(ModuleId::GithubTools);

    {
        let mut ctx = make_ctx(
            &cfg_on,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &sys,
            &[],
            ModuleFlags {
                no_upgrade: true,
                ..ModuleFlags::default()
            },
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(gh_mod.apply(&mut ctx).expect("apply"), ModuleOutcome::Ok);
        assert_eq!(ctx.tally.current, 1);
    }

    assert!(!inv.github_tools.act_managed);
    assert!(inv.github_tools.act_path.is_none());
    assert!(!inv.github_tools.managed);

    {
        let mut ctx = make_ctx(
            &cfg_off,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &sys,
            &[],
            ModuleFlags::default(),
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(gh_mod.remove(&mut ctx).expect("remove"), ModuleOutcome::Ok);
    }
    assert!(
        act_bin.is_file(),
        "pre-existing /usr/local/bin/act must not be deleted when act was never owned"
    );
}

#[test]
fn apt_remove_packages_short_circuits_when_apt_blocked() {
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_file.clone());
    let cfg = load_and_validate("apt:\n  enabled: false\n").expect("cfg");
    let sys = FakeSystem::new(&["apt-get", "dpkg-query"]).with_probe(|prog, _| match prog {
        "dpkg-query" => ok_out("install ok installed\n"),
        _ => ok_out(""),
    });

    let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let mut inv = Inventory::default();
    let mut ctx = make_ctx(
        &cfg,
        &layout,
        &state,
        &mut rec,
        &mut inv,
        &sys,
        &[],
        ModuleFlags::default(),
        None,
        None,
    );
    ctx.apt_blocked = true;

    // Empty candidate list stays a no-op even when apt_blocked is set.
    let empty_report = apt_remove_packages(&mut ctx, ModuleId::Apt, &[], &BTreeSet::new())
        .expect("empty removal must not fail");
    assert!(empty_report.removed.is_empty());

    // Installed unprotected candidate must error immediately without calling apt-get -s or run_apt.
    let err = apt_remove_packages(
        &mut ctx,
        ModuleId::Apt,
        &["ripgrep".to_string()],
        &BTreeSet::new(),
    )
    .expect_err("blocked apt removal must return Err");
    assert!(
        err.to_string().contains("apt blocked"),
        "unexpected error: {err}"
    );
    assert!(
        !sys.recorded().iter().any(|c| c.program == "apt-get"),
        "apt-get must not be invoked when apt_blocked is set: {:?}",
        sys.recorded()
    );
}

#[test]
fn docker_drift_emits_repo_service_group_details_and_accept_drift_verifies() {
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_file.clone());
    let config = load_and_validate("docker:\n  enabled: true\n").expect("cfg");
    let alice = TargetAccount {
        name: "alice".to_string(),
        uid: 1000,
        gid: 1000,
        home: PathBuf::from("/home/alice"),
        shell: "/bin/bash".to_string(),
    };
    let users = vec![alice.clone()];
    let alice_key = vm_init::modules::docker::docker_group_key(&alice);

    let alice_in_docker = std::rc::Rc::new(RefCell::new(false));
    let docker_active = std::rc::Rc::new(RefCell::new(false));
    let docker_enabled_state = std::rc::Rc::new(RefCell::new("disabled".to_string()));
    let docker_info_ok = std::rc::Rc::new(RefCell::new(true));
    let docker_pkg_installed = std::rc::Rc::new(RefCell::new(true));

    let make_sys = || {
        let a_probe = alice_in_docker.clone();
        let en_probe = docker_enabled_state.clone();
        let info_probe = docker_info_ok.clone();
        let pkg_probe = docker_pkg_installed.clone();
        let pkg_apt = docker_pkg_installed.clone();
        let a_run = alice_in_docker.clone();
        let act_status = docker_active.clone();
        let en_status = docker_enabled_state.clone();

        FakeSystem::new(&[
            "apt-get",
            "dpkg",
            "dpkg-query",
            "systemctl",
            "gpg",
            "docker",
            "getent",
        ])
        .with_probe(move |prog, args| match (prog, args.first().copied()) {
            ("lsb_release", Some("-cs")) => ok_out("noble\n"),
            ("dpkg-query", _) => {
                if *pkg_probe.borrow() {
                    if args.get(1).is_some_and(|f| f.contains("Version")) {
                        ok_out("install ok installed\t27.0.0\n")
                    } else {
                        ok_out("install ok installed\n")
                    }
                } else {
                    fail_out(1, "not installed")
                }
            }
            ("getent", Some("passwd")) => ok_out("alice:x:1000:1000::/home/alice:/bin/bash\n"),
            ("id", Some("-nG")) => {
                if *a_probe.borrow() {
                    ok_out("alice docker\n")
                } else {
                    ok_out("alice\n")
                }
            }
            ("systemctl", Some("is-enabled")) => ok_out(&format!("{}\n", en_probe.borrow())),
            _ => ok_out(""),
        })
        .with_run(move |prog, args| match (prog, args) {
            ("usermod", ["-aG", "docker", "alice"]) => {
                *a_run.borrow_mut() = true;
                ok_out("")
            }
            ("docker", ["info"]) => {
                if *info_probe.borrow() {
                    ok_out("ok\n")
                } else {
                    fail_out(1, "daemon unreachable")
                }
            }
            ("docker", ["compose", "version"]) => ok_out("Docker Compose version v2.29.0\n"),
            _ => ok_out(""),
        })
        .with_apt(move |args| {
            if args.first() == Some(&"install") && args.contains(&"docker-ce") {
                *pkg_apt.borrow_mut() = true;
            }
            ok_out("")
        })
        .with_status(move |prog, args| match (prog, args) {
            ("systemctl", ["enable", "docker"]) => {
                *en_status.borrow_mut() = "enabled".to_string();
                0
            }
            ("systemctl", ["start", "docker"]) => {
                *act_status.borrow_mut() = true;
                0
            }
            ("systemctl", ["is-active", "--quiet", "docker"]) => {
                if *act_status.borrow() {
                    0
                } else {
                    3
                }
            }
            ("systemctl", ["is-enabled", "--quiet", "docker"]) => {
                if *en_status.borrow() == "enabled" {
                    0
                } else {
                    1
                }
            }
            _ => 0,
        })
        .with_download(|_, dest| {
            fs::write(dest, b"FAKE-DOCKER-BINARY-GPG-KEY").expect("write key");
            Ok(())
        })
    };

    let docker_mod = module_by_id(ModuleId::Docker);
    let mut inv = Inventory::default();

    // Seed clean baselines via normal apply.
    {
        let sys = make_sys();
        let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
        let mut ctx = make_ctx(
            &config,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &sys,
            &users,
            ModuleFlags::default(),
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(
            docker_mod.apply(&mut ctx).expect("seed apply"),
            ModuleOutcome::Ok
        );
    }

    // Introduce drift in repo list, service, and group membership.
    let list_path = tmp.path().join("etc/apt/sources.list.d/docker.list");
    let custom_repo = "deb [arch=amd64] https://mirror.example.internal/docker noble stable\n";
    fs::write(&list_path, custom_repo).expect("write custom docker.list");
    *docker_enabled_state.borrow_mut() = "disabled".to_string();
    *docker_active.borrow_mut() = false;
    *docker_info_ok.borrow_mut() = false;
    *alice_in_docker.borrow_mut() = false;

    // Inspect emits structured DriftDetails for repo, service, and group.
    let (tx, rx) = unbounded();
    {
        let sys = make_sys();
        let mut rec = Reconciler::new(
            layout.state_dir.clone(),
            ReconcileOptions {
                readonly: true,
                ..ReconcileOptions::default()
            },
        )
        .with_events(tx.clone());
        let mut ctx = make_ctx(
            &config,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &sys,
            &users,
            ModuleFlags::default(),
            Some(&tx),
            Some(tmp.path().to_path_buf()),
        );
        docker_mod.inspect(&mut ctx).expect("inspect drifted");
    }
    drop(tx);
    let diffs: Vec<_> = rx
        .iter()
        .filter_map(|ev| match ev {
            AppEvent::ReconcileDiff {
                key,
                acceptable,
                details,
                ..
            } => Some((key, acceptable, details)),
            _ => None,
        })
        .collect();

    let repo_diff = diffs
        .iter()
        .find(|(k, _, _)| k == "docker.repository")
        .expect("docker.repository diff");
    assert!(repo_diff.1, "enabled repo drift must be acceptable");
    assert!(
        repo_diff.2.files.iter().any(|f| {
            f.path.ends_with("docker.list")
                && f.hunks.iter().any(|h| {
                    h.lines.iter().any(|l| {
                        matches!(l, vm_init::reconcile::DiffLine::Added(s) if s.contains("mirror.example.internal"))
                    }) && h.lines.iter().any(|l| {
                        matches!(l, vm_init::reconcile::DiffLine::Removed(s) if s.contains("download.docker.com"))
                    })
                })
        }),
        "expected docker.list unified diff, got: {:?}",
        repo_diff.2
    );

    let svc_diff = diffs
        .iter()
        .find(|(k, _, _)| k == "docker.service.docker")
        .expect("docker.service.docker diff");
    assert!(svc_diff.1, "enabled service drift must be acceptable");
    assert!(
        svc_diff.2.fields.iter().any(|f| {
            f.name == "systemd unit docker" && f.expected == "enabled" && f.observed == "disabled"
        }),
        "expected systemd unit docker field, got: {:?}",
        svc_diff.2
    );

    let grp_diff = diffs
        .iter()
        .find(|(k, _, _)| k == &alice_key)
        .expect("docker.group diff");
    assert!(grp_diff.1, "enabled group drift must be acceptable");
    assert!(
        grp_diff.2.fields.iter().any(|f| {
            f.name == "docker group (alice)" && f.expected == "present" && f.observed == "absent"
        }),
        "expected docker group (alice) field, got: {:?}",
        grp_diff.2
    );

    // Apply with accept_drift=true preserves custom repo, skips usermod & systemctl mutations,
    // and still installs missing docker packages while marking inventory.docker.managed = true.
    *docker_pkg_installed.borrow_mut() = false;
    inv.docker.managed = false;
    let apply_sys = make_sys();
    {
        let mut rec = Reconciler::new(
            layout.state_dir.clone(),
            ReconcileOptions {
                accept_drift: true,
                ..ReconcileOptions::default()
            },
        );
        let mut ctx = make_ctx(
            &config,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &apply_sys,
            &users,
            ModuleFlags {
                accept_drift: true,
                ..ModuleFlags::default()
            },
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(
            docker_mod.apply(&mut ctx).expect("apply accept_drift"),
            ModuleOutcome::Ok
        );
    }
    assert_eq!(
        fs::read_to_string(&list_path).expect("read list"),
        custom_repo
    );
    let calls = apply_sys.recorded();
    assert!(!calls.iter().any(|c| c.program == "usermod"));
    assert!(!calls.iter().any(|c| {
        c.program == "systemctl"
            && matches!(
                c.args.first().map(String::as_str),
                Some("unmask" | "enable" | "start")
            )
    }));
    assert!(calls
        .iter()
        .any(|c| { c.kind == "run_apt" && c.args.first().map(String::as_str) == Some("install") }));
    assert!(inv.docker.managed);
    assert!(inv.docker.installed_packages.contains("docker-ce"));

    // Subsequent inspect + verify (without accept_drift) stay quiet and pass.
    let (vtx, vrx) = unbounded();
    {
        let sys = make_sys();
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
            &config,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &sys,
            &users,
            ModuleFlags {
                verify: true,
                ..ModuleFlags::default()
            },
            Some(&vtx),
            Some(tmp.path().to_path_buf()),
        );
        docker_mod.inspect(&mut ctx).expect("re-inspect");
        assert!(docker_mod.verify(&mut ctx).expect("verify accepted"));
    }
    drop(vtx);
    assert!(
        !vrx.iter()
            .any(|ev| matches!(ev, AppEvent::ReconcileDiff { .. })),
        "accepted drift must not re-emit ReconcileDiff"
    );

    // Removal drift (dropped user + service removal) uses acceptable=false.
    let cfg_dropped = load_and_validate("users: [bob]\ndocker:\n  enabled: true\n").expect("cfg");
    *alice_in_docker.borrow_mut() = true;
    *docker_enabled_state.borrow_mut() = "masked".to_string();
    let cfg_off = load_and_validate("docker:\n  enabled: false\n").expect("cfg off");
    let (rtx, rrx) = unbounded();
    {
        let sys = make_sys();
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
            &cfg_dropped,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &sys,
            &[],
            ModuleFlags {
                accept_drift: true,
                ..ModuleFlags::default()
            },
            Some(&rtx),
            Some(tmp.path().to_path_buf()),
        );
        docker_mod.inspect(&mut ctx).expect("inspect dropped user");

        let mut ctx_off = make_ctx(
            &cfg_off,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &sys,
            &[],
            ModuleFlags {
                accept_drift: true,
                ..ModuleFlags::default()
            },
            Some(&rtx),
            Some(tmp.path().to_path_buf()),
        );
        docker_mod
            .inspect_remove(&mut ctx_off)
            .expect("inspect_remove");
    }
    drop(rtx);
    let remove_diffs: Vec<_> = rrx
        .iter()
        .filter_map(|ev| match ev {
            AppEvent::ReconcileDiff {
                key,
                acceptable,
                details,
                ..
            } => Some((key, acceptable, details)),
            _ => None,
        })
        .collect();
    let grp_rm = remove_diffs
        .iter()
        .find(|(k, _, _)| k == &alice_key)
        .expect("dropped user removal diff");
    assert!(
        !grp_rm.1,
        "dropped user removal drift must not be acceptable"
    );
    assert!(
        grp_rm
            .2
            .fields
            .iter()
            .any(|f| f.name == "docker group (alice)"),
        "expected docker group (alice) detail on removal, got: {:?}",
        grp_rm.2
    );
    let svc_rm = remove_diffs
        .iter()
        .find(|(k, _, _)| k == "docker.service.docker")
        .expect("service removal diff");
    assert!(!svc_rm.1, "service removal drift must not be acceptable");
    assert!(
        svc_rm
            .2
            .fields
            .iter()
            .any(|f| f.name == "systemd unit docker"),
        "expected systemd unit docker detail on removal, got: {:?}",
        svc_rm.2
    );
}

#[test]
fn yazi_and_gh_accept_repo_drift_completes_package_install() {
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_file.clone());
    let cfg = load_and_validate(
        r#"
yazi:
  enabled: true
github_tools:
  enabled: true
  gh: true
  act: false
"#,
    )
    .expect("cfg");
    let cfg_off = load_and_validate(
        r#"
yazi:
  enabled: false
github_tools:
  enabled: false
"#,
    )
    .expect("cfg off");

    let yazi_installed = std::rc::Rc::new(RefCell::new(true));
    let gh_installed = std::rc::Rc::new(RefCell::new(true));
    let make_sys = || {
        let yp = yazi_installed.clone();
        let gp = gh_installed.clone();
        let ya = yazi_installed.clone();
        let ga = gh_installed.clone();
        FakeSystem::new(&["apt-get", "dpkg", "dpkg-query", "gpg", "gh"])
            .with_probe(move |prog, args| match (prog, args.last().copied()) {
                ("dpkg-query", Some("yazi")) => {
                    if *yp.borrow() {
                        ok_out("install ok installed\t0.4.0\n")
                    } else {
                        fail_out(1, "not installed")
                    }
                }
                ("dpkg-query", Some("gh")) => {
                    if *gp.borrow() {
                        ok_out("install ok installed\t2.60.0\n")
                    } else {
                        fail_out(1, "not installed")
                    }
                }
                ("dpkg-query", _) => ok_out("install ok installed\t1.0\n"),
                ("gh", Some("--version")) => ok_out("gh version 2.60.0 (2024-11-01)\n"),
                _ => ok_out(""),
            })
            .with_apt(move |args| {
                if args.first() == Some(&"install") {
                    if args.contains(&"yazi") {
                        *ya.borrow_mut() = true;
                    }
                    if args.contains(&"gh") {
                        *ga.borrow_mut() = true;
                    }
                }
                ok_out("")
            })
            .with_download(|_, dest| {
                fs::write(dest, b"FAKE-BINARY-GPG-KEY").expect("write key");
                Ok(())
            })
    };

    let yazi_mod = module_by_id(ModuleId::Yazi);
    let gh_mod = module_by_id(ModuleId::GithubTools);
    let mut inv = Inventory::default();

    // Seed baselines via normal apply.
    {
        let sys = make_sys();
        let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
        let mut ctx = make_ctx(
            &cfg,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &sys,
            &[],
            ModuleFlags::default(),
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(
            yazi_mod.apply(&mut ctx).expect("yazi seed"),
            ModuleOutcome::Ok
        );
        assert_eq!(gh_mod.apply(&mut ctx).expect("gh seed"), ModuleOutcome::Ok);
    }

    // Drift both repo .list files (and remove yazi keyring to verify yazi::verify suppresses the incomplete warning once accepted).
    let yazi_list = tmp.path().join("etc/apt/sources.list.d/yazi.list");
    let yazi_keyring = tmp.path().join("usr/share/keyrings/yazi-keyring.gpg");
    let gh_list = tmp.path().join("etc/apt/sources.list.d/github-cli.list");
    let custom_yazi = "deb [arch=amd64] https://mirror.example.internal/yazi stable main\n";
    let custom_gh = "deb [arch=amd64] https://mirror.example.internal/gh stable main\n";
    fs::write(&yazi_list, custom_yazi).expect("write yazi.list");
    fs::remove_file(&yazi_keyring).expect("remove yazi keyring");
    fs::write(&gh_list, custom_gh).expect("write github-cli.list");

    // Inspect emits unified .list diffs with acceptable=true.
    let (tx, rx) = unbounded();
    {
        let sys = make_sys();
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
            &sys,
            &[],
            ModuleFlags::default(),
            Some(&tx),
            Some(tmp.path().to_path_buf()),
        );
        yazi_mod.inspect(&mut ctx).expect("yazi inspect");
        gh_mod.inspect(&mut ctx).expect("gh inspect");
    }
    drop(tx);
    let diffs: Vec<_> = rx
        .iter()
        .filter_map(|ev| match ev {
            AppEvent::ReconcileDiff {
                key,
                acceptable,
                details,
                ..
            } => Some((key, acceptable, details)),
            _ => None,
        })
        .collect();
    for (key, list_suffix) in [
        ("yazi.repository", "yazi.list"),
        ("github_tools.repository", "github-cli.list"),
    ] {
        let d = diffs
            .iter()
            .find(|(k, _, _)| k == key)
            .unwrap_or_else(|| panic!("missing diff for {key}"));
        assert!(d.1, "{key} drift must be acceptable");
        assert!(
            d.2.files.iter().any(|f| {
                f.path.ends_with(list_suffix)
                    && f.hunks.iter().any(|h| {
                        h.lines.iter().any(|l| {
                            matches!(l, vm_init::reconcile::DiffLine::Added(s) if s.contains("mirror.example.internal"))
                        })
                    })
            }),
            "expected unified diff for {list_suffix}, got: {:?}",
            d.2
        );
    }

    // Apply with accept_drift=true accepts repo drift and proceeds to install yazi and gh.
    *yazi_installed.borrow_mut() = false;
    *gh_installed.borrow_mut() = false;
    inv.yazi = Default::default();
    inv.github_tools = Default::default();
    {
        let sys = make_sys();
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
            &sys,
            &[],
            ModuleFlags {
                accept_drift: true,
                ..ModuleFlags::default()
            },
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(
            yazi_mod.apply(&mut ctx).expect("yazi apply"),
            ModuleOutcome::Ok
        );
        assert_eq!(gh_mod.apply(&mut ctx).expect("gh apply"), ModuleOutcome::Ok);
    }
    assert_eq!(
        fs::read_to_string(&yazi_list).expect("read yazi"),
        custom_yazi
    );
    assert_eq!(fs::read_to_string(&gh_list).expect("read gh"), custom_gh);
    assert!(inv.yazi.managed && inv.yazi.installed_package);
    assert!(
        inv.github_tools.managed
            && inv.github_tools.gh_managed
            && inv.github_tools.gh_installed_package
    );

    // Subsequent inspect + verify pass cleanly without ReconcileDiff or repo-incomplete warning.
    let (vtx, vrx) = unbounded();
    {
        let sys = make_sys();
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
            &sys,
            &[],
            ModuleFlags {
                verify: true,
                ..ModuleFlags::default()
            },
            Some(&vtx),
            Some(tmp.path().to_path_buf()),
        );
        yazi_mod.inspect(&mut ctx).expect("yazi re-inspect");
        gh_mod.inspect(&mut ctx).expect("gh re-inspect");
        assert!(yazi_mod.verify(&mut ctx).expect("yazi verify"));
        assert!(gh_mod.verify(&mut ctx).expect("gh verify"));
    }
    drop(vtx);
    let vevents: Vec<_> = vrx.iter().collect();
    assert!(!vevents
        .iter()
        .any(|ev| matches!(ev, AppEvent::ReconcileDiff { .. })));
    assert!(!vevents.iter().any(|ev| matches!(
        ev,
        AppEvent::LogLine {
            level: LogLevel::Warn,
            message,
            ..
        } if message.contains("yazi apt repository incomplete")
    )));

    // Removal drift is NOT accepted even with accept_drift=true.
    let (rtx, rrx) = unbounded();
    {
        let sys = make_sys();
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
            &sys,
            &[],
            ModuleFlags {
                accept_drift: true,
                ..ModuleFlags::default()
            },
            Some(&rtx),
            Some(tmp.path().to_path_buf()),
        );
        yazi_mod
            .inspect_remove(&mut ctx)
            .expect("yazi inspect_remove");
        gh_mod.inspect_remove(&mut ctx).expect("gh inspect_remove");
        assert!(rec
            .rows()
            .iter()
            .any(|r| r.resource == "yazi.repository" && r.state == ResourceState::Drifted));
        assert!(rec
            .rows()
            .iter()
            .any(|r| r.resource == "github_tools.repository" && r.state == ResourceState::Drifted));
    }
    drop(rtx);
    let rdiffs: Vec<_> = rrx
        .iter()
        .filter_map(|ev| match ev {
            AppEvent::ReconcileDiff {
                key,
                acceptable,
                details,
                ..
            } => Some((key, acceptable, details)),
            _ => None,
        })
        .collect();
    for key in ["yazi.repository", "github_tools.repository"] {
        let d = rdiffs
            .iter()
            .find(|(k, _, _)| k == key)
            .unwrap_or_else(|| panic!("missing removal diff for {key}"));
        assert!(!d.1, "{key} removal drift must not be acceptable");
        assert!(
            !d.2.files.is_empty(),
            "{key} removal diff must include file diff"
        );
    }
}
