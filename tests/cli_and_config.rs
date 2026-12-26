use std::collections::BTreeMap;
use std::path::PathBuf;

use assert_cmd::Command;
use predicates::prelude::PredicateBooleanExt;
use vm_init::cli::{
    parse_args, parse_args_with_env, render_help, Action, RepairTarget, ThemeChoice, UpdateAction,
};
use vm_init::config::accounts::{resolve_accounts, AccountSelection, TargetAccount};
use vm_init::config::{default_yaml, load_and_validate, ModuleId};

fn parse(args: &[&str]) -> Result<vm_init::cli::CliArgs, vm_init::cli::CliError> {
    let mut full = vec!["vm-init"];
    full.extend_from_slice(args);
    parse_args(full)
}

#[test]
fn cli_accepts_all_v1_actions_and_aliases() {
    assert_eq!(parse(&[]).unwrap().action, Action::Apply);
    for alias in ["run", "--run", "apply", "--apply", "-a"] {
        assert_eq!(parse(&[alias]).unwrap().action, Action::Apply, "{alias}");
    }
    for alias in ["plan", "--plan", "-p", "--dry-run"] {
        assert_eq!(parse(&[alias]).unwrap().action, Action::Plan, "{alias}");
    }
    for alias in ["status", "--status", "-s", "--verify"] {
        assert_eq!(parse(&[alias]).unwrap().action, Action::Status, "{alias}");
    }
    for alias in ["setup", "--setup", "-S"] {
        let parsed = parse(&[alias]).unwrap();
        assert_eq!(parsed.action, Action::Setup, "{alias}");
        assert!(parsed.setup, "{alias}");
    }
    for alias in ["update", "--update", "-u"] {
        assert_eq!(
            parse(&[alias]).unwrap().action,
            Action::Update(UpdateAction::Upgrade),
            "{alias}"
        );
    }
    assert_eq!(
        parse(&["update", "--check"]).unwrap().action,
        Action::Update(UpdateAction::Check)
    );
    assert_eq!(
        parse(&["--rollback", "update"]).unwrap().action,
        Action::Update(UpdateAction::Rollback)
    );
    for alias in ["repair", "--repair", "-r"] {
        assert_eq!(
            parse(&[alias, "dns"]).unwrap().action,
            Action::Repair(RepairTarget::Dns),
            "{alias} dns"
        );
        assert_eq!(
            parse(&[alias, "failed"]).unwrap().action,
            Action::Repair(RepairTarget::Failed),
            "{alias} failed"
        );
    }
    for alias in ["confirm-firewall", "--confirm-firewall", "-F"] {
        assert_eq!(
            parse(&[alias]).unwrap().action,
            Action::ConfirmFirewall,
            "{alias}"
        );
    }
    for alias in ["list-modules", "--list-modules", "-l"] {
        assert_eq!(
            parse(&[alias]).unwrap().action,
            Action::ListModules,
            "{alias}"
        );
    }
    for alias in ["write-default-config", "--write-default-config", "-w"] {
        assert_eq!(
            parse(&[alias]).unwrap().action,
            Action::WriteDefaultConfig,
            "{alias}"
        );
    }
    for alias in ["prepare", "--prepare", "-P"] {
        assert_eq!(parse(&[alias]).unwrap().action, Action::Prepare, "{alias}");
    }
    for alias in ["help", "--help", "-h"] {
        assert_eq!(
            parse(&[alias]).unwrap().action,
            Action::Help { repair_dns: false },
            "{alias}"
        );
    }
    assert_eq!(
        parse(&["repair", "dns", "--help"]).unwrap().action,
        Action::Help { repair_dns: true }
    );
    for alias in ["version", "--version", "-V"] {
        assert_eq!(parse(&[alias]).unwrap().action, Action::Version, "{alias}");
    }

    // Flags before and after command, plus new v2 flags and setup+plan combo
    let after = parse(&[
        "plan",
        "--only",
        "dns,ufw",
        "--forge-url",
        "https://codeberg.org",
        "--theme",
        "nord",
        "--restore-config",
    ])
    .unwrap();
    assert_eq!(after.action, Action::Plan);
    assert_eq!(after.only, vec![ModuleId::Dns, ModuleId::Ufw]);
    assert_eq!(after.forge_url.as_deref(), Some("https://codeberg.org"));
    assert_eq!(after.theme, Some(ThemeChoice::Nord));
    assert!(after.restore_config);

    let before = parse(&[
        "--skip",
        "docker",
        "--theme",
        "catppuccin",
        "--forge-url",
        "https://git.example.com",
        "apply",
        "--force",
        "--no-upgrade",
    ])
    .unwrap();
    assert_eq!(before.action, Action::Apply);
    assert_eq!(before.skip, vec![ModuleId::Docker]);
    assert_eq!(before.theme, Some(ThemeChoice::Catppuccin));
    assert_eq!(before.forge_url.as_deref(), Some("https://git.example.com"));
    assert!(before.force);
    assert!(before.no_upgrade);

    let setup_plan = parse(&["setup", "--dry-run"]).unwrap();
    assert_eq!(setup_plan.action, Action::Plan);
    assert!(setup_plan.setup);

    let plan_setup = parse(&["--plan", "setup"]).unwrap();
    assert_eq!(plan_setup.action, Action::Plan);
    assert!(plan_setup.setup);

    let repair_opts = parse(&[
        "repair",
        "dns",
        "--with-fallback",
        "--iface",
        "eth0",
        "--fallback",
        "1.1.1.1",
    ])
    .unwrap();
    assert_eq!(repair_opts.action, Action::Repair(RepairTarget::Dns));
    assert!(repair_opts.with_fallback);
    assert_eq!(repair_opts.iface.as_deref(), Some("eth0"));
    assert_eq!(repair_opts.fallback.as_deref(), Some("1.1.1.1"));

    // Passing --fallback alone implies with_fallback = true.
    let fallback_only = parse(&["repair", "dns", "--fallback", "9.9.9.9"]).unwrap();
    assert_eq!(fallback_only.action, Action::Repair(RepairTarget::Dns));
    assert!(fallback_only.with_fallback);
    assert_eq!(fallback_only.fallback.as_deref(), Some("9.9.9.9"));

    let status_json = parse(&["status", "--json"]).unwrap();
    assert_eq!(status_json.action, Action::Status);
    assert!(status_json.json);

    let features = parse(&["--features", "shell,docker", "--yes"]).unwrap();
    assert_eq!(features.action, Action::Setup);
    assert!(features.setup);
    assert_eq!(features.features, vec!["shell", "docker"]);
    assert!(features.yes);

    // Offline update from local binary or source repository
    for argv in [
        &["update", "--from-file", "/tmp/vm-init-linux-amd64"][..],
        &["--update", "--from-file", "/tmp/vm-init-linux-amd64"][..],
        &["-u", "--from-file", "/tmp/vm-init-linux-amd64"][..],
    ] {
        let parsed = parse(argv).unwrap();
        assert_eq!(
            parsed.action,
            Action::Update(UpdateAction::FromFile(PathBuf::from(
                "/tmp/vm-init-linux-amd64"
            )))
        );
    }
    for argv in [
        &["update", "--from-repo", "."][..],
        &["--update", "--from-repo", "/srv/vm-init"][..],
        &["-u", "--from-repo", "/srv/vm-init"][..],
    ] {
        let parsed = parse(argv).unwrap();
        let expected = if argv[2] == "." { "." } else { "/srv/vm-init" };
        assert_eq!(
            parsed.action,
            Action::Update(UpdateAction::FromRepo(PathBuf::from(expected)))
        );
    }

    // Hidden internal commands
    assert_eq!(
        parse(&["--internal-write-user-file", "/home/alice/.bashrc"])
            .unwrap()
            .action,
        Action::InternalWriteUserFile(PathBuf::from("/home/alice/.bashrc"))
    );
    assert_eq!(
        parse(&["--internal-ufw-rollback", "/opt/vm-init/state/ufw-snap"])
            .unwrap()
            .action,
        Action::InternalUfwRollback(PathBuf::from("/opt/vm-init/state/ufw-snap"))
    );
}

