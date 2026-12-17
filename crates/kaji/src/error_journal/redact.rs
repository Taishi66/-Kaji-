//! Fail-closed scrubbing for anything that leaves the machine in a report:
//! secrets are dropped whole (no prefix kept), URLs and internal host names
//! become placeholders, the home directory becomes `~` and the user name
//! `<user>`.

use std::sync::OnceLock;

use regex::Regex;

const REDACTED: &str = "[redacted]";

/// Words a user name could collide with in a report's own text.
const USER_NAME_COLLISIONS: [&str; 8] = [
    "kaji", "root", "user", "admin", "test", "runner", "ubuntu", "unknown",
];

struct Rules {
    header_line: Regex,
    bearer: Regex,
    basic: Regex,
    token_shapes: Regex,
    key_value: Regex,
    url_userinfo: Regex,
    url: Regex,
    email: Regex,
    unix_home: Regex,
    windows_home: Regex,
    internal_host: Regex,
    ipv4: Regex,
    backticked: Regex,
    long_quoted: Regex,
}

fn rules() -> &'static Rules {
    static RULES: OnceLock<Rules> = OnceLock::new();
    RULES.get_or_init(|| Rules {
        header_line: Regex::new(
            r#"(?im)\b(authorization|proxy-authorization|x-api-key|api-key|private-token|x-gitlab-token|x-redmine-api-key|cookie|set-cookie)\b(\s*[:=]\s*)[^\r\n]*"#,
        )
        .expect("static rule"),
        bearer: Regex::new(r"(?i)\bbearer\s+[A-Za-z0-9._~+/=\-]+").expect("static rule"),
        basic: Regex::new(r"(?i)\bbasic\s+[A-Za-z0-9+/=]{8,}").expect("static rule"),
        token_shapes: Regex::new(
            r"\b(?:glpat-[A-Za-z0-9_\-]+|gl[a-z]{2,4}-[A-Za-z0-9_\-]{10,}|sk-[A-Za-z0-9_\-]{6,}|sk_[A-Za-z0-9]{10,}|gh[pousr]_[A-Za-z0-9]{10,}|github_pat_[A-Za-z0-9_]{10,}|xox[abprs]-[A-Za-z0-9\-]{10,}|AKIA[0-9A-Z]{16}|AIza[0-9A-Za-z_\-]{30,}|eyJ[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9._\-]{10,})",
        )
        .expect("static rule"),
        key_value: Regex::new(
            r#"(?i)\b([A-Za-z0-9_\-]*(?:api[_\-]?key|apikey|token|secret|password|passwd|credential))\b(["']?\s*[:=]\s*["']?)[^"'\s,;}\]]+"#,
        )
        .expect("static rule"),
        url_userinfo: Regex::new(r"(?i)\b([a-z][a-z0-9+.\-]*://)[^/\s:@]+:[^/\s@]+@")
            .expect("static rule"),
        url: Regex::new(r#"(?i)\b(?:https?|wss?|ftp)://[^\s"'<>)\]`]+"#).expect("static rule"),
        email: Regex::new(r"\b[A-Za-z0-9._%+\-]+@[A-Za-z0-9.\-]+\.[A-Za-z]{2,}\b")
            .expect("static rule"),
        unix_home: Regex::new(r"/(?:Users|home)/[^/\s:'`\x22]+").expect("static rule"),
        windows_home: Regex::new(r"(?i)\b[A-Z]:\\Users\\[^\\\s]+").expect("static rule"),
        internal_host: Regex::new(
            r"(?i)\b[a-z0-9\-]+(?:\.[a-z0-9\-]+)*\.(?:local|lan|internal|intranet|intra|corp|home\.arpa|ts\.net)\b",
        )
        .expect("static rule"),
        ipv4: Regex::new(r"\b(?:25[0-5]|2[0-4]\d|1?\d?\d)(?:\.(?:25[0-5]|2[0-4]\d|1?\d?\d)){3}\b")
            .expect("static rule"),
        backticked: Regex::new(r"`[^`]*`").expect("static rule"),
        long_quoted: Regex::new(r#""[^"]{24,}""#).expect("static rule"),
    })
}

/// The placeholder a connector is reported as: its kind, never its host.
pub fn connector_placeholder(connector: &str) -> String {
    let lower = connector.to_ascii_lowercase();
    let kind = if lower.contains("gitlab") {
        "gitlab"
    } else if lower.contains("redmine") {
        "redmine"
    } else if lower.contains("sonar") {
        "sonar"
    } else if lower.contains("okd") || lower.contains("openshift") {
        "okd"
    } else {
        "connector"
    };
    format!("<{kind}>")
}

/// What a report hides about the machine it was written on.
#[derive(Debug, Clone, Default)]
pub struct Redactor {
    homes: Vec<String>,
    user: Option<String>,
    host: Option<String>,
    /// Configured connector hosts and the placeholder each becomes.
    connector_hosts: Vec<(String, String)>,
}

impl Redactor {
    pub fn from_environment() -> Self {
        let mut homes: Vec<String> = dirs::home_dir()
            .into_iter()
            .flat_map(|home| {
                let canonical = std::fs::canonicalize(&home).ok();
                [Some(home), canonical]
            })
            .flatten()
            .map(|home| home.to_string_lossy().trim_end_matches('/').to_string())
            .filter(|home| home.len() > 1)
            .collect();
        homes.sort_by_key(|home| std::cmp::Reverse(home.len()));
        homes.dedup();
        let user = std::env::var("USER")
            .or_else(|_| std::env::var("LOGNAME"))
            .or_else(|_| std::env::var("USERNAME"))
            .ok();
        Self {
            homes,
            user,
            host: Some(crate::session_context::session_host()),
            connector_hosts: Vec::new(),
        }
    }

    /// Adds the hosts of the connectors `config` declares (`connectors.<kind>.url`).
    pub fn with_connectors_of(mut self, config: &crate::config::Config) -> Self {
        let settings = config
            .get_param_from_files::<serde_json::Value>(
                crate::config::connectors::CONNECTORS_CONFIG_KEY,
            )
            .ok();
        if let Some(serde_json::Value::Object(kinds)) = settings {
            for (kind, settings) in kinds {
                let host = settings
                    .get("url")
                    .and_then(serde_json::Value::as_str)
                    .and_then(|url| url::Url::parse(url.trim()).ok())
                    .and_then(|url| url.host_str().map(str::to_string));
                if let Some(host) = host {
                    self.connector_hosts
                        .push((host, connector_placeholder(&kind)));
                }
            }
        }
        self.connector_hosts
            .sort_by_key(|(host, _)| std::cmp::Reverse(host.len()));
        self
    }

    #[cfg(test)]
    pub fn for_test(home: &str, user: &str, host: &str, connectors: &[(&str, &str)]) -> Self {
        Self {
            homes: vec![home.to_string()],
            user: Some(user.to_string()),
            host: Some(host.to_string()),
            connector_hosts: connectors
                .iter()
                .map(|(host, kind)| (host.to_string(), connector_placeholder(kind)))
                .collect(),
        }
    }

    fn url_placeholder(&self, url: &str) -> String {
        let host = url::Url::parse(url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_ascii_lowercase));
        host.and_then(|host| {
            self.connector_hosts
                .iter()
                .find(|(connector, _)| connector.eq_ignore_ascii_case(&host))
                .map(|(_, placeholder)| placeholder.clone())
        })
        .unwrap_or_else(|| "<url>".to_string())
    }

    pub fn apply(&self, text: &str) -> String {
        let rules = rules();
        let mut out = rules
            .header_line
            .replace_all(text, format!("$1$2{REDACTED}").as_str())
            .into_owned();
        out = rules
            .bearer
            .replace_all(&out, format!("Bearer {REDACTED}").as_str())
            .into_owned();
        out = rules
            .basic
            .replace_all(&out, format!("Basic {REDACTED}").as_str())
            .into_owned();
        out = rules.token_shapes.replace_all(&out, REDACTED).into_owned();
        out = rules
            .key_value
            .replace_all(&out, format!("$1$2{REDACTED}").as_str())
            .into_owned();
        out = rules
            .url_userinfo
            .replace_all(&out, format!("$1{REDACTED}@").as_str())
            .into_owned();
        out = rules
            .url
            .replace_all(&out, |caps: &regex::Captures| {
                self.url_placeholder(&caps[0])
            })
            .into_owned();
        for (host, placeholder) in &self.connector_hosts {
            out = replace_ignore_case(&out, host, placeholder);
        }
        out = rules.email.replace_all(&out, "<email>").into_owned();
        for home in &self.homes {
            out = out.replace(home.as_str(), "~");
        }
        out = rules.unix_home.replace_all(&out, "~").into_owned();
        out = rules.windows_home.replace_all(&out, "~").into_owned();
        if let Some(host) = self.host.as_deref().filter(|host| host.len() >= 3) {
            out = replace_whole_word(&out, host, "<host>");
        }
        out = rules.internal_host.replace_all(&out, "<host>").into_owned();
        out = rules.ipv4.replace_all(&out, "<ip>").into_owned();
        if let Some(user) = self.user.as_deref().filter(|user| {
            user.len() >= 3 && !USER_NAME_COLLISIONS.contains(&user.to_ascii_lowercase().as_str())
        }) {
            out = replace_whole_word(&out, user, "<user>");
        }
        out
    }
}

