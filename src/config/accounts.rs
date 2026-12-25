use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::OnceLock;

use regex::Regex;

use crate::config::ConfigError;

pub const DEFAULT_UID_MIN: u32 = 1000;
pub const DEFAULT_UID_MAX: u32 = 60000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetAccount {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub home: PathBuf,
    pub shell: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccountSelection {
    pub all_users: bool,
    pub cli_users: Vec<String>,
    pub config_users: Vec<String>,
}

pub fn is_valid_account_name(name: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"^[a-z_][a-zA-Z0-9_-]*\$?$").expect("account name regex must compile")
    });
    re.is_match(name)
}

fn is_human_account(entry: &TargetAccount) -> bool {
    entry.uid >= DEFAULT_UID_MIN
        && entry.uid <= DEFAULT_UID_MAX
        && !entry.shell.ends_with("nologin")
        && !entry.shell.ends_with("false")
}

pub fn resolve_accounts(
    opts: &AccountSelection,
    passwd_entries: &[TargetAccount],
    sudo_user: Option<&str>,
    current_user: &str,
) -> Result<Vec<TargetAccount>, ConfigError> {
    let raw_names: Vec<String> = if opts.all_users {
        let mut names = vec!["root".to_string()];
        for entry in passwd_entries {
            if is_human_account(entry) {
                names.push(entry.name.clone());
            }
        }
        names
    } else if !opts.cli_users.is_empty() {
        opts.cli_users.clone()
    } else if !opts.config_users.is_empty() {
        opts.config_users.clone()
    } else if let Some(user) = sudo_user.filter(|u| !u.is_empty() && *u != "root") {
        vec![user.to_string()]
    } else if !current_user.is_empty() {
        vec![current_user.to_string()]
    } else {
        return Err(ConfigError::Account(
            "Choose an account with --user <name>, users: [name] in config, or --all-users."
                .to_string(),
        ));
    };

    let mut seen = HashSet::new();
    let mut resolved = Vec::new();

    for raw in raw_names {
        if raw.contains('\n') || raw.contains('\r') || raw.contains('\0') {
            return Err(ConfigError::Account(
                "Account names must not contain line breaks or NUL characters".to_string(),
            ));
        }
        for token in raw.split(',').flat_map(str::split_whitespace) {
            if !is_valid_account_name(token) {
                return Err(ConfigError::Account(format!(
                    "Invalid account name: {token}"
                )));
            }
            let Some(account) = passwd_entries.iter().find(|entry| entry.name == token) else {
                return Err(ConfigError::Account(format!(
                    "Account does not exist: {token}"
                )));
            };
            if seen.insert(account.name.clone()) {
                resolved.push(account.clone());
            }
        }
    }

    if resolved.is_empty() {
        return Err(ConfigError::Account(
            "Select at least one account with --user".to_string(),
        ));
    }

    Ok(resolved)
}