#[test]
fn cli_rejects_mutually_exclusive_combinations() {
    let invalid_cases: &[&[&str]] = &[
        &["--verify", "--dry-run"],
        &["--user", "alice", "--all-users"],
        &["--json"],
        &["--json", "apply"],
        &["update", "--check", "--rollback"],
        &["--check"],
        &["--rollback"],
        &["--from-file", "/tmp/vm-init"],
        &["apply", "--from-file", "/tmp/vm-init"],
        &["update", "--from-file", "/tmp/vm-init", "--check"],
        &["update", "--from-file", "/tmp/vm-init", "--rollback"],
        &[
            "update",
            "--from-file",
            "/tmp/vm-init",
            "--forge-url",
            "https://github.com",
        ],
        &["--from-repo", "."],
        &["apply", "--from-repo", "."],
        &["update", "--from-repo", ".", "--check"],
        &["update", "--from-repo", ".", "--rollback"],
        &["update", "--from-repo", ".", "--from-file", "/tmp/vm-init"],
        &[
            "update",
            "--from-repo",
            ".",
            "--forge-url",
            "https://github.com",
        ],
        &["--restore-config", "status"],
        &["--restore-config", "update"],
        &["--restore-config", "list-modules"],
        &["--restore-config", "write-default-config"],
        &["--restore-config", "prepare"],
        &["--restore-config", "confirm-firewall"],
        &["--restore-config", "repair", "dns"],
        &["--with-fallback"],
        &["--with-fallback", "repair", "failed"],
        &["--iface", "eth0", "status"],
        &["--fallback", "9.9.9.9", "plan"],
        &["--only", "nonexistent"],
        &["--skip", "bogus_mod"],
        &["--features", "shell,,docker"],
        &["--features", "unknown"],
        &["--features", "shell", "status"],
        &["repair"],
        &["repair", "bogus"],
        &["--forge-url", "ftp://example.com"],
        &["--theme", "solarized"],
        &[
            "--internal-write-user-file",
            "/a",
            "--internal-ufw-rollback",
            "/b",
        ],
    ];

    for case in invalid_cases {
        assert!(parse(case).is_err(), "expected error for {:?}", case);
    }

    // --restore-config is valid with apply, setup, plan, and repair failed
    for valid in [
        &["--restore-config", "apply"][..],
        &["--restore-config", "setup"][..],
        &["--restore-config", "plan"][..],
        &["--restore-config", "repair", "failed"][..],
    ] {
        assert!(parse(valid).is_ok(), "expected ok for {:?}", valid);
    }
}

