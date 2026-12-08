use std::path::Path;

use russh::keys::ssh_key::{Algorithm, HashAlg, PublicKey};
use serde::{Deserialize, Serialize};
use tty7_common::config::{read_json, write_json};

static WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostKeyStatus {
    Known,
    Unknown,
    Changed {
        old_fingerprint_sha256: String,
    },
    /// The host is on file, but only under some *other* key algorithm.
    ///
    /// A server that grows an ed25519 key beside the ssh-rsa one it has always
    /// had has not been tampered with, and OpenSSH says so: it treats a key of
    /// an algorithm the host has no entry for as simply unknown, and saves the
    /// man-in-the-middle warning for a key that contradicts one on file. The
    /// algorithm travels with the status so the confirmation can name what the
    /// host was known by.
    ChangedAlgorithm {
        known_algorithm: String,
    },
    Revoked,
}

#[derive(Serialize, Deserialize)]
struct HostKey {
    host: String,
    port: u16,
    #[serde(serialize_with = "serialize_key", deserialize_with = "deserialize_key")]
    key: PublicKey,
    revoked: bool,
}

fn serialize_key<S: serde::Serializer>(key: &PublicKey, serializer: S) -> Result<S::Ok, S::Error> {
    key.to_openssh()
        .map_err(serde::ser::Error::custom)?
        .serialize(serializer)
}

