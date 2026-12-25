mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use serde_json::json;
use tempfile::tempdir;
use vm_init::config::accounts::TargetAccount;
use vm_init::config::{Config, ModuleId};
use vm_init::inventory::{
    AptInventory, DnsInventory, DockerInventory, Fail2banInventory, GithubReleasesInventory,
    GithubToolsInventory, Inventory, InventoryError, InventoryLoadState, KernelInventory,
    ManagedReleaseItem, ManagedShellAccount, PythonInventory, ReleaseInstallKind, ShellInventory,
    UfwInventory, YaziInventory, INVENTORY_SCHEMA_VERSION,
};
use vm_init::modules::docker::docker_group_key;
use vm_init::modules::shell::shell_account_key;
use vm_init::state::{StateError, StateStore};

use common::MockSystem;

fn sample_account(name: &str, uid: u32, home: &str, shell: &str) -> TargetAccount {
    TargetAccount {
        name: name.to_string(),
        uid,
        gid: uid,
        home: PathBuf::from(home),
        shell: shell.to_string(),
    }
}

fn write_baseline(state_dir: &std::path::Path, key: &str, desired: &str) {
    let dir = state_dir.join("baselines");
    fs::create_dir_all(&dir).unwrap();
    let payload = json!({
        "schema_version": 1,
        "desired": desired,
        "observed": desired,
        "run_id": "legacy-run"
    });
    fs::write(
        dir.join(format!("{key}.json")),
        serde_json::to_vec(&payload).unwrap(),
    )
    .unwrap();
}

#[test]
fn save_and_load_roundtrip_enforces_0600_and_rejects_bad_schema() {
    let tmp = tempdir().unwrap();
    let state_dir = tmp.path().join("state");
    let state = StateStore::open(state_dir.join("state"));

    let mut inv = Inventory {
        schema_version: INVENTORY_SCHEMA_VERSION,
        apt: AptInventory {
            managed: true,
            installed_packages: BTreeSet::from(["ripgrep".to_string(), "fd-find".to_string()]),
            legacy_untracked: false,
        },
        ufw: UfwInventory {
            managed: true,
            installed_package: true,
        },
        fail2ban: Fail2banInventory {
            managed: true,
            installed_package: true,
        },
        kernel: KernelInventory {
            managed: true,
            mitigations_off_added: true,
        },
        dns: DnsInventory {
            managed: true,
            installed_dnsproxy: true,
            installed_dnsutils: true,
            installed_systemd_resolved: false,
            recovered: false,
        },
        docker: DockerInventory {
            managed: true,
            installed_packages: BTreeSet::from(["docker-ce".to_string()]),
            repo_managed: true,
            service_managed: true,
            group_users: BTreeSet::from(["alice".to_string()]),
        },
        python: PythonInventory {
            managed: true,
            tools: BTreeSet::from(["httpie".to_string()]),
        },
        github_tools: GithubToolsInventory {
            managed: true,
            gh_managed: true,
            gh_installed_package: true,
            act_managed: true,
            act_path: Some("/usr/local/bin/act".to_string()),
        },
        github_releases: GithubReleasesInventory {
            managed: true,
            items: BTreeMap::from([
                (
                    "somo".to_string(),
                    ManagedReleaseItem {
                        kind: ReleaseInstallKind::Deb {
                            package: "somo".to_string(),
                        },
                        source: "custom:somo".to_string(),
                    },
                ),
                (
                    "bat".to_string(),
                    ManagedReleaseItem {
                        kind: ReleaseInstallKind::Binary {
                            path: "/usr/local/bin/bat".to_string(),
                        },
                        source: "custom:bat".to_string(),
                    },
                ),
            ]),
        },
        yazi: YaziInventory {
            managed: true,
            installed_package: true,
            repo_managed: true,
        },
        shell: ShellInventory {
            managed: true,
            installed_packages: BTreeSet::from(["fish".to_string(), "direnv".to_string()]),
            accounts: BTreeMap::from([(
                "alice".to_string(),
                ManagedShellAccount {
                    uid: 1000,
                    home: "/home/alice".to_string(),
                    original_shell: Some("/bin/bash".to_string()),
                    managed_shell: "fish".to_string(),
                    managed_files: BTreeSet::from([
                        "/home/alice/.config/fish/conf.d/90-vm-init.fish".to_string(),
                    ]),
                    bashrc_hook: None,
                    fisher_installed: true,
                    tide_installed: true,
                },
            )]),
        },
    };

    inv.save(&state_dir).unwrap();

    let dir_mode = fs::metadata(&state_dir).unwrap().permissions().mode() & 0o777;
    assert_eq!(dir_mode, 0o700);
    let path = Inventory::path(&state_dir);
    assert_eq!(path, state_dir.join("inventory.json"));
    let file_mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(file_mode, 0o600);

    let loaded = Inventory::load_or_bootstrap(&state_dir, &state, None, &[], None).unwrap();
    assert_eq!(loaded, inv);
    assert_eq!(
        loaded.managed_modules(),
        ModuleId::ALL.into_iter().collect::<BTreeSet<_>>()
    );
    let load_state = InventoryLoadState::Loaded(loaded);
    assert!(matches!(load_state, InventoryLoadState::Loaded(_)));

    // Unsupported schema_version -> InvalidSchema(99)
    inv.schema_version = 99;
    fs::write(&path, serde_json::to_vec(&inv).unwrap()).unwrap();
    let err = Inventory::load_or_bootstrap(&state_dir, &state, None, &[], None).unwrap_err();
    assert!(matches!(err, InventoryError::InvalidSchema(99)));

    // Missing schema_version -> InvalidSchema(0)
    fs::write(&path, b"{}").unwrap();
    let err = Inventory::load_or_bootstrap(&state_dir, &state, None, &[], None).unwrap_err();
    assert!(matches!(err, InventoryError::InvalidSchema(0)));

    // Invalid JSON -> Json(_)
    fs::write(&path, b"{not-json").unwrap();
    let err = Inventory::load_or_bootstrap(&state_dir, &state, None, &[], None).unwrap_err();
    assert!(matches!(err, InventoryError::Json(_)));
}