#[test]
fn cli_help_matches_v1_sections_and_respects_no_color() {
    let plain = render_help(false, false);
    for section in [
        "Usage:",
        "Options:",
        "Selection",
        "Execution",
        "Logging",
        "Info",
        "Modules:",
        "Status legend:",
        "Examples:",
        "Recovery:",
    ] {
        assert!(plain.contains(section), "missing section {section}");
    }
    for label in [
        "step completed",
        "skipped",
        "completed with warnings",
        "module failed",
        "--update",
        "update --from-file",
        "update --from-repo",
        "--forge-url",
        "--theme",
    ] {
        assert!(plain.contains(label), "missing label {label}");
    }
    for module in ModuleId::ALL {
        assert!(plain.contains(module.as_str()), "missing module {module}");
    }
    assert!(
        !plain.contains('\x1b'),
        "plain help must not emit ANSI escapes"
    );

    let colored = render_help(true, true);
    assert!(
        colored.contains('\x1b'),
        "colored help must emit ANSI escapes"
    );

    let mut cmd = Command::cargo_bin("vm-init").unwrap();
    cmd.env("NO_COLOR", "1")
        .env_remove("VM_INIT_FORCE_COLOR")
        .arg("--help")
        .assert()
        .success()
        .stdout(predicates::str::contains("Usage:"))
        .stdout(predicates::str::contains("Status legend:"))
        .stdout(predicates::str::contains('\x1b').not());

    let mut forced = Command::cargo_bin("vm-init").unwrap();
    forced
        .env("VM_INIT_FORCE_COLOR", "1")
        .arg("--help")
        .assert()
        .success()
        .stdout(predicates::str::contains('\x1b'));
}