fn replace_ignore_case(text: &str, needle: &str, replacement: &str) -> String {
    match Regex::new(&format!("(?i){}", regex::escape(needle))) {
        Ok(pattern) => pattern.replace_all(text, replacement).into_owned(),
        Err(_) => text.replace(needle, replacement),
    }
}

fn replace_whole_word(text: &str, word: &str, replacement: &str) -> String {
    match Regex::new(&format!(r"(?i)\b{}\b", regex::escape(word))) {
        Ok(pattern) => pattern.replace_all(text, replacement).into_owned(),
        Err(_) => text.replace(word, replacement),
    }
}

/// The scrubbing applied when an entry is journaled: everything but the
/// configured connector hosts, which a report adds (reading the
/// configuration from a panic hook could re-enter it).
pub fn sanitize(text: &str) -> String {
    static ENVIRONMENT: OnceLock<Redactor> = OnceLock::new();
    ENVIRONMENT
        .get_or_init(Redactor::from_environment)
        .apply(text)
}

/// Drops quoted spans from a panic message: Rust quotes the value it choked
/// on, which may be anything the user typed or a file held.
pub fn elide_quoted(text: &str) -> String {
    let rules = rules();
    let out = rules.backticked.replace_all(text, "`…`");
    rules.long_quoted.replace_all(&out, "\"…\"").into_owned()
}

pub fn bounded(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push('…');
    out
}