#[test]
fn load_returns_permission_denied_when_inventory_unreadable() {
    // SAFETY: geteuid has no preconditions and never fails.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }

    let tmp = tempdir().unwrap();
    let state_dir = tmp.path().join("state");
    let state = StateStore::open(state_dir.join("state"));
    Inventory::default().save(&state_dir).unwrap();

    let path = Inventory::path(&state_dir);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();

    let err = Inventory::load_or_bootstrap(&state_dir, &state, None, &[], None).unwrap_err();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

    assert!(matches!(err, InventoryError::PermissionDenied(p) if p == path));
}

#[test]
fn legacy_bootstrap_populates_from_state_baselines_and_last_config_without_writing() {
    let tmp = tempdir().unwrap();
    let state_dir = tmp.path().join("state");
    let sys_root = tmp.path().join("sys");
    let state = StateStore::open(state_dir.join("state"));

    let alice = sample_account("alice", 1000, "/home/alice", "/bin/bash");
    let bob = sample_account("bob", 1001, "/home/bob", "/bin/bash");
    let passwd = vec![
        sample_account("root", 0, "/root", "/bin/bash"),
        alice.clone(),
        bob.clone(),
    ];

    let act_path = sys_root.join("usr/local/bin/act");
    fs::create_dir_all(act_path.parent().unwrap()).unwrap();
    fs::write(&act_path, b"#!/bin/sh\n").unwrap();

    let config_path = state_dir.join("runs/r1/config.json");
    fs::create_dir_all(config_path.parent().unwrap()).unwrap();
    let last_cfg = json!({
        "users": ["alice", "bob"],
        "python": { "enabled": true, "tools": ["httpie", "black"] },
        "github_tools": { "enabled": true, "gh": true, "act": true },
        "shell": { "enabled": true, "default_shell": "fish", "fisher": true, "tide": true }
    });
    fs::write(&config_path, serde_json::to_vec(&last_cfg).unwrap()).unwrap();

    state
        .set_many(&[
            ("module.apt.status", "ok"),
            ("module.docker.status", "ok"),
            ("module.fail2ban.status", "removed"),
            ("module.python.status", "ok"),
            ("module.github_tools.status", "ok"),
            ("module.yazi.status", "skipped"),
            ("github_release.somo", "v1.0.0"),
            ("github_release.systemd-manager-tui", "v0.5.0"),
            ("github_release.fresh", "v0.2.0"),
            ("github_release.bat", "v0.25.0"),
            ("github_release.mytool", "v1.2.3"),
            ("last.config", &config_path.to_string_lossy()),
        ])
        .unwrap();

    write_baseline(&state_dir, "ufw.configuration", "{}");
    write_baseline(&state_dir, "kernel.mitigations_off", "true");
    write_baseline(&state_dir, &docker_group_key(&alice), "present");

    let shell_desired = json!({
        "content": "deadbeef",
        "file": "/home/alice/.config/fish/conf.d/90-vm-init.fish",
        "home": "/home/alice",
        "hook": "",
        "shell": "/usr/bin/fish"
    });
    let alice_shell_key = shell_account_key(&alice.name, alice.uid, &alice.home);
    write_baseline(
        &state_dir,
        &alice_shell_key,
        &serde_json::to_string(&shell_desired).unwrap(),
    );

    fs::create_dir_all(state_dir.join("dns-original")).unwrap();

    // Mock dpkg-query for docker packages (docker-ce, docker-ce-cli installed) and pipx list
    let mock = MockSystem::new(&["pipx"]);
    mock.push_capture(0, "install ok installed", ""); // docker-ce
    mock.push_capture(0, "install ok installed", ""); // docker-ce-cli
    mock.push_capture(1, "", ""); // containerd.io
    mock.push_capture(1, "", ""); // docker-buildx-plugin
    mock.push_capture(1, "", ""); // docker-compose-plugin
    mock.push_capture(0, "httpie 3.2.2\n", ""); // pipx list --short

    let inv =
        Inventory::load_or_bootstrap(&state_dir, &state, Some(&mock), &passwd, Some(&sys_root))
            .unwrap();

    // Read-only bootstrap must NEVER create inventory.json
    assert!(!state_dir.join("inventory.json").exists());

    // apt
    assert!(inv.apt.managed);
    assert!(inv.apt.legacy_untracked);
    assert!(inv.apt.installed_packages.is_empty());

    // ufw
    assert!(inv.ufw.managed);
    assert!(!inv.ufw.installed_package);

    // fail2ban ("removed" status with no baseline -> not managed)
    assert!(!inv.fail2ban.managed);
    assert!(!inv.fail2ban.installed_package);

    // kernel
    assert!(inv.kernel.managed);
    assert!(inv.kernel.mitigations_off_added);

    // dns
    assert!(inv.dns.managed);
    assert!(inv.dns.installed_dnsproxy);

    // docker
    assert!(inv.docker.managed);
    assert!(inv.docker.repo_managed);
    assert!(inv.docker.service_managed);
    assert_eq!(
        inv.docker.installed_packages,
        BTreeSet::from(["docker-ce".to_string(), "docker-ce-cli".to_string()])
    );
    assert_eq!(
        inv.docker.group_users,
        BTreeSet::from(["alice".to_string()])
    );

    // python intersected with pipx list
    assert!(inv.python.managed);
    assert_eq!(inv.python.tools, BTreeSet::from(["httpie".to_string()]));

    // github_tools
    assert!(inv.github_tools.managed);
    assert!(inv.github_tools.gh_managed);
    assert!(inv.github_tools.gh_installed_package);
    assert!(inv.github_tools.act_managed);
    assert_eq!(
        inv.github_tools.act_path.as_deref(),
        Some("/usr/local/bin/act")
    );

    // github_releases
    assert!(inv.github_releases.managed);
    assert_eq!(
        inv.github_releases.items["somo"].kind,
        ReleaseInstallKind::Deb {
            package: "somo".to_string()
        }
    );
    assert_eq!(
        inv.github_releases.items["systemd-manager-tui"].kind,
        ReleaseInstallKind::Deb {
            package: "systemd-manager-tui".to_string()
        }
    );
    assert_eq!(
        inv.github_releases.items["fresh"].kind,
        ReleaseInstallKind::Deb {
            package: "fresh-editor".to_string()
        }
    );
    assert_eq!(
        inv.github_releases.items["bat"].kind,
        ReleaseInstallKind::Binary {
            path: "/usr/local/bin/bat".to_string()
        }
    );
    assert_eq!(
        inv.github_releases.items["mytool"].kind,
        ReleaseInstallKind::Binary {
            path: "/usr/local/bin/mytool".to_string()
        }
    );
    assert_eq!(inv.github_releases.items["mytool"].source, "generic");

    // yazi ("skipped" status with no baseline -> not managed)
    assert!(!inv.yazi.managed);

    // shell
    assert!(inv.shell.managed);
    assert!(inv.shell.installed_packages.is_empty());
    assert!(inv.shell.accounts.contains_key("alice"));
    let acct = &inv.shell.accounts["alice"];
    assert_eq!(acct.uid, 1000);
    assert_eq!(acct.home, "/home/alice");
    assert!(acct.original_shell.is_none());
    assert_eq!(acct.managed_shell, "fish");
    assert!(acct
        .managed_files
        .contains("/home/alice/.config/fish/conf.d/90-vm-init.fish"));
    assert!(acct.bashrc_hook.is_none());
    assert!(acct.fisher_installed);
    assert!(acct.tide_installed);
}