#[test]
fn config_loads_embedded_default_and_defaults_omitted_modules_to_disabled() {
    let cfg = load_and_validate(default_yaml()).expect("embedded default vm-init.yml must load");
    assert!(cfg.apt.enabled);
    assert!(cfg.shell.enabled);
    assert!(!cfg.ufw.enabled);
    assert!(!cfg.fail2ban.enabled);
    assert!(!cfg.kernel.enabled);
    assert!(!cfg.dns.enabled);
    assert!(!cfg.docker.enabled);
    assert!(!cfg.python.enabled);
    assert!(!cfg.github_tools.enabled);
    assert!(!cfg.github_releases.enabled);
    assert!(!cfg.yazi.enabled);
    assert_eq!(cfg.shell.default_shell, "fish");
    assert_eq!(cfg.github_releases.generic.len(), 5);
    assert_eq!(cfg.github_releases.generic[0].forge_url, None);

    let minimal = load_and_validate("{}").expect("empty mapping must load with defaults");
    for module in ModuleId::ALL {
        assert!(!minimal.is_enabled(module), "{module} should default false");
    }
    assert_eq!(minimal.ufw.defaults.incoming, "deny");
    assert_eq!(minimal.ufw.defaults.outgoing, "allow");
    assert!(minimal.ufw.ipv6);
    assert_eq!(minimal.dns.server, "https://base.dns.mullvad.net/dns-query");
    assert_eq!(minimal.dns.listen_address, "127.0.0.1");
    assert_eq!(minimal.dns.listen_port, 5353);
    assert_eq!(minimal.dns.bootstrap, vec!["9.9.9.9", "149.112.112.112"]);
    assert_eq!(minimal.fail2ban.backend, "systemd");
    assert_eq!(minimal.fail2ban.bantime, "1h");
    assert_eq!(minimal.fail2ban.findtime, "10m");
    assert_eq!(minimal.fail2ban.maxretry, 5);
    assert_eq!(minimal.fail2ban.banaction, "auto");
    assert_eq!(minimal.fail2ban.ignoreip, vec!["127.0.0.1/8", "::1"]);
    assert_eq!(minimal.shell.default_shell, "fish");

    // forge_url + ui.theme + unknown extra key + numeric ufw.allow rule preserved
    let extended = load_and_validate(
        r#"
ui:
  theme: midnight
custom_root_key: keep-me
ufw:
  enabled: true
  allow:
    - 22
    - "443/tcp"
    - OpenSSH
github_releases:
  enabled: true
  generic:
    - repo: owner/tool
      asset_pattern: "tool_{version}.tar.gz"
      binary: tool
      forge_url: https://codeberg.org
"#,
    )
    .expect("valid extended config must load");
    assert_eq!(extended.ui.theme.as_deref(), Some("midnight"));
    assert_eq!(extended.ufw.allow, vec!["22", "443/tcp", "OpenSSH"]);
    assert_eq!(
        extended.github_releases.generic[0].forge_url.as_deref(),
        Some("https://codeberg.org")
    );
    let json = extended.canonical_json().expect("canonical json");
    assert_eq!(json["custom_root_key"], "keep-me");
    assert_eq!(json["ui"]["theme"], "midnight");
}

#[test]
fn config_rejects_invalid_schema_rules() {
    let invalid_docs = [
        ("non-mapping list", "- item1\n- item2\n"),
        ("empty doc", ""),
        ("multi doc", "a: 1\n---\nb: 2\n"),
        ("nul char", "users: [\"ali\\0ce\"]\n"),
        (
            "newline in value",
            "dns:\n  server: \"https://a.example\\nline2\"\n",
        ),
        (
            "fail2ban non-sshd jail",
            "fail2ban:\n  jails:\n    nginx:\n      enabled: true\n",
        ),
        (
            "tide without fisher",
            "shell:\n  default_shell: fish\n  fisher: false\n  tide: true\n",
        ),
        (
            "bash with fisher",
            "shell:\n  default_shell: bash\n  fisher: true\n",
        ),
        (
            "invalid alias name",
            "shell:\n  aliases:\n    \"bad alias\": ls\n",
        ),
        ("invalid username", "users: [\"123bad\"]\n"),
        ("invalid ufw rule", "ufw:\n  allow: [\"22; rm -rf /\"]\n"),
        ("invalid ui.theme", "ui:\n  theme: dracula\n"),
        (
            "invalid forge_url scheme",
            r#"
github_releases:
  generic:
    - repo: owner/tool
      asset_pattern: "tool.tar.gz"
      binary: tool
      forge_url: ftp://codeberg.org
"#,
        ),
        (
            "missing forge_url host",
            r#"
github_releases:
  generic:
    - repo: owner/tool
      asset_pattern: "tool.tar.gz"
      binary: tool
      forge_url: https://
"#,
        ),
    ];

    for (label, yaml) in invalid_docs {
        let err = load_and_validate(yaml).expect_err(&format!("expected config error for {label}"));
        let msg = err.to_string();
        assert!(
            !msg.contains("not implemented"),
            "unexpected stub error for {label}: {msg}"
        );
    }
}

