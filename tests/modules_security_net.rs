use std::cell::RefCell;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crossbeam_channel::unbounded;
use tempfile::tempdir;

use vm_init::config::accounts::TargetAccount;
use vm_init::config::{load_and_validate, Config, ModuleId};
use vm_init::events::{AppEvent, NoteKind};
use vm_init::inventory::Inventory;
use vm_init::layout::Layout;
use vm_init::modules::dns::{dns_target, DnsModule};
use vm_init::modules::fail2ban::{
    normalize_ignoreip_list, parse_fail2ban_duration, Fail2banModule,
};
use vm_init::modules::kernel::KernelModule;
use vm_init::modules::recover_dns::{recover_dns, RecoverDnsArgs};
use vm_init::modules::ufw::{
    apply_ufw_with_options, confirm_firewall, detect_ssh_connection_from_proc,
    internal_ufw_rollback, ufw_rule_exists, ufw_rule_present, ufw_stale_rule_numbers,
    UfwApplyOptions, UfwModule,
};
use vm_init::modules::{registry, Module, ModuleCtx, ModuleFlags, ModuleOutcome};
use vm_init::reconcile::{
    CmdExec, CmdOutput, DiffLine, ReconcileError, ReconcileOptions, Reconciler,
};
use vm_init::runtime::{CommandRunner, FileLock, RuntimeError};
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

struct FakeSystem {
    installed: Vec<String>,
    arch: String,
    calls: RefCell<Vec<Call>>,
    probe_fn: ProbeFn,
    run_fn: RunFn,
    status_fn: StatusFn,
    apt_fn: AptFn,
}

impl FakeSystem {
    fn new(installed: &[&str]) -> Self {
        Self {
            installed: installed.iter().map(|s| (*s).to_string()).collect(),
            arch: "amd64".to_string(),
            calls: RefCell::new(Vec::new()),
            probe_fn: Box::new(|_, _| ok_out("")),
            run_fn: Box::new(|_, _| ok_out("")),
            status_fn: Box::new(|_, _| 0),
            apt_fn: Box::new(|_| ok_out("")),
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
    fn run_capture(&self, program: &str, args: &[&str]) -> Result<CmdOutput, ReconcileError> {
        self.probe(program, args).map_err(Into::into)
    }

    fn run_status(&self, program: &str, args: &[&str]) -> Result<i32, ReconcileError> {
        self.record("status", program, args);
        Ok((self.status_fn)(program, args))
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

#[test]
fn registry_contains_security_and_network_modules_in_canonical_order() {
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
fn ufw_parses_verbose_numbered_and_profile_rules_and_deletes_only_vm_init_tagged_rules_descending()
{
    let proc_tmp = tempdir().expect("proc tempdir");
    let proc_root = proc_tmp.path();
    // Build a 6-hop chain: 200 -> 150 -> 120 -> 110 -> 105 -> 101 (SSH_CONNECTION at hop 6)
    let hops = [
        (200u32, 150u32, None),
        (150, 120, None),
        (120, 110, None),
        (110, 105, None),
        (105, 101, None),
        (101, 1, Some("198.51.100.1 55000 192.0.2.1 2222")),
    ];
    for (pid, ppid, ssh) in hops {
        let dir = proc_root.join(pid.to_string());
        fs::create_dir_all(&dir).expect("mkdir pid");
        let environ = match ssh {
            Some(val) => format!("PATH=/usr/bin\0SSH_CONNECTION={val}\0SECRET=do-not-log\0"),
            None => "PATH=/usr/bin\0SECRET=do-not-log\0".to_string(),
        };
        fs::write(dir.join("environ"), environ).expect("write environ");
        fs::write(dir.join("stat"), format!("{pid} (bash) S {ppid} 1 1 0\n")).expect("write stat");
    }

    assert_eq!(
        detect_ssh_connection_from_proc(None, 200, proc_root).as_deref(),
        Some("198.51.100.1 55000 192.0.2.1 2222")
    );
    assert_eq!(
        detect_ssh_connection_from_proc(Some("203.0.113.5 1 192.0.2.1 22"), 200, proc_root)
            .as_deref(),
        Some("203.0.113.5 1 192.0.2.1 22")
    );
    // Depth limit of 6: starting from 250 adds an extra hop so pid 101 is hop 7 (out of range).
    let d250 = proc_root.join("250");
    fs::create_dir_all(&d250).expect("mkdir 250");
    fs::write(d250.join("environ"), "PATH=/usr/bin\0").expect("env 250");
    fs::write(d250.join("stat"), "250 (sudo) S 200 1 1 0\n").expect("stat 250");
    assert_eq!(detect_ssh_connection_from_proc(None, 250, proc_root), None);

    let sys = FakeSystem::new(&["ufw"]).with_probe(|prog, args| match (prog, args) {
        ("ufw", ["app", "info", "OpenSSH"]) => {
            ok_out("Profile: OpenSSH\nTitle: SSH\n\nPort:\n  22/tcp\n")
        }
        ("ufw", ["app", "info", "Nginx Full"]) => {
            ok_out("Profile: Nginx Full\n\nPorts:\n  80,443/tcp\n")
        }
        _ => fail_out(1, "unknown profile"),
    });

    let verbose = "\
Status: active
Logging: on (low)
Default: deny (incoming), allow (outgoing), disabled (routed)

To                         Action      From
--                         ------      ----
22/tcp (OpenSSH)           ALLOW IN    Anywhere
51820/udp                  ALLOW IN    Anywhere                   # vm-init
8080/tcp                   DENY IN     Anywhere
22/tcp (OpenSSH) (v6)      ALLOW IN    Anywhere (v6)
51820/udp (v6)             ALLOW IN    Anywhere (v6)              # vm-init
";
    assert!(ufw_rule_present("OpenSSH", verbose, 4, &sys));
    assert!(ufw_rule_present("OpenSSH", verbose, 6, &sys));
    assert!(ufw_rule_present("22/tcp", verbose, 4, &sys));
    assert!(ufw_rule_present("51820/udp", verbose, 4, &sys));
    assert!(ufw_rule_present("51820/udp", verbose, 6, &sys));
    assert!(!ufw_rule_present("8080/tcp", verbose, 4, &sys));
    assert!(!ufw_rule_present("443/tcp", verbose, 4, &sys));

    let added = "\
Added user rules (see 'ufw status' for running firewall):
ufw allow in OpenSSH
ufw allow '51820/udp' comment vm-init
ufw allow 8080/tcp
";
    assert!(ufw_rule_exists("OpenSSH", added));
    assert!(ufw_rule_exists("51820/udp", added));
    assert!(ufw_rule_exists("8080/tcp", added));
    assert!(!ufw_rule_exists("9090/tcp", added));

    let numbered = "\
Status: active

     To                         Action      From
     --                         ------      ----
[ 1] 195.178.110.30             REJECT IN   Anywhere                   # by Fail2Ban after 5 attempts against sshd
[ 2] 22/tcp (OpenSSH)           ALLOW IN    Anywhere                   # vm-init
[ 3] 9000/tcp                   ALLOW IN    Anywhere                   # vm-init
[ 4] 51820/udp                  ALLOW IN    Anywhere                   # vm-init
[ 5] 9001/tcp                   ALLOW IN    Anywhere
[ 6] 9000/tcp (v6)              ALLOW IN    Anywhere (v6)              # vm-init
";
    let desired = vec!["OpenSSH".to_string(), "51820/udp".to_string()];
    let stale = ufw_stale_rule_numbers(&desired, numbered, &sys);
    assert_eq!(stale, vec![6, 3]);
}

#[test]
fn ufw_ssh_confirmation_requires_new_session_and_serializes_with_rollback_on_firewall_lock() {
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    fs::create_dir_all(&layout.state_dir).expect("state dir");
    fs::create_dir_all(tmp.path().join("etc/ufw")).expect("etc/ufw");
    fs::create_dir_all(tmp.path().join("etc/default")).expect("etc/default");
    fs::write(tmp.path().join("etc/ufw/user.rules"), "old-rules\n").expect("write user.rules");
    fs::write(tmp.path().join("etc/default/ufw"), "IPV6=yes\n").expect("write default/ufw");

    let state = StateStore::open(layout.state_file.clone());
    let cfg = load_and_validate(
        r#"
ufw:
  enabled: true
  ipv6: true
  defaults: {incoming: deny, outgoing: allow}
  allow: [OpenSSH, 51820/udp]
"#,
    )
    .expect("cfg");

    let original_ssh = "198.51.100.1 4000 192.0.2.1 2222";
    let new_ssh = "198.51.100.1 4001 192.0.2.1 2222";
    let active_after_apply = Rc::new(RefCell::new(false));
    let active_probe = active_after_apply.clone();
    let active_run = active_after_apply.clone();

    let deleted_stale = Rc::new(RefCell::new(false));
    let deleted_probe = deleted_stale.clone();
    let deleted_run = deleted_stale.clone();

    let sys = FakeSystem::new(&["apt-get", "ufw", "systemctl"])
        .with_probe(move |prog, args| match (prog, args) {
            ("ufw", ["app", "info", "OpenSSH"]) => ok_out("Profile: OpenSSH\n\nPort:\n  22/tcp\n"),
            ("ufw", ["status"]) => {
                if *active_probe.borrow() {
                    ok_out("Status: active\n")
                } else {
                    ok_out("Status: inactive\n")
                }
            }
            ("ufw", ["status", "verbose"]) => {
                if *active_probe.borrow() {
                    ok_out(
                        "\
Status: active
Default: deny (incoming), allow (outgoing), disabled (routed)

To                         Action      From
--                         ------      ----
22/tcp (OpenSSH)           ALLOW IN    Anywhere
51820/udp                  ALLOW IN    Anywhere                   # vm-init
2222/tcp                   ALLOW IN    Anywhere                   # vm-init
22/tcp (OpenSSH) (v6)      ALLOW IN    Anywhere (v6)
51820/udp (v6)             ALLOW IN    Anywhere (v6)              # vm-init
2222/tcp (v6)              ALLOW IN    Anywhere (v6)              # vm-init
",
                    )
                } else {
                    ok_out("Status: inactive\n")
                }
            }
            ("ufw", ["show", "added"]) => ok_out("ufw allow OpenSSH\n"),
            ("ufw", ["status", "numbered"]) => {
                if *deleted_probe.borrow() {
                    ok_out(
                        "\
Status: active

     To                         Action      From
     --                         ------      ----
[ 1] 195.178.110.30             REJECT IN   Anywhere                   # by Fail2Ban
",
                    )
                } else {
                    ok_out(
                        "\
Status: active

     To                         Action      From
     --                         ------      ----
[ 1] 195.178.110.30             REJECT IN   Anywhere                   # by Fail2Ban
[ 2] 9000/tcp                   ALLOW IN    Anywhere                   # vm-init
",
                    )
                }
            }
            ("systemctl", ["stop", "vm-init-firewall-rollback.timer"]) => ok_out(""),
            _ => ok_out(""),
        })
        .with_run(move |prog, args| {
            if prog == "ufw" && args == ["--force", "delete", "2"] {
                *deleted_run.borrow_mut() = true;
            }
            if prog == "ufw" && args == ["--force", "enable"] {
                *active_run.borrow_mut() = true;
            }
            ok_out("")
        });

    let (tx, rx) = unbounded();
    let mut rec = Reconciler::new(
        layout.state_dir.clone(),
        ReconcileOptions {
            run_id: "run-42".to_string(),
            ..ReconcileOptions::default()
        },
    );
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
        Some(&tx),
        Some(tmp.path().to_path_buf()),
    );

    let outcome = apply_ufw_with_options(
        &mut ctx,
        &UfwApplyOptions {
            ssh_connection: Some(original_ssh),
            confirm_seconds: 90,
            schedule_timer: true,
            rollback_exe: Some(PathBuf::from("/usr/local/bin/vm-init")),
        },
    )
    .expect("apply ufw");
    assert_eq!(outcome, ModuleOutcome::NeedsAction);

    // Verify systemd-run command shape matches spec verbatim.
    let timer_call = sys
        .recorded()
        .into_iter()
        .find(|c| c.program == "systemd-run")
        .expect("systemd-run should be invoked");
    assert!(timer_call
        .args
        .contains(&"--unit=vm-init-firewall-rollback".to_string()));
    assert!(timer_call
        .args
        .contains(&"--timer-property=AccuracySec=1s".to_string()));
    assert!(timer_call.args.contains(&"--on-active=90s".to_string()));
    assert!(timer_call
        .args
        .contains(&"/usr/local/bin/vm-init".to_string()));
    assert!(timer_call
        .args
        .contains(&"--internal-ufw-rollback".to_string()));

    // Verify stale vm-init rule deleted while Fail2ban rule was untouched.
    assert!(sys.recorded().iter().any(|c| {
        c.kind == "run_quiet" && c.program == "ufw" && c.args == ["--force", "delete", "2"]
    }));
    assert!(!sys
        .recorded()
        .iter()
        .any(|c| c.program == "ufw" && c.args == ["--force", "delete", "1"]));

    // Verify pending lifecycle files.
    let pending_path = layout.state_dir.join("firewall-pending");
    let deadline_path = layout.state_dir.join("firewall-deadline");
    let result_path = layout.state_dir.join("firewall-result");
    let pending_content = fs::read_to_string(&pending_path).expect("firewall-pending");
    let mut lines = pending_content.lines();
    let snapshot_dir = PathBuf::from(lines.next().expect("snapshot line"));
    assert_eq!(lines.next(), Some(original_ssh));
    assert_eq!(lines.next(), Some("run-42"));
    assert!(snapshot_dir.join("ready").is_file());
    assert!(snapshot_dir.join("baseline.json").is_file());

    let now_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs();
    let deadline: u64 = fs::read_to_string(&deadline_path)
        .expect("deadline")
        .trim()
        .parse()
        .expect("deadline u64");
    assert!(deadline >= now_epoch + 60 && deadline <= now_epoch + 100);
    assert_eq!(
        fs::read_to_string(&result_path).expect("result"),
        "run-42 pending\n"
    );

    let events: Vec<_> = rx.try_iter().collect();
    assert!(events.iter().any(|e| matches!(
        e,
        AppEvent::FirewallCountdown {
            seconds_remaining: 90,
            total_seconds: 90,
        }
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        AppEvent::Note {
            module: Some(ModuleId::Ufw),
            kind: NoteKind::Action,
            summary,
            ..
        } if summary == "confirm firewall"
    )));

    // Confirmation works independently of run.lock!
    let _held_run_lock =
        FileLock::try_acquire(&layout.state_dir.join("run.lock")).expect("run.lock");

    // Reject confirmation from the same SSH session or missing SSH_CONNECTION.
    let same_err = confirm_firewall(&layout.state_dir, &sys, Some(original_ssh), None)
        .expect_err("same SSH session must be rejected");
    assert!(same_err.to_string().contains("new SSH session"));
    assert!(confirm_firewall(&layout.state_dir, &sys, None, None).is_err());
    assert!(pending_path.is_file());

    // Confirm from a NEW SSH session while run.lock is still held.
    confirm_firewall(&layout.state_dir, &sys, Some(new_ssh), None).expect("confirm succeeds");
    assert!(!pending_path.exists());
    assert!(!deadline_path.exists());
    assert!(!snapshot_dir.exists());
    assert_eq!(
        fs::read_to_string(&result_path).expect("result"),
        "run-42 confirmed\n"
    );
    assert!(layout
        .state_dir
        .join("baselines/ufw.configuration.json")
        .is_file());

    // Calling internal_ufw_rollback after confirmation is a clean no-op!
    let rollback_sys = FakeSystem::new(&["ufw"]);
    internal_ufw_rollback(
        &layout.state_dir,
        &snapshot_dir,
        &rollback_sys,
        Duration::from_secs(1),
    )
    .expect("rollback after confirm is noop");
    assert!(rollback_sys.recorded().is_empty());

    // Now test an unconfirmed rollback restores snapshot files and writes rolled_back.
    let snap2 = layout.state_dir.join("firewall.test2");
    let rules_file = tmp.path().join("etc/ufw/user.rules");
    fs::write(&rules_file, "original-before-snap2\n").expect("write original");
    let snap2_file = snap2
        .join("files")
        .join(rules_file.to_string_lossy().trim_start_matches('/'));
    fs::create_dir_all(snap2_file.parent().expect("parent")).expect("mkdir snap2");
    fs::write(&snap2_file, "original-before-snap2\n").expect("write snap2 file");
    fs::write(
        snap2.join("paths"),
        format!("present {}\n", rules_file.display()),
    )
    .expect("paths");
    fs::write(snap2.join("active"), "1\n").expect("active");
    fs::write(&rules_file, "mutated-bad-rules\n").expect("mutate");
    fs::write(
        &pending_path,
        format!("{}\n{original_ssh}\nrun-99\n", snap2.display()),
    )
    .expect("pending2");
    fs::write(&deadline_path, "9999999999\n").expect("deadline2");

    let rb_sys = FakeSystem::new(&["ufw"]);
    internal_ufw_rollback(&layout.state_dir, &snap2, &rb_sys, Duration::from_secs(2))
        .expect("rollback executes");
    assert_eq!(
        fs::read_to_string(&rules_file).expect("restored"),
        "original-before-snap2\n"
    );
    assert!(!pending_path.exists());
    assert!(!deadline_path.exists());
    assert!(!snap2.exists());
    assert_eq!(
        fs::read_to_string(&result_path).expect("result2"),
        "run-99 rolled_back\n"
    );
    assert!(rb_sys
        .recorded()
        .iter()
        .any(|c| c.program == "ufw" && c.args == ["--force", "enable"]));
    assert!(rb_sys
        .recorded()
        .iter()
        .any(|c| c.program == "ufw" && c.args == ["reload"]));

    // Confirm module id matches.
    assert_eq!(UfwModule.id(), ModuleId::Ufw);
}

#[test]
fn fail2ban_duration_parser_and_ipnet_normalizer_match_fail2ban_semantics() {
    assert_eq!(parse_fail2ban_duration("1h").expect("1h"), 3600);
    assert_eq!(parse_fail2ban_duration("10m").expect("10m"), 600);
    assert_eq!(parse_fail2ban_duration("1d 2h").expect("1d 2h"), 93_600);
    assert_eq!(parse_fail2ban_duration("1h 30m").expect("1h 30m"), 5_400);
    assert_eq!(parse_fail2ban_duration("2w").expect("2w"), 1_209_600);
    assert_eq!(parse_fail2ban_duration("1y").expect("1y"), 31_536_000);
    assert_eq!(parse_fail2ban_duration("-1").expect("-1"), -1);
    assert_eq!(parse_fail2ban_duration("3600").expect("3600"), 3600);
    assert!(parse_fail2ban_duration("").is_err());
    assert!(parse_fail2ban_duration("10z").is_err());
    assert!(parse_fail2ban_duration("abc").is_err());

    assert_eq!(
        normalize_ignoreip_list("127.0.0.1/8 ::1 127.0.0.0/8 2001:0db8::1"),
        "127.0.0.0/8\n2001:db8::1/128\n::1/128"
    );
    assert_eq!(
        normalize_ignoreip_list("localhost 10.0.0.5/24"),
        "10.0.0.0/24\nlocalhost"
    );
}

#[test]
fn fail2ban_install_uses_policy_rc_guard_and_detects_runtime_drift() {
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_file.clone());
    fs::create_dir_all(tmp.path().join("usr/sbin")).expect("usr/sbin");

    let cfg = load_and_validate(
        r#"
fail2ban:
  enabled: true
  bantime: 1h
  findtime: 10m
  maxretry: 5
  backend: systemd
  banaction: auto
  ignoreip: [127.0.0.1/8, "::1"]
  jails:
    sshd:
      enabled: true
"#,
    )
    .expect("cfg");

    let policy_rc_path = tmp.path().join("usr/sbin/policy-rc.d");
    let policy_existed_during_apt = Rc::new(RefCell::new(false));
    let policy_check = policy_existed_during_apt.clone();
    let policy_path_clone = policy_rc_path.clone();
    let live_maxretry = Rc::new(RefCell::new("5".to_string()));
    let maxretry_probe = live_maxretry.clone();
    let active = Rc::new(RefCell::new(false));
    let active_status = active.clone();
    let active_run = active.clone();
    let enabled = Rc::new(RefCell::new("disabled".to_string()));
    let enabled_probe = enabled.clone();
    let enabled_run = enabled.clone();

    let sys = FakeSystem::new(&["apt-get", "systemctl", "ufw"])
        .with_apt(move |args| {
            if args.first() == Some(&"install") {
                *policy_check.borrow_mut() = policy_path_clone.is_file();
            }
            ok_out("")
        })
        .with_probe(move |prog, args| match (prog, args) {
            ("systemctl", ["is-enabled", "fail2ban"]) => ok_out(&enabled_probe.borrow()),
            ("systemctl", ["enable", "fail2ban"]) => {
                *enabled_run.borrow_mut() = "enabled".to_string();
                ok_out("")
            }
            ("fail2ban-client", ["status", "sshd"]) => ok_out("Status for the jail: sshd\n"),
            ("fail2ban-client", ["get", "sshd", "bantime"]) => ok_out("3600\n"),
            ("fail2ban-client", ["get", "sshd", "findtime"]) => ok_out("600\n"),
            ("fail2ban-client", ["get", "sshd", "maxretry"]) => {
                ok_out(&format!("{}\n", maxretry_probe.borrow()))
            }
            ("fail2ban-client", ["get", "sshd", "actions"]) => ok_out("ufw\n"),
            ("fail2ban-client", ["get", "sshd", "ignoreip"]) => {
                ok_out("These IP addresses/networks are ignored:\n|- 127.0.0.1/8\n`- ::1\n")
            }
            ("fail2ban-client", ["-d"]) => {
                ok_out("['set', 'syslogsocket', 'auto']\n['add', 'sshd', 'systemd']\n")
            }
            ("fail2ban-client", ["get", "sshd", "journalmatch"]) => {
                ok_out("_SYSTEMD_UNIT=sshd.service\n")
            }
            _ => ok_out(""),
        })
        .with_status(move |prog, args| match (prog, args) {
            ("systemctl", ["is-active", "--quiet", "fail2ban"]) => {
                if *active_status.borrow() {
                    0
                } else {
                    3
                }
            }
            _ => 0,
        })
        .with_run(move |prog, args| {
            if prog == "systemctl" && args == ["start", "fail2ban"] {
                *active_run.borrow_mut() = true;
            }
            ok_out("")
        });

    let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let mut inv = Inventory::default();
    let f2b_mod = Fail2banModule;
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
        let outcome = f2b_mod.apply(&mut ctx).expect("fail2ban apply");
        // fail2ban-client is not in the initial PATH list of the mock runner,
        // so verify_fail2ban warns that per-jail status could not be checked.
        assert_eq!(outcome, ModuleOutcome::Warned);
        assert!(ctx
            .notes
            .iter()
            .any(|n| n.kind == NoteKind::Warning && n.message.contains("fail2ban-client")));
    }

    assert!(
        *policy_existed_during_apt.borrow(),
        "policy-rc.d must be present during fail2ban apt install"
    );
    assert!(
        !policy_rc_path.exists(),
        "policy-rc.d must be removed once PolicyRcGuard drops"
    );

    let local_cfg = fs::read_to_string(tmp.path().join("etc/fail2ban/jail.d/vm-init.local"))
        .expect("vm-init.local");
    assert!(local_cfg.contains("banaction = ufw\n"));
    assert!(local_cfg.contains("banaction_allports = ufw\n"));
    assert!(local_cfg.contains("[sshd]\nenabled = true\n"));

    // Simulate runtime-only drift: fail2ban-client set sshd maxretry 9.
    *live_maxretry.borrow_mut() = "9".to_string();
    let installed_sys = FakeSystem::new(&["apt-get", "systemctl", "ufw", "fail2ban-client"])
        .with_probe(|prog, args| match (prog, args) {
            ("systemctl", ["is-enabled", "fail2ban"]) => ok_out("enabled\n"),
            ("fail2ban-client", ["status", "sshd"]) => ok_out("Status\n"),
            ("fail2ban-client", ["get", "sshd", "bantime"]) => ok_out("3600\n"),
            ("fail2ban-client", ["get", "sshd", "findtime"]) => ok_out("600\n"),
            ("fail2ban-client", ["get", "sshd", "maxretry"]) => ok_out("9\n"),
            ("fail2ban-client", ["get", "sshd", "actions"]) => ok_out("ufw\n"),
            ("fail2ban-client", ["get", "sshd", "ignoreip"]) => ok_out("|- 127.0.0.1/8\n`- ::1\n"),
            ("fail2ban-client", ["-d"]) => ok_out("['add', 'sshd', 'systemd']\n"),
            ("fail2ban-client", ["get", "sshd", "journalmatch"]) => {
                ok_out("_SYSTEMD_UNIT=sshd.service\n")
            }
            _ => ok_out(""),
        })
        .with_status(|_, _| 0);
    {
        let mut ctx = make_ctx(
            &cfg,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &installed_sys,
            &[],
            ModuleFlags::default(),
            None,
            Some(tmp.path().to_path_buf()),
        );
        let outcome = f2b_mod.apply(&mut ctx).expect("fail2ban drift");
        assert_eq!(outcome, ModuleOutcome::Drift);
    }
}

#[test]
fn dns_stages_all_6_files_verifies_routing_and_rolls_back_snapshot_on_verification_failure() {
    assert_eq!(dns_target("127.0.0.1", 5353), "127.0.0.1:5353");
    assert_eq!(dns_target("::1", 5353), "[::1]:5353");
    assert_eq!(dns_target("::1", 53), "::1");

    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_file.clone());

    // Pre-populate original DNS state so we can assert exact rollback.
    let resolv_conf = tmp.path().join("etc/resolv.conf");
    fs::create_dir_all(resolv_conf.parent().expect("etc")).expect("mkdir etc");
    fs::write(&resolv_conf, "nameserver 8.8.8.8\n").expect("write orig resolv.conf");

    let cfg = load_and_validate(
        r#"
dns:
  enabled: true
  server: https://dns.google/dns-query
  listen_address: "::1"
  listen_port: 5353
  bootstrap: [8.8.8.8, 8.8.4.4]
"#,
    )
    .expect("cfg");

    let dns_mod = DnsModule;
    let should_pass_routing = Rc::new(RefCell::new(true));
    let route_ok = should_pass_routing.clone();
    let active_dnsproxy = Rc::new(RefCell::new(false));
    let proxy_status = active_dnsproxy.clone();
    let proxy_probe = active_dnsproxy.clone();
    let resolved_active = Rc::new(RefCell::new(true));
    let res_status = resolved_active.clone();

    let sys = FakeSystem::new(&[
        "dnsproxy",
        "dpkg",
        "jq",
        "systemctl",
        "getent",
        "ss",
        "dig",
        "resolvectl",
        "ip",
    ])
    .with_probe(move |prog, args| match (prog, args) {
        ("systemctl", ["is-enabled", "dnsproxy" | "vm-init-dns-pin"]) => ok_out("enabled\n"),
        ("systemctl", ["is-enabled", "systemd-resolved"]) => ok_out("enabled\n"),
        ("systemctl", ["is-enabled", "--quiet", _]) => ok_out(""),
        ("systemctl", ["is-active", "--quiet", "dnsproxy"]) => {
            if *proxy_probe.borrow() {
                ok_out("")
            } else {
                fail_out(3, "inactive")
            }
        }
        ("systemctl", ["is-active", "--quiet", "systemd-resolved"]) => {
            if *res_status.borrow() {
                ok_out("")
            } else {
                fail_out(3, "inactive")
            }
        }
        ("systemctl", ["restart", "dnsproxy"]) => {
            *proxy_status.borrow_mut() = true;
            ok_out("")
        }
        ("systemctl", ["show", "dnsproxy", "--property=ExecStart", "--value"]) => ok_out(
            "{ path=/usr/local/bin/dnsproxy ; argv[]=/usr/local/bin/dnsproxy --upstream=https://dns.google/dns-query --listen=::1 --port=5353 --bootstrap 8.8.8.8 --bootstrap 8.8.4.4 --cache --upstream-mode=parallel ; }\n",
        ),
        ("systemctl", ["list-unit-files", "systemd-resolved.service"]) => ok_out("systemd-resolved.service enabled\n"),
        ("systemctl", ["cat", "systemd-resolved.service"]) => ok_out("[Unit]\n"),
        ("ss", ["-lunH", "sport = :5353"]) => ok_out("UNCONN 0 0 [::1]:5353 [::]:*\n"),
        ("resolvectl", ["dns"]) => {
            if *route_ok.borrow() {
                ok_out("Global: [::1]:5353\nLink 2 (eth0): [::1]:5353\n")
            } else {
                ok_out("Global: [::1]:5353 127.0.0.1:5354\nLink 2 (eth0): [::1]:5353\n")
            }
        }
        ("resolvectl", ["domain"]) => ok_out("Global:\nLink 2 (eth0): ~.\n"),
        ("resolvectl", ["default-route"]) => ok_out("Link 2 (eth0): yes\n"),
        ("ip", ["-4", "route", "show", "default"]) => ok_out("default via 192.0.2.1 dev eth0\n"),
        ("ip", ["-6", "route", "show", "default"]) => ok_out(""),
        ("getent", ["hosts", "example.com"]) => ok_out("93.184.216.34 example.com\n"),
        ("dig", _) => ok_out("93.184.216.34\n"),
        _ => ok_out(""),
    });

    // First pass: succeeds, stages all 6 files with IPv6 brackets and exact systemd boot ordering.
    let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let mut inv = Inventory::default();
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
        let outcome = dns_mod.apply(&mut ctx).expect("dns apply");
        assert_eq!(outcome, ModuleOutcome::Ok);
    }