#[test]
fn actionable_removal_returns_false_when_only_protected_apt_packages_remain() {
    let mut inv = Inventory {
        apt: AptInventory {
            managed: true,
            installed_packages: BTreeSet::from(["fish".to_string()]),
            legacy_untracked: false,
        },
        ..Default::default()
    };

    let mut cfg = Config::default();
    cfg.apt.enabled = false;
    cfg.shell.enabled = true;

    let protected = BTreeSet::from(["fish".to_string()]);
    assert!(!inv.has_actionable_removal(ModuleId::Apt, &cfg, &protected));
    assert!(inv.has_actionable_removal(ModuleId::Apt, &cfg, &BTreeSet::new()));

    // Enabled module never has actionable whole-module removal
    cfg.apt.enabled = true;
    assert!(!inv.has_actionable_removal(ModuleId::Apt, &cfg, &BTreeSet::new()));
    cfg.apt.enabled = false;

    // Legacy untracked apt stays actionable until cleared
    inv.apt.legacy_untracked = true;
    assert!(inv.has_actionable_removal(ModuleId::Apt, &cfg, &protected));

    // Shell with only protected packages and no accounts returns false
    cfg.shell.enabled = false;
    inv.shell = ShellInventory {
        managed: true,
        installed_packages: BTreeSet::from(["direnv".to_string()]),
        accounts: BTreeMap::new(),
    };
    let protected_direnv = BTreeSet::from(["direnv".to_string()]);
    assert!(!inv.has_actionable_removal(ModuleId::Shell, &cfg, &protected_direnv));
    assert!(inv.has_actionable_removal(ModuleId::Shell, &cfg, &BTreeSet::new()));

    // Shell with a managed account is still actionable even if packages are protected
    inv.shell.accounts.insert(
        "alice".to_string(),
        ManagedShellAccount {
            uid: 1000,
            home: "/home/alice".to_string(),
            managed_shell: "fish".to_string(),
            ..Default::default()
        },
    );
    assert!(inv.has_actionable_removal(ModuleId::Shell, &cfg, &protected_direnv));

    // Partial item without managed=true is still reported managed
    let mut partial = Inventory::default();
    partial.python.tools.insert("httpie".to_string());
    assert!(partial.is_module_managed(ModuleId::Python));
    assert!(partial.has_actionable_removal(ModuleId::Python, &cfg, &BTreeSet::new()));
}

