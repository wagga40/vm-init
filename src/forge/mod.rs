use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::Sender;
use flate2::read::GzDecoder;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tar::Archive;
use tempfile::NamedTempFile;
use thiserror::Error;
use ureq::http::HeaderMap;
use ureq::{Agent, Body};

use crate::cli::VERSION;
use crate::config::{validate_forge_url, ModuleId};
use crate::events::{AppEvent, LogLevel, ProgressUpdate};
use crate::runtime::{Cancellation, EnvConfig, Redactor};

const DOWNLOAD_CHUNK_BYTES: usize = 32 * 1024;
const MAX_REDIRECTS: usize = 10;
const MAX_API_BODY_BYTES: u64 = 16 * 1024 * 1024;
const MAX_CHECKSUM_BODY_BYTES: u64 = 1024 * 1024;
const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(100);
const CANCEL_SLEEP_STEP: Duration = Duration::from_millis(25);

#[derive(Debug, Error)]
pub enum ForgeError {
    #[error("Invalid forge URL: {0}")]
    InvalidUrl(String),
    #[error("Invalid repository path: {0}")]
    InvalidRepo(String),
    #[error("Invalid release tag or asset name: {0}")]
    InvalidName(String),
    #[error("{forge} API rate limit reached. Retry after the limit resets.")]
    RateLimited { forge: String },
    #[error("HTTP {status} for {url}: {message}")]
    HttpStatus {
        status: u16,
        url: String,
        message: String,
    },
    #[error("Redirect error: {0}")]
    Redirect(String),
    #[error("Network error: {0}")]
    Transport(String),
    #[error("Request timed out: {0}")]
    Timeout(String),
    #[error("Interrupted (exit {0})")]
    Cancelled(i32),
    #[error("Checksum mismatch for {file}: expected {expected}, got {actual}")]
    ChecksumMismatch {
        file: PathBuf,
        expected: String,
        actual: String,
    },
    #[error("Invalid checksum content: {0}")]
    InvalidChecksum(String),
    #[error("Archive error: {0}")]
    Archive(String),
    #[error("Asset '{asset}' not found in release {tag} of {repo}")]
    AssetNotFound {
        repo: String,
        tag: String,
        asset: String,
    },
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForgeKind {
    GitHub,
    Forgejo,
}

impl ForgeKind {
    fn label(self) -> &'static str {
        match self {
            ForgeKind::GitHub => "GitHub",
            ForgeKind::Forgejo => "Forgejo",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ReleaseAsset {
    pub name: String,
    #[serde(default)]
    pub browser_download_url: String,
    #[serde(default, rename = "url")]
    pub api_url: Option<String>,
    #[serde(default)]
    pub size: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ReleaseInfo {
    pub tag_name: String,
    #[serde(default)]
    pub assets: Vec<ReleaseAsset>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadStats {
    pub bytes: u64,
    pub elapsed: Duration,
    pub bytes_per_sec: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChecksumOutcome {
    Verified { expected: String, actual: String },
    Missing { url: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Origin {
    scheme: String,
    host: String,
    port: u16,
}

/// Normalize a GitHub or Forgejo base URL: validates scheme/host/port, rejects query/fragment,
/// lowercases scheme and host, preserves path case, and strips trailing slashes.
pub fn normalize_forge_url(raw: &str) -> Result<String, ForgeError> {
    validate_forge_url(raw).map_err(ForgeError::InvalidUrl)?;
    if raw.contains('?') || raw.contains('#') {
        return Err(ForgeError::InvalidUrl(
            "forge_url must not contain a query string or fragment".to_string(),
        ));
    }
    let (scheme, rest) = if let Some(r) = raw.strip_prefix("https://") {
        ("https", r)
    } else if let Some(r) = raw.strip_prefix("http://") {
        ("http", r)
    } else {
        return Err(ForgeError::InvalidUrl(
            "forge_url must start with https:// or http://".to_string(),
        ));
    };

    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    let lower_authority = lowercase_host_in_authority(authority);
    let trimmed_path = path.trim_end_matches('/');
    Ok(format!("{scheme}://{lower_authority}{trimmed_path}"))
}

fn lowercase_host_in_authority(authority: &str) -> String {
    let (userinfo, host_port) = match authority.rsplit_once('@') {
        Some((u, hp)) => (Some(u), hp),
        None => (None, authority),
    };
    let lower_hp = if let Some(after) = host_port.strip_prefix('[') {
        match after.split_once(']') {
            Some((ipv6, tail)) => format!("[{}]{tail}", ipv6.to_ascii_lowercase()),
            None => host_port.to_ascii_lowercase(),
        }
    } else if let Some((host, port)) = host_port.split_once(':') {
        format!("{}:{port}", host.to_ascii_lowercase())
    } else {
        host_port.to_ascii_lowercase()
    };
    match userinfo {
        Some(u) => format!("{u}@{lower_hp}"),
        None => lower_hp,
    }
}

fn parse_origin(url: &str) -> Result<Origin, ForgeError> {
    let (scheme, default_port, rest) = if let Some(r) = url.strip_prefix("https://") {
        ("https", 443u16, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        ("http", 80u16, r)
    } else {
        return Err(ForgeError::InvalidUrl(format!(
            "unsupported URL scheme: {url}"
        )));
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    if host_port.is_empty() {
        return Err(ForgeError::InvalidUrl("URL missing host".to_string()));
    }
    let (host, port) = if let Some(after) = host_port.strip_prefix('[') {
        let Some((ipv6, tail)) = after.split_once(']') else {
            return Err(ForgeError::InvalidUrl("malformed IPv6 host".to_string()));
        };
        let port = if tail.is_empty() {
            default_port
        } else if let Some(p) = tail.strip_prefix(':') {
            p.parse::<u16>()
                .map_err(|_| ForgeError::InvalidUrl("invalid port".to_string()))?
        } else {
            return Err(ForgeError::InvalidUrl("invalid port".to_string()));
        };
        (format!("[{}]", ipv6.to_ascii_lowercase()), port)
    } else if let Some((h, p)) = host_port.split_once(':') {
        let port = p
            .parse::<u16>()
            .map_err(|_| ForgeError::InvalidUrl("invalid port".to_string()))?;
        (h.to_ascii_lowercase(), port)
    } else {
        (host_port.to_ascii_lowercase(), default_port)
    };
    if host.is_empty() || port == 0 {
        return Err(ForgeError::InvalidUrl("invalid host or port".to_string()));
    }
    Ok(Origin {
        scheme: scheme.to_string(),
        host,
        port,
    })
}

fn url_scheme_and_authority(url: &str) -> Result<(&str, &str), ForgeError> {
    let (scheme, rest) = if let Some(r) = url.strip_prefix("https://") {
        ("https", r)
    } else if let Some(r) = url.strip_prefix("http://") {
        ("http", r)
    } else {
        return Err(ForgeError::InvalidUrl(format!(
            "unsupported URL scheme: {url}"
        )));
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() {
        return Err(ForgeError::InvalidUrl("URL missing authority".to_string()));
    }
    Ok((scheme, authority))
}

fn resolve_redirect_url(base: &str, location: &str) -> Result<String, ForgeError> {
    if location.is_empty()
        || location
            .chars()
            .any(|c| c.is_whitespace() || c.is_ascii_control())
    {
        return Err(ForgeError::Redirect("invalid Location header".to_string()));
    }
    if location.starts_with("https://") || location.starts_with("http://") {
        let _ = parse_origin(location)?;
        return Ok(location.to_string());
    }
    if location.contains("://") {
        return Err(ForgeError::Redirect(format!(
            "disallowed redirect scheme in {location}"
        )));
    }
    let (scheme, authority) = url_scheme_and_authority(base)?;
    if location.starts_with("//") {
        let resolved = format!("{scheme}:{location}");
        let _ = parse_origin(&resolved)?;
        return Ok(resolved);
    }
    if location.starts_with('/') {
        return Ok(format!("{scheme}://{authority}{location}"));
    }
    let base_no_frag = base.split(['?', '#']).next().unwrap_or(base);
    let prefix_len = scheme.len() + 3 + authority.len();
    let path = &base_no_frag[prefix_len..];
    let dir = match path.rfind('/') {
        Some(idx) => &path[..=idx],
        None => "/",
    };
    Ok(format!("{scheme}://{authority}{dir}{location}"))
}

pub fn validate_repo(repo: &str) -> Result<&str, ForgeError> {
    if repo.is_empty()
        || repo
            .chars()
            .any(|c| c.is_whitespace() || c.is_ascii_control() || matches!(c, '?' | '#' | '\\'))
    {
        return Err(ForgeError::InvalidRepo(repo.to_string()));
    }
    let segments: Vec<&str> = repo.split('/').collect();
    if segments.len() < 2
        || segments
            .iter()
            .any(|seg| seg.is_empty() || *seg == "." || *seg == "..")
    {
        return Err(ForgeError::InvalidRepo(repo.to_string()));
    }
    Ok(repo)
}

fn validate_path_segment(value: &str) -> Result<&str, ForgeError> {
    if value.is_empty()
        || value == "."
        || value == ".."
        || value.chars().any(|c| {
            c.is_whitespace() || c.is_ascii_control() || matches!(c, '/' | '\\' | '?' | '#')
        })
    {
        return Err(ForgeError::InvalidName(value.to_string()));
    }
    Ok(value)
}

pub fn detect_forge_kind(forge_url: &str) -> Result<ForgeKind, ForgeError> {
    let origin = parse_origin(&normalize_forge_url(forge_url)?)?;
    if origin.host == "github.com" || origin.host == "api.github.com" {
        Ok(ForgeKind::GitHub)
    } else {
        Ok(ForgeKind::Forgejo)
    }
}

pub fn latest_release_page_url(forge_url: &str, repo: &str) -> Result<String, ForgeError> {
    let base = normalize_forge_url(forge_url)?;
    let repo = validate_repo(repo)?;
    Ok(format!("{base}/{repo}/releases/latest"))
}

pub fn release_download_url(
    forge_url: &str,
    repo: &str,
    tag: &str,
    asset: &str,
) -> Result<String, ForgeError> {
    let base = normalize_forge_url(forge_url)?;
    let repo = validate_repo(repo)?;
    let tag = validate_path_segment(tag)?;
    let asset = validate_path_segment(asset)?;
    Ok(format!("{base}/{repo}/releases/download/{tag}/{asset}"))
}

fn extract_tag_from_url(url: &str) -> Option<String> {
    let clean = url.split(['?', '#']).next().unwrap_or(url);
    let clean = clean.trim_end_matches('/');
    if let Some((_, tail)) = clean.rsplit_once("/releases/tag/") {
        if !tail.is_empty() && !tail.contains('/') {
            return Some(tail.to_string());
        }
    }
    None
}

fn is_transient_status(status: u16) -> bool {
    matches!(status, 408 | 500 | 502 | 503 | 504)
}

fn is_auth_or_missing_status(status: u16) -> bool {
    matches!(status, 401 | 403 | 404)
}

fn is_rate_limit_response(status: u16, headers: &HeaderMap) -> bool {
    if status == 429 {
        return true;
    }
    if status < 400 {
        return false;
    }
    let remaining_zero = headers
        .get("x-ratelimit-remaining")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| s.trim() == "0");
    let has_retry_after = headers.contains_key("retry-after");
    remaining_zero || has_retry_after
}

fn map_ureq_error(err: ureq::Error, redactor: &Redactor, url: &str) -> ForgeError {
    let safe_url = redactor.redact_line(url);
    match err {
        ureq::Error::Timeout(kind) => ForgeError::Timeout(format!("{safe_url} ({kind:?})")),
        other => ForgeError::Transport(redactor.redact_line(&other.to_string())),
    }
}

fn sleep_with_cancel(duration: Duration, cancel: &Cancellation) -> Result<(), ForgeError> {
    if duration.is_zero() {
        return match cancel.exit_code() {
            Some(code) => Err(ForgeError::Cancelled(code)),
            None => Ok(()),
        };
    }
    let deadline = Instant::now() + duration;
    loop {
        if let Some(code) = cancel.exit_code() {
            return Err(ForgeError::Cancelled(code));
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(());
        }
        thread::sleep((deadline - now).min(CANCEL_SLEEP_STEP));
    }
}

pub fn sha256_file(path: &Path) -> Result<String, ForgeError> {
    let mut file = File::open(path).map_err(|source| ForgeError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; DOWNLOAD_CHUNK_BYTES];
    loop {
        let n = file.read(&mut buf).map_err(|source| ForgeError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn parse_checksum_text(
    content: &str,
    target_file_name: Option<&str>,
) -> Result<Option<String>, ForgeError> {
    let lines: Vec<&str> = content
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return Ok(None);
    }

    let chosen = if let Some(name) = target_file_name {
        lines
            .iter()
            .copied()
            .find(|line| {
                let mut parts = line.split_whitespace();
                let _hash = parts.next();
                parts.next().is_some_and(|raw_name| {
                    let clean = raw_name.strip_prefix('*').unwrap_or(raw_name);
                    clean == name || clean.rsplit('/').next() == Some(name)
                })
            })
            .unwrap_or(lines[0])
    } else {
        lines[0]
    };

    let Some(token) = chosen.split_whitespace().next() else {
        return Ok(None);
    };
    let lower = token.to_ascii_lowercase();
    if lower.len() != 64 || !lower.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ForgeError::InvalidChecksum(format!(
            "expected 64-character hex SHA-256 digest, got '{token}'"
        )));
    }
    Ok(Some(lower))
}

/// Verify `file` against a local `.sha256` sidecar file on disk.
pub fn verify_sha256_from_file(
    file: &Path,
    sha_file: &Path,
    target_file_name: Option<&str>,
) -> Result<ChecksumOutcome, ForgeError> {
    let reader = File::open(sha_file).map_err(|source| ForgeError::Io {
        path: sha_file.to_path_buf(),
        source,
    })?;
    let mut bytes = Vec::new();
    reader
        .take(MAX_CHECKSUM_BODY_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| ForgeError::Io {
            path: sha_file.to_path_buf(),
            source,
        })?;
    if bytes.len() as u64 > MAX_CHECKSUM_BODY_BYTES {
        return Err(ForgeError::InvalidChecksum(format!(
            "checksum file {} exceeded {MAX_CHECKSUM_BODY_BYTES} byte limit",
            sha_file.display()
        )));
    }
    let text = String::from_utf8_lossy(&bytes);
    let Some(expected) = parse_checksum_text(&text, target_file_name)? else {
        return Ok(ChecksumOutcome::Missing {
            url: sha_file.display().to_string(),
        });
    };
    let actual = sha256_file(file)?;
    if actual != expected {
        return Err(ForgeError::ChecksumMismatch {
            file: file.to_path_buf(),
            expected,
            actual,
        });
    }
    Ok(ChecksumOutcome::Verified { expected, actual })
}

#[derive(Clone)]
pub struct ForgeClient {
    env: EnvConfig,
    cancel: Cancellation,
    redactor: Redactor,
    events: Option<Sender<AppEvent>>,
    module: Option<ModuleId>,
    user_agent: String,
    github_token: Option<String>,
    forgejo_token: Option<String>,
    github_api_base: String,
    forge_kind_override: Option<ForgeKind>,
    rate_limited: Arc<AtomicBool>,
}

impl ForgeClient {
    pub fn new(env: EnvConfig, cancel: Cancellation, redactor: Redactor) -> Self {
        let github_token = std::env::var("GH_TOKEN")
            .ok()
            .filter(|s| !s.is_empty())
            .or_else(|| std::env::var("GITHUB_TOKEN").ok().filter(|s| !s.is_empty()));
        let forgejo_token = std::env::var("FORGEJO_TOKEN")
            .ok()
            .filter(|s| !s.is_empty());
        Self {
            env,
            cancel,
            redactor,
            events: None,
            module: None,
            user_agent: format!("vm-init/{VERSION}"),
            github_token,
            forgejo_token,
            github_api_base: "https://api.github.com".to_string(),
            forge_kind_override: None,
            rate_limited: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn with_tokens(
        mut self,
        github_token: Option<String>,
        forgejo_token: Option<String>,
    ) -> Self {
        self.github_token = github_token.filter(|s| !s.is_empty());
        self.forgejo_token = forgejo_token.filter(|s| !s.is_empty());
        if let Some(ref tok) = self.github_token {
            self.redactor = self.redactor.with_secret(tok.clone());
        }
        if let Some(ref tok) = self.forgejo_token {
            self.redactor = self.redactor.with_secret(tok.clone());
        }
        self
    }

    pub fn with_user_agent(mut self, user_agent: impl Into<String>) -> Self {
        self.user_agent = user_agent.into();
        self
    }

    pub fn with_events(mut self, events: Sender<AppEvent>) -> Self {
        self.events = Some(events);
        self
    }

    pub fn with_module(mut self, module: Option<ModuleId>) -> Self {
        self.module = module;
        self
    }

    pub fn with_github_api_base(mut self, base: impl Into<String>) -> Self {
        self.github_api_base = base.into().trim_end_matches('/').to_string();
        self
    }

    pub fn with_forge_kind_override(mut self, kind: ForgeKind) -> Self {
        self.forge_kind_override = Some(kind);
        self
    }

    pub fn is_rate_limited(&self) -> bool {
        self.rate_limited.load(Ordering::Acquire)
    }

    pub fn env(&self) -> &EnvConfig {
        &self.env
    }

    pub fn cancel(&self) -> &Cancellation {
        &self.cancel
    }

    pub fn events(&self) -> Option<&Sender<AppEvent>> {
        self.events.as_ref()
    }

    pub fn module(&self) -> Option<ModuleId> {
        self.module
    }

    pub fn emit_log(&self, level: LogLevel, message: impl Into<String>) {
        if let Some(ref tx) = self.events {
            let _ = tx.send(AppEvent::LogLine {
                module: self.module,
                level,
                message: self.redactor.redact_line(&message.into()),
            });
        }
    }

    pub fn effective_forge_kind(&self, forge_url: &str) -> Result<ForgeKind, ForgeError> {
        if let Some(kind) = self.forge_kind_override {
            let _ = normalize_forge_url(forge_url)?;
            return Ok(kind);
        }
        detect_forge_kind(forge_url)
    }

    pub fn has_token_for(&self, forge_url: &str) -> Result<bool, ForgeError> {
        Ok(self
            .auth_header_for(self.effective_forge_kind(forge_url)?)
            .is_some())
    }

    fn auth_header_for(&self, kind: ForgeKind) -> Option<String> {
        match kind {
            ForgeKind::GitHub => self.github_token.as_deref().map(|t| format!("Bearer {t}")),
            ForgeKind::Forgejo => self.forgejo_token.as_deref().map(|t| format!("token {t}")),
        }
    }

    pub fn latest_release_api_url(
        &self,
        forge_url: &str,
        repo: &str,
    ) -> Result<String, ForgeError> {
        let base = normalize_forge_url(forge_url)?;
        let repo = validate_repo(repo)?;
        match self.effective_forge_kind(&base)? {
            ForgeKind::GitHub => {
                let api_base = normalize_forge_url(&self.github_api_base)?;
                Ok(format!("{api_base}/repos/{repo}/releases/latest"))
            }
            ForgeKind::Forgejo => Ok(format!("{base}/api/v1/repos/{repo}/releases/latest")),
        }
    }

    pub fn release_by_tag_api_url(
        &self,
        forge_url: &str,
        repo: &str,
        tag: &str,
    ) -> Result<String, ForgeError> {
        let base = normalize_forge_url(forge_url)?;
        let repo = validate_repo(repo)?;
        let tag = validate_path_segment(tag)?;
        match self.effective_forge_kind(&base)? {
            ForgeKind::GitHub => {
                let api_base = normalize_forge_url(&self.github_api_base)?;
                Ok(format!("{api_base}/repos/{repo}/releases/tags/{tag}"))
            }
            ForgeKind::Forgejo => Ok(format!("{base}/api/v1/repos/{repo}/releases/tags/{tag}")),
        }
    }

    fn build_agent(&self, timeout: Duration) -> Agent {
        Agent::config_builder()
            .max_redirects(0)
            .http_status_as_error(false)
            .https_only(false)
            .user_agent(self.user_agent.as_str())
            .timeout_connect(Some(self.env.curl_connect_timeout.min(timeout)))
            .timeout_global(Some(timeout))
            .build()
            .into()
    }

    fn check_rate_limit(&self, kind: ForgeKind) -> Result<(), ForgeError> {
        if self.is_rate_limited() {
            return Err(ForgeError::RateLimited {
                forge: kind.label().to_string(),
            });
        }
        Ok(())
    }

    fn trip_rate_limit_if_needed(
        &self,
        kind: ForgeKind,
        status: u16,
        headers: &HeaderMap,
    ) -> Result<(), ForgeError> {
        if is_rate_limit_response(status, headers) {
            if !self.rate_limited.swap(true, Ordering::AcqRel) {
                self.emit_log(
                    LogLevel::Fail,
                    format!(
                        "{} API rate limit reached. Further API requests are paused for this run.",
                        kind.label()
                    ),
                );
            }
            return Err(ForgeError::RateLimited {
                forge: kind.label().to_string(),
            });
        }
        Ok(())
    }

    /// Execute an HTTP request following redirects manually, stripping `Authorization` on any
    /// cross-origin redirect (host, port, or scheme change).
    #[allow(clippy::too_many_arguments)]
    fn send_with_redirects(
        &self,
        agent: &Agent,
        url: &str,
        prefer_head: bool,
        auth_header: Option<&str>,
        accept: Option<&str>,
        stop_on_release_tag: bool,
    ) -> Result<(String, ureq::http::Response<Body>), ForgeError> {
        let mut current_url = url.to_string();
        let mut current_auth = auth_header.map(str::to_string);
        let mut current_origin = parse_origin(&current_url)?;

        for _ in 0..=MAX_REDIRECTS {
            if let Some(code) = self.cancel.exit_code() {
                return Err(ForgeError::Cancelled(code));
            }
            let response = self.send_single(
                agent,
                &current_url,
                prefer_head,
                current_auth.as_deref(),
                accept,
            )?;
            let status = response.status().as_u16();
            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                let location = response
                    .headers()
                    .get("location")
                    .ok_or_else(|| {
                        ForgeError::Redirect(format!(
                            "HTTP {status} redirect missing Location header from {}",
                            self.redactor.redact_line(&current_url)
                        ))
                    })?
                    .to_str()
                    .map_err(|_| {
                        ForgeError::Redirect(format!(
                            "HTTP {status} redirect has invalid Location header from {}",
                            self.redactor.redact_line(&current_url)
                        ))
                    })?;
                let next_url = resolve_redirect_url(&current_url, location)?;
                if stop_on_release_tag && extract_tag_from_url(&next_url).is_some() {
                    return Ok((next_url, response));
                }
                let next_origin = parse_origin(&next_url)?;
                if next_origin != current_origin {
                    current_auth = None;
                }
                current_origin = next_origin;
                current_url = next_url;
                continue;
            }
            return Ok((current_url, response));
        }

        Err(ForgeError::Redirect(format!(
            "exceeded {MAX_REDIRECTS} redirects starting from {}",
            self.redactor.redact_line(url)
        )))
    }

    fn send_single(
        &self,
        agent: &Agent,
        url: &str,
        prefer_head: bool,
        auth_header: Option<&str>,
        accept: Option<&str>,
    ) -> Result<ureq::http::Response<Body>, ForgeError> {
        let run = |use_head: bool| {
            let mut req = if use_head {
                agent.head(url)
            } else {
                agent.get(url)
            };
            if let Some(auth) = auth_header {
                req = req.header("Authorization", auth);
            }
            if let Some(acc) = accept {
                req = req.header("Accept", acc);
            }
            req.call()
                .map_err(|err| map_ureq_error(err, &self.redactor, url))
        };

        let response = run(prefer_head)?;
        if prefer_head && matches!(response.status().as_u16(), 405 | 501) {
            return run(false);
        }
        Ok(response)
    }

    /// Resolve the latest release tag via HTTP redirect on `<forge_url>/<repo>/releases/latest`
    /// without consuming API quota.
    pub fn latest_tag_via_redirect(
        &self,
        forge_url: &str,
        repo: &str,
        timeout: Duration,
    ) -> Result<String, ForgeError> {
        let page_url = latest_release_page_url(forge_url, repo)?;
        let agent = self.build_agent(timeout);
        let (effective_url, response) =
            self.send_with_redirects(&agent, &page_url, true, None, None, true)?;
        let status = response.status().as_u16();
        if status >= 400 {
            return Err(ForgeError::HttpStatus {
                status,
                url: self.redactor.redact_line(&effective_url),
                message: response
                    .status()
                    .canonical_reason()
                    .unwrap_or("request failed")
                    .to_string(),
            });
        }
        extract_tag_from_url(&effective_url).ok_or_else(|| {
            ForgeError::Redirect(format!(
                "no release tag found in redirect target {}",
                self.redactor.redact_line(&effective_url)
            ))
        })
    }

    /// Fetch latest release metadata via GitHub or Forgejo REST API with retry and circuit breaker.
    pub fn latest_release_api(
        &self,
        forge_url: &str,
        repo: &str,
    ) -> Result<ReleaseInfo, ForgeError> {
        let api_url = self.latest_release_api_url(forge_url, repo)?;
        self.fetch_release_api(forge_url, &api_url)
    }

    /// Fetch release metadata for an exact tag via GitHub or Forgejo REST API and verify the
    /// returned `tag_name` matches `tag`.
    pub fn release_by_tag_api(
        &self,
        forge_url: &str,
        repo: &str,
        tag: &str,
    ) -> Result<ReleaseInfo, ForgeError> {
        let api_url = self.release_by_tag_api_url(forge_url, repo, tag)?;
        let release = self.fetch_release_api(forge_url, &api_url)?;
        if release.tag_name != tag {
            return Err(ForgeError::InvalidName(format!(
                "release tag mismatch: expected '{tag}', got '{}'",
                release.tag_name
            )));
        }
        Ok(release)
    }

    fn fetch_release_api(&self, forge_url: &str, api_url: &str) -> Result<ReleaseInfo, ForgeError> {
        let kind = self.effective_forge_kind(forge_url)?;
        self.check_rate_limit(kind)?;
        let auth = self.auth_header_for(kind);
        let accept = match kind {
            ForgeKind::GitHub => "application/vnd.github+json",
            ForgeKind::Forgejo => "application/json",
        };
        let body = self.get_bytes_with_retry(
            api_url,
            auth.as_deref(),
            Some(accept),
            Some(kind),
            MAX_API_BODY_BYTES,
            self.env.curl_max_time,
        )?;
        match body {
            FetchBytesOutcome::Ok(bytes) => serde_json::from_slice::<ReleaseInfo>(&bytes)
                .map_err(|err| ForgeError::Transport(format!("invalid release JSON: {err}"))),
            FetchBytesOutcome::NotFound { url } => Err(ForgeError::HttpStatus {
                status: 404,
                url,
                message: "Not Found".to_string(),
            }),
        }
    }

    /// Download a release asset by trying the direct public URL first and falling back to the
    /// authenticated GitHub/Forgejo API on 401/403/404 when a matching token is configured.
    pub fn download_release_asset(
        &self,
        forge_url: &str,
        repo: &str,
        tag: &str,
        asset_name: &str,
        dest: &Path,
        label: &str,
    ) -> Result<DownloadStats, ForgeError> {
        let direct_url = release_download_url(forge_url, repo, tag, asset_name)?;
        match self.download_to_file_internal(
            &direct_url,
            dest,
            label,
            None,
            None,
            None,
            self.env.curl_max_time,
        ) {
            Ok(stats) => Ok(stats),
            Err(ForgeError::HttpStatus { status, .. })
                if is_auth_or_missing_status(status) && self.has_token_for(forge_url)? =>
            {
                let kind = self.effective_forge_kind(forge_url)?;
                let release = self.release_by_tag_api(forge_url, repo, tag)?;
                let asset = release
                    .assets
                    .iter()
                    .find(|a| a.name == asset_name)
                    .ok_or_else(|| ForgeError::AssetNotFound {
                        repo: repo.to_string(),
                        tag: tag.to_string(),
                        asset: asset_name.to_string(),
                    })?;
                let (api_asset_url, accept) = match kind {
                    ForgeKind::GitHub => {
                        let url = asset
                            .api_url
                            .as_deref()
                            .filter(|u| !u.is_empty())
                            .unwrap_or(&asset.browser_download_url);
                        (url, Some("application/octet-stream"))
                    }
                    ForgeKind::Forgejo => {
                        let url = if !asset.browser_download_url.is_empty() {
                            asset.browser_download_url.as_str()
                        } else {
                            asset.api_url.as_deref().unwrap_or("")
                        };
                        (url, Some("application/octet-stream"))
                    }
                };
                if api_asset_url.is_empty() {
                    return Err(ForgeError::AssetNotFound {
                        repo: repo.to_string(),
                        tag: tag.to_string(),
                        asset: asset_name.to_string(),
                    });
                }
                let auth = self.auth_header_for(kind);
                self.download_to_file_internal(
                    api_asset_url,
                    dest,
                    label,
                    auth.as_deref(),
                    accept,
                    Some(kind),
                    self.env.curl_max_time,
                )
            }
            Err(other) => Err(other),
        }
    }

    /// Stream a URL into `dest` in 32 KiB chunks with atomic rename, progress events, retries,
    /// and cancellation polling.
    pub fn download_to_file(
        &self,
        url: &str,
        dest: &Path,
        label: &str,
    ) -> Result<DownloadStats, ForgeError> {
        self.download_to_file_internal(url, dest, label, None, None, None, self.env.curl_max_time)
    }

    #[allow(clippy::too_many_arguments)]
    fn download_to_file_internal(
        &self,
        url: &str,
        dest: &Path,
        label: &str,
        auth_header: Option<&str>,
        accept: Option<&str>,
        api_kind: Option<ForgeKind>,
        timeout: Duration,
    ) -> Result<DownloadStats, ForgeError> {
        let max_attempts = self.env.retries.max(1);
        let mut delay = self.env.retry_delay;
        let parent = dest
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).map_err(|source| ForgeError::Io {
            path: parent.to_path_buf(),
            source,
        })?;

        for attempt in 1..=max_attempts {
            if let Some(code) = self.cancel.exit_code() {
                return Err(ForgeError::Cancelled(code));
            }
            if let Some(kind) = api_kind {
                self.check_rate_limit(kind)?;
            }

            let agent = self.build_agent(timeout);
            let result = self.attempt_download(
                &agent,
                url,
                dest,
                parent,
                label,
                auth_header,
                accept,
                api_kind,
            );
            match result {
                Ok(stats) => return Ok(stats),
                Err(err) if self.should_retry(&err) && attempt < max_attempts => {
                    self.emit_log(
                        LogLevel::Info,
                        format!(
                            "Retry {}/{max_attempts} in {}s",
                            attempt + 1,
                            delay.as_secs()
                        ),
                    );
                    sleep_with_cancel(delay, &self.cancel)?;
                    delay = delay.saturating_mul(2);
                }
                Err(err) => return Err(err),
            }
        }

        Err(ForgeError::Transport(
            "download retries exhausted".to_string(),
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn attempt_download(
        &self,
        agent: &Agent,
        url: &str,
        dest: &Path,
        parent: &Path,
        label: &str,
        auth_header: Option<&str>,
        accept: Option<&str>,
        api_kind: Option<ForgeKind>,
    ) -> Result<DownloadStats, ForgeError> {
        let (effective_url, response) =
            self.send_with_redirects(agent, url, false, auth_header, accept, false)?;
        let status = response.status().as_u16();
        if let Some(kind) = api_kind {
            self.trip_rate_limit_if_needed(kind, status, response.headers())?;
        } else if status == 429 {
            return Err(ForgeError::RateLimited {
                forge: "Remote".to_string(),
            });
        }
        if status >= 400 {
            return Err(ForgeError::HttpStatus {
                status,
                url: self.redactor.redact_line(&effective_url),
                message: response
                    .status()
                    .canonical_reason()
                    .unwrap_or("request failed")
                    .to_string(),
            });
        }

        let total = response.body().content_length();
        let mut reader = response.into_body().into_reader();
        let mut tmp = NamedTempFile::new_in(parent).map_err(|source| ForgeError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
        let mut buf = [0u8; DOWNLOAD_CHUNK_BYTES];
        let start = Instant::now();
        let mut last_emit = start;
        let mut done = 0u64;

        loop {
            if let Some(code) = self.cancel.exit_code() {
                return Err(ForgeError::Cancelled(code));
            }
            let n = reader.read(&mut buf).map_err(|err| {
                ForgeError::Transport(self.redactor.redact_line(&err.to_string()))
            })?;
            if n == 0 {
                break;
            }
            tmp.write_all(&buf[..n]).map_err(|source| ForgeError::Io {
                path: tmp.path().to_path_buf(),
                source,
            })?;
            done = done.saturating_add(n as u64);

            let now = Instant::now();
            if now.duration_since(last_emit) >= PROGRESS_EMIT_INTERVAL {
                self.emit_download_progress(label, done, total, now.duration_since(start));
                last_emit = now;
            }
        }

        tmp.flush().map_err(|source| ForgeError::Io {
            path: tmp.path().to_path_buf(),
            source,
        })?;
        tmp.as_file().sync_all().map_err(|source| ForgeError::Io {
            path: tmp.path().to_path_buf(),
            source,
        })?;
        tmp.persist(dest).map_err(|err| ForgeError::Io {
            path: dest.to_path_buf(),
            source: err.error,
        })?;

        let elapsed = start.elapsed();
        let bytes_per_sec = compute_speed(done, elapsed);
        self.emit_download_progress(label, done, total.or(Some(done)), elapsed);
        Ok(DownloadStats {
            bytes: done,
            elapsed,
            bytes_per_sec,
        })
    }

    fn emit_download_progress(
        &self,
        label: &str,
        bytes_done: u64,
        bytes_total: Option<u64>,
        elapsed: Duration,
    ) {
        let Some(ref tx) = self.events else {
            return;
        };
        let speed = compute_speed(bytes_done, elapsed);
        let percent = bytes_total
            .filter(|&t| t > 0)
            .map(|t| (bytes_done.saturating_mul(100) / t).min(100) as u8);
        let eta_seconds = match (bytes_total, speed) {
            (Some(t), s) if s > 0 && t >= bytes_done => Some((t - bytes_done) / s),
            _ => None,
        };
        let _ = tx.send(AppEvent::Progress {
            module: self.module,
            update: ProgressUpdate {
                phase: Some("download".to_string()),
                label: label.to_string(),
                percent,
                bytes_done: Some(bytes_done),
                bytes_total,
                bytes_per_sec: (speed > 0).then_some(speed),
                eta_seconds,
            },
        });
    }

    fn get_bytes_with_retry(
        &self,
        url: &str,
        auth_header: Option<&str>,
        accept: Option<&str>,
        api_kind: Option<ForgeKind>,
        limit_bytes: u64,
        timeout: Duration,
    ) -> Result<FetchBytesOutcome, ForgeError> {
        let max_attempts = self.env.retries.max(1);
        let mut delay = self.env.retry_delay;

        for attempt in 1..=max_attempts {
            if let Some(code) = self.cancel.exit_code() {
                return Err(ForgeError::Cancelled(code));
            }
            if let Some(kind) = api_kind {
                self.check_rate_limit(kind)?;
            }

            let agent = self.build_agent(timeout);
            let result = (|| -> Result<FetchBytesOutcome, ForgeError> {
                let (effective_url, response) =
                    self.send_with_redirects(&agent, url, false, auth_header, accept, false)?;
                let status = response.status().as_u16();
                if let Some(kind) = api_kind {
                    self.trip_rate_limit_if_needed(kind, status, response.headers())?;
                } else if status == 429 {
                    return Err(ForgeError::RateLimited {
                        forge: "Remote".to_string(),
                    });
                }
                if status == 404 {
                    return Ok(FetchBytesOutcome::NotFound {
                        url: self.redactor.redact_line(&effective_url),
                    });
                }
                if status >= 400 {
                    return Err(ForgeError::HttpStatus {
                        status,
                        url: self.redactor.redact_line(&effective_url),
                        message: response
                            .status()
                            .canonical_reason()
                            .unwrap_or("request failed")
                            .to_string(),
                    });
                }
                let mut reader = response.into_body().into_reader().take(limit_bytes + 1);
                let mut out = Vec::new();
                reader.read_to_end(&mut out).map_err(|err| {
                    ForgeError::Transport(self.redactor.redact_line(&err.to_string()))
                })?;
                if out.len() as u64 > limit_bytes {
                    return Err(ForgeError::Transport(format!(
                        "response exceeded {limit_bytes} byte limit"
                    )));
                }
                Ok(FetchBytesOutcome::Ok(out))
            })();

            match result {
                Ok(outcome) => return Ok(outcome),
                Err(err) if self.should_retry(&err) && attempt < max_attempts => {
                    self.emit_log(
                        LogLevel::Info,
                        format!(
                            "Retry {}/{max_attempts} in {}s",
                            attempt + 1,
                            delay.as_secs()
                        ),
                    );
                    sleep_with_cancel(delay, &self.cancel)?;
                    delay = delay.saturating_mul(2);
                }
                Err(err) => return Err(err),
            }
        }

        Err(ForgeError::Transport(
            "request retries exhausted".to_string(),
        ))
    }

    fn should_retry(&self, err: &ForgeError) -> bool {
        match err {
            ForgeError::HttpStatus { status, .. } => is_transient_status(*status),
            ForgeError::Transport(_) | ForgeError::Timeout(_) => true,
            _ => false,
        }
    }

    /// Download a `.sha256` sidecar URL and verify `file` against it.
    /// Returns `Ok(ChecksumOutcome::Missing)` when the sidecar returns HTTP 404 or is empty.
    pub fn verify_sha256_from_url(
        &self,
        file: &Path,
        sha_url: &str,
    ) -> Result<ChecksumOutcome, ForgeError> {
        self.verify_sha256_with_auth(
            file,
            sha_url,
            None,
            None,
            None,
            file.file_name().and_then(|n| n.to_str()),
        )
    }

    /// Verify a downloaded release asset's `.sha256` sidecar, falling back to authenticated API
    /// download on 401/403/404 when a matching forge token is configured.
    pub fn verify_sha256_for_release_asset(
        &self,
        file: &Path,
        forge_url: &str,
        repo: &str,
        tag: &str,
        sha_asset_name: &str,
    ) -> Result<ChecksumOutcome, ForgeError> {
        let sha_url = release_download_url(forge_url, repo, tag, sha_asset_name)?;
        let expected_asset_name = sha_asset_name
            .strip_suffix(".sha256")
            .filter(|s| !s.is_empty())
            .or_else(|| file.file_name().and_then(|n| n.to_str()));
        let direct =
            self.verify_sha256_with_auth(file, &sha_url, None, None, None, expected_asset_name);
        let direct_was_missing = matches!(&direct, Ok(ChecksumOutcome::Missing { .. }));
        let should_fallback = match &direct {
            Ok(ChecksumOutcome::Missing { .. }) => {
                !self.is_rate_limited() && self.has_token_for(forge_url)?
            }
            Err(ForgeError::HttpStatus { status, .. }) => {
                is_auth_or_missing_status(*status) && self.has_token_for(forge_url)?
            }
            _ => false,
        };
        if !should_fallback {
            return direct;
        }
        let fallback_res: Result<ChecksumOutcome, ForgeError> = (|| {
            let kind = self.effective_forge_kind(forge_url)?;
            let release = self.release_by_tag_api(forge_url, repo, tag)?;
            let Some(asset) = release.assets.iter().find(|a| a.name == sha_asset_name) else {
                return Ok(ChecksumOutcome::Missing {
                    url: self.redactor.redact_line(&sha_url),
                });
            };
            let api_asset_url = match kind {
                ForgeKind::GitHub => asset
                    .api_url
                    .as_deref()
                    .filter(|u| !u.is_empty())
                    .unwrap_or(&asset.browser_download_url),
                ForgeKind::Forgejo => {
                    if !asset.browser_download_url.is_empty() {
                        asset.browser_download_url.as_str()
                    } else {
                        asset.api_url.as_deref().unwrap_or("")
                    }
                }
            };
            if api_asset_url.is_empty() {
                return Ok(ChecksumOutcome::Missing {
                    url: self.redactor.redact_line(&sha_url),
                });
            }
            let auth = self.auth_header_for(kind);
            self.verify_sha256_with_auth(
                file,
                api_asset_url,
                auth.as_deref(),
                Some("application/octet-stream"),
                Some(kind),
                expected_asset_name,
            )
        })();

        match fallback_res {
            Err(ForgeError::HttpStatus { status, .. })
                if direct_was_missing && is_auth_or_missing_status(status) =>
            {
                direct
            }
            Err(ForgeError::RateLimited { .. }) if direct_was_missing => direct,
            other => other,
        }
    }

    fn verify_sha256_with_auth(
        &self,
        file: &Path,
        sha_url: &str,
        auth_header: Option<&str>,
        accept: Option<&str>,
        api_kind: Option<ForgeKind>,
        target_file_name: Option<&str>,
    ) -> Result<ChecksumOutcome, ForgeError> {
        let fetched = self.get_bytes_with_retry(
            sha_url,
            auth_header,
            accept,
            api_kind,
            MAX_CHECKSUM_BODY_BYTES,
            self.env.curl_max_time,
        )?;
        let bytes = match fetched {
            FetchBytesOutcome::NotFound { url } => return Ok(ChecksumOutcome::Missing { url }),
            FetchBytesOutcome::Ok(bytes) => bytes,
        };
        let text = String::from_utf8_lossy(&bytes);
        let Some(expected) = parse_checksum_text(&text, target_file_name)? else {
            return Ok(ChecksumOutcome::Missing {
                url: self.redactor.redact_line(sha_url),
            });
        };
        let actual = sha256_file(file)?;
        if actual != expected {
            return Err(ForgeError::ChecksumMismatch {
                file: file.to_path_buf(),
                expected,
                actual,
            });
        }
        Ok(ChecksumOutcome::Verified { expected, actual })
    }

    /// Extract a named regular executable binary from a `.tar.gz` archive safely into `dest`.
    pub fn extract_tar_gz_binary(
        &self,
        archive: &Path,
        binary: &str,
        dest: &Path,
    ) -> Result<(), ForgeError> {
        let _ = validate_path_segment(binary)
            .map_err(|_| ForgeError::Archive(format!("invalid binary name '{binary}'")))?;
        let file = File::open(archive).map_err(|source| ForgeError::Io {
            path: archive.to_path_buf(),
            source,
        })?;
        let decoder = GzDecoder::new(file);
        let mut tar = Archive::new(decoder);

        let entries = tar
            .entries()
            .map_err(|err| ForgeError::Archive(format!("failed to read archive: {err}")))?;
        for entry_res in entries {
            let mut entry = entry_res
                .map_err(|err| ForgeError::Archive(format!("corrupt archive entry: {err}")))?;
            if !entry.header().entry_type().is_file() {
                continue;
            }
            let path = entry
                .path()
                .map_err(|err| ForgeError::Archive(format!("invalid entry path: {err}")))?;
            let path_matches = path.file_name().and_then(|n| n.to_str()) == Some(binary);
            if !path_matches {
                continue;
            }
            if path.components().any(|c| {
                matches!(
                    c,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            }) {
                return Err(ForgeError::Archive(format!(
                    "unsafe path in archive: {}",
                    path.display()
                )));
            }

            let parent = dest
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            fs::create_dir_all(parent).map_err(|source| ForgeError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
            let mut tmp = NamedTempFile::new_in(parent).map_err(|source| ForgeError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
            io::copy(&mut entry, &mut tmp).map_err(|source| ForgeError::Io {
                path: tmp.path().to_path_buf(),
                source,
            })?;
            tmp.flush().map_err(|source| ForgeError::Io {
                path: tmp.path().to_path_buf(),
                source,
            })?;
            fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o755)).map_err(
                |source| ForgeError::Io {
                    path: tmp.path().to_path_buf(),
                    source,
                },
            )?;
            tmp.as_file().sync_all().map_err(|source| ForgeError::Io {
                path: tmp.path().to_path_buf(),
                source,
            })?;
            tmp.persist(dest).map_err(|err| ForgeError::Io {
                path: dest.to_path_buf(),
                source: err.error,
            })?;
            return Ok(());
        }

        Err(ForgeError::Archive(format!(
            "binary '{binary}' not found in archive {}",
            archive.display()
        )))
    }
}

enum FetchBytesOutcome {
    Ok(Vec<u8>),
    NotFound { url: String },
}

fn compute_speed(bytes: u64, elapsed: Duration) -> u64 {
    let secs = elapsed.as_secs_f64();
    if secs > 0.0 {
        (bytes as f64 / secs) as u64
    } else {
        0
    }
}
