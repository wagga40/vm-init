pub mod accounts;
pub mod editor;

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize};
use thiserror::Error;

pub const VALID_THEMES: [&str; 4] = ["midnight", "catppuccin", "nord", "ansi"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModuleId {
    Apt,
    Ufw,
    Fail2ban,
    Kernel,
    Dns,
    Docker,
    Python,
    GithubTools,
    GithubReleases,
    Yazi,
    Shell,
}

impl ModuleId {
    pub const ALL: [ModuleId; 11] = [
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
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ModuleId::Apt => "apt",
            ModuleId::Ufw => "ufw",
            ModuleId::Fail2ban => "fail2ban",
            ModuleId::Kernel => "kernel",
            ModuleId::Dns => "dns",
            ModuleId::Docker => "docker",
            ModuleId::Python => "python",
            ModuleId::GithubTools => "github_tools",
            ModuleId::GithubReleases => "github_releases",
            ModuleId::Yazi => "yazi",
            ModuleId::Shell => "shell",
        }
    }
}

impl fmt::Display for ModuleId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ModuleId {
    type Err = ConfigError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "apt" => Ok(ModuleId::Apt),
            "ufw" => Ok(ModuleId::Ufw),
            "fail2ban" => Ok(ModuleId::Fail2ban),
            "kernel" => Ok(ModuleId::Kernel),
            "dns" => Ok(ModuleId::Dns),
            "docker" => Ok(ModuleId::Docker),
            "python" => Ok(ModuleId::Python),
            "github_tools" => Ok(ModuleId::GithubTools),
            "github_releases" => Ok(ModuleId::GithubReleases),
            "yazi" => Ok(ModuleId::Yazi),
            "shell" => Ok(ModuleId::Shell),
            _ => Err(ConfigError::Validation(vec![format!(
                "Unknown module: '{s}'"
            )])),
        }
    }
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("Config is not valid YAML: {0}")]
    Parse(String),
    #[error("{}", .0.join("\n"))]
    Validation(Vec<String>),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Account(String),
}

fn default_true() -> bool {
    true
}

fn default_incoming() -> String {
    "deny".to_string()
}

fn default_outgoing() -> String {
    "allow".to_string()
}

fn default_fail2ban_backend() -> String {
    "systemd".to_string()
}

fn default_fail2ban_bantime() -> String {
    "1h".to_string()
}

fn default_fail2ban_findtime() -> String {
    "10m".to_string()
}

fn default_fail2ban_maxretry() -> u32 {
    5
}

fn default_fail2ban_banaction() -> String {
    "auto".to_string()
}

fn default_fail2ban_ignoreip() -> Vec<String> {
    vec!["127.0.0.1/8".to_string(), "::1".to_string()]
}

fn default_dns_server() -> String {
    "https://base.dns.mullvad.net/dns-query".to_string()
}

fn default_dns_listen_address() -> String {
    "127.0.0.1".to_string()
}

fn default_dns_listen_port() -> u16 {
    5353
}

fn default_dns_bootstrap() -> Vec<String> {
    vec!["9.9.9.9".to_string(), "149.112.112.112".to_string()]
}

fn default_shell_name() -> String {
    "fish".to_string()
}

fn deserialize_string_or_number<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    value_to_rule_string(&value).map_err(serde::de::Error::custom)
}

fn deserialize_string_or_number_vec<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let values = Vec::<serde_json::Value>::deserialize(deserializer)?;
    values
        .iter()
        .map(|v| value_to_rule_string(v).map_err(serde::de::Error::custom))
        .collect()
}