    let unit = fs::read_to_string(tmp.path().join("etc/systemd/system/dnsproxy.service"))
        .expect("dnsproxy.service");
    assert!(unit.contains("Before=systemd-resolved.service nss-lookup.target"));
    assert!(unit.contains("ExecStartPost=/bin/sh -c"));
    assert!(unit.contains("ss -lunH \"sport = :5353\""));
    assert!(unit.contains("--upstream=https://dns.google/dns-query --listen=::1 --port=5353 --bootstrap 8.8.8.8 --bootstrap 8.8.4.4"));

    let resolved_dropin = fs::read_to_string(
        tmp.path()
            .join("etc/systemd/resolved.conf.d/99-vm-init-dnsproxy.conf"),
    )
    .expect("99-vm-init-dnsproxy.conf");
    assert!(resolved_dropin.contains("DNS=[::1]:5353\n"));
    let unit_dropin = fs::read_to_string(
        tmp.path()
            .join("etc/systemd/system/systemd-resolved.service.d/10-vm-init-dnsproxy.conf"),
    )
    .expect("10-vm-init-dnsproxy.conf");
    assert!(unit_dropin.contains("Wants=dnsproxy.service\nAfter=dnsproxy.service\n"));

    let pin_unit = fs::read_to_string(
        tmp.path()
            .join("etc/systemd/system/vm-init-dns-pin.service"),
    )
    .expect("vm-init-dns-pin.service");
    assert!(pin_unit.contains("ExecStart=/usr/local/sbin/vm-init-dns-pin [::1]:5353\n"));

    let pin_script_path = tmp.path().join("usr/local/sbin/vm-init-dns-pin");
    assert!(pin_script_path.is_file());
    assert_eq!(
        fs::metadata(&pin_script_path)
            .expect("meta")
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
    assert_eq!(
        fs::read_link(&resolv_conf).expect("resolv.conf symlink"),
        PathBuf::from("/run/systemd/resolve/stub-resolv.conf")
    );
    assert!(layout.state_dir.join("dns-original/paths").is_file());

    // Unchanged second pass must not rewrite dnsproxy.service or restart dnsproxy/systemd-resolved.
    let unit_path = tmp.path().join("etc/systemd/system/dnsproxy.service");
    let before_meta = fs::metadata(&unit_path).expect("meta before");
    let before_calls = sys.recorded().len();
    {
        let mut ctx = make_ctx(
            &cfg,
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
        let outcome = dns_mod.apply(&mut ctx).expect("dns unchanged second pass");
        assert_eq!(outcome, ModuleOutcome::Ok);
    }
    let after_meta = fs::metadata(&unit_path).expect("meta after");
    assert_eq!(
        before_meta.modified().expect("mtime before"),
        after_meta.modified().expect("mtime after")
    );
    let second_pass_calls = &sys.recorded()[before_calls..];
    assert!(!second_pass_calls.iter().any(|c| {
        c.program == "systemctl" && c.args.first().map(String::as_str) == Some("restart")
    }));

    // Now test verification failure rolls back all 8 snapshot paths cleanly!
    let tmp2 = tempdir().expect("tempdir2");
    let layout2 = test_layout(tmp2.path());
    let state2 = StateStore::open(layout2.state_file.clone());
    let resolv2 = tmp2.path().join("etc/resolv.conf");
    fs::create_dir_all(resolv2.parent().expect("etc")).expect("mkdir etc");
    fs::write(&resolv2, "nameserver 9.9.9.9\n").expect("write orig2");
    *should_pass_routing.borrow_mut() = false;
    *active_dnsproxy.borrow_mut() = false;
    let mut rec2 = Reconciler::new(layout2.state_dir.clone(), ReconcileOptions::default());
    let mut inv2 = Inventory::default();
    {
        let mut ctx = make_ctx(
            &cfg,
            &layout2,
            &state2,
            &mut rec2,
            &mut inv2,
            &sys,
            &[],
            ModuleFlags::default(),
            None,
            Some(tmp2.path().to_path_buf()),
        );
        let err = dns_mod
            .apply(&mut ctx)
            .expect_err("routing mismatch must fail and rollback");
        assert!(
            err.to_string().contains("Effective global DNS differs"),
            "unexpected err: {err}"
        );
    }
    // Original resolv.conf restored as regular file and staged unit removed!
    assert_eq!(
        fs::read_to_string(&resolv2).expect("restored resolv.conf"),
        "nameserver 9.9.9.9\n"
    );
    assert!(!tmp2
        .path()
        .join("etc/systemd/system/dnsproxy.service")
        .exists());
    assert!(!layout2.state_dir.join("dns-original").exists());
}

#[test]
fn recover_dns_restores_original_snapshot_and_supports_offline_fallback() {
    let tmp = tempdir().expect("tempdir");
    let state_dir = tmp.path().join("state");
    let root = tmp.path().join("root");
    fs::create_dir_all(root.join("etc/systemd/system")).expect("mkdir");
    fs::create_dir_all(root.join("etc/systemd/resolved.conf.d")).expect("mkdir");
    fs::create_dir_all(root.join("etc/systemd/system/systemd-resolved.service.d")).expect("mkdir");
    fs::create_dir_all(root.join("usr/local/sbin")).expect("mkdir");

    // Reject invalid --fallback IPs before touching anything.
    let sys_basic = FakeSystem::new(&["systemctl", "getent", "resolvectl", "ip"]);
    let bad_err = recover_dns(
        &state_dir,
        &sys_basic,
        &RecoverDnsArgs {
            iface: None,
            with_fallback: true,
            fallback: Some("1.1.1.1 not-an-ip".to_string()),
        },
        Some(&root),
        None,
    )
    .expect_err("invalid fallback IP must be rejected");
    assert!(bad_err.to_string().contains("IP"));

    // Restore from dns-original snapshot when present and getent succeeds.
    let orig = state_dir.join("dns-original");
    let resolv_path = root.join("etc/resolv.conf");
    let saved_resolv = orig
        .join("files")
        .join(resolv_path.to_string_lossy().trim_start_matches('/'));
    fs::create_dir_all(saved_resolv.parent().expect("parent")).expect("mkdir");
    fs::write(&saved_resolv, "nameserver 192.0.2.53\n").expect("write saved");
    fs::write(
        orig.join("paths"),
        format!("present {}\n", resolv_path.display()),
    )
    .expect("paths");
    fs::write(orig.join("services"), "systemd-resolved 1 1\n").expect("services");
    fs::write(orig.join("links"), "").expect("links");
    fs::write(&resolv_path, "broken\n").expect("write broken");

    let sys_ok = FakeSystem::new(&["systemctl", "getent"]);
    recover_dns(
        &state_dir,
        &sys_ok,
        &RecoverDnsArgs::default(),
        Some(&root),
        None,
    )
    .expect("recover from snapshot");
    assert_eq!(
        fs::read_to_string(&resolv_path).expect("restored"),
        "nameserver 192.0.2.53\n"
    );

    // Offline fallback without dns-original: removes managed files, reverts non-lo links, writes 00-recovery-dns.conf.
    let tmp2 = tempdir().expect("tempdir2");
    let state2 = tmp2.path().join("state");
    let root2 = tmp2.path().join("root");
    let managed = [
        "etc/systemd/system/dnsproxy.service",
        "etc/systemd/system/vm-init-dns-pin.service",
        "etc/systemd/system/systemd-resolved.service.d/10-vm-init-dnsproxy.conf",
        "etc/systemd/resolved.conf.d/99-vm-init-dnsproxy.conf",
        "usr/local/sbin/vm-init-dns-pin",
    ];
    for rel in managed {
        let p = root2.join(rel);
        fs::create_dir_all(p.parent().expect("p")).expect("mkdir");
        fs::write(&p, "override\n").expect("write override");
    }

    let sys_fb = FakeSystem::new(&["systemctl", "getent", "resolvectl", "ip"]).with_probe(
        |prog, args| match (prog, args) {
            ("ip", ["-o", "link", "show"]) => ok_out(
                "1: lo: <LOOPBACK> mtu 65536\n2: eth0: <BROADCAST> mtu 1500\n3: veth1@if2: <BROADCAST> mtu 1500\n",
            ),
            _ => ok_out(""),
        },
    );
    recover_dns(
        &state2,
        &sys_fb,
        &RecoverDnsArgs {
            iface: None,
            with_fallback: true,
            fallback: Some("1.1.1.1 9.9.9.9".to_string()),
        },
        Some(&root2),
        None,
    )
    .expect("offline fallback succeeds");

    for rel in managed {
        assert!(!root2.join(rel).exists(), "{rel} should have been removed");
    }
    let recovery_conf =
        fs::read_to_string(root2.join("etc/systemd/resolved.conf.d/00-recovery-dns.conf"))
            .expect("recovery conf");
    assert_eq!(
        recovery_conf,
        "[Resolve]\nDNS=1.1.1.1 9.9.9.9\nFallbackDNS=\n"
    );
    assert_eq!(
        fs::read_link(root2.join("etc/resolv.conf")).expect("resolv link"),
        PathBuf::from("/run/systemd/resolve/stub-resolv.conf")
    );
    let reverts: Vec<_> = sys_fb
        .recorded()
        .into_iter()
        .filter(|c| {
            c.program == "resolvectl" && c.args.first().map(String::as_str) == Some("revert")
        })
        .map(|c| c.args[1].clone())
        .collect();
    assert_eq!(reverts, vec!["eth0".to_string(), "veth1".to_string()]);
}

#[derive(Default)]
struct CountingSendSystem {
    calls: std::sync::atomic::AtomicUsize,
}

impl CmdExec for CountingSendSystem {
    fn run_capture(&self, program: &str, args: &[&str]) -> Result<CmdOutput, ReconcileError> {
        self.probe(program, args).map_err(Into::into)
    }

    fn run_status(&self, _program: &str, _args: &[&str]) -> Result<i32, ReconcileError> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(0)
    }

    fn is_installed(&self, program: &str) -> bool {
        program == "ufw"
    }
}

impl CommandRunner for CountingSendSystem {
    fn run(&self, _program: &str, _args: &[&str]) -> Result<CmdOutput, RuntimeError> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        ok_out("")
    }

    fn run_quiet(&self, _program: &str, _args: &[&str]) -> Result<CmdOutput, RuntimeError> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        ok_out("")
    }

    fn probe(&self, _program: &str, _args: &[&str]) -> Result<CmdOutput, RuntimeError> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        ok_out("")
    }

    fn run_apt(&self, _args: &[&str]) -> Result<CmdOutput, RuntimeError> {
        ok_out("")
    }

    fn write_user_file(
        &self,
        _account: &TargetAccount,
        _dest: &Path,
        _content: &[u8],
    ) -> Result<(), RuntimeError> {
        Ok(())
    }

    fn run_as_user(
        &self,
        _account: &TargetAccount,
        _program: &str,
        _args: &[&str],
    ) -> Result<CmdOutput, RuntimeError> {
        ok_out("")
    }

    fn dpkg_arch(&self) -> Result<String, RuntimeError> {
        Ok("amd64".to_string())
    }

    fn as_cmd_exec(&self) -> &dyn CmdExec {
        self
    }
}

