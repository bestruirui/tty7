use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha512};

pub const SERVICE_PASSWORD: &str = "tty7-ssh";
pub const SERVICE_KEY_PASSPHRASE: &str = "tty7-ssh-key";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum CredentialKind {
    #[default]
    Password,
    KeyPassphrase,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct CredentialRef {
    #[serde(deserialize_with = "tty7_common::config::de_lenient")]
    pub kind: CredentialKind,
    pub account: String,
}

impl Default for CredentialRef {
    fn default() -> Self {
        Self {
            kind: CredentialKind::Password,
            account: String::new(),
        }
    }
}

impl CredentialRef {
    pub fn password(user: &str, host: &str, port: u16) -> Self {
        Self {
            kind: CredentialKind::Password,
            account: endpoint_account(user, host, port),
        }
    }

    pub fn key_passphrase(key_sha512_hex: impl Into<String>) -> Self {
        Self {
            kind: CredentialKind::KeyPassphrase,
            account: key_sha512_hex.into(),
        }
    }
}

pub fn endpoint_account(user: &str, host: &str, port: u16) -> String {
    format!("{user}@{host}:{port}")
}

pub fn key_account_from_contents(key_bytes: &[u8]) -> String {
    let digest = Sha512::digest(key_bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

#[cfg(test)]
mod credential_reference_tests {
    use super::*;

    #[test]
    fn endpoint_and_key_accounts_are_stable() {
        assert_eq!(
            endpoint_account("deploy", "10.0.0.5", 22),
            "deploy@10.0.0.5:22"
        );
        assert_eq!(
            endpoint_account("deploy", "10.0.0.5", 2222),
            "deploy@10.0.0.5:2222"
        );

        let a = key_account_from_contents(b"-----BEGIN OPENSSH PRIVATE KEY-----\n");
        let b = key_account_from_contents(b"-----BEGIN OPENSSH PRIVATE KEY-----\n");
        assert_eq!(a, b);
        assert_eq!(a.len(), 128);
        assert!(
            a.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
        assert_ne!(a, key_account_from_contents(b"different"));
    }

    #[test]
    fn credential_ref_round_trips_and_hides_secret() {
        let cref = CredentialRef::password("deploy", "10.0.0.5", 22);
        let json = serde_json::to_string(&cref).unwrap();
        assert!(json.contains("deploy@10.0.0.5:22"));
        assert!(json.contains("password"));
        let back: CredentialRef = serde_json::from_str(&json).unwrap();
        assert_eq!(back, cref);

        let lenient: CredentialRef =
            serde_json::from_str(r#"{"kind":"bogus","account":"x"}"#).unwrap();
        assert_eq!(lenient.kind, CredentialKind::Password);
        assert_eq!(lenient.account, "x");
    }
}

#[derive(Debug)]
pub enum CredentialError {
    Backend(String),
}

impl std::fmt::Display for CredentialError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CredentialError::Backend(reason) => write!(f, "credential store error: {reason}"),
        }
    }
}

impl std::error::Error for CredentialError {}

pub type CredentialResult<T> = Result<T, CredentialError>;

pub trait CredentialStore: Send + Sync {
    fn get(&self, service: &str, account: &str) -> CredentialResult<Option<String>>;

    fn set(&self, service: &str, account: &str, secret: &str) -> CredentialResult<()>;

    fn delete(&self, service: &str, account: &str) -> CredentialResult<()>;

    fn password_for(&self, user: &str, host: &str, port: u16) -> CredentialResult<Option<String>> {
        self.get(SERVICE_PASSWORD, &endpoint_account(user, host, port))
    }

    fn set_password(
        &self,
        user: &str,
        host: &str,
        port: u16,
        secret: &str,
    ) -> CredentialResult<CredentialRef> {
        let credential = CredentialRef::password(user, host, port);
        self.set(SERVICE_PASSWORD, &credential.account, secret)?;
        Ok(credential)
    }

    fn delete_password(&self, user: &str, host: &str, port: u16) -> CredentialResult<()> {
        self.delete(SERVICE_PASSWORD, &endpoint_account(user, host, port))
    }

    fn passphrase_for_key(&self, key_sha512_hex: &str) -> CredentialResult<Option<String>> {
        self.get(SERVICE_KEY_PASSPHRASE, key_sha512_hex)
    }

    fn set_key_passphrase(
        &self,
        key_sha512_hex: &str,
        secret: &str,
    ) -> CredentialResult<CredentialRef> {
        self.set(SERVICE_KEY_PASSPHRASE, key_sha512_hex, secret)?;
        Ok(CredentialRef::key_passphrase(key_sha512_hex.to_string()))
    }

    fn delete_key_passphrase(&self, key_sha512_hex: &str) -> CredentialResult<()> {
        self.delete(SERVICE_KEY_PASSPHRASE, key_sha512_hex)
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct OsCredentialStore;

impl CredentialStore for OsCredentialStore {
    fn get(&self, service: &str, account: &str) -> CredentialResult<Option<String>> {
        let entry = keyring::Entry::new(service, account)
            .map_err(|e| CredentialError::Backend(e.to_string()))?;
        match entry.get_password() {
            Ok(secret) => Ok(Some(secret)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(CredentialError::Backend(e.to_string())),
        }
    }

    fn set(&self, service: &str, account: &str, secret: &str) -> CredentialResult<()> {
        let entry = keyring::Entry::new(service, account)
            .map_err(|e| CredentialError::Backend(e.to_string()))?;
        entry
            .set_password(secret)
            .map_err(|e| CredentialError::Backend(e.to_string()))
    }

    fn delete(&self, service: &str, account: &str) -> CredentialResult<()> {
        let entry = keyring::Entry::new(service, account)
            .map_err(|e| CredentialError::Backend(e.to_string()))?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(CredentialError::Backend(e.to_string())),
        }
    }
}

/// A store with nothing in it, for building a spec whose secrets are going to
/// be stripped anyway. Asking the real one costs a trip to `securityd` per
/// credential, and the callers that want no secrets are the ones on the UI
/// thread.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoCredentials;

impl CredentialStore for NoCredentials {
    fn get(&self, _service: &str, _account: &str) -> CredentialResult<Option<String>> {
        Ok(None)
    }

    fn set(&self, _service: &str, _account: &str, _secret: &str) -> CredentialResult<()> {
        Err(CredentialError::Backend(
            "this store holds no credentials".into(),
        ))
    }

    fn delete(&self, _service: &str, _account: &str) -> CredentialResult<()> {
        Ok(())
    }
}

#[cfg(test)]
#[derive(Debug, Default)]
pub struct InMemoryCredentialStore {
    entries: std::sync::Mutex<std::collections::HashMap<(String, String), String>>,
}

#[cfg(test)]
impl InMemoryCredentialStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.entries
            .lock()
            .expect("credential store poisoned")
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
impl CredentialStore for InMemoryCredentialStore {
    fn get(&self, service: &str, account: &str) -> CredentialResult<Option<String>> {
        let entries = self.entries.lock().expect("credential store poisoned");
        Ok(entries
            .get(&(service.to_string(), account.to_string()))
            .cloned())
    }

    fn set(&self, service: &str, account: &str, secret: &str) -> CredentialResult<()> {
        let mut entries = self.entries.lock().expect("credential store poisoned");
        entries.insert(
            (service.to_string(), account.to_string()),
            secret.to_string(),
        );
        Ok(())
    }

    fn delete(&self, service: &str, account: &str) -> CredentialResult<()> {
        let mut entries = self.entries.lock().expect("credential store poisoned");
        entries.remove(&(service.to_string(), account.to_string()));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_memory_store_get_set_delete() {
        let store = InMemoryCredentialStore::new();
        assert!(store.is_empty());

        assert_eq!(store.password_for("deploy", "host", 22).unwrap(), None);

        let cref = store.set_password("deploy", "host", 22, "hunter2").unwrap();
        assert_eq!(cref, CredentialRef::password("deploy", "host", 22));
        assert_eq!(
            store.password_for("deploy", "host", 22).unwrap().as_deref(),
            Some("hunter2")
        );

        store.set_password("deploy", "host", 22, "newpass").unwrap();
        assert_eq!(store.len(), 1);
        assert_eq!(
            store.password_for("deploy", "host", 22).unwrap().as_deref(),
            Some("newpass")
        );

        store.delete_password("deploy", "host", 22).unwrap();
        assert_eq!(store.password_for("deploy", "host", 22).unwrap(), None);
        store.delete_password("deploy", "host", 22).unwrap();
        assert!(store.is_empty());
    }

    #[test]
    fn key_passphrase_helpers_use_the_key_service() {
        let store = InMemoryCredentialStore::new();
        let key_id = key_account_from_contents(b"encrypted-key-bytes");
        assert_eq!(store.passphrase_for_key(&key_id).unwrap(), None);

        let cref = store.set_key_passphrase(&key_id, "s3cret").unwrap();
        assert_eq!(cref.kind, CredentialKind::KeyPassphrase);
        assert_eq!(
            store.passphrase_for_key(&key_id).unwrap().as_deref(),
            Some("s3cret")
        );

        store.set_password("deploy", "host", 22, "pw").unwrap();
        assert_eq!(store.len(), 2);

        store.delete_key_passphrase(&key_id).unwrap();
        assert_eq!(store.passphrase_for_key(&key_id).unwrap(), None);
    }
}