fn value_to_rule_string(value: &serde_json::Value) -> Result<String, String> {
    match value {
        serde_json::Value::String(s) => Ok(s.clone()),
        serde_json::Value::Number(n) => Ok(n.to_string()),
        _ => Err("expected string or number".to_string()),
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiConfig {
    #[serde(default)]
    pub theme: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AptConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub packages: BTreeMap<String, Vec<String>>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UfwDefaults {
    #[serde(default = "default_incoming")]
    pub incoming: String,
    #[serde(default = "default_outgoing")]
    pub outgoing: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl Default for UfwDefaults {
    fn default() -> Self {
        Self {
            incoming: default_incoming(),
            outgoing: default_outgoing(),
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UfwConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub ipv6: bool,
    #[serde(default)]
    pub defaults: UfwDefaults,
    #[serde(default, deserialize_with = "deserialize_string_or_number_vec")]
    pub allow: Vec<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl Default for UfwConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            ipv6: true,
            defaults: UfwDefaults::default(),
            allow: Vec::new(),
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fail2banJailConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fail2banConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_fail2ban_backend")]
    pub backend: String,
    #[serde(
        default = "default_fail2ban_bantime",
        deserialize_with = "deserialize_string_or_number"
    )]
    pub bantime: String,
    #[serde(
        default = "default_fail2ban_findtime",
        deserialize_with = "deserialize_string_or_number"
    )]
    pub findtime: String,
    #[serde(default = "default_fail2ban_maxretry")]
    pub maxretry: u32,
    #[serde(default = "default_fail2ban_banaction")]
    pub banaction: String,
    #[serde(default = "default_fail2ban_ignoreip")]
    pub ignoreip: Vec<String>,
    #[serde(default)]
    pub jails: BTreeMap<String, Fail2banJailConfig>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl Default for Fail2banConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            backend: default_fail2ban_backend(),
            bantime: default_fail2ban_bantime(),
            findtime: default_fail2ban_findtime(),
            maxretry: default_fail2ban_maxretry(),
            banaction: default_fail2ban_banaction(),
            ignoreip: default_fail2ban_ignoreip(),
            jails: BTreeMap::new(),
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DnsConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_dns_server")]
    pub server: String,
    #[serde(default = "default_dns_listen_address")]
    pub listen_address: String,
    #[serde(default = "default_dns_listen_port")]
    pub listen_port: u16,
    #[serde(default = "default_dns_bootstrap")]
    pub bootstrap: Vec<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl Default for DnsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            server: default_dns_server(),
            listen_address: default_dns_listen_address(),
            listen_port: default_dns_listen_port(),
            bootstrap: default_dns_bootstrap(),
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KernelConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub mitigations_off: bool,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DockerConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PythonConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GithubToolsConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub gh: bool,
    #[serde(default = "default_true")]
    pub act: bool,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl Default for GithubToolsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            gh: true,
            act: true,
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GenericRelease {
    pub repo: String,
    pub asset_pattern: String,
    pub binary: String,
    #[serde(default)]
    pub arch_map: BTreeMap<String, String>,
    #[serde(default)]
    pub forge_url: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GithubReleasesConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub generic: Vec<GenericRelease>,
    #[serde(default)]
    pub custom: BTreeMap<String, bool>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct YaziConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_shell_name")]
    pub default_shell: String,
    #[serde(default)]
    pub fisher: bool,
    #[serde(default)]
    pub tide: bool,
    #[serde(default)]
    pub zoxide: bool,
    #[serde(default)]
    pub aliases: BTreeMap<String, String>,
    #[serde(default)]
    pub direnv: bool,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl Default for ShellConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            default_shell: default_shell_name(),
            fisher: false,
            tide: false,
            zoxide: false,
            aliases: BTreeMap::new(),
            direnv: false,
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub users: Vec<String>,
    #[serde(default)]
    pub ui: UiConfig,
    #[serde(default)]
    pub apt: AptConfig,
    #[serde(default)]
    pub ufw: UfwConfig,
    #[serde(default)]
    pub fail2ban: Fail2banConfig,
    #[serde(default)]
    pub dns: DnsConfig,
    #[serde(default)]
    pub kernel: KernelConfig,
    #[serde(default)]
    pub docker: DockerConfig,
    #[serde(default)]
    pub python: PythonConfig,
    #[serde(default)]
    pub github_tools: GithubToolsConfig,
    #[serde(default)]
    pub github_releases: GithubReleasesConfig,
    #[serde(default)]
    pub yazi: YaziConfig,
    #[serde(default)]
    pub shell: ShellConfig,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl Config {
    pub fn is_enabled(&self, module: ModuleId) -> bool {
        match module {
            ModuleId::Apt => self.apt.enabled,
            ModuleId::Ufw => self.ufw.enabled,
            ModuleId::Fail2ban => self.fail2ban.enabled,
            ModuleId::Kernel => self.kernel.enabled,
            ModuleId::Dns => self.dns.enabled,
            ModuleId::Docker => self.docker.enabled,
            ModuleId::Python => self.python.enabled,
            ModuleId::GithubTools => self.github_tools.enabled,
            ModuleId::GithubReleases => self.github_releases.enabled,
            ModuleId::Yazi => self.yazi.enabled,
            ModuleId::Shell => self.shell.enabled,
        }
    }

    pub fn set_enabled(&mut self, module: ModuleId, enabled: bool) {
        match module {
            ModuleId::Apt => self.apt.enabled = enabled,
            ModuleId::Ufw => self.ufw.enabled = enabled,
            ModuleId::Fail2ban => self.fail2ban.enabled = enabled,
            ModuleId::Kernel => self.kernel.enabled = enabled,
            ModuleId::Dns => self.dns.enabled = enabled,
            ModuleId::Docker => self.docker.enabled = enabled,
            ModuleId::Python => self.python.enabled = enabled,
            ModuleId::GithubTools => self.github_tools.enabled = enabled,
            ModuleId::GithubReleases => self.github_releases.enabled = enabled,
            ModuleId::Yazi => self.yazi.enabled = enabled,
            ModuleId::Shell => self.shell.enabled = enabled,
        }
    }

    pub fn canonical_json(&self) -> Result<serde_json::Value, ConfigError> {
        serde_json::to_value(self).map_err(|err| ConfigError::Parse(err.to_string()))
    }
}

pub fn default_yaml() -> &'static str {
    include_str!("../../vm-init.yml")
}

pub fn validate_forge_url(url: &str) -> Result<(), String> {
    if url.is_empty()
        || url
            .chars()
            .any(|c| c.is_whitespace() || c.is_ascii_control())
    {
        return Err("forge_url must be a valid http:// or https:// URL".to_string());
    }
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .ok_or_else(|| "forge_url must start with https:// or http://".to_string())?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    if host_port.is_empty() {
        return Err("forge_url must include a host".to_string());
    }
    let (host, port) = if let Some(after_bracket) = host_port.strip_prefix('[') {
        let Some((ipv6_host, tail)) = after_bracket.split_once(']') else {
            return Err("forge_url has malformed IPv6 host".to_string());
        };
        let port = if tail.is_empty() {
            None
        } else if let Some(p) = tail.strip_prefix(':') {
            Some(p)
        } else {
            return Err("forge_url has invalid port".to_string());
        };
        (ipv6_host, port)
    } else if let Some((h, p)) = host_port.split_once(':') {
        (h, Some(p))
    } else {
        (host_port, None)
    };
    if host.is_empty() {
        return Err("forge_url must include a host".to_string());
    }
    if let Some(port_str) = port {
        let parsed: u16 = port_str
            .parse()
            .map_err(|_| "forge_url has invalid port".to_string())?;
        if parsed == 0 {
            return Err("forge_url port must be between 1 and 65535".to_string());
        }
    }
    Ok(())
}

pub fn load_and_validate(yaml: &str) -> Result<Config, ConfigError> {
    let docs: Vec<serde_yaml_ng::Value> = serde_yaml_ng::Deserializer::from_str(yaml)
        .map(serde_yaml_ng::Value::deserialize)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| ConfigError::Parse(err.to_string()))?;

    if docs.len() != 1 {
        return Err(ConfigError::Parse("expected one YAML mapping".to_string()));
    }
    let Some(root_doc) = docs.into_iter().next() else {
        return Err(ConfigError::Parse("expected one YAML mapping".to_string()));
    };
    if !matches!(root_doc, serde_yaml_ng::Value::Mapping(_)) {
        return Err(ConfigError::Parse("expected one YAML mapping".to_string()));
    }

    let mut json = yaml_to_json(root_doc)?;
    let errors = validate_json(&json);
    if !errors.is_empty() {
        return Err(ConfigError::Validation(errors));
    }

    strip_null_objects(&mut json);
    serde_json::from_value(json).map_err(|err| ConfigError::Parse(err.to_string()))
}

fn yaml_to_json(value: serde_yaml_ng::Value) -> Result<serde_json::Value, ConfigError> {
    match value {
        serde_yaml_ng::Value::Null => Ok(serde_json::Value::Null),
        serde_yaml_ng::Value::Bool(b) => Ok(serde_json::Value::Bool(b)),
        serde_yaml_ng::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(serde_json::Value::from(i))
            } else if let Some(u) = n.as_u64() {
                Ok(serde_json::Value::from(u))
            } else if let Some(f) = n.as_f64() {
                serde_json::Number::from_f64(f)
                    .map(serde_json::Value::Number)
                    .ok_or_else(|| ConfigError::Parse("non-finite YAML number".to_string()))
            } else {
                Err(ConfigError::Parse("unsupported YAML number".to_string()))
            }
        }
        serde_yaml_ng::Value::String(s) => Ok(serde_json::Value::String(s)),
        serde_yaml_ng::Value::Sequence(items) => items
            .into_iter()
            .map(yaml_to_json)
            .collect::<Result<Vec<_>, _>>()
            .map(serde_json::Value::Array),
        serde_yaml_ng::Value::Mapping(map) => {
            let mut obj = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                let key = match k {
                    serde_yaml_ng::Value::String(s) => s,
                    _ => {
                        return Err(ConfigError::Parse(
                            "YAML mapping keys must be strings".to_string(),
                        ))
                    }
                };
                obj.insert(key, yaml_to_json(v)?);
            }
            Ok(serde_json::Value::Object(obj))
        }
        serde_yaml_ng::Value::Tagged(_) => Err(ConfigError::Parse(
            "YAML tags are not supported".to_string(),
        )),
    }
}