fn deserialize_key<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<PublicKey, D::Error> {
    PublicKey::from_openssh(&String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
}

fn path() -> std::io::Result<std::path::PathBuf> {
    tty7_common::paths::config_path("ssh/host_keys.json")
        .ok_or_else(|| std::io::Error::other("SSH trust directory is unavailable"))
}

pub fn check(host: &str, port: u16, key: &PublicKey) -> HostKeyStatus {
    let entries = path().and_then(|path| Ok(read_json::<Vec<HostKey>>(&path)?.unwrap_or_default()));
    match entries {
        Ok(entries) => check_entries(&entries, host, port, key),
        Err(error) => {
            log::warn!("cannot read SSH trust records: {error}");
            HostKeyStatus::Unknown
        }
    }
}

fn check_entries(entries: &[HostKey], host: &str, port: u16, key: &PublicKey) -> HostKeyStatus {
    let mut known = false;
    let mut changed = None;
    let mut other_algorithm = None;
    for entry in entries
        .iter()
        .filter(|entry| entry.port == port && entry.host.eq_ignore_ascii_case(host))
    {
        if entry.revoked {
            if entry.key.key_data() == key.key_data() {
                return HostKeyStatus::Revoked;
            }
        } else if entry.key.algorithm() == key.algorithm() {
            if entry.key.key_data() == key.key_data() {
                known = true;
            } else if changed.is_none() {
                changed = Some(fingerprint_sha256(&entry.key));
            }
        } else if other_algorithm.is_none() {
            other_algorithm = Some(entry.key.algorithm().as_str().to_string());
        }
    }
    if known {
        HostKeyStatus::Known
    } else if let Some(old_fingerprint_sha256) = changed {
        HostKeyStatus::Changed {
            old_fingerprint_sha256,
        }
    } else if let Some(known_algorithm) = other_algorithm {
        HostKeyStatus::ChangedAlgorithm { known_algorithm }
    } else {
        HostKeyStatus::Unknown
    }
}

pub fn known_algorithms(host: &str, port: u16) -> Vec<Algorithm> {
    let entries = path().and_then(|path| Ok(read_json::<Vec<HostKey>>(&path)?.unwrap_or_default()));
    match entries {
        Ok(entries) => algorithms(&entries, host, port),
        Err(_) => Vec::new(),
    }
}

fn algorithms(entries: &[HostKey], host: &str, port: u16) -> Vec<Algorithm> {
    let mut out = Vec::new();
    for entry in entries.iter().filter(|entry| {
        !entry.revoked && entry.port == port && entry.host.eq_ignore_ascii_case(host)
    }) {
        let algorithm = entry.key.algorithm();
        if !out.contains(&algorithm) {
            out.push(algorithm);
        }
    }
    out
}

pub fn remember(host: &str, port: u16, key: &PublicKey) -> std::io::Result<()> {
    let _guard = WRITE_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let path = path()?;
    let mut entries = read_json::<Vec<HostKey>>(&path)?.unwrap_or_default();
    remember_in(&mut entries, host, port, key);
    write_json(&path, &entries, true)
}

fn remember_in(entries: &mut Vec<HostKey>, host: &str, port: u16, key: &PublicKey) {
    // A replacement removes only this endpoint's superseded key algorithm.
    // Revocations and keys of other algorithms remain in force.
    entries.retain(|entry| {
        entry.revoked
            || entry.port != port
            || !entry.host.eq_ignore_ascii_case(host)
            || entry.key.algorithm() != key.algorithm()
    });
    entries.push(HostKey {
        host: host.to_string(),
        port,
        key: key.clone(),
        revoked: false,
    });
}

pub fn fingerprint_sha256(key: &PublicKey) -> String {
    key.fingerprint(HashAlg::Sha256).to_string()
}

pub(super) fn import(
    source: &Path,
    profiles: &[super::profile::SshProfile],
) -> std::io::Result<()> {
    if profiles.is_empty() {
        return Ok(());
    }
    let contents = match std::fs::read_to_string(source) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let _guard = WRITE_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let path = path()?;
    let mut entries = read_json::<Vec<HostKey>>(&path)?.unwrap_or_default();
    // A newly imported alias can name an endpoint tty7 already knows.
    let imported: Vec<_> = imported_entries(&contents, profiles)
        .into_iter()
        .filter(|entry| {
            !entries.iter().any(|known| {
                known.port == entry.port && known.host.eq_ignore_ascii_case(&entry.host)
            })
        })
        .collect();
    if !imported.is_empty() {
        entries.extend(imported);
        write_json(&path, &entries, true)?;
    }
    Ok(())
}

fn imported_entries(contents: &str, profiles: &[super::profile::SshProfile]) -> Vec<HostKey> {
    use hmac::{KeyInit as _, Mac as _};
    use russh::keys::ssh_key::known_hosts::{HostPatterns, KnownHosts, Marker};

    let mut out: Vec<HostKey> = Vec::new();
    for entry in KnownHosts::new(contents).filter_map(Result::ok) {
        if entry.marker() == Some(&Marker::CertAuthority) {
            continue;
        }
        for profile in profiles {
            let token = if profile.port == 22 {
                profile.host.clone()
            } else {
                format!("[{}]:{}", profile.host, profile.port)
            };
            let matched = match entry.host_patterns() {
                HostPatterns::HashedName { salt, hash } => {
                    hmac::Hmac::<sha1::Sha1>::new_from_slice(salt).is_ok_and(|mac| {
                        mac.chain_update(token.as_bytes())
                            .verify_slice(hash)
                            .is_ok()
                    })
                }
                HostPatterns::Patterns(patterns) => {
                    let mut matched = false;
                    for pattern in patterns {
                        if let Some(excluded) = pattern.strip_prefix('!') {
                            if host_glob_matches(excluded, &token) {
                                matched = false;
                                break;
                            }
                        } else if host_glob_matches(pattern, &token) {
                            matched = true;
                        }
                    }
                    matched
                }
            };
            let revoked = entry.marker() == Some(&Marker::Revoked);
            if matched
                && !out.iter().any(|known| {
                    known.port == profile.port
                        && known.host.eq_ignore_ascii_case(&profile.host)
                        && known.key.key_data() == entry.public_key().key_data()
                        && known.revoked == revoked
                })
            {
                out.push(HostKey {
                    host: profile.host.clone(),
                    port: profile.port,
                    key: entry.public_key().clone(),
                    revoked,
                });
            }
        }
    }
    out
}

fn host_glob_matches(pattern: &str, token: &str) -> bool {
    if !pattern.as_bytes().iter().any(|&b| b == b'*' || b == b'?') {
        return pattern.eq_ignore_ascii_case(token);
    }
    glob_match(pattern.as_bytes(), token.as_bytes())
}

fn glob_match(pattern: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut star_t = 0usize;
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == b'?' || pattern[p].eq_ignore_ascii_case(&text[t])) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == b'*' {
            star = Some(p);
            star_t = t;
            p += 1;
        } else if let Some(sp) = star {
            p = sp + 1;
            star_t += 1;
            t = star_t;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == b'*' {
        p += 1;
    }
    p == pattern.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check_in_str(contents: &str, host: &str, port: u16, key: &PublicKey) -> HostKeyStatus {
        let mut profile = super::super::profile::SshProfile::new("test");
        profile.host = host.to_string();
        profile.port = port;
        check_entries(&imported_entries(contents, &[profile]), host, port, key)
    }

    fn known_algorithms_in_str(contents: &str, host: &str, port: u16) -> Vec<Algorithm> {
        let mut profile = super::super::profile::SshProfile::new("test");
        profile.host = host.to_string();
        profile.port = port;
        algorithms(&imported_entries(contents, &[profile]), host, port)
    }
    const KEY_A: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIPXO/kBX63iuiTczoR6uNdl3wAFK7tGWz70jCKkKlw5r";
    const KEY_B: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIEUVe8YNCi/DX61b+J6+ou0f0kCiuYE2/+p0qCIU6fN4";

    fn key(s: &str) -> PublicKey {
        PublicKey::from_openssh(s).unwrap()
    }

    #[test]
    fn plaintext_known_and_unknown_and_changed() {
        let ka = key(KEY_A);
        let kb = key(KEY_B);
        let file = format!("example.com {KEY_A}\n");

        assert_eq!(
            check_in_str(&file, "example.com", 22, &ka),
            HostKeyStatus::Known
        );
        assert_eq!(
            check_in_str(&file, "other.com", 22, &ka),
            HostKeyStatus::Unknown
        );
        match check_in_str(&file, "example.com", 22, &kb) {
            HostKeyStatus::Changed { .. } => {}
            other => panic!("expected Changed, got {other:?}"),
        }
    }

    const KEY_ECDSA: &str = "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBCdv5xfuuCGyVbYZSTqcFjQWE7YtIsx8fqlXF1+v728j1RUnELLVrmgsC6gZ0zObXAzJ39JEynaQv9tf/v16V58=";

    /// Not `Changed`, which is the man-in-the-middle alarm: a host that has
    /// grown a second key type has not contradicted anything on file, and
    /// OpenSSH asks the same mild question it asks about any unseen key.
    #[test]
    fn a_key_of_a_new_algorithm_is_flagged_as_the_algorithm_being_new() {
        let file = format!("example.com {KEY_A}\n");
        match check_in_str(&file, "example.com", 22, &key(KEY_ECDSA)) {
            HostKeyStatus::ChangedAlgorithm {
                known_algorithm, ..
            } => assert_eq!(known_algorithm, "ssh-ed25519"),
            other => panic!("expected ChangedAlgorithm, got {other:?}"),
        }
        let file = format!("example.com {KEY_A}\nexample.com {KEY_ECDSA}\n");
        assert_eq!(
            check_in_str(&file, "example.com", 22, &key(KEY_ECDSA)),
            HostKeyStatus::Known
        );
    }

    #[test]
    fn a_different_key_of_the_same_algorithm_is_still_a_change() {
        let file = format!("example.com {KEY_A}\n");
        match check_in_str(&file, "example.com", 22, &key(KEY_B)) {
            HostKeyStatus::Changed {
                old_fingerprint_sha256,
            } => assert_eq!(old_fingerprint_sha256, fingerprint_sha256(&key(KEY_A))),
            other => panic!("expected Changed, got {other:?}"),
        }
    }

    /// The downgrade this split has to not open: an attacker offering a key of
    /// an algorithm the host also has an entry for gets the full alarm, however
    /// many other-algorithm lines sit alongside it.
    #[test]
    fn a_same_algorithm_mismatch_outranks_an_other_algorithm_entry() {
        let file = format!("example.com {KEY_ECDSA}\nexample.com {KEY_A}\n");
        match check_in_str(&file, "example.com", 22, &key(KEY_B)) {
            HostKeyStatus::Changed { .. } => {}
            other => panic!("expected Changed, got {other:?}"),
        }
    }

    #[test]
    fn known_algorithms_lists_each_algorithm_once_in_file_order() {
        let file = format!(
            "example.com {KEY_ECDSA}\nexample.com {KEY_A}\nexample.com {KEY_B}\nother.com {KEY_A}\n"
        );
        let algs = known_algorithms_in_str(&file, "example.com", 22);
        assert_eq!(
            algs.iter().map(|a| a.as_str()).collect::<Vec<_>>(),
            vec!["ecdsa-sha2-nistp256", "ssh-ed25519"]
        );
        assert!(known_algorithms_in_str(&file, "nowhere.com", 22).is_empty());
    }

    #[test]
    fn known_algorithms_ignores_revoked_and_cert_authority_lines() {
        let file = format!("@revoked example.com {KEY_A}\n@cert-authority example.com {KEY_B}\n");
        assert!(known_algorithms_in_str(&file, "example.com", 22).is_empty());
    }

    #[test]
    fn non_default_port_uses_bracket_syntax() {
        let ka = key(KEY_A);
        let file = format!("[example.com]:2222 {KEY_A}\n");
        assert_eq!(
            check_in_str(&file, "example.com", 2222, &ka),
            HostKeyStatus::Known
        );
        assert_eq!(
            check_in_str(&file, "example.com", 22, &ka),
            HostKeyStatus::Unknown
        );
    }

    #[test]
    fn revoked_line_hard_rejects_the_matching_key() {
        let ka = key(KEY_A);
        let file = format!("@revoked example.com {KEY_A}\n");
        assert_eq!(
            check_in_str(&file, "example.com", 22, &ka),
            HostKeyStatus::Revoked
        );
    }

    #[test]
    fn revoked_takes_precedence_over_an_earlier_trusted_line() {
        let ka = key(KEY_A);
        let file = format!("example.com {KEY_A}\n@revoked example.com {KEY_A}\n");
        assert_eq!(
            check_in_str(&file, "example.com", 22, &ka),
            HostKeyStatus::Revoked
        );
    }

    #[test]
    fn cert_authority_line_is_skipped_not_flagged_as_changed() {
        let ka = key(KEY_A);
        let file = format!("@cert-authority example.com {KEY_B}\n");
        assert_eq!(
            check_in_str(&file, "example.com", 22, &ka),
            HostKeyStatus::Unknown
        );
    }

    #[test]
    fn comment_lines_are_ignored() {
        let ka = key(KEY_A);
        let file = format!("# a comment\n\nexample.com {KEY_A}\n");
        assert_eq!(
            check_in_str(&file, "example.com", 22, &ka),
            HostKeyStatus::Known
        );
    }

    #[test]
    fn hashed_host_matches_via_hmac_sha1() {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        use hmac::{KeyInit as _, Mac as _};
        let token = "example.com";
        let salt = b"0123456789abcdef1234";
        let hash = hmac::Hmac::<sha1::Sha1>::new_from_slice(salt)
            .unwrap()
            .chain_update(token.as_bytes())
            .finalize()
            .into_bytes();
        let line = format!(
            "|1|{}|{} {KEY_A}\n",
            STANDARD.encode(salt),
            STANDARD.encode(hash)
        );
        let ka = key(KEY_A);
        assert_eq!(
            check_in_str(&line, "example.com", 22, &ka),
            HostKeyStatus::Known
        );
        assert_eq!(
            check_in_str(&line, "nope.com", 22, &ka),
            HostKeyStatus::Unknown
        );
    }

    #[test]
    fn remembering_preserves_other_hosts_and_replaces_the_old_key() {
        let mut entries = vec![
            HostKey {
                host: "other.com".into(),
                port: 22,
                key: key(KEY_A),
                revoked: false,
            },
            HostKey {
                host: "example.com".into(),
                port: 22,
                key: key(KEY_A),
                revoked: false,
            },
            HostKey {
                host: "example.com".into(),
                port: 22,
                key: key(KEY_ECDSA),
                revoked: false,
            },
            HostKey {
                host: "example.com".into(),
                port: 22,
                key: key(KEY_A),
                revoked: true,
            },
        ];
        remember_in(&mut entries, "example.com", 22, &key(KEY_B));
        let json = serde_json::to_string(&entries).unwrap();
        let entries: Vec<HostKey> = serde_json::from_str(&json).unwrap();
        assert_eq!(
            check_entries(&entries, "other.com", 22, &key(KEY_A)),
            HostKeyStatus::Known
        );
        assert_eq!(
            check_entries(&entries, "example.com", 22, &key(KEY_B)),
            HostKeyStatus::Known
        );
        assert_eq!(
            check_entries(&entries, "example.com", 22, &key(KEY_A)),
            HostKeyStatus::Revoked
        );
        assert_eq!(
            check_entries(&entries, "example.com", 22, &key(KEY_ECDSA)),
            HostKeyStatus::Known
        );
        assert!(
            !entries.iter().any(|entry| entry.host == "example.com"
                && !entry.revoked
                && entry.key == key(KEY_A))
        );
    }

    #[test]
    fn wildcard_star_matches_hostname_glob() {
        let ka = key(KEY_A);
        let file = format!("*.example.com {KEY_A}\n");
        assert_eq!(
            check_in_str(&file, "web1.example.com", 22, &ka),
            HostKeyStatus::Known
        );
        assert_eq!(
            check_in_str(&file, "a.b.example.com", 22, &ka),
            HostKeyStatus::Known
        );
        assert_eq!(
            check_in_str(&file, "web1.example.org", 22, &ka),
            HostKeyStatus::Unknown
        );
    }

    #[test]
    fn wildcard_question_matches_single_char() {
        let ka = key(KEY_A);
        let file = format!("host? {KEY_A}\n");
        assert_eq!(check_in_str(&file, "host1", 22, &ka), HostKeyStatus::Known);
        assert_eq!(check_in_str(&file, "host", 22, &ka), HostKeyStatus::Unknown);
        assert_eq!(
            check_in_str(&file, "host12", 22, &ka),
            HostKeyStatus::Unknown
        );
    }

    #[test]
    fn negated_pattern_disqualifies_the_line() {
        let ka = key(KEY_A);
        let file = format!("*.example.com,!secret.example.com {KEY_A}\n");
        assert_eq!(
            check_in_str(&file, "web.example.com", 22, &ka),
            HostKeyStatus::Known
        );
        assert_eq!(
            check_in_str(&file, "secret.example.com", 22, &ka),
            HostKeyStatus::Unknown
        );
    }

    #[test]
    fn host_match_is_case_insensitive() {
        let ka = key(KEY_A);
        let file = format!("Example.COM {KEY_A}\n");
        assert_eq!(
            check_in_str(&file, "example.com", 22, &ka),
            HostKeyStatus::Known
        );
    }

    #[test]
    fn comma_list_of_hosts_matches_any_member() {
        let ka = key(KEY_A);
        let file = format!("alpha.example.com,10.0.0.5 {KEY_A}\n");
        assert_eq!(
            check_in_str(&file, "10.0.0.5", 22, &ka),
            HostKeyStatus::Known
        );
    }

    #[test]
    fn glob_matcher_edge_cases() {
        assert!(glob_match(b"*", b""));
        assert!(glob_match(b"*", b"anything"));
        assert!(glob_match(b"a*c", b"ac"));
        assert!(glob_match(b"a*c", b"abbbc"));
        assert!(!glob_match(b"a*c", b"abbb"));
        assert!(glob_match(b"a?c", b"abc"));
        assert!(!glob_match(b"a?c", b"ac"));
    }
}