#[test]
fn actionable_removal_respects_protected_packages_across_all_modules() {
    let mut cfg = Config::default();
    cfg.apt.enabled = false;
    cfg.shell.enabled = false;
    cfg.yazi.enabled = false;
    cfg.github_tools.enabled = false;
    cfg.docker.enabled = false;
    cfg.github_releases.enabled = false;
    cfg.ufw.enabled = false;
    cfg.fail2ban.enabled = false;
    cfg.dns.enabled = false;

    let mut inv = Inventory {
        apt: AptInventory {
            managed: true,
            installed_packages: BTreeSet::from(["fish:amd64".to_string()]),
            legacy_untracked: false,
        },
        shell: ShellInventory {
            managed: true,
            installed_packages: BTreeSet::from(["fish:amd64".to_string()]),
            accounts: BTreeMap::new(),
        },
        yazi: YaziInventory {
            managed: true,
            installed_package: true,
            repo_managed: true,
        },
        github_tools: GithubToolsInventory {
            managed: true,
            gh_managed: true,
            gh_installed_package: true,
            act_managed: false,
            act_path: None,
        },
        docker: DockerInventory {
            managed: true,
            installed_packages: BTreeSet::from([
                "docker-ce".to_string(),
                "docker-ce-cli".to_string(),
            ]),
            repo_managed: true,
            service_managed: true,
            group_users: BTreeSet::from(["alice".to_string()]),
        },
        github_releases: GithubReleasesInventory {
            managed: true,
            items: BTreeMap::from([(
                "somo".to_string(),
                ManagedReleaseItem {
                    kind: ReleaseInstallKind::Deb {
                        package: "somo".to_string(),
                    },
                    source: "custom:somo".to_string(),
                },
            )]),
        },
        ufw: UfwInventory {
            managed: false,
            installed_package: true,
        },
        fail2ban: Fail2banInventory {
            managed: false,
            installed_package: true,
        },
        dns: DnsInventory {
            managed: false,
            installed_dnsproxy: false,
            installed_dnsutils: false,
            installed_systemd_resolved: true,
            recovered: true,
        },
        ..Default::default()
    };

    let protected = BTreeSet::from([
        "fish".to_string(),
        "yazi".to_string(),
        "gh".to_string(),
        "docker-ce".to_string(),
        "somo".to_string(),
        "ufw".to_string(),
        "fail2ban".to_string(),
        "dnsutils".to_string(),
    ]);

    for id in [
        ModuleId::Apt,
        ModuleId::Shell,
        ModuleId::Yazi,
        ModuleId::GithubTools,
        ModuleId::Docker,
        ModuleId::GithubReleases,
        ModuleId::Ufw,
        ModuleId::Fail2ban,
        ModuleId::Dns,
    ] {
        assert!(
            !inv.has_actionable_removal(id, &cfg, &protected),
            "{id:?} should not have actionable removal when only protected items remain"
        );
    }

    // Dns with only installed_systemd_resolved=true is non-actionable even with empty protected set.
    assert!(!inv.has_actionable_removal(ModuleId::Dns, &cfg, &BTreeSet::new()));
    inv.dns.installed_dnsutils = true;
    assert!(!inv.has_actionable_removal(ModuleId::Dns, &cfg, &protected));
    assert!(inv.has_actionable_removal(ModuleId::Dns, &cfg, &BTreeSet::new()));
    inv.dns.installed_dnsutils = false;
    inv.dns.installed_dnsproxy = true;
    assert!(inv.has_actionable_removal(ModuleId::Dns, &cfg, &protected));

    // Actionable again when unprotected or non-package resources remain.
    assert!(inv.has_actionable_removal(ModuleId::Apt, &cfg, &BTreeSet::new()));
    assert!(inv.has_actionable_removal(ModuleId::Shell, &cfg, &BTreeSet::new()));
    assert!(inv.has_actionable_removal(ModuleId::Yazi, &cfg, &BTreeSet::new()));
    assert!(inv.has_actionable_removal(ModuleId::Docker, &cfg, &BTreeSet::new()));
    inv.github_tools.act_managed = true;
    assert!(inv.has_actionable_removal(ModuleId::GithubTools, &cfg, &protected));
    inv.github_releases.items.insert(
        "bat".to_string(),
        ManagedReleaseItem {
            kind: ReleaseInstallKind::Binary {
                path: "/usr/local/bin/bat".to_string(),
            },
            source: "custom:bat".to_string(),
        },
    );
    assert!(inv.has_actionable_removal(ModuleId::GithubReleases, &cfg, &protected));
    inv.ufw.managed = true;
    assert!(inv.has_actionable_removal(ModuleId::Ufw, &cfg, &protected));
    inv.fail2ban.managed = true;
    assert!(inv.has_actionable_removal(ModuleId::Fail2ban, &cfg, &protected));
}