fn acct(name: &str, uid: u32, shell: &str) -> TargetAccount {
    TargetAccount {
        name: name.to_string(),
        uid,
        gid: uid,
        home: PathBuf::from(if uid == 0 {
            "/root".to_string()
        } else {
            format!("/home/{name}")
        }),
        shell: shell.to_string(),
    }
}

#[test]
fn accounts_resolution_precedence() {
    let passwd = vec![
        acct("root", 0, "/bin/bash"),
        acct("alice", 1000, "/bin/bash"),
        acct("bob", 1001, "/usr/bin/fish"),
        acct("svc", 999, "/usr/sbin/nologin"),
        acct("nobody", 65534, "/usr/sbin/nologin"),
        acct("disabled_human", 1002, "/bin/false"),
    ];

    // --all-users includes root and human accounts (uid 1000..=60000 with interactive shell)
    let all = resolve_accounts(
        &AccountSelection {
            all_users: true,
            cli_users: vec![],
            config_users: vec!["alice".into()],
        },
        &passwd,
        Some("bob"),
        "root",
    )
    .unwrap();
    let all_names: Vec<_> = all.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(all_names, vec!["root", "alice", "bob"]);

    // --user overrides config users and deduplicates preserving order
    let cli = resolve_accounts(
        &AccountSelection {
            all_users: false,
            cli_users: vec!["bob".into(), "alice".into(), "bob".into()],
            config_users: vec!["root".into()],
        },
        &passwd,
        Some("alice"),
        "root",
    )
    .unwrap();
    let cli_names: Vec<_> = cli.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(cli_names, vec!["bob", "alice"]);

    // YAML users overrides SUDO_USER and current_user
    let yaml = resolve_accounts(
        &AccountSelection {
            all_users: false,
            cli_users: vec![],
            config_users: vec!["alice,bob".into(), "alice".into()],
        },
        &passwd,
        Some("bob"),
        "root",
    )
    .unwrap();
    let yaml_names: Vec<_> = yaml.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(yaml_names, vec!["alice", "bob"]);

    // SUDO_USER (non-root) overrides current_user
    let sudo =
        resolve_accounts(&AccountSelection::default(), &passwd, Some("bob"), "root").unwrap();
    assert_eq!(sudo.len(), 1);
    assert_eq!(sudo[0].name, "bob");

    // current_user fallback when SUDO_USER is absent or root
    let current =
        resolve_accounts(&AccountSelection::default(), &passwd, Some("root"), "alice").unwrap();
    assert_eq!(current.len(), 1);
    assert_eq!(current[0].name, "alice");

    // Nonexistent user fails
    assert!(resolve_accounts(
        &AccountSelection {
            all_users: false,
            cli_users: vec!["ghost".into()],
            config_users: vec![],
        },
        &passwd,
        None,
        "root",
    )
    .is_err());

    // Invalid name fails
    assert!(resolve_accounts(
        &AccountSelection {
            all_users: false,
            cli_users: vec!["bad\nalice".into()],
            config_users: vec![],
        },
        &passwd,
        None,
        "root",
    )
    .is_err());

    // Empty current_user with no selection fails
    assert!(resolve_accounts(&AccountSelection::default(), &passwd, None, "").is_err());
}

