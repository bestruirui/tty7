use super::{SshAlgorithms, SshAuthMode, SshForwardRule};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::core::keychain::CredentialRef;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct SshProfile {
    #[serde(default = "new_id")]
    pub id: Uuid,
    pub name: String,
    pub group: Option<String>,

    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    pub user: String,
    pub jump_host: Option<Uuid>,
    pub proxy_command: Option<String>,
    pub socks_proxy: Option<HostPort>,
    pub http_proxy: Option<HostPort>,

    #[serde(deserialize_with = "tty7_common::config::de_lenient")]
    pub auth: SshAuthMode,
    pub identity_files: Vec<String>,
    pub credential_ref: Option<CredentialRef>,

    pub forwards: Vec<SshForwardRule>,

    pub keepalive_interval_s: Option<u32>,
    pub keepalive_count_max: Option<u32>,
    pub connect_timeout_s: Option<u32>,
    pub warn_on_close: Option<bool>,
    pub skip_banner: bool,
    /// Permit programs on this host to write image data to the local system
    /// clipboard with OSC 5522. Off by default because terminal output is
    /// otherwise enough to replace data outside the terminal.
    pub remote_clipboard_write: bool,

    pub algorithms: SshAlgorithms,
    pub verify_host_keys: Option<bool>,
}

impl Default for SshProfile {
    fn default() -> Self {
        Self {
            id: new_id(),
            name: String::new(),
            group: None,
            host: String::new(),
            port: default_port(),
            user: String::new(),
            jump_host: None,
            proxy_command: None,
            socks_proxy: None,
            http_proxy: None,
            auth: SshAuthMode::Auto,
            identity_files: Vec::new(),
            credential_ref: None,
            forwards: Vec::new(),
            keepalive_interval_s: None,
            keepalive_count_max: None,
            connect_timeout_s: None,
            warn_on_close: None,
            skip_banner: false,
            remote_clipboard_write: false,
            algorithms: SshAlgorithms::default(),
            verify_host_keys: None,
        }
    }
}