#[test]
fn state_store_remove_and_entries_with_prefix() {
    let tmp = tempdir().unwrap();
    let state_path = tmp.path().join("state/state");
    let store = StateStore::open(state_path.clone());

    // Removing from missing file is a no-op and does not create it
    store.remove("github_release.bat").unwrap();
    assert!(!state_path.exists());

    store
        .set_many(&[
            ("github_release.somo", "v2"),
            ("github_release.bat", "v1"),
            ("module.apt.status", "ok"),
        ])
        .unwrap();

    let entries = store.entries_with_prefix("github_release.");
    assert_eq!(
        entries,
        vec![
            ("github_release.bat".to_string(), "v1".to_string()),
            ("github_release.somo".to_string(), "v2".to_string()),
        ]
    );

    store.remove("github_release.bat").unwrap();
    assert_eq!(store.get("github_release.bat"), None);
    assert_eq!(store.get("github_release.somo").as_deref(), Some("v2"));
    assert_eq!(store.get("module.apt.status").as_deref(), Some("ok"));
    assert_eq!(
        store.entries_with_prefix("github_release."),
        vec![("github_release.somo".to_string(), "v2".to_string())]
    );

    assert!(matches!(
        store.remove("bad key"),
        Err(StateError::InvalidEntry(_))
    ));
}