#[test]
fn cli_honors_v1_env_flag_defaults_without_breaking_non_apply_actions() {
    let mut env = BTreeMap::new();
    env.insert("VM_INIT_FORCE".to_string(), "1".to_string());
    env.insert("VM_INIT_NO_UPGRADE".to_string(), "1".to_string());
    env.insert("VM_INIT_RESTORE_CONFIG".to_string(), "1".to_string());
    let lookup = |k: &str| env.get(k).cloned();

    for cmd in [
        &["vm-init", "apply"][..],
        &["vm-init", "setup"][..],
        &["vm-init", "plan"][..],
        &["vm-init", "repair", "failed"][..],
    ] {
        let parsed = parse_args_with_env(cmd.iter().copied(), lookup).expect("mutating/plan cmd");
        assert!(parsed.force, "{cmd:?} should honor VM_INIT_FORCE=1");
        assert!(
            parsed.no_upgrade,
            "{cmd:?} should honor VM_INIT_NO_UPGRADE=1"
        );
        assert!(
            parsed.restore_config,
            "{cmd:?} should honor VM_INIT_RESTORE_CONFIG=1"
        );
    }

    // Non-apply commands inherit VM_INIT_RESTORE_CONFIG=1 without failing spuriously.
    for cmd in [
        &["vm-init", "status"][..],
        &["vm-init", "update", "--check"][..],
        &["vm-init", "list-modules"][..],
        &["vm-init", "help"][..],
        &["vm-init", "version"][..],
        &["vm-init", "repair", "dns"][..],
    ] {
        let parsed = parse_args_with_env(cmd.iter().copied(), lookup)
            .unwrap_or_else(|e| panic!("{cmd:?} must not fail with VM_INIT_RESTORE_CONFIG=1: {e}"));
        assert!(
            !parsed.restore_config,
            "{cmd:?} must not enable restore_config from env"
        );
    }

    // Explicit --restore-config on status/update STILL returns Conflict even with env set.
    assert!(parse_args_with_env(["vm-init", "status", "--restore-config"], lookup).is_err());
    assert!(parse_args_with_env(["vm-init", "update", "--restore-config"], lookup).is_err());
}

#[test]
fn purge_flag_and_env_allowed_on_apply_plan_setup_repair_failed_and_rejected_elsewhere() {
    for cmd in [
        &["apply", "--purge"][..],
        &["plan", "--purge"][..],
        &["setup", "--purge"][..],
        &["repair", "failed", "--purge"][..],
    ] {
        let parsed = parse(cmd).unwrap_or_else(|e| panic!("expected ok for {cmd:?}: {e}"));
        assert!(parsed.purge, "{cmd:?} should set purge=true");
    }

    let mut env = BTreeMap::new();
    env.insert("VM_INIT_PURGE".to_string(), "1".to_string());
    let lookup = |k: &str| env.get(k).cloned();

    for cmd in [
        &["vm-init", "apply"][..],
        &["vm-init", "plan"][..],
        &["vm-init", "setup"][..],
        &["vm-init", "repair", "failed"][..],
    ] {
        let parsed = parse_args_with_env(cmd.iter().copied(), lookup)
            .unwrap_or_else(|e| panic!("expected ok for {cmd:?}: {e}"));
        assert!(parsed.purge, "{cmd:?} should honor VM_INIT_PURGE=1");
    }

    for cmd in [
        &["vm-init", "status"][..],
        &["vm-init", "update"][..],
        &["vm-init", "repair", "dns"][..],
    ] {
        let parsed = parse_args_with_env(cmd.iter().copied(), lookup)
            .unwrap_or_else(|e| panic!("{cmd:?} must not fail with VM_INIT_PURGE=1: {e}"));
        assert!(!parsed.purge, "{cmd:?} must not enable purge from env");
    }

    for cmd in [
        &["status", "--purge"][..],
        &["update", "--purge"][..],
        &["repair", "dns", "--purge"][..],
        &["list-modules", "--purge"][..],
        &["write-default-config", "--purge"][..],
        &["prepare", "--purge"][..],
        &["confirm-firewall", "--purge"][..],
    ] {
        let err = parse(cmd).expect_err(&format!("expected Conflict for {cmd:?}"));
        assert!(
            matches!(err, vm_init::cli::CliError::Conflict(_)),
            "expected CliError::Conflict for {cmd:?}, got {err:?}"
        );
    }

    assert!(
        render_help(false, false).contains("--purge"),
        "render_help must document --purge"
    );
}