fn strip_null_objects(value: &mut serde_json::Value) {
    if let serde_json::Value::Object(map) = value {
        let keys_to_remove: Vec<String> = map
            .iter()
            .filter_map(|(k, v)| if v.is_null() { Some(k.clone()) } else { None })
            .collect();
        for key in keys_to_remove {
            map.remove(&key);
        }
        for val in map.values_mut() {
            strip_null_objects(val);
        }
    }
}

fn get_path<'a>(root: &'a serde_json::Value, path: &[&str]) -> Option<&'a serde_json::Value> {
    let mut cur = root;
    for seg in path {
        cur = cur.as_object()?.get(*seg)?;
    }
    Some(cur)
}

fn alias_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-zA-Z_][a-zA-Z0-9_-]*$").expect("alias regex must compile"))
}

fn ufw_rule_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^[A-Za-z0-9][A-Za-z0-9 /:_-]*$").expect("ufw rule regex must compile")
    })
}

fn check_forbidden_chars(value: &serde_json::Value, found: &mut bool) {
    if *found {
        return;
    }
    match value {
        serde_json::Value::String(s) => {
            if s.contains('\0') || s.contains('\n') || s.contains('\r') {
                *found = true;
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                check_forbidden_chars(item, found);
            }
        }
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                if k.contains('\0') || k.contains('\n') || k.contains('\r') {
                    *found = true;
                    return;
                }
                check_forbidden_chars(v, found);
            }
        }
        _ => {}
    }
}

