use std::collections::{HashMap, HashSet};

use uuid::Uuid;

use crate::core::config::Config;
use crate::core::keychain::{CredentialStore, key_account_from_contents};
use crate::core::ssh::profile::{HostPort, SshProfile};
use crate::core::ssh::{SshAuthMode, SshProxy, SshSpec};

use super::app::Tty7App;

impl Tty7App {
    pub(crate) fn connect_ssh_profile(
        &mut self,
        profile_id: uuid::Uuid,
        cx: &mut gpui::Context<Self>,
    ) {
        let target = crate::core::session::RemoteTarget::Profile { id: profile_id };
        let Some(choice) = crate::ui::remote_connect::available_hosts(cx)
            .into_iter()
            .find(|choice| choice.target == target)
        else {
            return;
        };
        self.bump_ssh_frecency(profile_id, cx);
        self.connect_to_host(choice, cx);
    }

    pub(crate) fn quick_connect(
        &mut self,
        qc: crate::core::ssh::profile::QuickConnect,
        cx: &mut gpui::Context<Self>,
    ) {
        use crate::core::session::RemoteTarget;
        if qc.user.is_none()
            && qc.port.is_none()
            && let Some(profile) = cx
                .global::<Config>()
                .ssh_profiles
                .iter()
                .find(|p| p.name == qc.host)
        {
            self.connect_ssh_profile(profile.id, cx);
            return;
        }
        let target = RemoteTarget::Direct {
            user: qc.user.unwrap_or_default(),
            host: qc.host,
            port: qc.port.unwrap_or(22),
        };
        let label = target.to_string();
        self.connect_to_host(
            crate::ui::remote_connect::HostChoice {
                target,
                detail: label.clone(),
                label,
            },
            cx,
        );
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

    /// The host form for a machine you are looking at somewhere else: its own
    /// profile when it has one, otherwise a new profile prefilled from the
    /// address it was reached by. A hostname or password typed wrong used to
    /// be fixable only by finding the same host again in Settings (#438).
    pub(crate) fn edit_ssh_host_of_target(
        &mut self,
        target: &crate::core::session::RemoteTarget,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        use crate::core::session::RemoteTarget;
        match target {
            RemoteTarget::Profile { id } => self.open_ssh_profile_in_settings(*id, window, cx),
            RemoteTarget::Direct { user, host, port } => {
                let mut profile = SshProfile::new(String::new());
                profile.user = user.clone();
                profile.host = host.clone();
                profile.port = *port;
                let target = crate::core::ssh::profile::to_connect_string(&profile);
                self.open_ssh_profile_new_from_target(target, window, cx);
            }
        }
    }

    fn bump_ssh_frecency(&mut self, profile_id: uuid::Uuid, cx: &mut gpui::Context<Self>) {
        self.update_config(cx, |cfg| {
            let entry = cfg.ssh_profile_frecency.entry(profile_id).or_default();
            entry.count = entry.count.saturating_add(1);
            entry.last_used = crate::core::config::unix_now();
        });
    }
}

pub(crate) fn ssh_profiles_by_frecency(cx: &gpui::App) -> Vec<SshProfile> {
    let cfg = cx.global::<Config>();
    let now = crate::core::config::unix_now();
    let mut profiles = cfg.ssh_profiles.clone();
    profiles.sort_by(|a, b| {
        let score = |p: &SshProfile| {
            cfg.ssh_profile_frecency
                .get(&p.id)
                .map(|u| u.score(now))
                .unwrap_or(0.0)
        };
        score(b)
            .partial_cmp(&score(a))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    profiles
}

pub(crate) fn build_ssh_spec(
    profile: &SshProfile,
    profiles: &[SshProfile],
    store: &dyn CredentialStore,
    global_verify_host_keys: bool,
) -> SshSpec {
    let mut visited = HashSet::new();
    visited.insert(profile.id);
    build_spec_inner(
        profile,
        profiles,
        store,
        global_verify_host_keys,
        &mut visited,
    )
}

fn build_spec_inner(
    profile: &SshProfile,
    profiles: &[SshProfile],
    store: &dyn CredentialStore,
    global_verify_host_keys: bool,
    visited: &mut HashSet<Uuid>,
) -> SshSpec {
    let identity_files = profile.expanded_identity_files();

    let password = if matches!(profile.auth, SshAuthMode::Auto | SshAuthMode::Password) {
        store
            .password_for(&profile.user, &profile.host, profile.port)
            .ok()
            .flatten()
    } else {
        None
    };

    let mut key_passphrases: HashMap<String, String> = HashMap::new();
    if matches!(profile.auth, SshAuthMode::Auto | SshAuthMode::PublicKey) {
        // Whichever list the daemon will actually offer (#484, #513): the
        // profile's own files, or — only when it names none — the same
        // `~/.ssh` defaults, from the one shared candidate list. The daemon
        // looks passphrases up by the candidate string, so both sides must
        // spell them identically.
        let owned = identity_files.clone();
        let probed = if owned.is_empty() {
            crate::core::ssh::profile::default_identity_candidates()
        } else {
            owned
        };
        for path in &probed {
            let Ok(bytes) = std::fs::read(path) else {
                continue;
            };
            let account = key_account_from_contents(&bytes);
            if let Ok(Some(passphrase)) = store.passphrase_for_key(&account) {
                key_passphrases.insert(path.clone(), passphrase);
            }
        }
    }

    let jump = profile
        .jump_host
        .and_then(|id| {
            if visited.contains(&id) {
                return None;
            }
            profiles.iter().find(|p| p.id == id)
        })
        .map(|jp| {
            visited.insert(jp.id);
            Box::new(build_spec_inner(
                jp,
                profiles,
                store,
                global_verify_host_keys,
                visited,
            ))
        });

    SshSpec {
        host: profile.host.clone(),
        port: profile.port,
        user: crate::core::ssh::profile::login_user(&profile.user),
        auth_mode: profile.auth,
        identity_files,
        password,
        key_passphrases: (!key_passphrases.is_empty()).then_some(key_passphrases),
        proxy: map_proxy(profile),
        jump,
        forwards: profile.forwards.clone(),
        keepalive_interval_s: profile.keepalive_interval_s,
        keepalive_count_max: profile.keepalive_count_max,
        connect_timeout_s: profile.connect_timeout_s,
        algorithms: profile.algorithms.clone(),

        verify_host_keys: profile.verify_host_keys.unwrap_or(global_verify_host_keys),
        skip_banner: profile.skip_banner,
        remote_clipboard_write: profile.remote_clipboard_write,
        // What the pane calls itself before the remote shell says anything.
        // A nameless profile falls back to its address.
        display_name: Some(match profile.name.trim() {
            "" => crate::core::ssh::profile::to_connect_string(profile),
            name => name.to_string(),
        }),
        profile_id: Some(profile.id.to_string()),
    }
}

fn map_proxy(profile: &SshProfile) -> SshProxy {
    if let Some(cmd) = &profile.proxy_command {
        if !cmd.trim().is_empty() {
            return SshProxy::Command(cmd.clone());
        }
    }
    // Port 0 is not somewhere a proxy listens. The settings form used to write
    // it whenever the address had no port or an unparseable one, so configs
    // carrying it are already on disk; connecting direct is the honest reading
    // of an address that names nowhere.
    if let Some(HostPort { host, port }) = &profile.socks_proxy {
        if !host.is_empty() && *port != 0 {
            return SshProxy::Socks {
                host: host.clone(),
                port: *port,
            };
        }
    }
    if let Some(HostPort { host, port }) = &profile.http_proxy {
        if !host.is_empty() && *port != 0 {
            return SshProxy::Http {
                host: host.clone(),
                port: *port,
            };
        }
    }
    SshProxy::None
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

        let full = build_ssh_spec(&p, &profiles, &store, true);
        assert_eq!(full.password.as_deref(), Some("hunter2"));
        assert_eq!(
            build_ssh_spec(&p, &profiles, &crate::core::keychain::NoCredentials, true),
            full.without_secrets()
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
    fn jump_cycle_is_broken_not_infinite() {
        let mut a = profile("a", "a.example.com", "u");
        let mut b = profile("b", "b.example.com", "u");
        a.jump_host = Some(b.id);
        b.jump_host = Some(a.id);
        let profiles = vec![a.clone(), b.clone()];
        let store = InMemoryCredentialStore::new();

        let spec = build_ssh_spec(&a, &profiles, &store, true);
        let jump = spec.jump.expect("first hop resolves");
        assert_eq!(jump.host, "b.example.com");
        assert!(jump.jump.is_none(), "cycle back to `a` is cut");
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
    fn a_proxy_on_port_zero_is_no_proxy() {
        // What the settings form wrote for `proxy.example.com` before it
        // checked the port, and what is still sitting in configs saved then.
        let store = InMemoryCredentialStore::new();
        let mut p = profile("web", "h", "u");
        p.socks_proxy = Some(HostPort::new("socks", 0));
        assert!(matches!(
            build_ssh_spec(&p, &[], &store, true).proxy,
            SshProxy::None
        ));
        p.http_proxy = Some(HostPort::new("http", 8080));
        assert!(matches!(
            build_ssh_spec(&p, &[], &store, true).proxy,
            SshProxy::Http { .. }
        ));
    }
}