#[test]
fn no_mouse_flag_and_env_accepted_globally_and_documented_in_help() {
    for cmd in [
        &["apply", "--no-mouse"][..],
        &["setup", "--no-mouse"][..],
        &["plan", "--no-mouse"][..],
        &["status", "--no-mouse"][..],
        &["repair", "failed", "--no-mouse"][..],
        &["update", "--check", "--no-mouse"][..],
    ] {
        let parsed = parse(cmd).unwrap_or_else(|e| panic!("expected ok for {cmd:?}: {e}"));
        assert!(parsed.no_mouse, "{cmd:?} should set no_mouse=true");
    }

    let empty_env = BTreeMap::<String, String>::new();
    let default_parsed = parse_args_with_env(["vm-init", "apply"], |k| empty_env.get(k).cloned())
        .expect("apply without --no-mouse");
    assert!(!default_parsed.no_mouse, "no_mouse should default to false");

    let mut env = BTreeMap::new();
    env.insert("VM_INIT_NO_MOUSE".to_string(), "1".to_string());
    let env_parsed = parse_args_with_env(["vm-init", "setup"], |k| env.get(k).cloned())
        .expect("setup with VM_INIT_NO_MOUSE=1");
    assert!(
        env_parsed.no_mouse,
        "VM_INIT_NO_MOUSE=1 should set no_mouse=true"
    );

    let help = render_help(false, false);
    assert!(help.contains("--no-mouse"), "help must document --no-mouse");
    assert!(
        help.contains("VM_INIT_NO_MOUSE"),
        "help must document VM_INIT_NO_MOUSE"
    );
}

#[test]
fn accept_drift_valid_on_apply_setup_plan_and_repair_failed() {
    for cmd in [
        &["apply", "--accept-drift"][..],
        &["setup", "--accept-drift"][..],
        &["plan", "--accept-drift"][..],
        &["repair", "failed", "--accept-drift"][..],
    ] {
        let parsed = parse(cmd).unwrap_or_else(|e| panic!("expected ok for {cmd:?}: {e}"));
        assert!(parsed.accept_drift, "{cmd:?} should set accept_drift=true");
    }
}

#[test]
fn accept_drift_rejected_on_unsupported_actions() {
    for cmd in [
        &["status", "--accept-drift"][..],
        &["update", "--accept-drift"][..],
        &["list-modules", "--accept-drift"][..],
        &["write-default-config", "--accept-drift"][..],
        &["prepare", "--accept-drift"][..],
        &["confirm-firewall", "--accept-drift"][..],
        &["repair", "dns", "--accept-drift"][..],
    ] {
        let err = parse(cmd).expect_err(&format!("expected Conflict for {cmd:?}"));
        assert!(
            matches!(err, vm_init::cli::CliError::Conflict(_)),
            "expected CliError::Conflict for {cmd:?}, got {err:?}"
        );
        assert!(
            err.to_string()
                .contains("--accept-drift requires apply, setup, plan, or repair failed"),
            "unexpected error message for {cmd:?}: {err}"
        );
    }
}

#[test]
fn accept_drift_env_var_applies_only_to_supported_actions() {
    let mut env = BTreeMap::new();
    env.insert("VM_INIT_ACCEPT_DRIFT".to_string(), "1".to_string());
    let lookup = |k: &str| env.get(k).cloned();

    for cmd in [
        &["vm-init", "apply"][..],
        &["vm-init", "setup"][..],
        &["vm-init", "plan"][..],
        &["vm-init", "repair", "failed"][..],
    ] {
        let parsed = parse_args_with_env(cmd.iter().copied(), lookup)
            .unwrap_or_else(|e| panic!("expected ok for {cmd:?}: {e}"));
        assert!(
            parsed.accept_drift,
            "{cmd:?} should honor VM_INIT_ACCEPT_DRIFT=1"
        );
    }

    for cmd in [&["vm-init", "status"][..], &["vm-init", "update"][..]] {
        let parsed = parse_args_with_env(cmd.iter().copied(), lookup)
            .unwrap_or_else(|e| panic!("{cmd:?} must not fail with VM_INIT_ACCEPT_DRIFT=1: {e}"));
        assert!(
            !parsed.accept_drift,
            "{cmd:?} must not enable accept_drift from env"
        );
    }

    let err = parse_args_with_env(["vm-init", "status", "--accept-drift"], lookup)
        .expect_err("explicit status --accept-drift must still fail");
    assert!(matches!(err, vm_init::cli::CliError::Conflict(_)));
}

