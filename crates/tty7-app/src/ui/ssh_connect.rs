use std::collections::HashMap;
use std::sync::Arc;

use crate::core::keychain::{CredentialStore, key_account_from_contents};
use crate::core::ssh::profile::{HostPort, SshProfile};
use crate::core::ssh::{SshAuthMode, SshProxy, SshSpec};

use super::app::Tty7App;

pub(crate) struct SshConnectionTest {
    pub profile: uuid::Uuid,
    pub window: gpui::AnyWindowHandle,
    pub result: Option<Result<(), String>>,
}

impl Tty7App {
    pub(crate) fn test_ssh_profile(
        &mut self,
        id: uuid::Uuid,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        use crate::core::session::RemoteTarget;
        use crate::ui::remote_connect;

        if self
            .ssh_test
            .as_ref()
            .is_some_and(|test| test.result.is_none())
        {
            return;
        }
        self.ssh_test = Some(SshConnectionTest {
            profile: id,
            window: window.window_handle(),
            result: None,
        });
        let target = RemoteTarget::Profile { id };
        let spec = match remote_connect::connection_spec(&target, cx) {
            Ok(spec) => spec,
            Err(error) => {
                self.ssh_test.as_mut().unwrap().result = Some(Err(error));
                cx.notify();
                return;
            }
        };
        let running = Arc::new(std::sync::atomic::AtomicBool::new(true));
        self.watch_for_remote_operation(target.host_id(), running.clone(), cx);
        let task = crate::core::server::runtime().spawn(async move {
            crate::core::ssh::SshManager::test_connection(
                &spec,
                Arc::new(remote_connect::GuiRouteAuth),
            )
            .await
        });
        cx.spawn(async move |this, cx| {
            let result = task
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result.map_err(|error| error.to_string()));
            running.store(false, std::sync::atomic::Ordering::Relaxed);
            let _ = this.update(cx, |this, cx| {
                this.ssh_test.as_mut().unwrap().result = Some(result);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Open the host form on a blank profile — the "add a host" route for
    /// everywhere outside the settings list, which is where the only `+` used
    /// to live.
    pub(crate) fn open_new_ssh_host(
        &mut self,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        self.open_ssh_profile_form(SshProfile::new(String::new()), window, cx);
    }
}

pub(crate) fn build_ssh_spec(
    profile: &SshProfile,
    profiles: &[SshProfile],
    store: &dyn CredentialStore,
    global_verify_host_keys: bool,
) -> SshSpec {
    let jump = profile.jump_host.map(|id| {
        let profile = profiles.iter().find(|profile| profile.id == id).unwrap();
        Box::new(build_ssh_spec(
            profile,
            profiles,
            store,
            global_verify_host_keys,
        ))
    });

    let mut spec = SshSpec {
        host: profile.host.clone(),
        port: profile.port,
        user: crate::core::ssh::profile::login_user(&profile.user),
        auth_mode: profile.auth,
        identity_files: profile.expanded_identity_files(),
        password: None,
        key_passphrases: None,
        proxy: map_proxy(profile),
        jump,
        forwards: profile.forwards.clone(),
        keepalive_interval_s: profile.keepalive_interval_s,
        keepalive_count_max: profile.keepalive_count_max,
        connect_timeout_s: profile.connect_timeout_s,
        algorithms: profile.algorithms.clone(),

        verify_host_keys: profile.verify_host_keys.unwrap_or(global_verify_host_keys),
        remote_clipboard_write: profile.remote_clipboard_write,
        // What the pane calls itself before the remote shell says anything.
        // A nameless profile falls back to its address.
        display_name: Some(match profile.name.trim() {
            "" => crate::core::ssh::profile::to_connect_string(profile),
            name => name.to_string(),
        }),
        profile_id: Some(profile.id),
    };
    load_ssh_credentials(&mut spec, &profile.user, store);
    spec
}

fn load_ssh_credentials(spec: &mut SshSpec, user: &str, store: &dyn CredentialStore) {
    if matches!(spec.auth_mode, SshAuthMode::Auto | SshAuthMode::Password) {
        spec.password = store
            .password_for(user, &spec.host, spec.port)
            .ok()
            .flatten();
    }
    if matches!(spec.auth_mode, SshAuthMode::Auto | SshAuthMode::PublicKey) {
        let paths = if spec.identity_files.is_empty() {
            crate::core::ssh::profile::default_identity_candidates()
        } else {
            spec.identity_files.clone()
        };
        let mut passphrases = HashMap::new();
        for path in paths {
            let Ok(bytes) = std::fs::read(&path) else {
                continue;
            };
            if let Ok(Some(passphrase)) =
                store.passphrase_for_key(&key_account_from_contents(&bytes))
            {
                passphrases.insert(path, passphrase);
            }
        }
        spec.key_passphrases = (!passphrases.is_empty()).then_some(passphrases);
    }
}

fn map_proxy(profile: &SshProfile) -> SshProxy {
    if let Some(command) = &profile.proxy_command {
        SshProxy::Command(command.clone())
    } else if let Some(HostPort { host, port }) = &profile.socks_proxy {
        SshProxy::Socks {
            host: host.clone(),
            port: *port,
        }
    } else if let Some(HostPort { host, port }) = &profile.http_proxy {
        SshProxy::Http {
            host: host.clone(),
            port: *port,
        }
    } else {
        SshProxy::None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::keychain::InMemoryCredentialStore;

    fn profile(name: &str, host: &str, user: &str) -> SshProfile {
        let mut p = SshProfile::new(name);
        p.host = host.into();
        p.user = user.into();
        p
    }

    #[test]
    fn resolves_stored_password_for_auto_and_password_modes() {
        let store = InMemoryCredentialStore::new();
        store
            .set_password("deploy", "10.0.0.5", 22, "hunter2")
            .unwrap();
        let mut p = profile("web", "10.0.0.5", "deploy");

        p.auth = SshAuthMode::Auto;
        let spec = build_ssh_spec(&p, &[], &store, true);
        assert_eq!(spec.password.as_deref(), Some("hunter2"));

        p.auth = SshAuthMode::Password;
        let spec = build_ssh_spec(&p, &[], &store, true);
        assert_eq!(spec.password.as_deref(), Some("hunter2"));

        p.auth = SshAuthMode::PublicKey;
        let spec = build_ssh_spec(&p, &[], &store, true);
        assert_eq!(spec.password, None);
    }

    /// A pane's route is built on the UI thread with the keychain left out of
    /// it; that must describe the same connection as the full spec with its
    /// secrets stripped, jump host and all.
    #[test]
    fn a_spec_built_without_credentials_is_the_full_one_stripped() {
        let store = InMemoryCredentialStore::new();
        store
            .set_password("deploy", "10.0.0.5", 22, "hunter2")
            .unwrap();
        store.set_password("ops", "bastion", 22, "s3cret").unwrap();
        let jump = profile("bastion", "bastion", "ops");
        let mut p = profile("web", "10.0.0.5", "deploy");
        p.jump_host = Some(jump.id);
        let profiles = [p.clone(), jump];

        let mut full = build_ssh_spec(&p, &profiles, &store, true);
        assert_eq!(full.password.as_deref(), Some("hunter2"));
        full.password = None;
        full.key_passphrases = None;
        let jump = full.jump.as_mut().unwrap();
        jump.password = None;
        jump.key_passphrases = None;
        assert_eq!(
            build_ssh_spec(&p, &profiles, &crate::core::keychain::NoCredentials, true),
            full
        );
    }

    /// The pane wears this until the remote shell titles itself, so a host
    /// nobody bothered to name still says where it went (#438). Every host
    /// imported from `~/.ssh/config` used to arrive nameless, and every one
    /// of them opened a tab called "tty7".
    #[test]
    fn a_spec_names_itself_after_the_profile_or_its_address() {
        let store = InMemoryCredentialStore::new();

        let named = profile("prod-web", "10.0.0.5", "deploy");
        let spec = build_ssh_spec(&named, &[], &store, true);
        assert_eq!(spec.display_name.as_deref(), Some("prod-web"));

        let mut nameless = profile("", "10.0.0.5", "deploy");
        let spec = build_ssh_spec(&nameless, &[], &store, true);
        assert_eq!(spec.display_name.as_deref(), Some("deploy@10.0.0.5"));

        nameless.port = 2222;
        let spec = build_ssh_spec(&nameless, &[], &store, true);
        assert_eq!(spec.display_name.as_deref(), Some("deploy@10.0.0.5:2222"));
    }

    /// Both halves of "remember passphrase" key the keychain entry off the
    /// *contents* of the key file, so the read-back here and the write in
    /// `ui::ssh_prompt` only ever meet if both expand a leading `~/` first.
    /// They do — `expanded_identity_files` runs the path through
    /// `expand_tilde` — and this pins that down from the outside: whichever
    /// way the profile spells the path, the spec lists it expanded and files
    /// the passphrase under that same string, which is the key the daemon's
    /// `spec.key_passphrases` lookup uses.
    #[test]
    fn a_tilde_and_an_absolute_identity_path_resolve_the_same_stored_passphrase() {
        let home = crate::core::ssh::profile::expand_tilde("~");
        let dir = tempfile::Builder::new()
            .prefix("tty7-key-test")
            .tempdir_in(&home)
            .expect("the home directory is writable");
        let key = dir.path().join("id_ed25519");
        std::fs::write(&key, b"-----BEGIN OPENSSH PRIVATE KEY-----\nencrypted\n")
            .expect("the temp directory is writable");

        let store = InMemoryCredentialStore::new();
        let account = key_account_from_contents(&std::fs::read(&key).unwrap());
        store.set_key_passphrase(&account, "pp").unwrap();

        let leaf = dir
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let mut p = profile("web", "10.0.0.5", "deploy");
        p.auth = SshAuthMode::PublicKey;

        for spelling in [
            format!("~/{leaf}/id_ed25519"),
            key.to_string_lossy().to_string(),
        ] {
            p.identity_files = vec![spelling.clone()];
            let spec = build_ssh_spec(&p, &[], &store, true);
            let listed = spec
                .identity_files
                .first()
                .expect("the profile lists one key");
            assert!(!listed.starts_with('~'), "{spelling} was left unexpanded");
            assert_eq!(
                spec.key_passphrases
                    .as_ref()
                    .and_then(|m| m.get(listed))
                    .map(String::as_str),
                Some("pp"),
                "{spelling} should resolve its stored passphrase"
            );
        }

        // A mode that will never offer the key does not go looking for its
        // secret either.
        p.auth = SshAuthMode::Password;
        assert!(
            build_ssh_spec(&p, &[], &store, true)
                .key_passphrases
                .is_none()
        );
    }

    #[test]
    fn resolves_jump_chain_into_nested_specs() {
        let bastion = profile("bastion", "bastion.example.com", "jump");
        let mut web = profile("web", "10.0.0.5", "deploy");
        web.jump_host = Some(bastion.id);

        let profiles = vec![bastion.clone(), web.clone()];
        let store = InMemoryCredentialStore::new();
        let spec = build_ssh_spec(&web, &profiles, &store, true);

        let jump = spec.jump.expect("jump host should resolve");
        assert_eq!(jump.host, "bastion.example.com");
        assert_eq!(jump.user, "jump");
        assert!(jump.jump.is_none());
    }

    #[test]
    fn jump_cycles_are_rejected_before_connecting() {
        let mut a = profile("a", "a.example.com", "u");
        let mut b = profile("b", "b.example.com", "u");
        a.jump_host = Some(b.id);
        b.jump_host = Some(a.id);
        assert!(crate::core::ssh::profile::validate_profiles(&mut [a, b]).is_err());
    }

    #[test]
    fn global_verify_host_keys_is_the_fallback() {
        let store = InMemoryCredentialStore::new();
        let mut p = profile("web", "h", "u");

        p.verify_host_keys = None;
        assert!(!build_ssh_spec(&p, &[], &store, false).verify_host_keys);
        assert!(build_ssh_spec(&p, &[], &store, true).verify_host_keys);

        p.verify_host_keys = Some(false);
        assert!(!build_ssh_spec(&p, &[], &store, true).verify_host_keys);
    }

    #[test]
    fn maps_proxy_precedence_command_over_socks_over_http() {
        let store = InMemoryCredentialStore::new();
        let mut p = profile("web", "h", "u");
        p.socks_proxy = Some(HostPort::new("socks", 1080));
        p.http_proxy = Some(HostPort::new("http", 8080));
        assert!(matches!(
            build_ssh_spec(&p, &[], &store, true).proxy,
            SshProxy::Socks { .. }
        ));
        p.proxy_command = Some("nc %h %p".into());
        assert!(matches!(
            build_ssh_spec(&p, &[], &store, true).proxy,
            SshProxy::Command(_)
        ));
    }

    #[test]
    fn invalid_proxy_ports_are_rejected_before_connecting() {
        let mut p = profile("web", "h", "u");
        p.socks_proxy = Some(HostPort::new("socks", 0));
        assert!(crate::core::ssh::profile::validate_profiles(&mut [p]).is_err());
    }
}
