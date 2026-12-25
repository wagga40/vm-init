use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::config::accounts::TargetAccount;
use crate::config::{Config, ModuleId};
use crate::layout::write_atomic_file;
use crate::modules::apt_is_installed;
use crate::modules::docker::{docker_group_key, DOCKER_PACKAGES};
use crate::modules::shell::shell_account_key;
use crate::reconcile::Baseline;
use crate::runtime::CommandRunner;
use crate::state::StateStore;

pub const INVENTORY_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Error)]
pub enum InventoryError {
    #[error("Permission denied reading inventory at {0}")]
    PermissionDenied(PathBuf),
    #[error("Unsupported inventory schema_version: {0} (expected {INVENTORY_SCHEMA_VERSION})")]
    InvalidSchema(u32),
    #[error("Invalid inventory JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

#[allow(clippy::large_enum_variant)] // Preserves the spec/brief `Loaded(Inventory)` API for downstream tasks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InventoryLoadState {
    Loaded(Inventory),
    Unreadable(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Inventory {
    #[serde(default)]
    pub schema_version: u32,
    #[serde(default)]
    pub apt: AptInventory,
    #[serde(default)]
    pub ufw: UfwInventory,
    #[serde(default)]
    pub fail2ban: Fail2banInventory,
    #[serde(default)]
    pub kernel: KernelInventory,
    #[serde(default)]
    pub dns: DnsInventory,
    #[serde(default)]
    pub docker: DockerInventory,
    #[serde(default)]
    pub python: PythonInventory,
    #[serde(default)]
    pub github_tools: GithubToolsInventory,
    #[serde(default)]
    pub github_releases: GithubReleasesInventory,
    #[serde(default)]
    pub yazi: YaziInventory,
    #[serde(default)]
    pub shell: ShellInventory,
}

impl Default for Inventory {
    fn default() -> Self {
        Self {
            schema_version: INVENTORY_SCHEMA_VERSION,
            apt: AptInventory::default(),
            ufw: UfwInventory::default(),
            fail2ban: Fail2banInventory::default(),
            kernel: KernelInventory::default(),
            dns: DnsInventory::default(),
            docker: DockerInventory::default(),
            python: PythonInventory::default(),
            github_tools: GithubToolsInventory::default(),
            github_releases: GithubReleasesInventory::default(),
            yazi: YaziInventory::default(),
            shell: ShellInventory::default(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AptInventory {
    pub managed: bool,
    pub installed_packages: BTreeSet<String>,
    pub legacy_untracked: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UfwInventory {
    pub managed: bool,
    pub installed_package: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Fail2banInventory {
    pub managed: bool,
    pub installed_package: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct KernelInventory {
    pub managed: bool,
    pub mitigations_off_added: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DnsInventory {
    pub managed: bool,
    pub installed_dnsproxy: bool,
    pub installed_dnsutils: bool,
    pub installed_systemd_resolved: bool,
    pub recovered: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DockerInventory {
    pub managed: bool,
    pub installed_packages: BTreeSet<String>,
    pub repo_managed: bool,
    pub service_managed: bool,
    pub group_users: BTreeSet<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PythonInventory {
    pub managed: bool,
    pub tools: BTreeSet<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GithubToolsInventory {
    pub managed: bool,
    pub gh_managed: bool,
    pub gh_installed_package: bool,
    pub act_managed: bool,
    pub act_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReleaseInstallKind {
    Binary { path: String },
    Deb { package: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedReleaseItem {
    pub kind: ReleaseInstallKind,
    #[serde(default)]
    pub source: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GithubReleasesInventory {
    pub managed: bool,
    pub items: BTreeMap<String, ManagedReleaseItem>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct YaziInventory {
    pub managed: bool,
    pub installed_package: bool,
    pub repo_managed: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ShellInventory {
    pub managed: bool,
    pub installed_packages: BTreeSet<String>,
    pub accounts: BTreeMap<String, ManagedShellAccount>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ManagedShellAccount {
    pub uid: u32,
    pub home: String,
    pub original_shell: Option<String>,
    pub managed_shell: String,
    pub managed_files: BTreeSet<String>,
    pub bashrc_hook: Option<String>,
    pub fisher_installed: bool,
    pub tide_installed: bool,
}

impl Inventory {
    pub fn path(state_dir: &Path) -> PathBuf {
        state_dir.join("inventory.json")
    }

    pub fn load_or_bootstrap(
        state_dir: &Path,
        state: &StateStore,
        runner: Option<&dyn CommandRunner>,
        passwd_entries: &[TargetAccount],
        system_root: Option<&Path>,
    ) -> Result<Inventory, InventoryError> {
        let path = Self::path(state_dir);
        match fs::read_to_string(&path) {
            Ok(raw) => {
                let inv: Inventory = serde_json::from_str(&raw)?;
                if inv.schema_version != INVENTORY_SCHEMA_VERSION {
                    return Err(InventoryError::InvalidSchema(inv.schema_version));
                }
                Ok(inv)
            }
            Err(err) if err.kind() == ErrorKind::PermissionDenied => {
                Err(InventoryError::PermissionDenied(path))
            }
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(bootstrap_legacy(
                state_dir,
                state,
                runner,
                passwd_entries,
                system_root,
            )),
            Err(source) => Err(InventoryError::Io { path, source }),
        }
    }

    pub fn save(&self, state_dir: &Path) -> Result<(), InventoryError> {
        if !state_dir.exists() {
            fs::create_dir_all(state_dir).map_err(|source| InventoryError::Io {
                path: state_dir.to_path_buf(),
                source,
            })?;
            fs::set_permissions(state_dir, fs::Permissions::from_mode(0o700)).map_err(
                |source| InventoryError::Io {
                    path: state_dir.to_path_buf(),
                    source,
                },
            )?;
        }

        let mut encoded = serde_json::to_vec_pretty(self)?;
        encoded.push(b'\n');

        let path = Self::path(state_dir);
        write_atomic_file(&path, &encoded, 0o600)
            .map_err(|source| InventoryError::Io { path, source })
    }

    pub fn is_module_managed(&self, id: ModuleId) -> bool {
        match id {
            ModuleId::Apt => {
                self.apt.managed
                    || !self.apt.installed_packages.is_empty()
                    || self.apt.legacy_untracked
            }
            ModuleId::Ufw => self.ufw.managed || self.ufw.installed_package,
            ModuleId::Fail2ban => self.fail2ban.managed || self.fail2ban.installed_package,
            ModuleId::Kernel => self.kernel.managed || self.kernel.mitigations_off_added,
            ModuleId::Dns => {
                self.dns.managed
                    || self.dns.installed_dnsproxy
                    || self.dns.installed_dnsutils
                    || self.dns.installed_systemd_resolved
            }
            ModuleId::Docker => {
                self.docker.managed
                    || !self.docker.installed_packages.is_empty()
                    || self.docker.repo_managed
                    || self.docker.service_managed
                    || !self.docker.group_users.is_empty()
            }
            ModuleId::Python => self.python.managed || !self.python.tools.is_empty(),
            ModuleId::GithubTools => {
                self.github_tools.managed
                    || self.github_tools.gh_managed
                    || self.github_tools.gh_installed_package
                    || self.github_tools.act_managed
                    || self.github_tools.act_path.is_some()
            }
            ModuleId::GithubReleases => {
                self.github_releases.managed || !self.github_releases.items.is_empty()
            }
            ModuleId::Yazi => {
                self.yazi.managed || self.yazi.installed_package || self.yazi.repo_managed
            }
            ModuleId::Shell => {
                self.shell.managed
                    || !self.shell.installed_packages.is_empty()
                    || !self.shell.accounts.is_empty()
            }
        }
    }

    pub fn has_actionable_removal(
        &self,
        id: ModuleId,
        config: &Config,
        protected: &BTreeSet<String>,
    ) -> bool {
        if config.is_enabled(id) || !self.is_module_managed(id) {
            return false;
        }
        match id {
            ModuleId::Apt => {
                self.apt.legacy_untracked
                    || self
                        .apt
                        .installed_packages
                        .iter()
                        .any(|pkg| !crate::modules::is_pkg_protected(pkg, protected))
            }
            ModuleId::Shell => {
                !self.shell.accounts.is_empty()
                    || self
                        .shell
                        .installed_packages
                        .iter()
                        .any(|pkg| !crate::modules::is_pkg_protected(pkg, protected))
            }
            ModuleId::Yazi => {
                !(self.yazi.installed_package
                    && crate::modules::is_pkg_protected("yazi", protected))
            }
            ModuleId::GithubTools => {
                self.github_tools.act_managed
                    || (self.github_tools.gh_managed
                        && !(self.github_tools.gh_installed_package
                            && crate::modules::is_pkg_protected("gh", protected)))
            }
            ModuleId::Docker => {
                !(!self.docker.installed_packages.is_empty()
                    && self
                        .docker
                        .installed_packages
                        .iter()
                        .any(|pkg| crate::modules::is_pkg_protected(pkg, protected)))
            }
            ModuleId::GithubReleases => self.github_releases.items.values().any(|item| match &item
                .kind
            {
                ReleaseInstallKind::Binary { .. } => true,
                ReleaseInstallKind::Deb { package } => {
                    !crate::modules::is_pkg_protected(package, protected)
                }
            }),
            ModuleId::Ufw => {
                self.ufw.managed
                    || (self.ufw.installed_package
                        && !crate::modules::is_pkg_protected("ufw", protected))
            }
            ModuleId::Fail2ban => {
                self.fail2ban.managed
                    || (self.fail2ban.installed_package
                        && !crate::modules::is_pkg_protected("fail2ban", protected))
            }
            ModuleId::Dns => {
                self.dns.managed
                    || self.dns.installed_dnsproxy
                    || (self.dns.installed_dnsutils
                        && !crate::modules::is_pkg_protected("dnsutils", protected))
            }
            ModuleId::Kernel | ModuleId::Python => true,
        }
    }

    pub fn managed_modules(&self) -> BTreeSet<ModuleId> {
        ModuleId::ALL
            .into_iter()
            .filter(|&id| self.is_module_managed(id))
            .collect()
    }
}

fn bootstrap_legacy(
    state_dir: &Path,
    state: &StateStore,
    runner: Option<&dyn CommandRunner>,
    passwd_entries: &[TargetAccount],
    system_root: Option<&Path>,
) -> Inventory {
    let mut inv = Inventory::default();
    let baselines_dir = state_dir.join("baselines");
    let last_cfg = load_last_config(state);

    if module_status_present(state, ModuleId::Apt) {
        inv.apt.managed = true;
        inv.apt.installed_packages.clear();
        inv.apt.legacy_untracked = true;
    }

    if baseline_exists(&baselines_dir, "ufw.configuration")
        || module_status_present(state, ModuleId::Ufw)
    {
        inv.ufw.managed = true;
        inv.ufw.installed_package = false;
    }

    if baseline_exists(&baselines_dir, "fail2ban.configuration")
        || module_status_present(state, ModuleId::Fail2ban)
    {
        inv.fail2ban.managed = true;
        inv.fail2ban.installed_package = true;
    }

    if baseline_exists(&baselines_dir, "kernel.mitigations_off")
        || module_status_present(state, ModuleId::Kernel)
    {
        inv.kernel.managed = true;
        inv.kernel.mitigations_off_added =
            load_baseline_desired(&baselines_dir, "kernel.mitigations_off").as_deref()
                == Some("true");
    }

    if baseline_exists(&baselines_dir, "dns.configuration")
        || state_dir.join("dns-original").is_dir()
        || module_status_present(state, ModuleId::Dns)
    {
        inv.dns.managed = true;
        inv.dns.installed_dnsproxy = true;
    }

    let has_docker_group = has_baseline_with_prefix(&baselines_dir, "docker.group.");
    if baseline_exists(&baselines_dir, "docker.repository")
        || baseline_exists(&baselines_dir, "docker.service.docker")
        || has_docker_group
        || module_status_present(state, ModuleId::Docker)
    {
        inv.docker.managed = true;
        inv.docker.repo_managed = true;
        inv.docker.service_managed = true;
        inv.docker.installed_packages = bootstrap_docker_packages(runner);
        let mut group_users: BTreeSet<String> = passwd_entries
            .iter()
            .filter(|acct| acct.name != "root")
            .filter(|acct| baseline_exists(&baselines_dir, &docker_group_key(acct)))
            .map(|acct| acct.name.clone())
            .collect();
        if group_users.is_empty() {
            if let Some(cfg) = last_cfg.as_ref() {
                for user in &cfg.users {
                    if !user.is_empty() && user != "root" {
                        group_users.insert(user.clone());
                    }
                }
            }
        }
        inv.docker.group_users = group_users;
    }

    if module_status_present(state, ModuleId::Python) {
        inv.python.managed = true;
        if let Some(cfg) = last_cfg.as_ref() {
            let configured: BTreeSet<String> = cfg
                .python
                .tools
                .iter()
                .filter(|t| !t.is_empty())
                .cloned()
                .collect();
            inv.python.tools = match installed_pipx_tools(runner) {
                Some(installed) => configured.intersection(&installed).cloned().collect(),
                None => configured,
            };
        }
    }

    let has_gh_repo = baseline_exists(&baselines_dir, "github_tools.repository");
    if has_gh_repo || module_status_present(state, ModuleId::GithubTools) {
        inv.github_tools.managed = true;
        let gh_managed = has_gh_repo || last_cfg.as_ref().is_some_and(|c| c.github_tools.gh);
        inv.github_tools.gh_managed = gh_managed;
        inv.github_tools.gh_installed_package = gh_managed;

        let act_cfg = last_cfg.as_ref().is_some_and(|c| c.github_tools.act);
        if act_cfg && system_path(system_root, "/usr/local/bin/act").exists() {
            inv.github_tools.act_managed = true;
            inv.github_tools.act_path = Some("/usr/local/bin/act".to_string());
        }
    }

    let release_entries = state.entries_with_prefix("github_release.");
    if !release_entries.is_empty() || module_status_present(state, ModuleId::GithubReleases) {
        inv.github_releases.managed = true;
        for (full_key, _version) in release_entries {
            let Some(binary) = full_key.strip_prefix("github_release.") else {
                continue;
            };
            if binary.is_empty() {
                continue;
            }
            let item = legacy_release_item(binary, last_cfg.as_ref());
            inv.github_releases.items.insert(binary.to_string(), item);
        }
    }

    if baseline_exists(&baselines_dir, "yazi.repository")
        || module_status_present(state, ModuleId::Yazi)
    {
        inv.yazi.managed = true;
        inv.yazi.installed_package = true;
        inv.yazi.repo_managed = true;
    }

    let has_shell_account = has_baseline_with_prefix(&baselines_dir, "shell.account.");
    if has_shell_account || module_status_present(state, ModuleId::Shell) {
        inv.shell.managed = true;
        let cfg_shell = last_cfg.as_ref().map(|c| &c.shell);
        for acct in passwd_entries {
            let key = shell_account_key(&acct.name, acct.uid, &acct.home);
            let Some(desired_raw) = load_baseline_desired(&baselines_dir, &key) else {
                continue;
            };
            let Ok(spec) = serde_json::from_str::<serde_json::Value>(&desired_raw) else {
                continue;
            };
            let file = spec
                .get("file")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let hook = spec
                .get("hook")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let shell_path = spec
                .get("shell")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let managed_shell = if file.ends_with(".fish") || shell_path.ends_with("/fish") {
                "fish".to_string()
            } else if file.ends_with("bash.sh") || shell_path.ends_with("/bash") {
                "bash".to_string()
            } else {
                cfg_shell
                    .map(|s| s.default_shell.clone())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "fish".to_string())
            };
            let mut managed_files = BTreeSet::new();
            if !file.is_empty() {
                managed_files.insert(file.to_string());
            }
            let bashrc_hook = (!hook.is_empty()).then(|| hook.to_string());
            let is_fish = managed_shell == "fish";
            inv.shell.accounts.insert(
                acct.name.clone(),
                ManagedShellAccount {
                    uid: acct.uid,
                    home: acct.home.to_string_lossy().into_owned(),
                    original_shell: None,
                    managed_shell,
                    managed_files,
                    bashrc_hook,
                    fisher_installed: is_fish && cfg_shell.is_some_and(|s| s.fisher),
                    tide_installed: is_fish && cfg_shell.is_some_and(|s| s.tide),
                },
            );
        }
    }

    inv
}

fn bootstrap_docker_packages(runner: Option<&dyn CommandRunner>) -> BTreeSet<String> {
    let all = || {
        DOCKER_PACKAGES
            .iter()
            .map(|&p| p.to_string())
            .collect::<BTreeSet<_>>()
    };
    let Some(r) = runner else {
        return all();
    };
    let mut any_ok = false;
    let mut found = BTreeSet::new();
    for pkg in DOCKER_PACKAGES {
        if let Ok(installed) = apt_is_installed(r, pkg) {
            any_ok = true;
            if installed {
                found.insert(pkg.to_string());
            }
        }
    }
    if any_ok {
        found
    } else {
        all()
    }
}

fn installed_pipx_tools(runner: Option<&dyn CommandRunner>) -> Option<BTreeSet<String>> {
    let r = runner?;
    if !r.is_installed("pipx") {
        return None;
    }
    let out = r
        .probe(
            "env",
            &[
                "PIPX_HOME=/opt/pipx",
                "PIPX_BIN_DIR=/usr/local/bin",
                "pipx",
                "list",
                "--short",
            ],
        )
        .ok()?;
    if !out.success() {
        return None;
    }
    let tools = out
        .stdout
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|name| !name.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    Some(tools)
}

fn legacy_release_item(binary: &str, last_cfg: Option<&Config>) -> ManagedReleaseItem {
    let is_generic = last_cfg.is_some_and(|cfg| {
        cfg.github_releases
            .generic
            .iter()
            .any(|entry| entry.binary == binary)
    });
    let (kind, default_source) = match binary {
        "somo" => (
            ReleaseInstallKind::Deb {
                package: "somo".to_string(),
            },
            "custom:somo",
        ),
        "systemd-manager-tui" => (
            ReleaseInstallKind::Deb {
                package: "systemd-manager-tui".to_string(),
            },
            "custom:systemd_manager_tui",
        ),
        "fresh" => (
            ReleaseInstallKind::Deb {
                package: "fresh-editor".to_string(),
            },
            "custom:fresh",
        ),
        "bandwhich" => (
            ReleaseInstallKind::Binary {
                path: "/usr/local/bin/bandwhich".to_string(),
            },
            "custom:bandwhich",
        ),
        "vortix" => (
            ReleaseInstallKind::Binary {
                path: "/usr/local/bin/vortix".to_string(),
            },
            "custom:vortix",
        ),
        "bat" => (
            ReleaseInstallKind::Binary {
                path: "/usr/local/bin/bat".to_string(),
            },
            "custom:bat",
        ),
        other => (
            ReleaseInstallKind::Binary {
                path: format!("/usr/local/bin/{other}"),
            },
            "generic",
        ),
    };
    let source = if is_generic {
        "generic".to_string()
    } else {
        default_source.to_string()
    };
    ManagedReleaseItem { kind, source }
}

fn module_status_present(state: &StateStore, id: ModuleId) -> bool {
    state
        .get(&format!("module.{}.status", id.as_str()))
        .is_some_and(|status| status != "skipped" && status != "removed")
}

fn baseline_exists(baselines_dir: &Path, key: &str) -> bool {
    baselines_dir.join(format!("{key}.json")).is_file()
}

fn has_baseline_with_prefix(baselines_dir: &Path, prefix: &str) -> bool {
    let Ok(entries) = fs::read_dir(baselines_dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with(prefix) && name_str.ends_with(".json") && entry.path().is_file() {
            return true;
        }
    }
    false
}

fn load_baseline_desired(baselines_dir: &Path, key: &str) -> Option<String> {
    let raw = fs::read_to_string(baselines_dir.join(format!("{key}.json"))).ok()?;
    let baseline: Baseline = serde_json::from_str(&raw).ok()?;
    if baseline.schema_version != 1 {
        return None;
    }
    Some(baseline.desired)
}

fn load_last_config(state: &StateStore) -> Option<Config> {
    let path = state.get("last.config")?;
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str::<Config>(&raw)
        .ok()
        .or_else(|| crate::config::load_and_validate(&raw).ok())
}

fn system_path(system_root: Option<&Path>, abs_path: &str) -> PathBuf {
    match system_root {
        Some(root) => root.join(abs_path.trim_start_matches('/')),
        None => PathBuf::from(abs_path),
    }
}