#[test]
fn ufw_confirm_handles_unloaded_timer_and_serializes_with_firewall_lock() {
    let tmp = tempdir().expect("tempdir");
    let state_dir = tmp.path().join("state");
    let snap = state_dir.join("firewall.race1");
    fs::create_dir_all(&snap).expect("mkdir snap");
    fs::write(snap.join("ready"), b"").expect("write ready");
    fs::write(
        snap.join("baseline.json"),
        b"{\"schema_version\":1,\"desired\":\"d\",\"observed\":\"d\",\"run_id\":\"run-race\"}\n",
    )
    .expect("write baseline");
    let pending_path = state_dir.join("firewall-pending");
    let deadline_path = state_dir.join("firewall-deadline");
    let result_path = state_dir.join("firewall-result");
    let orig_ssh = "198.51.100.10 4000 192.0.2.1 22";
    let new_ssh = "198.51.100.10 4001 192.0.2.1 22";
    fs::write(
        &pending_path,
        format!("{}\n{orig_ssh}\nrun-race\n", snap.display()),
    )
    .expect("write pending");
    fs::write(&deadline_path, "9999999999\n").expect("write deadline");

    // 1. If systemctl stop fails for an unrelated error while the timer is still active,
    // confirm_firewall must abort and keep firewall-pending intact.
    let sys_stop_err =
        FakeSystem::new(&["systemctl"]).with_probe(|prog, args| match (prog, args) {
            ("systemctl", ["stop", "vm-init-firewall-rollback.timer"]) => {
                fail_out(1, "Permission denied")
            }
            ("systemctl", ["is-active", "vm-init-firewall-rollback.timer"]) => ok_out("active\n"),
            _ => ok_out(""),
        });
    let err = confirm_firewall(&state_dir, &sys_stop_err, Some(new_ssh), None)
        .expect_err("stop failure with active timer must abort");
    assert!(err.to_string().contains("Permission denied"));
    assert!(pending_path.is_file());

    // 2. If the --collect timer already unloaded right as confirm_firewall holds firewall.lock
    // (while firewall-pending still exists and rollback-started does not), confirmation succeeds.
    let sys_unloaded =
        FakeSystem::new(&["systemctl"]).with_probe(|prog, args| match (prog, args) {
            ("systemctl", ["stop", "vm-init-firewall-rollback.timer"]) => {
                fail_out(5, "Unit vm-init-firewall-rollback.timer not loaded.")
            }
            _ => ok_out(""),
        });
    confirm_firewall(&state_dir, &sys_unloaded, Some(new_ssh), None)
        .expect("unloaded timer must still allow confirmation");
    assert!(!pending_path.exists());
    assert!(!deadline_path.exists());
    assert!(!snap.exists());
    assert_eq!(
        fs::read_to_string(&result_path).expect("result"),
        "run-race confirmed\n"
    );
    assert!(state_dir.join("baselines/ufw.configuration.json").is_file());

    // 3. Holding firewall.lock causes confirm_firewall to fail busy, causes
    // internal_ufw_rollback to time out with LockBusy when held past its deadline,
    // and causes a waiting rollback thread to exit cleanly as a no-op once
    // confirmation removes firewall-pending before releasing the lock.
    let snap2 = state_dir.join("firewall.race2");
    fs::create_dir_all(&snap2).expect("mkdir snap2");
    fs::write(snap2.join("ready"), b"").expect("write ready2");
    fs::write(
        &pending_path,
        format!("{}\n{orig_ssh}\nrun-lock\n", snap2.display()),
    )
    .expect("write pending2");

    let fw_lock = FileLock::try_acquire(&state_dir.join("firewall.lock")).expect("hold fw lock");
    let busy_err = confirm_firewall(&state_dir, &sys_unloaded, Some(new_ssh), None)
        .expect_err("confirm must fail busy while firewall.lock is held");
    assert!(busy_err.to_string().contains("still running"));

    let timeout_sys = CountingSendSystem::default();
    let timeout_err =
        internal_ufw_rollback(&state_dir, &snap2, &timeout_sys, Duration::from_millis(80))
            .expect_err("rollback must time out while firewall.lock is held");
    assert!(
        matches!(
            timeout_err.downcast_ref::<RuntimeError>(),
            Some(RuntimeError::LockBusy(_))
        ),
        "expected LockBusy, got: {timeout_err}"
    );
    assert_eq!(
        timeout_sys.calls.load(std::sync::atomic::Ordering::SeqCst),
        0
    );

    let state_thread = state_dir.clone();
    let snap_thread = snap2.clone();
    let waiter_sys = std::sync::Arc::new(CountingSendSystem::default());
    let waiter_sys_thread = waiter_sys.clone();
    let handle = std::thread::spawn(move || {
        internal_ufw_rollback(
            &state_thread,
            &snap_thread,
            waiter_sys_thread.as_ref(),
            Duration::from_secs(2),
        )
    });
    std::thread::sleep(Duration::from_millis(60));
    fs::remove_file(&pending_path).expect("simulate confirmation clearing pending");
    drop(fw_lock);
    handle
        .join()
        .expect("join rollback thread")
        .expect("rollback exits cleanly as no-op after confirm");
    assert_eq!(
        waiter_sys.calls.load(std::sync::atomic::Ordering::SeqCst),
        0
    );
}

#[test]
fn dns_does_not_create_dns_original_when_verify_dns_fails() {
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_file.clone());
    let resolv_conf = tmp.path().join("etc/resolv.conf");
    fs::create_dir_all(resolv_conf.parent().expect("etc")).expect("mkdir etc");
    fs::write(&resolv_conf, "nameserver 1.0.0.1\n").expect("write orig resolv.conf");

    let cfg = load_and_validate(
        r#"
dns:
  enabled: true
  server: https://dns.google/dns-query
  listen_address: "127.0.0.1"
  listen_port: 5353
  bootstrap: [8.8.8.8]
"#,
    )
    .expect("cfg");

    let active_dnsproxy = Rc::new(RefCell::new(false));
    let proxy_probe = active_dnsproxy.clone();
    let proxy_restart = active_dnsproxy.clone();
    let sys = FakeSystem::new(&[
        "dnsproxy",
        "dpkg",
        "systemctl",
        "getent",
        "ss",
        "dig",
        "resolvectl",
        "ip",
    ])
    .with_probe(move |prog, args| match (prog, args) {
        ("systemctl", ["is-enabled", "dnsproxy" | "vm-init-dns-pin" | "systemd-resolved"]) => {
            ok_out("enabled\n")
        }
        ("systemctl", ["is-enabled", "--quiet", _]) => ok_out(""),
        ("systemctl", ["is-active", "--quiet", "dnsproxy"]) => {
            if *proxy_probe.borrow() {
                ok_out("")
            } else {
                fail_out(3, "inactive")
            }
        }
        ("systemctl", ["is-active", "--quiet", "systemd-resolved"]) => ok_out(""),
        ("systemctl", ["restart", "dnsproxy"]) => {
            *proxy_restart.borrow_mut() = true;
            ok_out("")
        }
        ("systemctl", ["show", "dnsproxy", "--property=ExecStart", "--value"]) => ok_out(
            "{ path=/usr/local/bin/dnsproxy ; argv[]=/usr/local/bin/dnsproxy --upstream=https://dns.google/dns-query --listen=127.0.0.1 --port=5353 --bootstrap 8.8.8.8 --cache --upstream-mode=parallel ; }\n",
        ),
        ("systemctl", ["list-unit-files", "systemd-resolved.service"]) => {
            ok_out("systemd-resolved.service enabled\n")
        }
        ("systemctl", ["cat", "systemd-resolved.service"]) => ok_out("[Unit]\n"),
        ("ss", ["-lunH", "sport = :5353"]) => ok_out("UNCONN 0 0 127.0.0.1:5353 0.0.0.0:*\n"),
        ("resolvectl", ["dns"]) => ok_out("Global: 127.0.0.1:5353\nLink 2 (eth0): 127.0.0.1:5353\n"),
        ("resolvectl", ["domain"]) => ok_out("Global:\nLink 2 (eth0): ~.\n"),
        ("resolvectl", ["default-route"]) => ok_out("Link 2 (eth0): yes\n"),
        ("ip", ["-4", "route", "show", "default"]) => ok_out("default via 192.0.2.1 dev eth0\n"),
        ("ip", ["-6", "route", "show", "default"]) => ok_out(""),
        // Routing passes, but verify_dns fails on getent!
        ("getent", ["hosts", "example.com"]) => fail_out(2, "name resolution failed"),
        ("dig", _) => ok_out("93.184.216.34\n"),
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
        Some(tmp.path().to_path_buf()),
    );
    let err = DnsModule
        .apply(&mut ctx)
        .expect_err("verify_dns failure must fail and roll back");
    assert!(
        err.to_string()
            .contains("DNS post-apply verification failed"),
        "unexpected err: {err}"
    );
    assert_eq!(
        fs::read_to_string(&resolv_conf).expect("restored resolv.conf"),
        "nameserver 1.0.0.1\n"
    );
    assert!(!tmp
        .path()
        .join("etc/systemd/system/dnsproxy.service")
        .exists());
    assert!(
        !layout.state_dir.join("dns-original").exists(),
        "dns-original must not be left behind after verify_dns fails"
    );
}

