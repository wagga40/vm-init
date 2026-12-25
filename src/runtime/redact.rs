use std::sync::OnceLock;

use regex::Regex;

const TOKEN_ENV_VARS: [&str; 3] = ["GH_TOKEN", "GITHUB_TOKEN", "FORGEJO_TOKEN"];

/// Strips known secret tokens, Authorization headers, URL userinfo, and secret query parameters.
#[derive(Debug, Clone, Default)]
pub struct Redactor {
    secrets: Vec<String>,
}

impl Redactor {
    /// Construct a redactor with explicit secret values (empty strings ignored).
    pub fn new<I, S>(secrets: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut list: Vec<String> = secrets
            .into_iter()
            .map(Into::into)
            .filter(|s| !s.is_empty())
            .collect();
        list.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        list.dedup();
        Self { secrets: list }
    }

    /// Construct a redactor seeded from `GH_TOKEN`, `GITHUB_TOKEN`, and `FORGEJO_TOKEN`.
    pub fn from_env() -> Self {
        let secrets = TOKEN_ENV_VARS
            .iter()
            .filter_map(|name| std::env::var(name).ok());
        Self::new(secrets)
    }

    /// Add another secret value while preserving longest-first matching order.
    pub fn with_secret(mut self, secret: impl Into<String>) -> Self {
        let value = secret.into();
        if !value.is_empty() && !self.secrets.iter().any(|s| s == &value) {
            self.secrets.push(value);
            self.secrets
                .sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        }
        self
    }

    /// Redact a single line of text.
    pub fn redact_line(&self, line: &str) -> String {
        let mut out = line.to_string();
        for secret in &self.secrets {
            if out.contains(secret.as_str()) {
                out = out.replace(secret.as_str(), "[redacted]");
            }
        }
        let out = auth_header_re().replace_all(&out, "${1}[redacted]");
        let out = url_userinfo_re().replace_all(&out, "${1}[redacted]@");
        query_secret_re()
            .replace_all(&out, "${1}[redacted]")
            .into_owned()
    }

    /// Redact multi-line text line by line, preserving original line terminators.
    pub fn redact_text(&self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        for segment in text.split_inclusive('\n') {
            if let Some(body) = segment.strip_suffix("\r\n") {
                out.push_str(&self.redact_line(body));
                out.push_str("\r\n");
            } else if let Some(body) = segment.strip_suffix('\n') {
                out.push_str(&self.redact_line(body));
                out.push('\n');
            } else {
                out.push_str(&self.redact_line(segment));
            }
        }
        out
    }
}

fn auth_header_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(Authorization:[^\S\r\n]*[^\s]+[^\S\r\n]+)[^\s]+")
            .expect("authorization regex must compile")
    })
}

fn url_userinfo_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(https?://)[^/\s]+@").expect("url userinfo regex must compile")
    })
}

fn query_secret_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)([?&](?:token|key|access_token)=)[^&\s]+")
            .expect("query secret regex must compile")
    })
}