#[test]
fn accept_drift_conflicts_with_restore_config_and_force_cli_and_env() {
    let empty = BTreeMap::<String, String>::new();
    let mut env_restore = BTreeMap::new();
    env_restore.insert("VM_INIT_RESTORE_CONFIG".to_string(), "1".to_string());
    let mut env_force = BTreeMap::new();
    env_force.insert("VM_INIT_FORCE".to_string(), "1".to_string());
    let mut env_accept = BTreeMap::new();
    env_accept.insert("VM_INIT_ACCEPT_DRIFT".to_string(), "1".to_string());
    let mut env_both_restore = BTreeMap::new();
    env_both_restore.insert("VM_INIT_ACCEPT_DRIFT".to_string(), "1".to_string());
    env_both_restore.insert("VM_INIT_RESTORE_CONFIG".to_string(), "1".to_string());
    let mut env_both_force = BTreeMap::new();
    env_both_force.insert("VM_INIT_ACCEPT_DRIFT".to_string(), "1".to_string());
    env_both_force.insert("VM_INIT_FORCE".to_string(), "1".to_string());

    let cases: &[(&[&str], &BTreeMap<String, String>, &str)] = &[
        (
            &["vm-init", "apply", "--accept-drift", "--restore-config"],
            &empty,
            "--accept-drift and --restore-config are mutually exclusive",
        ),
        (
            &["vm-init", "apply", "--accept-drift", "--force"],
            &empty,
            "--accept-drift and --force are mutually exclusive",
        ),
        (
            &["vm-init", "apply", "--accept-drift"],
            &env_restore,
            "--accept-drift and --restore-config are mutually exclusive",
        ),
        (
            &["vm-init", "apply", "--accept-drift"],
            &env_force,
            "--accept-drift and --force are mutually exclusive",
        ),
        (
            &["vm-init", "apply", "--restore-config"],
            &env_accept,
            "--accept-drift and --restore-config are mutually exclusive",
        ),
        (
            &["vm-init", "apply"],
            &env_both_restore,
            "--accept-drift and --restore-config are mutually exclusive",
        ),
        (
            &["vm-init", "apply", "--force"],
            &env_accept,
            "--accept-drift and --force are mutually exclusive",
        ),
        (
            &["vm-init", "apply"],
            &env_both_force,
            "--accept-drift and --force are mutually exclusive",
        ),
    ];

    for (argv, env, expected_msg) in cases {
        let err = parse_args_with_env(argv.iter().copied(), |k| env.get(k).cloned())
            .expect_err(&format!("expected Conflict for {argv:?} with env {env:?}"));
        assert!(
            matches!(err, vm_init::cli::CliError::Conflict(_)),
            "expected Conflict for {argv:?}, got {err:?}"
        );
        assert!(
            err.to_string().contains(expected_msg),
            "expected message containing '{expected_msg}' for {argv:?}, got '{err}'"
        );
    }

    // Unsupported actions ignore both env flags without spurious conflict.
    let status = parse_args_with_env(["vm-init", "status"], |k| env_both_restore.get(k).cloned())
        .expect("status ignores env accept/restore flags");
    assert!(!status.accept_drift);
    assert!(!status.restore_config);

    let status_force =
        parse_args_with_env(["vm-init", "status"], |k| env_both_force.get(k).cloned())
            .expect("status ignores env accept_drift against force");
    assert!(!status_force.accept_drift);
    assert!(status_force.force);
}

#[test]
fn help_output_documents_accept_drift() {
    let help = render_help(false, false);
    assert!(
        help.contains("--accept-drift"),
        "help must document --accept-drift"
    );
    assert!(
        help.contains("VM_INIT_ACCEPT_DRIFT"),
        "help must document VM_INIT_ACCEPT_DRIFT"
    );
}