impl SshProfile {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ..Self::default()
        }
    }

    pub fn expanded_identity_files(&self) -> Vec<String> {
        self.identity_files
            .iter()
            .map(|f| expand_identity_placeholders(f, &self.host, &self.user))
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct HostPort {
    pub host: String,
    pub port: u16,
}

impl Default for HostPort {
    fn default() -> Self {
        Self {
            host: String::new(),
            port: 0,
        }
    }
}

impl HostPort {
    pub fn new(host: impl Into<String>, port: u16) -> Self {
        Self {
            host: host.into(),
            port,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickConnect {
    pub user: Option<String>,
    pub host: String,
    pub port: Option<u16>,
}

impl QuickConnect {
    pub fn port_or_default(&self) -> u16 {
        self.port.unwrap_or(22)
    }
}

pub fn parse_quick_connect(input: &str) -> Option<QuickConnect> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let body = trimmed
        .strip_prefix("ssh://")
        .or_else(|| trimmed.strip_prefix("SSH://"))
        .unwrap_or(trimmed);

    let (user, hostport) = match body.rfind('@') {
        Some(ix) => {
            let u = &body[..ix];
            let user = if u.is_empty() {
                None
            } else {
                Some(u.to_string())
            };
            (user, &body[ix + 1..])
        }
        None => (None, body),
    };

    let (host, port) = split_host_port(hostport)?;
    if host.is_empty() {
        return None;
    }
    Some(QuickConnect { user, host, port })
}

fn split_host_port(hostport: &str) -> Option<(String, Option<u16>)> {
    if hostport.is_empty() {
        return Some((String::new(), None));
    }
    if let Some(rest) = hostport.strip_prefix('[') {
        let close = rest.find(']')?;
        let host = rest[..close].to_string();
        let after = &rest[close + 1..];
        let port = match after.strip_prefix(':') {
            Some(p) => Some(parse_port(p)?),
            None if after.is_empty() => None,
            None => return None,
        };
        return Some((host, port));
    }
    match hostport.matches(':').count() {
        0 => Some((hostport.to_string(), None)),
        1 => {
            let (h, p) = hostport.split_once(':').expect("one colon present");
            Some((h.to_string(), Some(parse_port(p)?)))
        }
        _ => Some((hostport.to_string(), None)),
    }
}

fn parse_port(s: &str) -> Option<u16> {
    s.parse::<u16>().ok().filter(|&p| p != 0)
}

/// The user a profile logs in as: its own, or — left blank, as the form's
/// "resolved at connect" says — this machine's login name, the way `ssh`
/// itself does. Sending the blank on was an empty user name the server
/// refused, reported as every key being rejected.
pub fn login_user(profile_user: &str) -> String {
    if !profile_user.trim().is_empty() {
        return profile_user.to_string();
    }
    ["USER", "LOGNAME", "USERNAME"]
        .iter()
        .filter_map(|var| std::env::var(var).ok())
        .map(|name| name.trim().to_string())
        .find(|name| !name.is_empty())
        .unwrap_or_default()
}

pub fn to_connect_string(profile: &SshProfile) -> String {
    let host = if profile.host.contains(':') {
        format!("[{}]", profile.host)
    } else {
        profile.host.clone()
    };
    let mut out = String::new();
    if !profile.user.is_empty() {
        out.push_str(&profile.user);
        out.push('@');
    }
    out.push_str(&host);
    if profile.port != 22 {
        out.push(':');
        out.push_str(&profile.port.to_string());
    }
    out
}

#[cfg(test)]
use tty7_common::paths::default_identity_candidates_in;
pub use tty7_common::paths::{
    default_identity_candidates, expand_identity_placeholders, expand_tilde,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_blank_user_logs_in_as_this_machines_user() {
        assert_eq!(login_user("deploy"), "deploy");
        let here = login_user("");
        assert!(!here.is_empty(), "a blank user must resolve to someone");
        assert_eq!(login_user("  "), here);
    }

    #[test]
    fn quick_connect_parses_basic_forms() {
        let q = parse_quick_connect("deploy@10.0.0.5").unwrap();
        assert_eq!(q.user.as_deref(), Some("deploy"));
        assert_eq!(q.host, "10.0.0.5");
        assert_eq!(q.port, None);
        assert_eq!(q.port_or_default(), 22);

        let q = parse_quick_connect("deploy@10.0.0.5:2222").unwrap();
        assert_eq!(q.user.as_deref(), Some("deploy"));
        assert_eq!(q.host, "10.0.0.5");
        assert_eq!(q.port, Some(2222));

        let q = parse_quick_connect("example.com").unwrap();
        assert_eq!(q.user, None);
        assert_eq!(q.host, "example.com");
        assert_eq!(q.port, None);

        let q = parse_quick_connect("example.com:8022").unwrap();
        assert_eq!(q.user, None);
        assert_eq!(q.host, "example.com");
        assert_eq!(q.port, Some(8022));
    }

    #[test]
    fn quick_connect_strips_scheme_and_whitespace() {
        let q = parse_quick_connect("  ssh://deploy@host:22 ").unwrap();
        assert_eq!(q.user.as_deref(), Some("deploy"));
        assert_eq!(q.host, "host");
        assert_eq!(q.port, Some(22));
    }

    #[test]
    fn quick_connect_at_in_username_uses_last_at() {
        let q = parse_quick_connect("me@corp.com@bastion").unwrap();
        assert_eq!(q.user.as_deref(), Some("me@corp.com"));
        assert_eq!(q.host, "bastion");
        assert_eq!(q.port, None);

        let q = parse_quick_connect("@host").unwrap();
        assert_eq!(q.user, None);
        assert_eq!(q.host, "host");
    }

    #[test]
    fn quick_connect_ipv6_bracket_form() {
        let q = parse_quick_connect("[::1]:2222").unwrap();
        assert_eq!(q.user, None);
        assert_eq!(q.host, "::1");
        assert_eq!(q.port, Some(2222));

        let q = parse_quick_connect("root@[fe80::1]").unwrap();
        assert_eq!(q.user.as_deref(), Some("root"));
        assert_eq!(q.host, "fe80::1");
        assert_eq!(q.port, None);

        let q = parse_quick_connect("[2001:db8::dead:beef]:22").unwrap();
        assert_eq!(q.host, "2001:db8::dead:beef");
        assert_eq!(q.port, Some(22));

        let q = parse_quick_connect("fe80::1").unwrap();
        assert_eq!(q.host, "fe80::1");
        assert_eq!(q.port, None);
    }

    #[test]
    fn quick_connect_rejects_bad_ports_and_empties() {
        assert!(parse_quick_connect("").is_none());
        assert!(parse_quick_connect("   ").is_none());
        assert!(parse_quick_connect("host:70000").is_none());
        assert!(parse_quick_connect("host:0").is_none());
        assert!(parse_quick_connect("host:ssh").is_none());
        assert!(parse_quick_connect("deploy@").is_none());
        assert_eq!(parse_quick_connect("host:65535").unwrap().port, Some(65535));
    }

    #[test]
    fn connect_string_omits_default_user_and_port() {
        let mut p = SshProfile::new("prod");
        p.host = "10.0.0.5".to_string();
        p.user = "deploy".to_string();
        p.port = 22;
        assert_eq!(to_connect_string(&p), "deploy@10.0.0.5");

        p.port = 2222;
        assert_eq!(to_connect_string(&p), "deploy@10.0.0.5:2222");

        p.user = String::new();
        p.port = 22;
        assert_eq!(to_connect_string(&p), "10.0.0.5");

        p.host = "::1".to_string();
        p.user = "root".to_string();
        p.port = 2200;
        let s = to_connect_string(&p);
        assert_eq!(s, "root@[::1]:2200");
        let q = parse_quick_connect(&s).unwrap();
        assert_eq!(q.user.as_deref(), Some("root"));
        assert_eq!(q.host, "::1");
        assert_eq!(q.port, Some(2200));
    }

    #[test]
    fn identity_placeholder_expansion() {
        let home = expand_tilde("~");
        assert_eq!(
            expand_identity_placeholders("~/.ssh/id_%h", "example.com", "deploy"),
            format!("{home}/.ssh/id_example.com")
        );
        assert_eq!(
            expand_identity_placeholders("~/keys/%r@%h.pem", "host", "alice"),
            format!("{home}/keys/alice@host.pem")
        );
        assert_eq!(
            expand_identity_placeholders("100%%-%d-%h", "h", "u"),
            "100%-%d-h"
        );
        assert_eq!(expand_identity_placeholders("%h", "%r", "u"), "%r");
        assert_eq!(
            expand_identity_placeholders("/abs/.ssh/id_ed25519", "h", "u"),
            "/abs/.ssh/id_ed25519"
        );
    }

    #[test]
    fn expand_tilde_only_touches_a_leading_tilde() {
        let home = expand_tilde("~");
        assert!(!home.is_empty() && home != "~");
        assert_eq!(expand_tilde("~/.ssh/id"), format!("{home}/.ssh/id"));
        assert_eq!(expand_tilde("/a/~/b"), "/a/~/b");
        assert_eq!(expand_tilde("~user/x"), "~user/x");
        assert_eq!(expand_tilde("/abs/path"), "/abs/path");
    }

    #[test]
    fn default_identity_candidates_are_ordered_and_home_relative() {
        assert_eq!(
            default_identity_candidates_in("/home/me"),
            vec![
                "/home/me/.ssh/id_ed25519".to_string(),
                "/home/me/.ssh/id_ecdsa".to_string(),
                "/home/me/.ssh/id_rsa".to_string()
            ]
        );
        // A trailing separator must not double up, and the strings must be
        // exactly what an explicit `~/.ssh/...` entry expands to, because
        // `key_passphrases` is keyed on them.
        assert_eq!(
            default_identity_candidates_in("/home/me/"),
            default_identity_candidates_in("/home/me")
        );
    }

    #[test]
    fn profile_expanded_identity_files_uses_own_host_user() {
        let mut p = SshProfile::new("x");
        p.host = "srv".to_string();
        p.user = "bob".to_string();
        p.identity_files = vec![
            "~/.ssh/id_%r_%h".to_string(),
            "~/.ssh/id_ed25519".to_string(),
        ];
        let home = expand_tilde("~");
        assert_eq!(
            p.expanded_identity_files(),
            vec![
                format!("{home}/.ssh/id_bob_srv"),
                format!("{home}/.ssh/id_ed25519")
            ]
        );
    }

    #[test]
    fn profile_serde_defaults_and_round_trip() {
        let p: SshProfile = serde_json::from_str(r#"{"name":"min","host":"h"}"#).unwrap();
        assert_eq!(p.name, "min");
        assert_eq!(p.host, "h");
        assert_eq!(p.port, 22);
        assert_eq!(p.auth, SshAuthMode::Auto);
        assert!(p.credential_ref.is_none());
        assert!(!p.remote_clipboard_write);

        let p: SshProfile =
            serde_json::from_str(r#"{"name":"old","host":"h","use_system_ssh":true}"#).unwrap();
        assert_eq!(p.name, "old");
        assert_eq!(p.host, "h");

        let p: SshProfile =
            serde_json::from_str(r#"{"name":"x","host":"h","auth":"bogus"}"#).unwrap();
        assert_eq!(p.auth, SshAuthMode::Auto);

        let mut original = SshProfile::new("full");
        original.host = "10.0.0.9".to_string();
        original.user = "deploy".to_string();
        original.port = 2222;
        original.auth = SshAuthMode::PublicKey;
        original.identity_files = vec!["~/.ssh/id_%h".to_string()];
        original.forwards = vec![SshForwardRule {
            kind: crate::core::ssh::SshForwardKind::Remote,
            bind_host: "127.0.0.1".into(),
            bind_port: 8080,
            target_host: "10.0.0.1".into(),
            target_port: 80,
            description: Some("web".to_string()),
            enabled: false,
        }];
        original.socks_proxy = Some(HostPort::new("proxy", 1080));
        original.algorithms.kex = vec!["curve25519-sha256".to_string()];
        original.credential_ref = Some(CredentialRef::password("deploy", "10.0.0.9", 2222));
        original.remote_clipboard_write = true;

        let json = serde_json::to_string(&original).unwrap();
        let back: SshProfile = serde_json::from_str(&json).unwrap();
        assert_eq!(back, original);
    }

    #[test]
    fn auth_mode_kebab_case_serialization() {
        assert_eq!(
            serde_json::to_string(&SshAuthMode::PublicKey).unwrap(),
            "\"public-key\""
        );
        assert_eq!(
            serde_json::to_string(&SshAuthMode::KeyboardInteractive).unwrap(),
            "\"keyboard-interactive\""
        );
        let m: SshAuthMode = serde_json::from_str("\"agent\"").unwrap();
        assert_eq!(m, SshAuthMode::Agent);
    }
}

fn new_id() -> Uuid {
    Uuid::new_v4()
}

fn default_port() -> u16 {
    22
}