#[test]
fn fail2ban_active_reload_and_yaml_change_when_live_policy_matches_previous_file() {
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_file.clone());
    let f2b_mod = Fail2banModule;
    let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());

    let cfg_v1 = load_and_validate(
        r#"
fail2ban:
  enabled: true
  bantime: 1h
  findtime: 10m
  maxretry: 5
  backend: systemd
  banaction: auto
  ignoreip: [127.0.0.1/8, "::1"]
  jails:
    sshd:
      enabled: true
"#,
    )
    .expect("cfg v1");

    let live_maxretry = Rc::new(RefCell::new("5".to_string()));
    let next_maxretry = Rc::new(RefCell::new("5".to_string()));
    let maxretry_probe = live_maxretry.clone();
    let maxretry_reload = live_maxretry.clone();
    let next_reload = next_maxretry.clone();

    let sys = FakeSystem::new(&["apt-get", "systemctl", "ufw", "fail2ban-client"])
        .with_probe(move |prog, args| match (prog, args) {
            ("systemctl", ["is-enabled", "fail2ban"]) => ok_out("enabled\n"),
            ("fail2ban-client", ["status", "sshd"]) => ok_out("Status for the jail: sshd\n"),
            ("fail2ban-client", ["get", "sshd", "bantime"]) => ok_out("3600\n"),
            ("fail2ban-client", ["get", "sshd", "findtime"]) => ok_out("600\n"),
            ("fail2ban-client", ["get", "sshd", "maxretry"]) => {
                ok_out(&format!("{}\n", maxretry_probe.borrow()))
            }
            ("fail2ban-client", ["get", "sshd", "actions"]) => ok_out("ufw\n"),
            ("fail2ban-client", ["get", "sshd", "ignoreip"]) => ok_out("|- 127.0.0.1/8\n`- ::1\n"),
            ("fail2ban-client", ["-d"]) => ok_out("['add', 'sshd', 'systemd']\n"),
            ("fail2ban-client", ["get", "sshd", "journalmatch"]) => {
                ok_out("_SYSTEMD_UNIT=sshd.service\n")
            }
            _ => ok_out(""),
        })
        .with_run(move |prog, args| {
            if prog == "fail2ban-client" && args == ["reload", "--restart"] {
                *maxretry_reload.borrow_mut() = next_reload.borrow().clone();
            }
            ok_out("")
        })
        .with_status(|_, _| 0);

    // First apply with fail2ban-client installed returns Ok and checks sshd jail loaded.
    let mut inv = Inventory::default();
    {
        let mut ctx = make_ctx(
            &cfg_v1,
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
        let outcome = f2b_mod.apply(&mut ctx).expect("fail2ban initial apply");
        assert_eq!(outcome, ModuleOutcome::Ok);
        assert!(ctx.notes.is_empty());
    }
    let config_path = tmp.path().join("etc/fail2ban/jail.d/vm-init.local");
    assert!(fs::read_to_string(&config_path)
        .expect("read v1")
        .contains("maxretry = 5\n"));

    // Reset live maxretry to 5 (matching previous generated file) and change YAML to 7.
    *live_maxretry.borrow_mut() = "5".to_string();
    *next_maxretry.borrow_mut() = "7".to_string();
    let cfg_v2 = load_and_validate(
        r#"
fail2ban:
  enabled: true
  bantime: 1h
  findtime: 10m
  maxretry: 7
  backend: systemd
  banaction: auto
  ignoreip: [127.0.0.1/8, "::1"]
  jails:
    sshd:
      enabled: true
"#,
    )
    .expect("cfg v2");

    let before_calls = sys.recorded().len();
    {
        let mut ctx = make_ctx(
            &cfg_v2,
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
        let outcome = f2b_mod
            .apply(&mut ctx)
            .expect("YAML change matching live previous policy must apply cleanly");
        assert_eq!(outcome, ModuleOutcome::Ok);
    }
    assert!(fs::read_to_string(&config_path)
        .expect("read v2")
        .contains("maxretry = 7\n"));
    let v2_calls = &sys.recorded()[before_calls..];
    assert!(v2_calls
        .iter()
        .any(|c| c.program == "fail2ban-client" && c.args == ["-t"]));
    assert!(v2_calls
        .iter()
        .any(|c| c.program == "fail2ban-client" && c.args == ["reload", "--restart"]));
}

#[test]
fn recover_dns_fallback_option_implies_with_fallback() {
    let tmp = tempdir().expect("tempdir");
    let state_dir = tmp.path().join("state");
    let root = tmp.path().join("root");

    // Pre-create a broken dns-original snapshot whose restored getent fails once,
    // verifying --fallback alone proceeds into fallback mode instead of aborting.
    let orig = state_dir.join("dns-original");
    fs::create_dir_all(&orig).expect("mkdir orig");
    fs::write(orig.join("paths"), "").expect("paths");
    fs::write(orig.join("services"), "").expect("services");
    fs::write(orig.join("links"), "").expect("links");

    let getent_calls = Rc::new(RefCell::new(0usize));
    let getent_probe = getent_calls.clone();
    let sys = FakeSystem::new(&["systemctl", "getent", "resolvectl", "ip"]).with_probe(
        move |prog, args| match (prog, args) {
            ("ip", ["-o", "link", "show"]) => {
                ok_out("1: lo: <LOOPBACK>\n2: eth0: <BROADCAST> mtu 1500\n")
            }
            ("getent", ["hosts", "example.com"]) => {
                let mut count = getent_probe.borrow_mut();
                *count += 1;
                if *count == 1 {
                    fail_out(2, "still broken after snapshot restore")
                } else {
                    ok_out("93.184.216.34 example.com\n")
                }
            }
            _ => ok_out(""),
        },
    );

    recover_dns(
        &state_dir,
        &sys,
        &RecoverDnsArgs {
            iface: None,
            with_fallback: false,
            fallback: Some("9.9.9.9 1.1.1.1".to_string()),
        },
        Some(&root),
        None,
    )
    .expect("passing fallback alone must imply with_fallback");

    let recovery_conf =
        fs::read_to_string(root.join("etc/systemd/resolved.conf.d/00-recovery-dns.conf"))
            .expect("00-recovery-dns.conf must be written");
    assert_eq!(
        recovery_conf,
        "[Resolve]\nDNS=9.9.9.9 1.1.1.1\nFallbackDNS=\n"
    );
}

#[test]
fn ufw_remove_disables_firewall_respects_drift_and_firewall_pending() {
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    fs::create_dir_all(&layout.state_dir).expect("state dir");
    fs::create_dir_all(tmp.path().join("etc/ufw")).expect("etc/ufw");
    fs::create_dir_all(tmp.path().join("etc/default")).expect("etc/default");
    fs::write(tmp.path().join("etc/default/ufw"), "IPV6=yes\n").expect("write default/ufw");

    let state = StateStore::open(layout.state_file.clone());
    let cfg_enabled = load_and_validate(
        r#"
ufw:
  enabled: true
  ipv6: true
  defaults: {incoming: deny, outgoing: allow}
  allow: [OpenSSH, 51820/udp]
"#,
    )
    .expect("cfg enabled");
    let cfg_disabled = load_and_validate("ufw: { enabled: false }\n").expect("cfg disabled");

    // Pre-existing ufw must record managed=true, installed_package=false.
    let active = Rc::new(RefCell::new(false));
    let active_probe = active.clone();
    let active_run = active.clone();
    let has_vm_init_rule = Rc::new(RefCell::new(true));
    let rule_probe = has_vm_init_rule.clone();
    let rule_run = has_vm_init_rule.clone();
    let drifted = Rc::new(RefCell::new(false));
    let drift_probe = drifted.clone();

    let sys = FakeSystem::new(&["apt-get", "ufw", "dpkg-query"])
        .with_probe(move |prog, args| match (prog, args) {
            ("ufw", ["app", "info", "OpenSSH"]) => ok_out("Profile: OpenSSH\n\nPort:\n  22/tcp\n"),
            ("ufw", ["status"]) => {
                if *active_probe.borrow() {
                    ok_out("Status: active\n")
                } else {
                    ok_out("Status: inactive\n")
                }
            }
            ("ufw", ["status", "verbose"]) => {
                if !*active_probe.borrow() {
                    ok_out("Status: inactive\n")
                } else if *drift_probe.borrow() {
                    ok_out(
                        "\
Status: active
Default: allow (incoming), allow (outgoing), disabled (routed)

To                         Action      From
--                         ------      ----
22/tcp (OpenSSH)           ALLOW IN    Anywhere
9999/tcp                   ALLOW IN    Anywhere
",
                    )
                } else {
                    ok_out(
                        "\
Status: active
Default: deny (incoming), allow (outgoing), disabled (routed)

To                         Action      From
--                         ------      ----
22/tcp (OpenSSH)           ALLOW IN    Anywhere
51820/udp                  ALLOW IN    Anywhere                   # vm-init
22/tcp (OpenSSH) (v6)      ALLOW IN    Anywhere (v6)
51820/udp (v6)             ALLOW IN    Anywhere (v6)              # vm-init
",
                    )
                }
            }
            ("ufw", ["show", "added"]) => ok_out("ufw allow OpenSSH\nufw allow 51820/udp\n"),
            ("ufw", ["status", "numbered"]) => {
                if !*active_probe.borrow() {
                    ok_out("Status: inactive\n")
                } else if *rule_probe.borrow() {
                    ok_out(
                        "\
Status: active

     To                         Action      From
     --                         ------      ----
[ 1] 195.178.110.30             REJECT IN   Anywhere                   # by Fail2Ban
[ 2] 51820/udp                  ALLOW IN    Anywhere                   # vm-init
",
                    )
                } else {
                    ok_out(
                        "\
Status: active

     To                         Action      From
     --                         ------      ----
[ 1] 195.178.110.30             REJECT IN   Anywhere                   # by Fail2Ban
",
                    )
                }
            }
            ("dpkg-query", ["-W", "-f=${Status}", "ufw"]) => ok_out("install ok installed"),
            ("apt-get", ["-s", "remove", "ufw"]) => ok_out("Remv ufw [0.36.2]\n"),
            ("apt-get", ["-s", "purge", "--auto-remove", "ufw"]) => ok_out("Purg ufw [0.36.2]\n"),
            _ => ok_out(""),
        })
        .with_run(move |prog, args| {
            if prog == "ufw" && args == ["--force", "enable"] {
                *active_run.borrow_mut() = true;
            }
            if prog == "ufw" && args == ["--force", "disable"] {
                *active_run.borrow_mut() = false;
            }
            if prog == "ufw" && args == ["--force", "delete", "2"] {
                *rule_run.borrow_mut() = false;
            }
            if prog == "ufw" && args == ["--force", "reset"] {
                *rule_run.borrow_mut() = false;
            }
            ok_out("")
        });

    let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let mut inv = Inventory::default();
    {
        let mut ctx = make_ctx(
            &cfg_enabled,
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
        let outcome = apply_ufw_with_options(
            &mut ctx,
            &UfwApplyOptions {
                ssh_connection: None,
                confirm_seconds: 90,
                schedule_timer: false,
                rollback_exe: None,
            },
        )
        .expect("apply ufw");
        assert_eq!(outcome, ModuleOutcome::Ok);
    }
    assert!(inv.ufw.managed);
    assert!(!inv.ufw.installed_package);
    assert!(layout
        .state_dir
        .join("baselines/ufw.configuration.json")
        .is_file());
    fs::write(layout.state_dir.join("firewall-result"), "r1 confirmed\n").expect("fw result");

    // 1. firewall-pending present -> remove() returns Err.
    let pending = layout.state_dir.join("firewall-pending");
    fs::write(&pending, "snap\nssh\nr1\n").expect("write pending");
    {
        let mut ctx = make_ctx(
            &cfg_disabled,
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
        let err = UfwModule
            .remove(&mut ctx)
            .expect_err("firewall-pending must refuse removal");
        assert!(err.to_string().contains("confirmation"));
    }
    fs::remove_file(&pending).expect("rm pending");

    // 2. Locally edited UFW rules -> Drift without calling ufw disable/reset.
    *drifted.borrow_mut() = true;
    let before_drift = sys.recorded().len();
    {
        let mut ctx = make_ctx(
            &cfg_disabled,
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
        let outcome = UfwModule.remove(&mut ctx).expect("drifted remove");
        assert_eq!(outcome, ModuleOutcome::Drift);
    }
    assert!(!sys.recorded()[before_drift..]
        .iter()
        .any(|c| c.program == "ufw"
            && (c.args == ["--force", "disable"] || c.args == ["--force", "reset"])));
    assert!(inv.ufw.managed);

    // 3. Clean baseline -> deletes # vm-init rule (leaving Fail2ban rule), disables ufw,
    // emits NoteKind::Warning, clears baseline and firewall-result, keeps pre-existing pkg.
    *drifted.borrow_mut() = false;
    let before_clean = sys.recorded().len();
    let (tx, rx) = unbounded();
    {
        let mut ctx = make_ctx(
            &cfg_disabled,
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
        let outcome = UfwModule.remove(&mut ctx).expect("clean remove");
        assert_eq!(outcome, ModuleOutcome::Warned);
        assert!(ctx
            .notes
            .iter()
            .any(|n| n.kind == NoteKind::Warning && n.message.contains("UFW firewall")));
        assert_eq!(ctx.tally.removed, 1);
    }
    let clean_calls = &sys.recorded()[before_clean..];
    assert!(clean_calls
        .iter()
        .any(|c| c.program == "ufw" && c.args == ["--force", "delete", "2"]));
    assert!(!clean_calls
        .iter()
        .any(|c| c.program == "ufw" && c.args == ["--force", "delete", "1"]));
    assert!(clean_calls
        .iter()
        .any(|c| c.program == "ufw" && c.args == ["--force", "disable"]));
    assert!(!clean_calls.iter().any(|c| c.kind == "run_apt"));
    assert!(!inv.ufw.managed);
    assert!(!layout
        .state_dir
        .join("baselines/ufw.configuration.json")
        .exists());
    assert!(!layout.state_dir.join("firewall-result").exists());
    assert!(rx.try_iter().any(|e| matches!(
        e,
        AppEvent::Note {
            module: Some(ModuleId::Ufw),
            kind: NoteKind::Warning,
            ..
        }
    )));

    {
        let mut ctx = make_ctx(
            &cfg_disabled,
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
        assert!(UfwModule.verify_absent(&mut ctx).expect("verify_absent"));
    }

    // 4. Missing baseline with active UFW returns Drift without disabling/resetting (even with --purge).
    inv.ufw.managed = true;
    inv.ufw.installed_package = true;
    *active.borrow_mut() = true;
    *has_vm_init_rule.borrow_mut() = true;
    let before_missing_baseline = sys.recorded().len();
    {
        let mut ctx = make_ctx(
            &cfg_disabled,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &sys,
            &[],
            ModuleFlags {
                purge: true,
                ..ModuleFlags::default()
            },
            None,
            Some(tmp.path().to_path_buf()),
        );
        let outcome = UfwModule
            .remove(&mut ctx)
            .expect("missing baseline remove must report drift");
        assert_eq!(outcome, ModuleOutcome::Drift);
    }
    assert!(!sys.recorded()[before_missing_baseline..]
        .iter()
        .any(|c| c.program == "ufw"
            && (c.args == ["--force", "disable"] || c.args == ["--force", "reset"])));
    assert!(inv.ufw.managed);

    // With restore_config=true + purge=true, removes active UFW: reset, disable, and apt-get purge.
    let mut rec_restore = Reconciler::new(
        layout.state_dir.clone(),
        ReconcileOptions {
            restore_config: true,
            ..ReconcileOptions::default()
        },
    );
    let before_purge = sys.recorded().len();
    {
        let mut ctx = make_ctx(
            &cfg_disabled,
            &layout,
            &state,
            &mut rec_restore,
            &mut inv,
            &sys,
            &[],
            ModuleFlags {
                purge: true,
                restore_config: true,
                ..ModuleFlags::default()
            },
            None,
            Some(tmp.path().to_path_buf()),
        );
        let outcome = UfwModule.remove(&mut ctx).expect("purge remove");
        assert_eq!(outcome, ModuleOutcome::Warned);
    }
    let purge_calls = &sys.recorded()[before_purge..];
    assert!(purge_calls
        .iter()
        .any(|c| c.program == "ufw" && c.args == ["--force", "reset"]));
    assert!(purge_calls
        .iter()
        .any(|c| c.program == "ufw" && c.args == ["--force", "disable"]));
    assert!(purge_calls
        .iter()
        .any(|c| c.kind == "run_apt" && c.args == ["purge", "-y", "-q", "--auto-remove", "ufw"]));
    assert!(!inv.ufw.managed);
    assert!(!inv.ufw.installed_package);

    // 5. verify_absent propagates probe errors instead of swallowing them.
    let err_sys = FakeSystem::new(&["ufw"]).with_probe(|prog, args| match (prog, args) {
        ("ufw", ["status", "verbose"]) => Err(RuntimeError::CommandFailed {
            command: "ufw status verbose".to_string(),
            status: 1,
            message: "boom".to_string(),
        }),
        _ => ok_out(""),
    });
    {
        let mut ctx = make_ctx(
            &cfg_disabled,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &err_sys,
            &[],
            ModuleFlags::default(),
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert!(UfwModule.verify_absent(&mut ctx).is_err());
    }
}

#[test]
fn fail2ban_apply_remove_and_reenable_roundtrip_has_no_false_drift() {
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_file.clone());
    fs::create_dir_all(tmp.path().join("usr/sbin")).expect("usr/sbin");

    let cfg_enabled = load_and_validate(
        r#"
fail2ban:
  enabled: true
  bantime: 1h
  findtime: 10m
  maxretry: 5
  backend: systemd
  banaction: auto
  ignoreip: [127.0.0.1/8, "::1"]
  jails:
    sshd:
      enabled: true
"#,
    )
    .expect("cfg enabled");
    let cfg_disabled = load_and_validate("fail2ban: { enabled: false }\n").expect("cfg disabled");

    let pkg_installed = Rc::new(RefCell::new(false));
    let pkg_probe = pkg_installed.clone();
    let pkg_apt = pkg_installed.clone();
    let active = Rc::new(RefCell::new(false));
    let active_status = active.clone();
    let active_run = active.clone();
    let active_probe = active.clone();
    let enabled = Rc::new(RefCell::new("disabled".to_string()));
    let enabled_probe = enabled.clone();
    let enabled_set = enabled.clone();

    let sys_absent = FakeSystem::new(&["apt-get", "systemctl", "ufw", "dpkg-query"])
        .with_apt(move |args| {
            if args.first() == Some(&"install") {
                *pkg_apt.borrow_mut() = true;
            } else if args.first() == Some(&"remove") || args.first() == Some(&"purge") {
                *pkg_apt.borrow_mut() = false;
            }
            ok_out("")
        })
        .with_probe(move |prog, args| match (prog, args) {
            ("systemctl", ["is-enabled", "fail2ban"]) => ok_out(&enabled_probe.borrow()),
            ("systemctl", ["enable", "fail2ban"]) => {
                *enabled_set.borrow_mut() = "enabled".to_string();
                ok_out("")
            }
            ("systemctl", ["disable", "--now", "fail2ban"]) => {
                *enabled_set.borrow_mut() = "disabled".to_string();
                *active_probe.borrow_mut() = false;
                ok_out("")
            }
            ("fail2ban-client", ["status", "sshd"]) => ok_out("Status for the jail: sshd\n"),
            ("fail2ban-client", ["get", "sshd", "bantime"]) => ok_out("3600\n"),
            ("fail2ban-client", ["get", "sshd", "findtime"]) => ok_out("600\n"),
            ("fail2ban-client", ["get", "sshd", "maxretry"]) => ok_out("5\n"),
            ("fail2ban-client", ["get", "sshd", "actions"]) => ok_out("ufw\n"),
            ("fail2ban-client", ["get", "sshd", "ignoreip"]) => ok_out("|- 127.0.0.1/8\n`- ::1\n"),
            ("fail2ban-client", ["-d"]) => ok_out("['add', 'sshd', 'systemd']\n"),
            ("fail2ban-client", ["get", "sshd", "journalmatch"]) => {
                ok_out("_SYSTEMD_UNIT=sshd.service\n")
            }
            ("dpkg-query", ["-W", "-f=${Status}", "fail2ban"]) => {
                if *pkg_probe.borrow() {
                    ok_out("install ok installed")
                } else {
                    fail_out(1, "not installed")
                }
            }
            ("apt-get", ["-s", "remove", "fail2ban"]) => ok_out("Remv fail2ban [1.0]\n"),
            _ => ok_out(""),
        })
        .with_status(move |prog, args| match (prog, args) {
            ("systemctl", ["is-active", "--quiet", "fail2ban"]) => {
                if *active_status.borrow() {
                    0
                } else {
                    3
                }
            }
            _ => 0,
        })
        .with_run(move |prog, args| {
            if prog == "systemctl" && args == ["start", "fail2ban"] {
                *active_run.borrow_mut() = true;
            }
            ok_out("")
        });

    let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let mut inv = Inventory::default();
    let f2b = Fail2banModule;

    // 1. Initial apply (fail2ban-client absent -> installed_package=true).
    {
        let mut ctx = make_ctx(
            &cfg_enabled,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &sys_absent,
            &[],
            ModuleFlags::default(),
            None,
            Some(tmp.path().to_path_buf()),
        );
        let outcome = f2b.apply(&mut ctx).expect("initial apply");
        assert_eq!(outcome, ModuleOutcome::Warned); // fail2ban-client not in initial PATH
    }
    assert!(inv.fail2ban.managed);
    assert!(inv.fail2ban.installed_package);
    let local_cfg = tmp.path().join("etc/fail2ban/jail.d/vm-init.local");
    assert!(local_cfg.is_file());
    assert!(layout
        .state_dir
        .join("baselines/fail2ban.configuration.json")
        .is_file());

    // 2. Locally modified vm-init.local -> remove() reports Drift without disabling or deleting.
    let saved_cfg = fs::read_to_string(&local_cfg).expect("read cfg");
    fs::write(&local_cfg, "[DEFAULT]\nmaxretry = 99\n").expect("tamper");
    let pkg_installed2 = Rc::new(RefCell::new(true));
    let pkg_probe2 = pkg_installed2.clone();
    let pkg_apt2 = pkg_installed2.clone();
    let active2 = Rc::new(RefCell::new(true));
    let active_status2 = active2.clone();
    let active_probe2 = active2.clone();
    let active_run2 = active2.clone();
    let enabled2 = Rc::new(RefCell::new("enabled".to_string()));
    let enabled_probe2 = enabled2.clone();
    let enabled_set2 = enabled2.clone();

    let sys_installed = FakeSystem::new(&[
        "apt-get",
        "systemctl",
        "ufw",
        "dpkg-query",
        "fail2ban-client",
    ])
    .with_apt(move |args| {
        if args.first() == Some(&"remove") || args.first() == Some(&"purge") {
            *pkg_apt2.borrow_mut() = false;
        } else if args.first() == Some(&"install") {
            *pkg_apt2.borrow_mut() = true;
        }
        ok_out("")
    })
    .with_probe(move |prog, args| match (prog, args) {
        ("systemctl", ["is-enabled", "fail2ban"]) => ok_out(&enabled_probe2.borrow()),
        ("systemctl", ["enable", "fail2ban"]) => {
            *enabled_set2.borrow_mut() = "enabled".to_string();
            ok_out("")
        }
        ("systemctl", ["disable", "--now", "fail2ban"]) => {
            *enabled_set2.borrow_mut() = "disabled".to_string();
            *active_probe2.borrow_mut() = false;
            ok_out("")
        }
        ("fail2ban-client", ["status", "sshd"]) => ok_out("Status for the jail: sshd\n"),
        ("fail2ban-client", ["get", "sshd", "bantime"]) => ok_out("3600\n"),
        ("fail2ban-client", ["get", "sshd", "findtime"]) => ok_out("600\n"),
        ("fail2ban-client", ["get", "sshd", "maxretry"]) => ok_out("5\n"),
        ("fail2ban-client", ["get", "sshd", "actions"]) => ok_out("ufw\n"),
        ("fail2ban-client", ["get", "sshd", "ignoreip"]) => ok_out("|- 127.0.0.1/8\n`- ::1\n"),
        ("fail2ban-client", ["-d"]) => ok_out("['add', 'sshd', 'systemd']\n"),
        ("fail2ban-client", ["get", "sshd", "journalmatch"]) => {
            ok_out("_SYSTEMD_UNIT=sshd.service\n")
        }
        ("dpkg-query", ["-W", "-f=${Status}", "fail2ban"]) => {
            if *pkg_probe2.borrow() {
                ok_out("install ok installed")
            } else {
                fail_out(1, "not installed")
            }
        }
        ("apt-get", ["-s", "remove", "fail2ban"]) => ok_out("Remv fail2ban [1.0]\n"),
        _ => ok_out(""),
    })
    .with_status(move |prog, args| match (prog, args) {
        ("systemctl", ["is-active", "--quiet", "fail2ban"]) => {
            if *active_status2.borrow() {
                0
            } else {
                3
            }
        }
        _ => 0,
    })
    .with_run(move |prog, args| {
        if prog == "systemctl" && args == ["start", "fail2ban"] {
            *active_run2.borrow_mut() = true;
        }
        ok_out("")
    });

    let before_drift = sys_installed.recorded().len();
    {
        let mut ctx = make_ctx(
            &cfg_disabled,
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
        let outcome = f2b.remove(&mut ctx).expect("drifted remove");
        assert_eq!(outcome, ModuleOutcome::Drift);
    }
    assert!(local_cfg.is_file());
    assert!(!sys_installed.recorded()[before_drift..]
        .iter()
        .any(|c| c.program == "systemctl" && c.args == ["disable", "--now", "fail2ban"]));

    // 3. Clean remove stops/disables service, deletes vm-init.local, removes fail2ban pkg, clears baseline.
    fs::write(&local_cfg, &saved_cfg).expect("restore cfg");
    let before_rm = sys_installed.recorded().len();
    {
        let mut ctx = make_ctx(
            &cfg_disabled,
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
        let outcome = f2b.remove(&mut ctx).expect("clean remove");
        assert_eq!(outcome, ModuleOutcome::Ok);
    }
    let rm_calls = &sys_installed.recorded()[before_rm..];
    assert!(rm_calls
        .iter()
        .any(|c| c.program == "systemctl" && c.args == ["disable", "--now", "fail2ban"]));
    assert!(rm_calls
        .iter()
        .any(|c| c.kind == "run_apt" && c.args == ["remove", "-y", "-q", "fail2ban"]));
    assert!(!local_cfg.exists());
    assert!(!layout
        .state_dir
        .join("baselines/fail2ban.configuration.json")
        .exists());
    assert!(!inv.fail2ban.managed);
    assert!(!inv.fail2ban.installed_package);

    // 4. verify_absent returns true.
    {
        let mut ctx = make_ctx(
            &cfg_disabled,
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
        assert!(f2b.verify_absent(&mut ctx).expect("verify_absent"));
    }

    // 5. Simulate Orchestrator persisting module.fail2ban.status=removed, then re-apply -> Ok (no drift).
    state
        .set("module.fail2ban.status", "removed")
        .expect("set removed status");
    {
        let mut ctx = make_ctx(
            &cfg_enabled,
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
        let outcome = f2b.apply(&mut ctx).expect("re-apply fail2ban");
        assert_eq!(outcome, ModuleOutcome::Ok);
    }
    assert!(local_cfg.is_file());
    assert!(inv.fail2ban.managed);
}

#[test]
fn kernel_remove_strips_mitigations_off_runs_update_grub_and_emits_reboot_action() {
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_file.clone());
    let grub_path = tmp.path().join("etc/default/grub");
    let backup_path = tmp.path().join("etc/default/grub.vm-init.bak");
    fs::create_dir_all(grub_path.parent().expect("etc/default")).expect("mkdir");
    fs::write(
        &grub_path,
        "GRUB_DEFAULT=0\nGRUB_CMDLINE_LINUX_DEFAULT=\"quiet splash\"\n",
    )
    .expect("write grub");

    let cfg_enabled = load_and_validate("kernel: { enabled: true, mitigations_off: true }\n")
        .expect("cfg enabled");
    let cfg_disabled = load_and_validate("kernel: { enabled: false }\n").expect("cfg disabled");
    let sys = FakeSystem::new(&["update-grub"]);
    let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let mut inv = Inventory::default();
    let kernel = KernelModule;

    // Apply mitigations_off=true.
    {
        let mut ctx = make_ctx(
            &cfg_enabled,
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
        let outcome = kernel.apply(&mut ctx).expect("kernel apply");
        assert_eq!(outcome, ModuleOutcome::NeedsAction);
    }
    assert!(inv.kernel.managed);
    assert!(inv.kernel.mitigations_off_added);
    assert!(backup_path.is_file());
    assert!(fs::read_to_string(&grub_path)
        .expect("grub")
        .contains("mitigations=off"));

    // Remove without --purge: strips mitigations=off, runs update-grub, emits reboot action,
    // keeps grub.vm-init.bak, clears baseline.
    let before_rm = sys.recorded().len();
    {
        let mut ctx = make_ctx(
            &cfg_disabled,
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
        let outcome = kernel.remove(&mut ctx).expect("kernel remove");
        assert_eq!(outcome, ModuleOutcome::NeedsAction);
        assert!(ctx
            .notes
            .iter()
            .any(|n| n.kind == NoteKind::Action && n.summary == "reboot required"));
        assert_eq!(ctx.tally.removed, 1);
    }
    assert!(sys.recorded()[before_rm..]
        .iter()
        .any(|c| c.program == "update-grub"));
    assert!(!fs::read_to_string(&grub_path)
        .expect("grub after remove")
        .contains("mitigations=off"));
    assert!(backup_path.is_file(), "backup kept without --purge");
    assert!(!layout
        .state_dir
        .join("baselines/kernel.mitigations_off.json")
        .exists());
    assert!(!inv.kernel.managed);
    assert!(!inv.kernel.mitigations_off_added);
    {
        let mut ctx = make_ctx(
            &cfg_disabled,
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
        assert!(kernel.verify_absent(&mut ctx).expect("verify_absent"));
    }

    // Re-apply with module.kernel.status=removed (no false drift even though .bak remains),
    // then remove with --purge to delete grub.vm-init.bak.
    state
        .set("module.kernel.status", "removed")
        .expect("set removed");
    {
        let mut ctx = make_ctx(
            &cfg_enabled,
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
        let outcome = kernel.apply(&mut ctx).expect("kernel reapply");
        assert_eq!(outcome, ModuleOutcome::NeedsAction);
    }
    {
        let mut ctx = make_ctx(
            &cfg_disabled,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &sys,
            &[],
            ModuleFlags {
                purge: true,
                ..ModuleFlags::default()
            },
            None,
            Some(tmp.path().to_path_buf()),
        );
        let outcome = kernel.remove(&mut ctx).expect("kernel purge");
        assert_eq!(outcome, ModuleOutcome::NeedsAction);
    }
    assert!(!backup_path.exists(), "backup deleted with --purge");
    assert!(!inv.kernel.managed);

    // Drift protection: baseline observed="false", user manually added mitigations=off while
    // mitigations_off_added=true -> remove() returns Drift without stripping or running update-grub.
    fs::write(
        &grub_path,
        "GRUB_DEFAULT=0\nGRUB_CMDLINE_LINUX_DEFAULT=\"quiet splash mitigations=off\"\n",
    )
    .expect("write manual mitigations=off");
    rec.accept(
        ModuleId::Kernel,
        "kernel.mitigations_off",
        None,
        "false",
        "false",
        false,
    )
    .expect("seed false baseline");
    inv.kernel.managed = true;
    inv.kernel.mitigations_off_added = true;
    let before_drift = sys.recorded().len();
    {
        let mut ctx = make_ctx(
            &cfg_disabled,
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
            kernel.remove(&mut ctx).expect("drifted kernel remove"),
            ModuleOutcome::Drift
        );
    }
    assert!(fs::read_to_string(&grub_path)
        .expect("grub preserved")
        .contains("mitigations=off"));
    assert!(!sys.recorded()[before_drift..]
        .iter()
        .any(|c| c.program == "update-grub"));
    assert!(inv.kernel.managed);
}

#[test]
fn dns_remove_restores_original_rolls_back_on_resolution_failure_and_handles_repair_dns() {
    let cfg_enabled = load_and_validate(
        r#"
dns:
  enabled: true
  server: https://dns.google/dns-query
  listen_address: "127.0.0.1"
  listen_port: 5353
  bootstrap: [8.8.8.8]
"#,
    )
    .expect("cfg enabled");
    let cfg_disabled = load_and_validate("dns: { enabled: false }\n").expect("cfg disabled");

    // Case A: clean remove restores dns-original, removes /usr/local/bin/dnsproxy, verifies getent,
    // deletes dns-original and baseline; removes owned dnsutils, never uninstalls systemd-resolved.
    let tmp_a = tempdir().expect("tempdir a");
    let layout_a = test_layout(tmp_a.path());
    let state_a = StateStore::open(layout_a.state_file.clone());
    let resolv_a = tmp_a.path().join("etc/resolv.conf");
    fs::create_dir_all(resolv_a.parent().expect("etc")).expect("mkdir etc");
    fs::write(&resolv_a, "nameserver 8.8.8.8\n").expect("orig resolv");
    let dnsproxy_bin_a = tmp_a.path().join("usr/local/bin/dnsproxy");
    fs::create_dir_all(dnsproxy_bin_a.parent().expect("bin")).expect("mkdir bin");
    fs::write(&dnsproxy_bin_a, "fake-dnsproxy\n").expect("write dnsproxy");

    let active_proxy_a = Rc::new(RefCell::new(false));
    let proxy_probe_a = active_proxy_a.clone();
    let proxy_restart_a = active_proxy_a.clone();
    let proxy_stop_a = active_proxy_a.clone();
    let getent_ok_a = Rc::new(RefCell::new(true));
    let getent_probe_a = getent_ok_a.clone();

    let sys_a = FakeSystem::new(&[
        "dnsproxy",
        "dpkg",
        "dpkg-query",
        "apt-get",
        "systemctl",
        "getent",
        "ss",
        "dig",
        "resolvectl",
        "ip",
    ])
    .with_probe(move |prog, args| match (prog, args) {
        ("systemctl", ["is-enabled", "dnsproxy" | "vm-init-dns-pin" | "systemd-resolved"]) => {
            ok_out("enabled\n")
        }
        ("systemctl", ["is-enabled", "--quiet", _]) => ok_out(""),
        ("systemctl", ["is-active", "--quiet", "dnsproxy"]) => {
            if *proxy_probe_a.borrow() {
                ok_out("")
            } else {
                fail_out(3, "inactive")
            }
        }
        ("systemctl", ["is-active", "--quiet", "systemd-resolved"]) => ok_out(""),
        ("systemctl", ["is-active", "--quiet", "vm-init-dns-pin"]) => fail_out(3, "inactive"),
        ("systemctl", ["restart", "dnsproxy"]) => {
            *proxy_restart_a.borrow_mut() = true;
            ok_out("")
        }
        ("systemctl", ["stop", "dnsproxy", "vm-init-dns-pin"])
        | ("systemctl", ["disable", "--now", "dnsproxy", "vm-init-dns-pin"])
        | ("systemctl", ["stop", "dnsproxy"]) => {
            *proxy_stop_a.borrow_mut() = false;
            ok_out("")
        }
        ("systemctl", ["show", "dnsproxy", "--property=ExecStart", "--value"]) => ok_out(
            "{ path=/usr/local/bin/dnsproxy ; argv[]=/usr/local/bin/dnsproxy --upstream=https://dns.google/dns-query --listen=127.0.0.1 --port=5353 --bootstrap 8.8.8.8 --cache --upstream-mode=parallel ; }\n",
        ),
        ("systemctl", ["list-unit-files", "systemd-resolved.service"]) => {
            ok_out("systemd-resolved.service enabled\n")
        }
        ("systemctl", ["cat", "systemd-resolved.service"]) => ok_out("[Unit]\n"),
        ("ss", ["-lunH", "sport = :5353"]) => ok_out("UNCONN 0 0 127.0.0.1:5353 0.0.0.0:*\n"),
        ("resolvectl", ["dns"]) => ok_out("Global: 127.0.0.1:5353\nLink 2 (eth0): 127.0.0.1:5353\n"),
        ("resolvectl", ["domain"]) => ok_out("Global:\nLink 2 (eth0): ~.\n"),
        ("resolvectl", ["default-route"]) => ok_out("Link 2 (eth0): yes\n"),
        ("ip", ["-4", "route", "show", "default"]) => ok_out("default via 192.0.2.1 dev eth0\n"),
        ("ip", ["-6", "route", "show", "default"]) => ok_out(""),
        ("getent", ["hosts", "example.com"]) => {
            if *getent_probe_a.borrow() {
                ok_out("93.184.216.34 example.com\n")
            } else {
                fail_out(2, "resolution failed")
            }
        }
        ("dig", _) => ok_out("93.184.216.34\n"),
        ("dpkg-query", ["-W", "-f=${Status}", "dnsutils"]) => ok_out("install ok installed"),
        ("apt-get", ["-s", "remove", "dnsutils"]) => ok_out("Remv dnsutils [1:9.18]\n"),
        _ => ok_out(""),
    });

    let mut rec_a = Reconciler::new(layout_a.state_dir.clone(), ReconcileOptions::default());
    let mut inv_a = Inventory::default();
    {
        let mut ctx = make_ctx(
            &cfg_enabled,
            &layout_a,
            &state_a,
            &mut rec_a,
            &mut inv_a,
            &sys_a,
            &[],
            ModuleFlags::default(),
            None,
            Some(tmp_a.path().to_path_buf()),
        );
        assert_eq!(
            DnsModule.apply(&mut ctx).expect("dns apply"),
            ModuleOutcome::Ok
        );
    }
    inv_a.dns.installed_dnsproxy = true;
    inv_a.dns.installed_dnsutils = true;
    inv_a.dns.installed_systemd_resolved = true;

    // Case B: getent hosts fails during remove -> rolls back transaction snapshot and keeps managed=true.
    *getent_ok_a.borrow_mut() = false;
    {
        let mut ctx = make_ctx(
            &cfg_disabled,
            &layout_a,
            &state_a,
            &mut rec_a,
            &mut inv_a,
            &sys_a,
            &[],
            ModuleFlags::default(),
            None,
            Some(tmp_a.path().to_path_buf()),
        );
        assert!(DnsModule.remove(&mut ctx).is_err());
    }
    assert!(inv_a.dns.managed, "managed must stay true after rollback");
    assert!(layout_a.state_dir.join("dns-original").is_dir());
    assert!(layout_a
        .state_dir
        .join("baselines/dns.configuration.json")
        .is_file());
    assert!(tmp_a
        .path()
        .join("etc/systemd/system/dnsproxy.service")
        .is_file());
    assert!(dnsproxy_bin_a.is_file());

    // Now Case A succeeds when getent works!
    *getent_ok_a.borrow_mut() = true;
    *active_proxy_a.borrow_mut() = true;
    let before_rm_a = sys_a.recorded().len();
    {
        let mut ctx = make_ctx(
            &cfg_disabled,
            &layout_a,
            &state_a,
            &mut rec_a,
            &mut inv_a,
            &sys_a,
            &[],
            ModuleFlags::default(),
            None,
            Some(tmp_a.path().to_path_buf()),
        );
        assert_eq!(
            DnsModule.remove(&mut ctx).expect("clean dns remove"),
            ModuleOutcome::Ok
        );
    }
    let rm_calls_a = &sys_a.recorded()[before_rm_a..];
    assert_eq!(
        fs::read_to_string(&resolv_a).expect("restored resolv"),
        "nameserver 8.8.8.8\n"
    );
    assert!(!dnsproxy_bin_a.exists());
    assert!(!layout_a.state_dir.join("dns-original").exists());
    assert!(!layout_a
        .state_dir
        .join("baselines/dns.configuration.json")
        .exists());
    assert!(rm_calls_a
        .iter()
        .any(|c| c.kind == "run_apt" && c.args == ["remove", "-y", "-q", "dnsutils"]));
    assert!(!rm_calls_a
        .iter()
        .any(|c| c.kind == "run_apt" && c.args.iter().any(|a| a == "systemd-resolved")));
    assert!(!inv_a.dns.managed);
    {
        let mut ctx = make_ctx(
            &cfg_disabled,
            &layout_a,
            &state_a,
            &mut rec_a,
            &mut inv_a,
            &sys_a,
            &[],
            ModuleFlags::default(),
            None,
            Some(tmp_a.path().to_path_buf()),
        );
        assert!(DnsModule.verify_absent(&mut ctx).expect("verify_absent"));
    }

    // Case C1: repair dns --with-fallback creates 00-recovery-dns.conf, cleans baseline/pending,
    // dns-original, owned <system_root>/usr/local/bin/dnsproxy, and updates inventory.json.
    let tmp_c = tempdir().expect("tempdir c");
    let state_c = tmp_c.path().join("state");
    let root_c = tmp_c.path().join("root");
    fs::create_dir_all(state_c.join("baselines")).expect("mkdir baselines");
    fs::create_dir_all(state_c.join("dns-original")).expect("mkdir orig");
    fs::write(state_c.join("baselines/dns.configuration.json"), "{}\n").expect("baseline");
    fs::write(
        state_c.join("baselines/dns.configuration.json.pending"),
        "{}\n",
    )
    .expect("pending");
    let dnsproxy_c = root_c.join("usr/local/bin/dnsproxy");
    fs::create_dir_all(dnsproxy_c.parent().expect("bin")).expect("mkdir bin");
    fs::write(&dnsproxy_c, "bin\n").expect("write dnsproxy");
    let mut inv_c = Inventory::default();
    inv_c.dns.managed = true;
    inv_c.dns.installed_dnsproxy = true;
    inv_c.save(&state_c).expect("save inv_c");

    let sys_c = FakeSystem::new(&["systemctl", "getent", "resolvectl", "ip"]).with_probe(
        |prog, args| match (prog, args) {
            ("ip", ["-o", "link", "show"]) => ok_out("1: lo: <LOOPBACK>\n2: eth0: <BROADCAST>\n"),
            _ => ok_out(""),
        },
    );
    recover_dns(
        &state_c,
        &sys_c,
        &RecoverDnsArgs {
            iface: None,
            with_fallback: true,
            fallback: Some("1.1.1.1 9.9.9.9".to_string()),
        },
        Some(&root_c),
        None,
    )
    .expect("recover_dns fallback");
    assert!(root_c
        .join("etc/systemd/resolved.conf.d/00-recovery-dns.conf")
        .is_file());
    assert!(!state_c.join("baselines/dns.configuration.json").exists());
    assert!(!state_c
        .join("baselines/dns.configuration.json.pending")
        .exists());
    assert!(!state_c.join("dns-original").exists());
    assert!(!dnsproxy_c.exists());
    let reloaded_c = Inventory::load_or_bootstrap(
        &state_c,
        &StateStore::open(state_c.join("state")),
        None,
        &[],
        Some(&root_c),
    )
    .expect("reload inv_c");
    assert!(!reloaded_c.dns.managed);
    assert!(reloaded_c.dns.recovered);
    assert!(!reloaded_c.dns.installed_dnsproxy);

    // Case C2: legacy v2.0.x host with 00-recovery-dns.conf + stale baseline + dns-original + dnsproxy ->
    // DnsModule::remove cleans up without drift and preserves 00-recovery-dns.conf.
    let tmp_l = tempdir().expect("tempdir legacy");
    let layout_l = test_layout(tmp_l.path());
    let state_l = StateStore::open(layout_l.state_file.clone());
    let recovery_l = tmp_l
        .path()
        .join("etc/systemd/resolved.conf.d/00-recovery-dns.conf");
    fs::create_dir_all(recovery_l.parent().expect("dir")).expect("mkdir");
    fs::write(&recovery_l, "[Resolve]\nDNS=1.1.1.1\nFallbackDNS=\n").expect("write recovery");
    fs::create_dir_all(layout_l.state_dir.join("baselines")).expect("mkdir baselines");
    fs::create_dir_all(layout_l.state_dir.join("dns-original")).expect("mkdir orig");
    fs::write(
        layout_l.state_dir.join("baselines/dns.configuration.json"),
        "{\"schema_version\":1,\"desired\":\"stale\",\"observed\":\"stale\",\"run_id\":\"v2\"}\n",
    )
    .expect("stale baseline");
    let dnsproxy_l = tmp_l.path().join("usr/local/bin/dnsproxy");
    fs::create_dir_all(dnsproxy_l.parent().expect("bin")).expect("mkdir bin");
    fs::write(&dnsproxy_l, "old-dnsproxy\n").expect("write old dnsproxy");

    let mut rec_l = Reconciler::new(layout_l.state_dir.clone(), ReconcileOptions::default());
    let mut inv_l = Inventory::default();
    inv_l.dns.managed = true;
    inv_l.dns.installed_dnsproxy = true;
    let sys_l = FakeSystem::new(&["systemctl", "getent"]);
    {
        let mut ctx = make_ctx(
            &cfg_disabled,
            &layout_l,
            &state_l,
            &mut rec_l,
            &mut inv_l,
            &sys_l,
            &[],
            ModuleFlags::default(),
            None,
            Some(tmp_l.path().to_path_buf()),
        );
        DnsModule
            .inspect_remove(&mut ctx)
            .expect("inspect_remove legacy");
        assert_eq!(
            DnsModule.remove(&mut ctx).expect("remove legacy"),
            ModuleOutcome::Ok
        );
    }
    assert!(
        recovery_l.is_file(),
        "00-recovery-dns.conf must be preserved"
    );
    assert!(!dnsproxy_l.exists());
    assert!(!layout_l.state_dir.join("dns-original").exists());
    assert!(!layout_l
        .state_dir
        .join("baselines/dns.configuration.json")
        .exists());
    assert!(!inv_l.dns.managed);
    assert!(inv_l.dns.recovered);
    assert!(!inv_l.dns.installed_dnsproxy);
    assert!(!sys_l
        .recorded()
        .iter()
        .any(|c| c.program == "systemctl" && c.args == ["daemon-reload"]));

    // Case C3: recover_dns fast path (dns-original) cleans baseline, pending, dns-original,
    // owned <system_root>/usr/local/bin/dnsproxy, and inventory.json.
    let tmp_f = tempdir().expect("tempdir fast");
    let state_f = tmp_f.path().join("state");
    let root_f = tmp_f.path().join("root");
    let orig_f = state_f.join("dns-original");
    fs::create_dir_all(state_f.join("baselines")).expect("mkdir baselines");
    fs::create_dir_all(&orig_f).expect("mkdir orig");
    fs::write(orig_f.join("paths"), "").expect("paths");
    fs::write(orig_f.join("services"), "").expect("services");
    fs::write(orig_f.join("links"), "").expect("links");
    fs::write(state_f.join("baselines/dns.configuration.json"), "{}\n").expect("baseline");
    fs::write(
        state_f.join("baselines/dns.configuration.json.pending"),
        "{}\n",
    )
    .expect("pending");
    let dnsproxy_f = root_f.join("usr/local/bin/dnsproxy");
    fs::create_dir_all(dnsproxy_f.parent().expect("bin")).expect("mkdir bin");
    fs::write(&dnsproxy_f, "bin\n").expect("write dnsproxy");
    let mut inv_f = Inventory::default();
    inv_f.dns.managed = true;
    inv_f.dns.installed_dnsproxy = true;
    inv_f.dns.installed_systemd_resolved = true;
    inv_f.save(&state_f).expect("save inv_f");

    let sys_f = FakeSystem::new(&["systemctl", "getent"]);
    recover_dns(
        &state_f,
        &sys_f,
        &RecoverDnsArgs::default(),
        Some(&root_f),
        None,
    )
    .expect("recover_dns fast path");
    assert!(!state_f.join("baselines/dns.configuration.json").exists());
    assert!(!state_f
        .join("baselines/dns.configuration.json.pending")
        .exists());
    assert!(!orig_f.exists());
    assert!(!dnsproxy_f.exists());
    let reloaded_f = Inventory::load_or_bootstrap(
        &state_f,
        &StateStore::open(state_f.join("state")),
        None,
        &[],
        Some(&root_f),
    )
    .expect("reload inv_f");
    assert!(!reloaded_f.dns.managed);
    assert!(reloaded_f.dns.recovered);
    assert!(!reloaded_f.dns.installed_dnsproxy);
    assert!(!reloaded_f.dns.installed_systemd_resolved);
    assert!(!reloaded_f.is_module_managed(ModuleId::Dns));

    // Case C4: legacy host without inventory.json removes <system_root>/usr/local/bin/dnsproxy
    // and marks module.dns.status=removed in state.
    let tmp_n = tempdir().expect("tempdir noinv");
    let state_n = tmp_n.path().join("state");
    let root_n = tmp_n.path().join("root");
    let orig_n = state_n.join("dns-original");
    fs::create_dir_all(&orig_n).expect("mkdir orig");
    fs::write(orig_n.join("paths"), "").expect("paths");
    fs::write(orig_n.join("services"), "").expect("services");
    fs::write(orig_n.join("links"), "").expect("links");
    let store_n = StateStore::open(state_n.join("state"));
    store_n.set("module.dns.status", "ok").expect("set status");
    let dnsproxy_n = root_n.join("usr/local/bin/dnsproxy");
    fs::create_dir_all(dnsproxy_n.parent().expect("bin")).expect("mkdir bin");
    fs::write(&dnsproxy_n, "legacy-bin\n").expect("write legacy dnsproxy");

    recover_dns(
        &state_n,
        &sys_f,
        &RecoverDnsArgs::default(),
        Some(&root_n),
        None,
    )
    .expect("recover_dns legacy no inventory");
    assert!(!dnsproxy_n.exists());
    assert_eq!(store_n.get("module.dns.status").as_deref(), Some("removed"));
}

#[test]
fn kernel_preserves_preexisting_mitigations_off_across_apply_and_remove() {
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_file.clone());
    let grub_path = tmp.path().join("etc/default/grub");
    fs::create_dir_all(grub_path.parent().expect("etc/default")).expect("mkdir");
    fs::write(
        &grub_path,
        "GRUB_DEFAULT=0\nGRUB_CMDLINE_LINUX_DEFAULT=\"quiet splash mitigations=off\"\n",
    )
    .expect("write grub");

    let cfg_enabled = load_and_validate("kernel: { enabled: true, mitigations_off: true }\n")
        .expect("cfg enabled");
    let cfg_disabled = load_and_validate("kernel: { enabled: false }\n").expect("cfg disabled");
    let sys = FakeSystem::new(&["update-grub"]);
    let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let mut inv = Inventory::default();
    let kernel = KernelModule;

    // Unchanged path with pre-existing mitigations=off must not claim ownership.
    {
        let mut ctx = make_ctx(
            &cfg_enabled,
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
        assert_eq!(kernel.apply(&mut ctx).expect("apply"), ModuleOutcome::Ok);
    }
    assert!(inv.kernel.managed);
    assert!(!inv.kernel.mitigations_off_added);

    // Apply path (`else if want`) under --force + pending journal must also leave mitigations_off_added=false.
    rec.accept(
        ModuleId::Kernel,
        "kernel.mitigations_off",
        None,
        "false",
        "false",
        false,
    )
    .expect("seed false baseline");
    rec.begin("kernel.mitigations_off", "true", "false")
        .expect("seed pending journal");
    let mut rec_force = Reconciler::new(
        layout.state_dir.clone(),
        ReconcileOptions {
            force: true,
            ..ReconcileOptions::default()
        },
    );
    {
        let mut ctx = make_ctx(
            &cfg_enabled,
            &layout,
            &state,
            &mut rec_force,
            &mut inv,
            &sys,
            &[],
            ModuleFlags {
                force: true,
                ..ModuleFlags::default()
            },
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(
            kernel.apply(&mut ctx).expect("force apply"),
            ModuleOutcome::Ok
        );
    }
    assert!(!inv.kernel.mitigations_off_added);

    // remove() must preserve pre-existing mitigations=off and avoid update-grub.
    let before_rm = sys.recorded().len();
    {
        let mut ctx = make_ctx(
            &cfg_disabled,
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
        assert_eq!(kernel.remove(&mut ctx).expect("remove"), ModuleOutcome::Ok);
    }
    assert!(fs::read_to_string(&grub_path)
        .expect("read grub")
        .contains("mitigations=off"));
    assert!(!sys.recorded()[before_rm..]
        .iter()
        .any(|c| c.program == "update-grub"));
    assert!(!inv.kernel.managed);
    assert!(!inv.kernel.mitigations_off_added);
}

#[test]
fn dns_remove_cleans_leftover_files_when_dnsproxy_service_absent_without_recovery_dropin() {
    let cfg_disabled = load_and_validate("dns: { enabled: false }\n").expect("cfg disabled");

    // Case (a): dnsproxy.service and 00-recovery-dns.conf are absent while routing-critical
    // drop-ins (10-vm-init-dnsproxy.conf, 99-vm-init-dnsproxy.conf) remain -> must run the
    // full safe restoration path (revert links, daemon-reload, restart systemd-resolved,
    // restore /etc/resolv.conf, and verify getent hosts example.com).
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_file.clone());
    let leftovers = [
        "etc/systemd/system/vm-init-dns-pin.service",
        "etc/systemd/system/systemd-resolved.service.d/10-vm-init-dnsproxy.conf",
        "etc/systemd/resolved.conf.d/99-vm-init-dnsproxy.conf",
        "usr/local/sbin/vm-init-dns-pin",
    ];
    for rel in leftovers {
        let p = tmp.path().join(rel);
        fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        fs::write(&p, "leftover\n").expect("write leftover");
    }
    let dnsproxy_bin = tmp.path().join("usr/local/bin/dnsproxy");
    fs::create_dir_all(dnsproxy_bin.parent().expect("bin")).expect("mkdir bin");
    fs::write(&dnsproxy_bin, "bin\n").expect("write bin");

    let pin_active = Rc::new(RefCell::new(true));
    let pin_active_probe = pin_active.clone();
    let pin_stop = pin_active.clone();
    let sys = FakeSystem::new(&["systemctl", "getent", "resolvectl", "ip"]).with_probe(
        move |prog, args| match (prog, args) {
            ("systemctl", ["is-active", "--quiet", "dnsproxy"]) => fail_out(3, "inactive"),
            ("systemctl", ["is-active", "--quiet", "vm-init-dns-pin"]) => {
                if *pin_active_probe.borrow() {
                    ok_out("")
                } else {
                    fail_out(3, "inactive")
                }
            }
            ("systemctl", ["is-enabled", "--quiet", "vm-init-dns-pin"]) => ok_out(""),
            ("systemctl", ["disable", "--now", "dnsproxy", "vm-init-dns-pin"]) => {
                *pin_stop.borrow_mut() = false;
                ok_out("")
            }
            ("ip", ["-o", "link", "show"]) => {
                ok_out("1: lo: <LOOPBACK>\n2: eth0: <BROADCAST> mtu 1500\n")
            }
            _ => ok_out(""),
        },
    );

    let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let mut inv = Inventory::default();
    inv.dns.managed = true;
    inv.dns.installed_dnsproxy = true;
    {
        let mut ctx = make_ctx(
            &cfg_disabled,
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
            DnsModule.remove(&mut ctx).expect("remove"),
            ModuleOutcome::Ok
        );
        assert!(DnsModule.verify_absent(&mut ctx).expect("verify_absent"));
    }

    for rel in leftovers {
        assert!(!tmp.path().join(rel).exists(), "{rel} should be removed");
    }
    assert!(!dnsproxy_bin.exists());
    assert_eq!(
        fs::read_link(tmp.path().join("etc/resolv.conf")).expect("resolv link"),
        PathBuf::from("/run/systemd/resolve/stub-resolv.conf")
    );
    assert!(!inv.dns.managed);
    assert!(!inv.dns.installed_dnsproxy);
    let recorded = sys.recorded();
    assert!(recorded
        .iter()
        .any(|c| c.program == "resolvectl" && c.args == ["revert", "eth0"]));
    assert!(recorded
        .iter()
        .any(|c| c.program == "systemctl" && c.args == ["daemon-reload"]));
    assert!(recorded
        .iter()
        .any(|c| c.program == "systemctl" && c.args == ["enable", "--now", "systemd-resolved"]));
    assert!(recorded
        .iter()
        .any(|c| c.program == "systemctl" && c.args == ["restart", "systemd-resolved"]));
    assert!(recorded
        .iter()
        .any(|c| c.program == "getent" && c.args == ["hosts", "example.com"]));

    // Case (b): dnsproxy.service, 00-recovery-dns.conf, AND both routing drop-ins are absent,
    // leaving only vm-init-dns-pin artifacts -> recovery cleanup path disables pin and reloads.
    let tmp_b = tempdir().expect("tempdir b");
    let layout_b = test_layout(tmp_b.path());
    let state_b = StateStore::open(layout_b.state_file.clone());
    let pin_only = [
        "etc/systemd/system/vm-init-dns-pin.service",
        "usr/local/sbin/vm-init-dns-pin",
    ];
    for rel in pin_only {
        let p = tmp_b.path().join(rel);
        fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        fs::write(&p, "leftover\n").expect("write leftover");
    }
    let pin_b_active = Rc::new(RefCell::new(true));
    let pin_b_probe = pin_b_active.clone();
    let pin_b_stop = pin_b_active.clone();
    let sys_b = FakeSystem::new(&["systemctl", "getent"]).with_probe(move |prog, args| {
        match (prog, args) {
            ("systemctl", ["is-active", "--quiet", "dnsproxy"]) => fail_out(3, "inactive"),
            ("systemctl", ["is-active", "--quiet", "vm-init-dns-pin"]) => {
                if *pin_b_probe.borrow() {
                    ok_out("")
                } else {
                    fail_out(3, "inactive")
                }
            }
            ("systemctl", ["is-enabled", "--quiet", "vm-init-dns-pin"]) => ok_out(""),
            ("systemctl", ["disable", "--now", "vm-init-dns-pin"]) => {
                *pin_b_stop.borrow_mut() = false;
                ok_out("")
            }
            _ => ok_out(""),
        }
    });

    let mut rec_b = Reconciler::new(layout_b.state_dir.clone(), ReconcileOptions::default());
    let mut inv_b = Inventory::default();
    inv_b.dns.managed = true;
    {
        let mut ctx = make_ctx(
            &cfg_disabled,
            &layout_b,
            &state_b,
            &mut rec_b,
            &mut inv_b,
            &sys_b,
            &[],
            ModuleFlags::default(),
            None,
            Some(tmp_b.path().to_path_buf()),
        );
        assert_eq!(
            DnsModule.remove(&mut ctx).expect("remove pin-only"),
            ModuleOutcome::Ok
        );
        assert!(DnsModule
            .verify_absent(&mut ctx)
            .expect("verify_absent pin-only"));
    }
    for rel in pin_only {
        assert!(!tmp_b.path().join(rel).exists(), "{rel} should be removed");
    }
    assert!(!inv_b.dns.managed);
    assert!(inv_b.dns.recovered);
    let recorded_b = sys_b.recorded();
    assert!(recorded_b
        .iter()
        .any(|c| c.program == "systemctl" && c.args == ["disable", "--now", "vm-init-dns-pin"]));
    assert!(recorded_b
        .iter()
        .any(|c| c.program == "systemctl" && c.args == ["daemon-reload"]));

    // Case (c): stale baseline exists while dnsproxy.service and 00-recovery-dns.conf are absent
    // and 99-vm-init-dnsproxy.conf still remains -> must restore DNS rather than returning Drift.
    let tmp_c = tempdir().expect("tempdir c");
    let layout_c = test_layout(tmp_c.path());
    let state_c = StateStore::open(layout_c.state_file.clone());
    let dropin_c = tmp_c
        .path()
        .join("etc/systemd/resolved.conf.d/99-vm-init-dnsproxy.conf");
    fs::create_dir_all(dropin_c.parent().expect("parent")).expect("mkdir");
    fs::write(&dropin_c, "[Resolve]\nDNS=127.0.0.1:5353\n").expect("write dropin");
    let mut rec_c = Reconciler::new(layout_c.state_dir.clone(), ReconcileOptions::default());
    rec_c
        .accept(
            ModuleId::Dns,
            "dns.configuration",
            None,
            "{}",
            "{\"old\":true}",
            false,
        )
        .expect("seed stale dns baseline");
    let sys_c = FakeSystem::new(&["systemctl", "getent", "resolvectl", "ip"]).with_probe(
        |prog, args| match (prog, args) {
            ("systemctl", ["is-active", "--quiet", "dnsproxy"]) => fail_out(3, "inactive"),
            ("ip", ["-o", "link", "show"]) => {
                ok_out("1: lo: <LOOPBACK>\n2: eth0: <BROADCAST> mtu 1500\n")
            }
            _ => ok_out(""),
        },
    );
    let mut inv_c = Inventory::default();
    inv_c.dns.managed = true;
    {
        let mut ctx = make_ctx(
            &cfg_disabled,
            &layout_c,
            &state_c,
            &mut rec_c,
            &mut inv_c,
            &sys_c,
            &[],
            ModuleFlags::default(),
            None,
            Some(tmp_c.path().to_path_buf()),
        );
        assert_eq!(
            DnsModule.remove(&mut ctx).expect("remove stale baseline"),
            ModuleOutcome::Ok
        );
    }
    assert!(!dropin_c.exists());
    assert!(!inv_c.dns.managed);
    let recorded_c = sys_c.recorded();
    assert!(recorded_c
        .iter()
        .any(|c| c.program == "resolvectl" && c.args == ["revert", "eth0"]));
    assert!(recorded_c
        .iter()
        .any(|c| c.program == "systemctl" && c.args == ["restart", "systemd-resolved"]));
    assert!(recorded_c
        .iter()
        .any(|c| c.program == "getent" && c.args == ["hosts", "example.com"]));
}

#[test]
fn dns_remove_and_recover_reset_failed_before_restarting_systemd_resolved() {
    // Reproduces Ubuntu 24.04 CI failure where repeated restarts within 10s trip
    // systemd's StartLimitBurst ('start-limit-hit') unless `systemctl reset-failed`
    // clears the start-limit counter immediately before restarting systemd-resolved.
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_file.clone());
    fs::create_dir_all(&layout.state_dir).expect("mkdir state_dir");

    // Seed dns-original snapshot with systemd-resolved enabled & active.
    let orig = layout.state_dir.join("dns-original");
    fs::create_dir_all(orig.join("files")).expect("mkdir orig files");
    fs::write(orig.join("paths"), "").expect("write orig paths");
    fs::write(
        orig.join("services"),
        "dnsproxy 0 0\nvm-init-dns-pin 0 0\nsystemd-resolved 1 1\n",
    )
    .expect("write orig services");
    fs::write(orig.join("links"), "dns eth0 \n").expect("write orig links");

    // Seed managed unit + matching baseline so remove proceeds through dns_restore_state.
    let unit = tmp.path().join("etc/systemd/system/dnsproxy.service");
    fs::create_dir_all(unit.parent().expect("parent")).expect("mkdir");
    fs::write(&unit, "[Unit]\nDescription=dnsproxy\n").expect("write unit");
    let dropin = tmp
        .path()
        .join("etc/systemd/resolved.conf.d/99-vm-init-dnsproxy.conf");
    fs::create_dir_all(dropin.parent().expect("parent")).expect("mkdir");
    fs::write(&dropin, "[Resolve]\nDNS=127.0.0.1:5353\n").expect("write dropin");

    let cfg_disabled = load_and_validate("dns:\n  enabled: false\n").expect("cfg");
    let mut rec = Reconciler::new(
        layout.state_dir.clone(),
        ReconcileOptions {
            restore_config: true,
            ..ReconcileOptions::default()
        },
    );
    let mut inv = Inventory::default();
    inv.dns.managed = true;

    let reset_seen = Rc::new(RefCell::new(false));
    let reset_seen_probe = reset_seen.clone();
    let sys = FakeSystem::new(&["systemctl", "getent", "resolvectl", "ip"]).with_probe(
        move |prog, args| match (prog, args) {
            ("systemctl", ["reset-failed", "systemd-resolved"]) => {
                *reset_seen_probe.borrow_mut() = true;
                ok_out("")
            }
            ("systemctl", ["restart", "systemd-resolved"]) => {
                let was_reset = *reset_seen_probe.borrow();
                *reset_seen_probe.borrow_mut() = false;
                if was_reset {
                    ok_out("")
                } else {
                    fail_out(1, "Start request repeated too quickly (start-limit-hit)")
                }
            }
            _ => ok_out(""),
        },
    );

    {
        let mut ctx = make_ctx(
            &cfg_disabled,
            &layout,
            &state,
            &mut rec,
            &mut inv,
            &sys,
            &[],
            ModuleFlags {
                restore_config: true,
                ..ModuleFlags::default()
            },
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(
            DnsModule
                .remove(&mut ctx)
                .expect("dns remove must reset-failed before restart"),
            ModuleOutcome::Ok
        );
    }

    // Also verify recover_dns fallback path resets start-limit before restarting systemd-resolved.
    let tmp_rec = tempdir().expect("tempdir rec");
    let state_rec = tmp_rec.path().join("state");
    fs::create_dir_all(&state_rec).expect("mkdir state_rec");
    let reset_seen_2 = Rc::new(RefCell::new(false));
    let reset_seen_2_probe = reset_seen_2.clone();
    let sys_rec = FakeSystem::new(&["systemctl", "getent", "resolvectl", "ip"]).with_probe(
        move |prog, args| match (prog, args) {
            ("ip", ["-o", "link", "show"]) => {
                ok_out("1: lo: <LOOPBACK>\n2: eth0: <BROADCAST> mtu 1500\n")
            }
            ("systemctl", ["reset-failed", "systemd-resolved"]) => {
                *reset_seen_2_probe.borrow_mut() = true;
                ok_out("")
            }
            ("systemctl", ["restart", "systemd-resolved"]) => {
                let was_reset = *reset_seen_2_probe.borrow();
                *reset_seen_2_probe.borrow_mut() = false;
                if was_reset {
                    ok_out("")
                } else {
                    fail_out(1, "Start request repeated too quickly (start-limit-hit)")
                }
            }
            _ => ok_out(""),
        },
    );
    recover_dns(
        &state_rec,
        &sys_rec,
        &RecoverDnsArgs::default(),
        Some(tmp_rec.path()),
        None,
    )
    .expect("recover_dns must reset-failed before restart");
}

#[test]
fn dns_verify_and_drift_detect_bootstrap_override_dropin_and_surface_reason() {
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_dir.join("state"));
    let cfg = load_and_validate(
        r#"
dns:
  enabled: true
  server: https://dns.nextdns.io/486be1
  listen_address: 127.0.0.1
  listen_port: 5353
  bootstrap:
    - 1.1.1.1
    - 149.112.112.112
"#,
    )
    .expect("valid dns cfg");

    fs::create_dir_all(tmp.path().join("etc")).expect("mkdir etc");
    fs::write(tmp.path().join("etc/resolv.conf"), "nameserver 1.1.1.1\n").expect("seed resolv");

    let dropin_active = Rc::new(RefCell::new(true));
    let dropin_exec = dropin_active.clone();
    let dropin_paths = dropin_active.clone();
    let proxy_active = Rc::new(RefCell::new(false));
    let proxy_probe = proxy_active.clone();
    let proxy_restart = proxy_active.clone();

    let sys = FakeSystem::new(&[
        "dpkg",
        "systemctl",
        "getent",
        "ss",
        "dig",
        "resolvectl",
        "ip",
        "dnsproxy",
    ])
    .with_probe(move |prog, args| match (prog, args) {
        ("systemctl", ["is-enabled", "dnsproxy"])
        | ("systemctl", ["is-enabled", "systemd-resolved"])
        | ("systemctl", ["is-enabled", "vm-init-dns-pin"]) => ok_out("enabled\n"),
        ("systemctl", ["is-active", "--quiet", "dnsproxy"]) => {
            if *proxy_probe.borrow() {
                ok_out("")
            } else {
                fail_out(3, "inactive")
            }
        }
        ("systemctl", ["is-active", "--quiet", "systemd-resolved"])
        | ("systemctl", ["is-active", "--quiet", "vm-init-dns-pin"]) => ok_out(""),
        ("systemctl", ["restart", "dnsproxy"]) => {
            *proxy_restart.borrow_mut() = true;
            ok_out("")
        }
        ("systemctl", ["show", "dnsproxy", "--property=ExecStart", "--value"]) => {
            if *dropin_exec.borrow() {
                ok_out("{ path=/usr/local/bin/dnsproxy ; argv[]=/usr/local/bin/dnsproxy --upstream=https://dns.nextdns.io/486be1 --listen=127.0.0.1 --port=5353 --bootstrap 1.1.1.1 --bootstrap 213.186.33.99 --cache --upstream-mode=parallel ; }\n")
            } else {
                ok_out("{ path=/usr/local/bin/dnsproxy ; argv[]=/usr/local/bin/dnsproxy --upstream=https://dns.nextdns.io/486be1 --listen=127.0.0.1 --port=5353 --bootstrap 1.1.1.1 --bootstrap 149.112.112.112 --cache --upstream-mode=parallel ; }\n")
            }
        }
        ("systemctl", ["show", "dnsproxy", "--property=DropInPaths", "--value"]) => {
            if *dropin_paths.borrow() {
                ok_out("/etc/systemd/system/dnsproxy.service.d/bootstrap.conf\n")
            } else {
                ok_out("\n")
            }
        }
        ("systemctl", ["list-unit-files", "systemd-resolved.service"]) => {
            ok_out("systemd-resolved.service enabled\n")
        }
        ("systemctl", ["cat", "systemd-resolved.service"]) => ok_out("[Unit]\n"),
        ("ss", ["-lunH", "sport = :5353"]) => ok_out("UNCONN 0 0 127.0.0.1:5353 0.0.0.0:*\n"),
        ("resolvectl", ["dns"]) => ok_out("Global: 127.0.0.1:5353\nLink 2 (ens3): 127.0.0.1:5353\n"),
        ("resolvectl", ["domain"]) => ok_out("Global: ~.\nLink 2 (ens3): ~.\n"),
        ("resolvectl", ["default-route"]) => ok_out("Link 2 (ens3): yes\n"),
        ("ip", ["-4", "route", "show", "default"]) => ok_out("default via 51.91.52.1 dev ens3\n"),
        ("ip", ["-6", "route", "show", "default"]) => ok_out(""),
        ("getent", ["hosts", "example.com"]) => ok_out("93.184.216.34 example.com\n"),
        ("dig", _) => ok_out("93.184.216.34\n"),
        _ => ok_out(""),
    });

    // 1. Applying while a foreign systemd drop-in overrides --bootstrap must fail
    //    verification (not falsely accept effective=true) and name the drop-in.
    let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let mut inv = Inventory::default();
    let err = {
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
        DnsModule
            .apply(&mut ctx)
            .expect_err("apply must reject bootstrap override drop-in")
    };
    let err_msg = err.to_string();
    assert!(
        err_msg.contains("bootstrap")
            && err_msg.contains("149.112.112.112")
            && err_msg.contains("213.186.33.99")
            && err_msg.contains("/etc/systemd/system/dnsproxy.service.d/bootstrap.conf"),
        "expected detailed bootstrap & drop-in diagnostic, got: {err_msg}"
    );

    // 2. Clean apply without the drop-in succeeds and saves baseline.
    *dropin_active.borrow_mut() = false;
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
            DnsModule.apply(&mut ctx).expect("clean apply"),
            ModuleOutcome::Ok
        );
    }

    // 3. When a foreign drop-in later overrides --bootstrap, drift detection surfaces
    //    the exact runtime check reason (including the drop-in path) in events.
    *dropin_active.borrow_mut() = true;
    let (tx, rx) = unbounded();
    let mut rec_drift = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default())
        .with_events(tx.clone());
    {
        let mut ctx = make_ctx(
            &cfg,
            &layout,
            &state,
            &mut rec_drift,
            &mut inv,
            &sys,
            &[],
            ModuleFlags::default(),
            Some(&tx),
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(
            DnsModule.apply(&mut ctx).expect("drift apply"),
            ModuleOutcome::Drift
        );
    }
    drop(rec_drift);
    drop(tx);
    let log_lines: Vec<String> = rx
        .try_iter()
        .filter_map(|ev| match ev {
            AppEvent::LogLine { message, .. } => Some(message),
            _ => None,
        })
        .collect();
    assert!(
        log_lines.iter().any(|m| {
            m.contains("DNS runtime check:")
                && m.contains("149.112.112.112")
                && m.contains("213.186.33.99")
                && m.contains("/etc/systemd/system/dnsproxy.service.d/bootstrap.conf")
        }),
        "expected DNS runtime check log with bootstrap mismatch and drop-in path, got: {log_lines:#?}"
    );
}

#[test]
fn kernel_drift_emits_grub_details_and_accept_drift_converges_and_verifies() {
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_file.clone());
    let grub_path = tmp.path().join("etc/default/grub");
    fs::create_dir_all(grub_path.parent().expect("etc/default")).expect("mkdir");
    fs::write(
        &grub_path,
        "GRUB_DEFAULT=0\nGRUB_CMDLINE_LINUX_DEFAULT=\"quiet splash\"\n",
    )
    .expect("seed grub");
    let cmdline_path = tmp.path().join("proc/cmdline");
    fs::create_dir_all(cmdline_path.parent().expect("proc")).expect("mkdir proc");
    fs::write(&cmdline_path, "BOOT_IMAGE=/vmlinuz quiet splash\n").expect("seed cmdline");

    let cfg_on = load_and_validate("kernel:\n  mitigations_off: true\n").expect("cfg on");
    let sys = FakeSystem::new(&["update-grub"]);
    let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let mut inv = Inventory::default();

    // Baseline converged with mitigations_off: true.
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
            KernelModule.apply(&mut ctx).expect("initial kernel apply"),
            ModuleOutcome::NeedsAction
        );
    }
    let applied_grub = fs::read_to_string(&grub_path).expect("read grub");
    assert!(applied_grub.contains("mitigations=off"));

    // Local edit removes mitigations=off from /etc/default/grub.
    let local_grub = "GRUB_DEFAULT=0\nGRUB_CMDLINE_LINUX_DEFAULT=\"quiet splash pci=nomsi\"\n";
    fs::write(&grub_path, local_grub).expect("drift grub");

    let (tx, rx) = unbounded();
    let mut rec_drift = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default())
        .with_events(tx.clone());
    {
        let mut ctx = make_ctx(
            &cfg_on,
            &layout,
            &state,
            &mut rec_drift,
            &mut inv,
            &sys,
            &[],
            ModuleFlags::default(),
            Some(&tx),
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(
            KernelModule.apply(&mut ctx).expect("kernel drift"),
            ModuleOutcome::Drift
        );
    }
    let diffs: Vec<_> = rx
        .try_iter()
        .filter_map(|e| match e {
            AppEvent::ReconcileDiff {
                key,
                acceptable,
                details,
                ..
            } => Some((key, acceptable, details)),
            _ => None,
        })
        .collect();
    assert_eq!(diffs.len(), 1);
    let (key, acceptable, details) = &diffs[0];
    assert_eq!(key, "kernel.mitigations_off");
    assert!(*acceptable);
    assert!(
        details.fields.iter().any(|f| {
            f.name == "mitigations_off"
                && f.expected.contains("enabled")
                && f.observed.contains("disabled")
        }),
        "expected mitigations_off field, got: {details:#?}"
    );
    assert!(
        details.fields.iter().any(|f| {
            f.name == "GRUB_CMDLINE_LINUX_DEFAULT"
                && f.expected.contains("mitigations=off")
                && f.observed.contains("pci=nomsi")
        }),
        "expected GRUB_CMDLINE_LINUX_DEFAULT field, got: {details:#?}"
    );

    // Apply with accept_drift = true preserves local grub and skips update-grub.
    let update_grub_before = sys
        .recorded()
        .iter()
        .filter(|c| c.program == "update-grub")
        .count();
    let mut rec_accept = Reconciler::new(
        layout.state_dir.clone(),
        ReconcileOptions {
            accept_drift: true,
            ..ReconcileOptions::default()
        },
    );
    inv.kernel.managed = false;
    {
        let mut ctx = make_ctx(
            &cfg_on,
            &layout,
            &state,
            &mut rec_accept,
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
            KernelModule.apply(&mut ctx).expect("accept kernel drift"),
            ModuleOutcome::Ok
        );
    }
    assert!(inv.kernel.managed);
    assert_eq!(fs::read_to_string(&grub_path).expect("grub"), local_grub);
    assert_eq!(
        sys.recorded()
            .iter()
            .filter(|c| c.program == "update-grub")
            .count(),
        update_grub_before,
        "update-grub must not run on accepted drift"
    );

    // Subsequent apply (without accept_drift), inspect, and verify pass quietly with zero drift.
    let (tx2, rx2) = unbounded();
    let mut rec_next = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default())
        .with_events(tx2.clone());
    {
        let mut ctx = make_ctx(
            &cfg_on,
            &layout,
            &state,
            &mut rec_next,
            &mut inv,
            &sys,
            &[],
            ModuleFlags::default(),
            Some(&tx2),
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(
            KernelModule.apply(&mut ctx).expect("repeat apply"),
            ModuleOutcome::Ok
        );
    }
    let (tx3, rx3) = unbounded();
    let mut rec_status = Reconciler::new(
        layout.state_dir.clone(),
        ReconcileOptions {
            verify: true,
            ..ReconcileOptions::default()
        },
    )
    .with_events(tx3.clone());
    {
        let mut ctx = make_ctx(
            &cfg_on,
            &layout,
            &state,
            &mut rec_status,
            &mut inv,
            &sys,
            &[],
            ModuleFlags {
                verify: true,
                ..ModuleFlags::default()
            },
            Some(&tx3),
            Some(tmp.path().to_path_buf()),
        );
        KernelModule.inspect(&mut ctx).expect("inspect");
        assert!(KernelModule.verify(&mut ctx).expect("verify"));
    }
    assert!(!rx2
        .try_iter()
        .any(|e| matches!(e, AppEvent::ReconcileDiff { .. })));
    assert!(!rx3
        .try_iter()
        .any(|e| matches!(e, AppEvent::ReconcileDiff { .. })));

    // Flipping /etc/default/grub back to desired (or flipping config.kernel.mitigations_off to match)
    // converges and clears accepted_drift so a subsequent edit re-triggers Drift.
    let cfg_off = load_and_validate("kernel:\n  mitigations_off: false\n").expect("cfg off");
    {
        let mut rec_yaml = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
        let mut ctx = make_ctx(
            &cfg_off,
            &layout,
            &state,
            &mut rec_yaml,
            &mut inv,
            &sys,
            &[],
            ModuleFlags::default(),
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(
            KernelModule.apply(&mut ctx).expect("yaml flip converges"),
            ModuleOutcome::Ok
        );
    }
    assert!(
        !rec_next
            .load_baseline("kernel.mitigations_off")
            .expect("load baseline")
            .expect("baseline present")
            .accepted_drift,
        "converging on YAML flip must clear accepted_drift"
    );
    fs::write(
        &grub_path,
        "GRUB_DEFAULT=0\nGRUB_CMDLINE_LINUX_DEFAULT=\"quiet mitigations=off\"\n",
    )
    .expect("re-edit grub");
    {
        let mut rec_edit = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
        let mut ctx = make_ctx(
            &cfg_off,
            &layout,
            &state,
            &mut rec_edit,
            &mut inv,
            &sys,
            &[],
            ModuleFlags::default(),
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(
            KernelModule.apply(&mut ctx).expect("post-clear grub edit"),
            ModuleOutcome::Drift
        );
    }

    // Disabling kernel after acceptance emits DriftDetails with acceptable == false
    // and refuses to remove even with accept_drift = true.
    let grub_with_mit = "GRUB_DEFAULT=0\nGRUB_CMDLINE_LINUX_DEFAULT=\"quiet mitigations=off\"\n";
    fs::write(&grub_path, grub_with_mit).expect("grub with mitigations");
    inv.kernel.mitigations_off_added = true;
    let (tx_rem, rx_rem) = unbounded();
    let mut rec_rem = Reconciler::new(
        layout.state_dir.clone(),
        ReconcileOptions {
            accept_drift: true,
            ..ReconcileOptions::default()
        },
    )
    .with_events(tx_rem.clone());
    {
        let mut ctx = make_ctx(
            &cfg_off,
            &layout,
            &state,
            &mut rec_rem,
            &mut inv,
            &sys,
            &[],
            ModuleFlags {
                accept_drift: true,
                ..ModuleFlags::default()
            },
            Some(&tx_rem),
            Some(tmp.path().to_path_buf()),
        );
        KernelModule
            .inspect_remove(&mut ctx)
            .expect("inspect remove");
        assert_eq!(
            KernelModule.remove(&mut ctx).expect("remove refused"),
            ModuleOutcome::Drift
        );
    }
    let rem_diffs: Vec<_> = rx_rem
        .try_iter()
        .filter_map(|e| match e {
            AppEvent::ReconcileDiff {
                acceptable,
                details,
                ..
            } => Some((acceptable, details)),
            _ => None,
        })
        .collect();
    assert!(!rem_diffs.is_empty());
    assert!(rem_diffs.iter().all(|(acc, _)| !*acc));
    assert!(rem_diffs.iter().any(|(_, d)| d
        .fields
        .iter()
        .any(|f| f.name == "GRUB_CMDLINE_LINUX_DEFAULT")));
    assert_eq!(
        fs::read_to_string(&grub_path).expect("still there"),
        grub_with_mit
    );
}

#[test]
fn fail2ban_drift_emits_file_diff_and_accept_drift_converges_and_verifies() {
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_file.clone());
    let local_path = tmp.path().join("etc/fail2ban/jail.d/vm-init.local");
    let cfg = load_and_validate(
        r#"
fail2ban:
  enabled: true
  bantime: 1h
  findtime: 10m
  maxretry: 5
  backend: systemd
  banaction: auto
  ignoreip: [127.0.0.1/8, "::1"]
  jails:
    sshd:
      enabled: true
"#,
    )
    .expect("cfg");

    let enabled_state = Rc::new(RefCell::new("enabled".to_string()));
    let enabled_probe = enabled_state.clone();
    let maxretry_state = Rc::new(RefCell::new("5".to_string()));
    let maxretry_probe = maxretry_state.clone();
    let sys = FakeSystem::new(&["apt-get", "systemctl", "ufw", "fail2ban-client"])
        .with_probe(move |prog, args| match (prog, args) {
            ("systemctl", ["is-enabled", "fail2ban"]) => ok_out(&enabled_probe.borrow()),
            ("fail2ban-client", ["status", "sshd"]) => ok_out("Status\n"),
            ("fail2ban-client", ["get", "sshd", "bantime"]) => ok_out("3600\n"),
            ("fail2ban-client", ["get", "sshd", "findtime"]) => ok_out("600\n"),
            ("fail2ban-client", ["get", "sshd", "maxretry"]) => {
                ok_out(&format!("{}\n", maxretry_probe.borrow()))
            }
            ("fail2ban-client", ["get", "sshd", "actions"]) => ok_out("ufw\n"),
            ("fail2ban-client", ["get", "sshd", "ignoreip"]) => ok_out("|- 127.0.0.1/8\n`- ::1\n"),
            ("fail2ban-client", ["-d"]) => ok_out("['add', 'sshd', 'systemd']\n"),
            ("fail2ban-client", ["get", "sshd", "journalmatch"]) => {
                ok_out("_SYSTEMD_UNIT=sshd.service\n")
            }
            _ => ok_out(""),
        })
        .with_status(|_, _| 0);

    let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let mut inv = Inventory::default();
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
            Fail2banModule.apply(&mut ctx).expect("initial fail2ban"),
            ModuleOutcome::Ok
        );
    }

    // Edit file locally, disable service, and diverge runtime maxretry.
    let edited = fs::read_to_string(&local_path)
        .expect("read local")
        .replace("bantime = 1h", "bantime = 2h");
    fs::write(&local_path, &edited).expect("write edited local");
    *enabled_state.borrow_mut() = "disabled".to_string();
    *maxretry_state.borrow_mut() = "9".to_string();

    let (tx, rx) = unbounded();
    let mut rec_drift = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default())
        .with_events(tx.clone());
    {
        let mut ctx = make_ctx(
            &cfg,
            &layout,
            &state,
            &mut rec_drift,
            &mut inv,
            &sys,
            &[],
            ModuleFlags::default(),
            Some(&tx),
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(
            Fail2banModule.apply(&mut ctx).expect("fail2ban drift"),
            ModuleOutcome::Drift
        );
    }
    let diffs: Vec<_> = rx
        .try_iter()
        .filter_map(|e| match e {
            AppEvent::ReconcileDiff {
                key,
                acceptable,
                details,
                ..
            } => Some((key, acceptable, details)),
            _ => None,
        })
        .collect();
    assert_eq!(diffs.len(), 1);
    let (key, acceptable, details) = &diffs[0];
    assert_eq!(key, "fail2ban.configuration");
    assert!(*acceptable);
    assert!(
        details.files.iter().any(|f| {
            f.path == "/etc/fail2ban/jail.d/vm-init.local"
                && f.hunks.iter().any(|h| {
                    h.lines
                        .iter()
                        .any(|l| matches!(l, DiffLine::Removed(s) if s.contains("bantime = 1h")))
                        && h.lines
                            .iter()
                            .any(|l| matches!(l, DiffLine::Added(s) if s.contains("bantime = 2h")))
                })
        }),
        "expected unified INI file diff, got: {details:#?}"
    );
    assert!(
        details.fields.iter().any(|f| {
            f.name == "service_enabled" && f.expected == "enabled" && f.observed == "disabled"
        }),
        "expected service_enabled field, got: {details:#?}"
    );
    assert!(
        details.fields.iter().any(|f| {
            f.name == "runtime_policy" && f.expected == "matching" && f.observed == "different"
        }),
        "expected runtime_policy field, got: {details:#?}"
    );
    assert!(
        details
            .notes
            .iter()
            .any(|n| n.contains("bantime") || n.contains("maxretry")),
        "expected specific mismatch reason note, got: {details:#?}"
    );

    // Accept drift preserves local file and skips systemctl enable/restart/start.
    let before_calls = sys.recorded().len();
    inv.fail2ban.managed = false;
    let mut rec_accept = Reconciler::new(
        layout.state_dir.clone(),
        ReconcileOptions {
            accept_drift: true,
            ..ReconcileOptions::default()
        },
    );
    {
        let mut ctx = make_ctx(
            &cfg,
            &layout,
            &state,
            &mut rec_accept,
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
            Fail2banModule.apply(&mut ctx).expect("accept fail2ban"),
            ModuleOutcome::Ok
        );
    }
    assert!(inv.fail2ban.managed);
    assert_eq!(fs::read_to_string(&local_path).expect("local"), edited);
    let new_calls = &sys.recorded()[before_calls..];
    assert!(!new_calls.iter().any(|c| {
        c.program == "systemctl"
            && c.args
                .first()
                .is_some_and(|a| matches!(a.as_str(), "enable" | "restart" | "start" | "unmask"))
    }));

    // Subsequent inspect + verify passes even though runtime policy differs from YAML.
    let (tx2, rx2) = unbounded();
    let mut rec_status = Reconciler::new(
        layout.state_dir.clone(),
        ReconcileOptions {
            verify: true,
            ..ReconcileOptions::default()
        },
    )
    .with_events(tx2.clone());
    {
        let mut ctx = make_ctx(
            &cfg,
            &layout,
            &state,
            &mut rec_status,
            &mut inv,
            &sys,
            &[],
            ModuleFlags {
                verify: true,
                ..ModuleFlags::default()
            },
            Some(&tx2),
            Some(tmp.path().to_path_buf()),
        );
        Fail2banModule.inspect(&mut ctx).expect("inspect");
        assert!(Fail2banModule.verify(&mut ctx).expect("verify"));
    }
    assert!(!rx2
        .try_iter()
        .any(|e| matches!(e, AppEvent::ReconcileDiff { .. })));

    // Removal emits DriftFileDiff with acceptable == false.
    let (tx_rem, rx_rem) = unbounded();
    let mut rec_rem = Reconciler::new(
        layout.state_dir.clone(),
        ReconcileOptions {
            accept_drift: true,
            ..ReconcileOptions::default()
        },
    )
    .with_events(tx_rem.clone());
    {
        let mut ctx = make_ctx(
            &cfg,
            &layout,
            &state,
            &mut rec_rem,
            &mut inv,
            &sys,
            &[],
            ModuleFlags {
                accept_drift: true,
                ..ModuleFlags::default()
            },
            Some(&tx_rem),
            Some(tmp.path().to_path_buf()),
        );
        Fail2banModule
            .inspect_remove(&mut ctx)
            .expect("inspect_remove");
        assert_eq!(
            Fail2banModule.remove(&mut ctx).expect("remove drift"),
            ModuleOutcome::Drift
        );
    }
    let rem_diffs: Vec<_> = rx_rem
        .try_iter()
        .filter_map(|e| match e {
            AppEvent::ReconcileDiff {
                acceptable,
                details,
                ..
            } => Some((acceptable, details)),
            _ => None,
        })
        .collect();
    assert!(!rem_diffs.is_empty());
    assert!(rem_diffs.iter().all(|(acc, _)| !*acc));
    assert!(rem_diffs.iter().any(|(_, d)| {
        d.files
            .iter()
            .any(|f| f.path == "/etc/fail2ban/jail.d/vm-init.local" && !f.hunks.is_empty())
    }));
}

#[test]
fn ufw_drift_emits_parsed_fields_and_accept_drift_converges_and_verifies() {
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_file.clone());
    fs::create_dir_all(&layout.state_dir).expect("state dir");
    fs::create_dir_all(tmp.path().join("etc/ufw")).expect("etc/ufw");
    fs::create_dir_all(tmp.path().join("etc/default")).expect("etc/default");
    fs::write(tmp.path().join("etc/default/ufw"), "IPV6=yes\n").expect("default ufw");

    let cfg = load_and_validate(
        r#"
ufw:
  enabled: true
  ipv6: true
  defaults: {incoming: deny, outgoing: allow}
  allow: [OpenSSH, 22/tcp, 443/tcp]
"#,
    )
    .expect("cfg");

    let clean_verbose = "\
Status: active
Logging: on (low)
Default: deny (incoming), allow (outgoing), disabled (routed)

To                         Action      From
--                         ------      ----
22/tcp (OpenSSH)           ALLOW IN    Anywhere
443/tcp                    ALLOW IN    Anywhere                   # vm-init
22/tcp (OpenSSH) (v6)      ALLOW IN    Anywhere (v6)
443/tcp (v6)               ALLOW IN    Anywhere (v6)              # vm-init
";
    let drifted_verbose = "\
Status: active
Logging: on (low)
Default: reject (incoming), allow (outgoing), disabled (routed)

To                         Action      From
--                         ------      ----
22/tcp (OpenSSH)           ALLOW IN    Anywhere
22/tcp (OpenSSH) (v6)      ALLOW IN    Anywhere (v6)
";
    let clean_numbered = "Status: active\n\n[ 1] 22/tcp (OpenSSH) ALLOW IN Anywhere # vm-init\n";
    let drifted_numbered = "\
Status: active

[ 1] 22/tcp (OpenSSH)           ALLOW IN    Anywhere                   # vm-init
[ 2] 9000/tcp                   ALLOW IN    Anywhere                   # vm-init
";
    let verbose_state = Rc::new(RefCell::new(clean_verbose.to_string()));
    let verbose_probe = verbose_state.clone();
    let numbered_state = Rc::new(RefCell::new(clean_numbered.to_string()));
    let numbered_probe = numbered_state.clone();

    let sys = FakeSystem::new(&["ufw"]).with_probe(move |prog, args| match (prog, args) {
        ("ufw", ["app", "info", "OpenSSH"]) => ok_out("Profile: OpenSSH\n\nPort:\n  22/tcp\n"),
        ("ufw", ["status"]) => ok_out("Status: active\n"),
        ("ufw", ["status", "verbose"]) => ok_out(&verbose_probe.borrow()),
        ("ufw", ["status", "numbered"]) => ok_out(&numbered_probe.borrow()),
        ("ufw", ["show", "added"]) => ok_out("ufw allow OpenSSH\n"),
        _ => ok_out(""),
    });

    let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let mut inv = Inventory::default();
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
            apply_ufw_with_options(
                &mut ctx,
                &UfwApplyOptions {
                    ssh_connection: None,
                    confirm_seconds: 60,
                    schedule_timer: false,
                    rollback_exe: None,
                },
            )
            .expect("initial ufw apply"),
            ModuleOutcome::Ok
        );
    }

    // Alter default_incoming, ipv6, missing allow rule 443/tcp, and add stale # vm-init rule.
    *verbose_state.borrow_mut() = drifted_verbose.to_string();
    *numbered_state.borrow_mut() = drifted_numbered.to_string();
    fs::write(tmp.path().join("etc/default/ufw"), "IPV6=no\n").expect("drift ipv6");

    let (tx, rx) = unbounded();
    let mut rec_drift = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default())
        .with_events(tx.clone());
    {
        let mut ctx = make_ctx(
            &cfg,
            &layout,
            &state,
            &mut rec_drift,
            &mut inv,
            &sys,
            &[],
            ModuleFlags::default(),
            Some(&tx),
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(
            apply_ufw_with_options(
                &mut ctx,
                &UfwApplyOptions {
                    ssh_connection: None,
                    confirm_seconds: 60,
                    schedule_timer: false,
                    rollback_exe: None,
                },
            )
            .expect("ufw drift"),
            ModuleOutcome::Drift
        );
    }
    let diffs: Vec<_> = rx
        .try_iter()
        .filter_map(|e| match e {
            AppEvent::ReconcileDiff {
                key,
                acceptable,
                details,
                ..
            } => Some((key, acceptable, details)),
            _ => None,
        })
        .collect();
    assert_eq!(diffs.len(), 1);
    let (key, acceptable, details) = &diffs[0];
    assert_eq!(key, "ufw.configuration");
    assert!(*acceptable);
    for expected_field in [
        "default_incoming",
        "ipv6",
        "missing_allow_rules",
        "stale_vm_init_rules",
    ] {
        assert!(
            details.fields.iter().any(|f| f.name == expected_field),
            "expected field {expected_field}, got: {details:#?}"
        );
    }
    assert!(details
        .fields
        .iter()
        .any(|f| f.name == "default_incoming" && f.expected == "deny" && f.observed == "reject"));
    assert!(details
        .fields
        .iter()
        .any(|f| f.name == "ipv6" && f.expected == "yes" && f.observed == "no"));
    assert!(details
        .fields
        .iter()
        .any(|f| f.name == "missing_allow_rules" && f.expected.contains("443/tcp")));
    assert!(details
        .fields
        .iter()
        .any(|f| f.name == "stale_vm_init_rules" && f.observed.contains("9000/tcp")));

    // Accept drift leaves UFW untouched, schedules no rollback timer, marks managed = true.
    let before_calls = sys.recorded().len();
    inv.ufw.managed = false;
    let mut rec_accept = Reconciler::new(
        layout.state_dir.clone(),
        ReconcileOptions {
            accept_drift: true,
            ..ReconcileOptions::default()
        },
    );
    {
        let mut ctx = make_ctx(
            &cfg,
            &layout,
            &state,
            &mut rec_accept,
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
            apply_ufw_with_options(
                &mut ctx,
                &UfwApplyOptions {
                    ssh_connection: Some("198.51.100.1 5000 192.0.2.1 22"),
                    confirm_seconds: 60,
                    schedule_timer: true,
                    rollback_exe: Some(PathBuf::from("/usr/local/bin/vm-init")),
                },
            )
            .expect("accept ufw"),
            ModuleOutcome::Ok
        );
    }
    assert!(inv.ufw.managed);
    let new_calls = &sys.recorded()[before_calls..];
    assert!(!new_calls
        .iter()
        .any(|c| c.program == "systemd-run" || c.kind == "run_quiet"));
    assert!(!layout.state_dir.join("firewall-pending").exists());

    // Subsequent apply + inspect + verify pass quietly (and verify keeps firewall-pending note).
    let (tx2, rx2) = unbounded();
    let mut rec_next = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default())
        .with_events(tx2.clone());
    {
        let mut ctx = make_ctx(
            &cfg,
            &layout,
            &state,
            &mut rec_next,
            &mut inv,
            &sys,
            &[],
            ModuleFlags::default(),
            Some(&tx2),
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(
            apply_ufw_with_options(
                &mut ctx,
                &UfwApplyOptions {
                    ssh_connection: Some("198.51.100.1 5000 192.0.2.1 22"),
                    confirm_seconds: 60,
                    schedule_timer: false,
                    rollback_exe: None,
                },
            )
            .expect("repeat ufw apply"),
            ModuleOutcome::Ok
        );
    }
    assert!(!rx2
        .try_iter()
        .any(|e| matches!(e, AppEvent::ReconcileDiff { .. })));

    // Wait: SSH port 22/tcp is in ssh_connection above; align cfg check via inspect+verify without SSH.
    fs::write(layout.state_dir.join("firewall-pending"), "dummy\n").expect("pending marker");
    let mut rec_status = Reconciler::new(
        layout.state_dir.clone(),
        ReconcileOptions {
            verify: true,
            ..ReconcileOptions::default()
        },
    );
    {
        let mut ctx = make_ctx(
            &cfg,
            &layout,
            &state,
            &mut rec_status,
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
        UfwModule.inspect(&mut ctx).expect("ufw inspect");
        assert!(UfwModule.verify(&mut ctx).expect("ufw verify"));
        assert!(ctx.notes.iter().any(|n| n.summary == "confirm firewall"));
    }
    fs::remove_file(layout.state_dir.join("firewall-pending")).expect("rm pending");

    // Pre-decide guard: when saved.accepted_drift == true and live UFW is edited again,
    // inspect_ufw must NOT substitute saved.observed; it re-triggers Drift.
    *verbose_state.borrow_mut() = drifted_verbose.replace("reject", "drop");
    let (tx_re, rx_re) = unbounded();
    let mut rec_redrift = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default())
        .with_events(tx_re.clone());
    {
        let mut ctx = make_ctx(
            &cfg,
            &layout,
            &state,
            &mut rec_redrift,
            &mut inv,
            &sys,
            &[],
            ModuleFlags::default(),
            Some(&tx_re),
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(
            apply_ufw_with_options(
                &mut ctx,
                &UfwApplyOptions {
                    ssh_connection: None,
                    confirm_seconds: 60,
                    schedule_timer: false,
                    rollback_exe: None,
                },
            )
            .expect("ufw redrift"),
            ModuleOutcome::Drift
        );
    }
    assert!(rx_re.try_iter().any(|e| match e {
        AppEvent::ReconcileDiff { details, .. } => details
            .notes
            .iter()
            .any(|n| n.contains("local state changed again since drift was accepted")),
        _ => false,
    }));

    // inspect_ufw_remove emits readable details with acceptable == false.
    let (tx_rem, rx_rem) = unbounded();
    let mut rec_rem = Reconciler::new(
        layout.state_dir.clone(),
        ReconcileOptions {
            accept_drift: true,
            ..ReconcileOptions::default()
        },
    )
    .with_events(tx_rem.clone());
    {
        let mut ctx = make_ctx(
            &cfg,
            &layout,
            &state,
            &mut rec_rem,
            &mut inv,
            &sys,
            &[],
            ModuleFlags {
                accept_drift: true,
                ..ModuleFlags::default()
            },
            Some(&tx_rem),
            Some(tmp.path().to_path_buf()),
        );
        UfwModule.inspect_remove(&mut ctx).expect("inspect remove");
    }
    let rem_diffs: Vec<_> = rx_rem
        .try_iter()
        .filter_map(|e| match e {
            AppEvent::ReconcileDiff {
                acceptable,
                details,
                ..
            } => Some((acceptable, details)),
            _ => None,
        })
        .collect();
    assert_eq!(rem_diffs.len(), 1);
    assert!(!rem_diffs[0].0);
    assert!(rem_diffs[0].1.fields.iter().any(|f| f.name == "status"));
}

#[test]
fn dns_drift_emits_field_and_file_diffs_and_accept_drift_converges_and_verifies() {
    let tmp = tempdir().expect("tempdir");
    let layout = test_layout(tmp.path());
    let state = StateStore::open(layout.state_dir.join("state"));
    let cfg = load_and_validate(
        r#"
dns:
  enabled: true
  server: https://dns.nextdns.io/486be1
  listen_address: 127.0.0.1
  listen_port: 5353
  bootstrap:
    - 1.1.1.1
"#,
    )
    .expect("valid dns cfg");

    fs::create_dir_all(tmp.path().join("etc")).expect("mkdir etc");
    fs::write(tmp.path().join("etc/resolv.conf"), "nameserver 1.1.1.1\n").expect("seed resolv");

    let proxy_active = Rc::new(RefCell::new(false));
    let proxy_probe = proxy_active.clone();
    let proxy_restart = proxy_active.clone();
    let pin_enabled = Rc::new(RefCell::new("enabled".to_string()));
    let pin_probe = pin_enabled.clone();
    let routing_bad = Rc::new(RefCell::new(false));
    let routing_probe = routing_bad.clone();

    let sys = FakeSystem::new(&[
        "dpkg",
        "systemctl",
        "getent",
        "ss",
        "dig",
        "resolvectl",
        "ip",
        "dnsproxy",
    ])
    .with_probe(move |prog, args| match (prog, args) {
        ("systemctl", ["is-enabled", "dnsproxy"])
        | ("systemctl", ["is-enabled", "systemd-resolved"]) => ok_out("enabled\n"),
        ("systemctl", ["is-enabled", "vm-init-dns-pin"]) => {
            ok_out(&format!("{}\n", pin_probe.borrow()))
        }
        ("systemctl", ["is-active", "--quiet", "dnsproxy"]) => {
            if *proxy_probe.borrow() {
                ok_out("")
            } else {
                fail_out(3, "inactive")
            }
        }
        ("systemctl", ["is-active", "--quiet", "systemd-resolved"])
        | ("systemctl", ["is-active", "--quiet", "vm-init-dns-pin"]) => ok_out(""),
        ("systemctl", ["restart", "dnsproxy"]) => {
            *proxy_restart.borrow_mut() = true;
            ok_out("")
        }
        ("systemctl", ["show", "dnsproxy", "--property=ExecStart", "--value"]) => {
            if *routing_probe.borrow() {
                ok_out("{ path=/usr/local/bin/dnsproxy ; argv[]=/usr/local/bin/dnsproxy --upstream=https://dns.nextdns.io/486be1 --listen=127.0.0.1 --port=5353 --bootstrap 9.9.9.9 --cache --upstream-mode=parallel ; }\n")
            } else {
                ok_out("{ path=/usr/local/bin/dnsproxy ; argv[]=/usr/local/bin/dnsproxy --upstream=https://dns.nextdns.io/486be1 --listen=127.0.0.1 --port=5353 --bootstrap 1.1.1.1 --cache --upstream-mode=parallel ; }\n")
            }
        }
        ("systemctl", ["list-unit-files", "systemd-resolved.service"]) => {
            ok_out("systemd-resolved.service enabled\n")
        }
        ("systemctl", ["cat", "systemd-resolved.service"]) => ok_out("[Unit]\n"),
        ("ss", ["-lunH", "sport = :5353"]) => ok_out("UNCONN 0 0 127.0.0.1:5353 0.0.0.0:*\n"),
        ("resolvectl", ["dns"]) => ok_out("Global: 127.0.0.1:5353\nLink 2 (ens3): 127.0.0.1:5353\n"),
        ("resolvectl", ["domain"]) => ok_out("Global: ~.\nLink 2 (ens3): ~.\n"),
        ("resolvectl", ["default-route"]) => ok_out("Link 2 (ens3): yes\n"),
        ("ip", ["-4", "route", "show", "default"]) => ok_out("default via 51.91.52.1 dev ens3\n"),
        ("ip", ["-6", "route", "show", "default"]) => ok_out(""),
        ("getent", ["hosts", "example.com"]) => ok_out("93.184.216.34 example.com\n"),
        ("dig", _) => ok_out("93.184.216.34\n"),
        _ => ok_out(""),
    });

    let mut rec = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    let mut inv = Inventory::default();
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
            DnsModule.apply(&mut ctx).expect("initial dns apply"),
            ModuleOutcome::Ok
        );
    }

    // Locally edit drop-in, repoint /etc/resolv.conf symlink, disable pin service, and break routing.
    let dropin = tmp
        .path()
        .join("etc/systemd/resolved.conf.d/99-vm-init-dnsproxy.conf");
    let edited_dropin = fs::read_to_string(&dropin)
        .expect("read dropin")
        .replace("DNSStubListener=yes", "DNSStubListener=no");
    fs::write(&dropin, &edited_dropin).expect("write edited dropin");
    let resolv = tmp.path().join("etc/resolv.conf");
    fs::remove_file(&resolv).expect("rm resolv");
    symlink("/etc/resolv.conf.local", &resolv).expect("symlink resolv");
    *pin_enabled.borrow_mut() = "disabled".to_string();
    *routing_bad.borrow_mut() = true;

    let (tx, rx) = unbounded();
    let mut rec_drift = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default())
        .with_events(tx.clone());
    {
        let mut ctx = make_ctx(
            &cfg,
            &layout,
            &state,
            &mut rec_drift,
            &mut inv,
            &sys,
            &[],
            ModuleFlags::default(),
            Some(&tx),
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(
            DnsModule.apply(&mut ctx).expect("dns drift"),
            ModuleOutcome::Drift
        );
    }
    let diffs: Vec<_> = rx
        .try_iter()
        .filter_map(|e| match e {
            AppEvent::ReconcileDiff {
                key,
                acceptable,
                details,
                ..
            } => Some((key, acceptable, details)),
            _ => None,
        })
        .collect();
    assert_eq!(diffs.len(), 1);
    let (key, acceptable, details) = &diffs[0];
    assert_eq!(key, "dns.configuration");
    assert!(*acceptable);
    assert!(
        details.files.iter().any(|f| {
            f.path == "/etc/systemd/resolved.conf.d/99-vm-init-dnsproxy.conf"
                && f.hunks.iter().any(|h| {
                    h.lines.iter().any(
                        |l| matches!(l, DiffLine::Removed(s) if s.contains("DNSStubListener=yes")),
                    ) && h.lines.iter().any(
                        |l| matches!(l, DiffLine::Added(s) if s.contains("DNSStubListener=no")),
                    )
                })
        }),
        "expected drop-in text hunk, got: {details:#?}"
    );
    assert!(
        details.files.iter().any(|f| {
            f.path == "/etc/resolv.conf"
                && f.expected_status
                    .contains("symlink -> /run/systemd/resolve/stub-resolv.conf")
                && f.observed_status
                    .contains("symlink -> /etc/resolv.conf.local")
        }),
        "expected resolv.conf symlink diff, got: {details:#?}"
    );
    assert!(details
        .fields
        .iter()
        .any(|f| f.name == "service.vm-init-dns-pin"
            && f.expected == "enabled"
            && f.observed == "disabled"));
    assert!(details
        .fields
        .iter()
        .any(|f| f.name == "effective" && f.expected == "true" && f.observed == "false"));
    assert!(details
        .notes
        .iter()
        .any(|n| n.contains("bootstrap") && n.contains("9.9.9.9")));

    // Accept drift preserves local DNS files, skips restarts/snapshot, marks managed = true.
    let before_calls = sys.recorded().len();
    inv.dns.managed = false;
    let mut rec_accept = Reconciler::new(
        layout.state_dir.clone(),
        ReconcileOptions {
            accept_drift: true,
            ..ReconcileOptions::default()
        },
    );
    {
        let mut ctx = make_ctx(
            &cfg,
            &layout,
            &state,
            &mut rec_accept,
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
            DnsModule.apply(&mut ctx).expect("accept dns"),
            ModuleOutcome::Ok
        );
    }
    assert!(inv.dns.managed);
    assert_eq!(fs::read_to_string(&dropin).expect("dropin"), edited_dropin);
    assert_eq!(
        fs::read_link(&resolv).expect("link").to_string_lossy(),
        "/etc/resolv.conf.local"
    );
    let new_calls = &sys.recorded()[before_calls..];
    assert!(!new_calls.iter().any(|c| {
        c.program == "systemctl"
            && c.args
                .first()
                .is_some_and(|a| matches!(a.as_str(), "restart" | "start" | "daemon-reload"))
    }));

    // Subsequent apply + inspect + verify pass quietly.
    let (tx2, rx2) = unbounded();
    let mut rec_status = Reconciler::new(
        layout.state_dir.clone(),
        ReconcileOptions {
            verify: true,
            ..ReconcileOptions::default()
        },
    )
    .with_events(tx2.clone());
    {
        let mut ctx = make_ctx(
            &cfg,
            &layout,
            &state,
            &mut rec_status,
            &mut inv,
            &sys,
            &[],
            ModuleFlags {
                verify: true,
                ..ModuleFlags::default()
            },
            Some(&tx2),
            Some(tmp.path().to_path_buf()),
        );
        DnsModule.inspect(&mut ctx).expect("dns inspect");
        assert!(DnsModule.verify(&mut ctx).expect("dns verify"));
    }
    assert!(!rx2
        .try_iter()
        .any(|e| matches!(e, AppEvent::ReconcileDiff { .. })));

    // Pre-decide guard: further local edit re-triggers Drift.
    fs::write(&dropin, format!("{edited_dropin}# extra local edit\n")).expect("re-edit dropin");
    let mut rec_redrift = Reconciler::new(layout.state_dir.clone(), ReconcileOptions::default());
    {
        let mut ctx = make_ctx(
            &cfg,
            &layout,
            &state,
            &mut rec_redrift,
            &mut inv,
            &sys,
            &[],
            ModuleFlags::default(),
            None,
            Some(tmp.path().to_path_buf()),
        );
        assert_eq!(
            DnsModule.apply(&mut ctx).expect("dns redrift"),
            ModuleOutcome::Drift
        );
    }

    // inspect_dns_remove emits details with acceptable == false.
    let (tx_rem, rx_rem) = unbounded();
    let mut rec_rem = Reconciler::new(
        layout.state_dir.clone(),
        ReconcileOptions {
            accept_drift: true,
            ..ReconcileOptions::default()
        },
    )
    .with_events(tx_rem.clone());
    {
        let mut ctx = make_ctx(
            &cfg,
            &layout,
            &state,
            &mut rec_rem,
            &mut inv,
            &sys,
            &[],
            ModuleFlags {
                accept_drift: true,
                ..ModuleFlags::default()
            },
            Some(&tx_rem),
            Some(tmp.path().to_path_buf()),
        );
        DnsModule.inspect_remove(&mut ctx).expect("inspect remove");
    }
    let rem_diffs: Vec<_> = rx_rem
        .try_iter()
        .filter_map(|e| match e {
            AppEvent::ReconcileDiff {
                acceptable,
                details,
                ..
            } => Some((acceptable, details)),
            _ => None,
        })
        .collect();
    assert_eq!(rem_diffs.len(), 1);
    assert!(!rem_diffs[0].0);
    assert!(rem_diffs[0]
        .1
        .files
        .iter()
        .any(|f| f.path == "/etc/systemd/resolved.conf.d/99-vm-init-dnsproxy.conf"));
}