fn check_type(
    root: &serde_json::Value,
    path: &[&str],
    expected: &str,
    predicate: fn(&serde_json::Value) -> bool,
    errors: &mut Vec<String>,
) {
    if let Some(val) = get_path(root, path) {
        if !val.is_null() && !predicate(val) {
            errors.push(format!("{} must be {expected}", path.join(".")));
        }
    }
}

fn validate_json(root: &serde_json::Value) -> Vec<String> {
    let mut errors = Vec::new();
    let Some(root_obj) = root.as_object() else {
        errors.push("expected one YAML mapping".to_string());
        return errors;
    };

    for module in ModuleId::ALL {
        let name = module.as_str();
        if let Some(val) = root_obj.get(name) {
            if !val.is_null() {
                if let Some(obj) = val.as_object() {
                    if let Some(enabled) = obj.get("enabled") {
                        if !enabled.is_boolean() {
                            errors.push(format!("{name}.enabled must be boolean (true or false)"));
                        }
                    }
                } else {
                    errors.push(format!("{name} must be object"));
                }
            }
        }
    }

    check_type(
        root,
        &["ui"],
        "object",
        serde_json::Value::is_object,
        &mut errors,
    );
    if let Some(theme_val) = get_path(root, &["ui", "theme"]) {
        if !theme_val.is_null() {
            match theme_val.as_str() {
                Some(t) if VALID_THEMES.contains(&t) => {}
                _ => errors.push(format!(
                    "ui.theme must be one of: {}",
                    VALID_THEMES.join(", ")
                )),
            }
        }
    }

    for path in [
        &["ufw", "ipv6"][..],
        &["kernel", "mitigations_off"][..],
        &["shell", "fisher"][..],
        &["shell", "tide"][..],
        &["shell", "zoxide"][..],
        &["shell", "direnv"][..],
        &["github_tools", "gh"][..],
        &["github_tools", "act"][..],
    ] {
        check_type(
            root,
            path,
            "boolean",
            serde_json::Value::is_boolean,
            &mut errors,
        );
    }

    for path in [
        &["apt", "packages"][..],
        &["ufw", "defaults"][..],
        &["fail2ban", "jails"][..],
        &["github_releases", "custom"][..],
        &["shell", "aliases"][..],
    ] {
        check_type(
            root,
            path,
            "object",
            serde_json::Value::is_object,
            &mut errors,
        );
    }

    for path in [
        &["users"][..],
        &["ufw", "allow"][..],
        &["dns", "bootstrap"][..],
        &["fail2ban", "ignoreip"][..],
        &["python", "tools"][..],
        &["github_releases", "generic"][..],
    ] {
        check_type(
            root,
            path,
            "array",
            serde_json::Value::is_array,
            &mut errors,
        );
    }

    for path in [
        &["dns", "server"][..],
        &["dns", "listen_address"][..],
        &["shell", "default_shell"][..],
        &["fail2ban", "backend"][..],
        &["fail2ban", "banaction"][..],
        &["ufw", "defaults", "incoming"][..],
        &["ufw", "defaults", "outgoing"][..],
    ] {
        check_type(
            root,
            path,
            "string",
            serde_json::Value::is_string,
            &mut errors,
        );
    }

    if let Some(pkgs) = get_path(root, &["apt", "packages"]).and_then(serde_json::Value::as_object)
    {
        for (group, val) in pkgs {
            match val.as_array() {
                None => errors.push(format!("apt.packages.{group} must be array")),
                Some(items) if items.iter().any(|item| !item.is_string()) => {
                    errors.push(format!("apt.packages.{group} must contain package names"));
                }
                Some(_) => {}
            }
        }
    }

    if let Some(users) = get_path(root, &["users"]).and_then(serde_json::Value::as_array) {
        for user in users {
            match user.as_str() {
                Some(name) if accounts::is_valid_account_name(name) => {}
                _ => errors.push("users must contain account names".to_string()),
            }
        }
    }

    if let Some(aliases) =
        get_path(root, &["shell", "aliases"]).and_then(serde_json::Value::as_object)
    {
        for (k, v) in aliases {
            if !alias_regex().is_match(k) || !v.is_string() {
                errors.push(
                    "shell.aliases must map plain alias names to command strings".to_string(),
                );
            }
        }
    }

    if let Some(custom) =
        get_path(root, &["github_releases", "custom"]).and_then(serde_json::Value::as_object)
    {
        for (k, v) in custom {
            if !v.is_boolean() {
                errors.push(format!("github_releases.custom.{k} must be boolean"));
            }
        }
    }

    if let Some(jails) =
        get_path(root, &["fail2ban", "jails"]).and_then(serde_json::Value::as_object)
    {
        for (k, v) in jails {
            if k != "sshd" {
                errors.push(format!("fail2ban.jails.{k} is not supported (use sshd)"));
            } else if let Some(obj) = v.as_object() {
                if let Some(enabled) = obj.get("enabled") {
                    if !enabled.is_boolean() {
                        errors.push("fail2ban.jails.sshd.enabled must be boolean".to_string());
                    }
                }
            } else {
                errors.push("fail2ban.jails.sshd must be object".to_string());
            }
        }
    }

    if let Some(generic) =
        get_path(root, &["github_releases", "generic"]).and_then(serde_json::Value::as_array)
    {
        for (idx, item) in generic.iter().enumerate() {
            let Some(obj) = item.as_object() else {
                errors.push(format!("github_releases.generic[{idx}] must be object"));
                continue;
            };
            for req in ["repo", "asset_pattern", "binary"] {
                if !obj.get(req).is_some_and(serde_json::Value::is_string) {
                    errors.push(format!(
                        "github_releases.generic[{idx}].{req} must be string"
                    ));
                }
            }
            if let Some(forge_val) = obj.get("forge_url") {
                if !forge_val.is_null() {
                    match forge_val.as_str() {
                        Some(url) => {
                            if let Err(msg) = validate_forge_url(url) {
                                errors.push(format!("github_releases.generic[{idx}].{msg}"));
                            }
                        }
                        None => {
                            errors.push(format!(
                                "github_releases.generic[{idx}].forge_url must be string"
                            ));
                        }
                    }
                }
            }
        }
    }

    if let Some(tools) = get_path(root, &["python", "tools"]).and_then(serde_json::Value::as_array)
    {
        for tool in tools {
            if !tool.is_string() {
                errors.push("python.tools must contain strings".to_string());
            }
        }
    }

    if let Some(ips) = get_path(root, &["dns", "bootstrap"]).and_then(serde_json::Value::as_array) {
        for ip in ips {
            if !ip.is_string() {
                errors.push("dns.bootstrap must contain IP address strings".to_string());
            }
        }
    }

    if let Some(ips) =
        get_path(root, &["fail2ban", "ignoreip"]).and_then(serde_json::Value::as_array)
    {
        for ip in ips {
            if !ip.is_string() {
                errors.push("fail2ban.ignoreip must contain address strings".to_string());
            }
        }
    }

    if let Some(rules) = get_path(root, &["ufw", "allow"]).and_then(serde_json::Value::as_array) {
        for rule in rules {
            match value_to_rule_string(rule) {
                Ok(text) if ufw_rule_regex().is_match(&text) => {}
                Ok(_) => errors.push("ufw.allow contains an invalid rule".to_string()),
                Err(_) => {
                    errors.push("ufw.allow must contain ports or application names".to_string())
                }
            }
        }
    }

    let default_shell =
        get_path(root, &["shell", "default_shell"]).and_then(serde_json::Value::as_str);
    if let Some(shell_name) = default_shell {
        if shell_name != "fish" && shell_name != "bash" {
            errors.push("shell.default_shell must be fish or bash".to_string());
        }
    }

    let fisher =
        get_path(root, &["shell", "fisher"]).and_then(serde_json::Value::as_bool) == Some(true);
    let tide =
        get_path(root, &["shell", "tide"]).and_then(serde_json::Value::as_bool) == Some(true);
    if tide && !fisher {
        errors.push("shell.tide requires shell.fisher: true".to_string());
    }
    if default_shell == Some("bash") && (fisher || tide) {
        errors.push("Fisher and Tide require shell.default_shell: fish".to_string());
    }

    let mut has_forbidden = false;
    check_forbidden_chars(root, &mut has_forbidden);
    if has_forbidden {
        errors.push(
            "Configuration values must not contain line breaks or NUL characters".to_string(),
        );
    }

    errors
}
