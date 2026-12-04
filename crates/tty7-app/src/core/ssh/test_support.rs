//! SSH connection and authentication fixtures.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use russh::Channel;
use russh::keys::PrivateKey;
use russh::keys::ssh_key::private::Ed25519Keypair;
use russh::server::{self, Auth, ChannelOpenHandle, Session};

use crate::core::ssh::{SshAuthMode, SshProxy, SshSpec};

use super::PromptBroker;
use super::session::ClientHandler;
use super::session::RemoteForwardTable;
use super::{ConnectionKey, SshConnection};

struct Sshd {
    unanswered: Vec<ChannelOpenHandle>,
}

impl server::Handler for Sshd {
    type Error = russh::Error;
    async fn auth_none(&mut self, _user: &str) -> Result<Auth, Self::Error> {
        Ok(Auth::Accept)
    }

    async fn channel_open_session(
        &mut self,
        _channel: Channel<server::Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.unanswered.push(reply);
        Ok(())
    }

    async fn channel_open_direct_tcpip(
        &mut self,
        _channel: Channel<server::Msg>,
        _host: &str,
        _port: u32,
        _origin: &str,
        _origin_port: u32,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.unanswered.push(reply);
        Ok(())
    }
}

pub struct FakeSshd {
    pub conn: Arc<SshConnection>,
}

impl FakeSshd {
    pub async fn connect_unanswering() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let mut config = server::Config::default();
        config.inactivity_timeout = None;
        config
            .keys
            .push(PrivateKey::from(Ed25519Keypair::from_seed(&[7; 32])));
        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let running = server::run_stream(
                Arc::new(config),
                socket,
                Sshd {
                    unanswered: Vec::new(),
                },
            )
            .await
            .unwrap();
            let _ = running.await;
        });
        let spec = spec_for(address.port());
        let forwards = RemoteForwardTable::default();
        let handler = ClientHandler {
            host: spec.host.clone(),
            port: spec.port,
            verify_host_keys: false,
            skip_banner: true,
            broker: PromptBroker::new(Box::new(|_, _| {})),
            remote_forwards: forwards.clone(),
        };
        let mut handle =
            russh::client::connect(Arc::new(russh::client::Config::default()), address, handler)
                .await
                .unwrap();
        assert!(handle.authenticate_none("tester").await.unwrap().success());
        Self {
            conn: SshConnection::new(handle, ConnectionKey::from_spec(&spec), forwards),
        }
    }
}

pub fn base_spec() -> SshSpec {
    SshSpec {
        host: "h".into(),
        port: 22,
        user: "u".into(),
        auth_mode: SshAuthMode::Auto,
        identity_files: vec![],
        password: None,
        key_passphrases: None,
        proxy: SshProxy::None,
        jump: None,
        forwards: vec![],
        keepalive_interval_s: None,
        keepalive_count_max: None,
        connect_timeout_s: None,
        algorithms: Default::default(),

        verify_host_keys: true,
        skip_banner: false,
        remote_clipboard_write: false,
        display_name: None,
        profile_id: None,
    }
}

fn spec_for(port: u16) -> SshSpec {
    let mut spec = base_spec();
    spec.host = "127.0.0.1".into();
    spec.port = port;
    spec.verify_host_keys = false;
    spec
}

/// What a password server was asked for, so a test can say not only what the
/// user was shown but what actually went out on the wire.
#[derive(Default)]
struct AuthCounts {
    passwords: AtomicUsize,
    kbdint: AtomicUsize,
}

/// A server that wants a password and offers `keyboard-interactive` as the
/// other way to hand it one, counting both.
///
/// This is the shape of the host in #820: OpenSSH with `PasswordAuthentication
/// yes` advertises both methods, and a client that treats them as two separate
/// questions asks the same person the same thing twice.
struct PasswordSshd {
    secret: String,
    counts: Arc<AuthCounts>,
}

impl PasswordSshd {
    fn reject() -> Auth {
        Auth::Reject {
            proceed_with_methods: Some(russh::MethodSet::from(
                &[
                    russh::MethodKind::Password,
                    russh::MethodKind::KeyboardInteractive,
                ][..],
            )),
            partial_success: false,
        }
    }
}

impl server::Handler for PasswordSshd {
    type Error = russh::Error;

    async fn auth_none(&mut self, _user: &str) -> Result<Auth, Self::Error> {
        Ok(Self::reject())
    }

    async fn auth_password(&mut self, _user: &str, password: &str) -> Result<Auth, Self::Error> {
        self.counts.passwords.fetch_add(1, Ordering::SeqCst);
        match password == self.secret {
            true => Ok(Auth::Accept),
            false => Ok(Self::reject()),
        }
    }

    async fn auth_keyboard_interactive<'a>(
        &'a mut self,
        _user: &str,
        _submethods: &str,
        response: Option<russh::server::Response<'a>>,
    ) -> Result<Auth, Self::Error> {
        self.counts.kbdint.fetch_add(1, Ordering::SeqCst);
        match response {
            // The opening request asks the question; only a client that got an
            // answer out of somebody comes back carrying one.
            None => Ok(Auth::Partial {
                name: "".into(),
                instructions: "".into(),
                prompts: vec![("Password: ".into(), false)].into(),
            }),
            Some(_) => Ok(Self::reject()),
        }
    }
}

/// A client handle parked on a password server with not one authentication
/// method run yet, so a test can drive [`super::auth::authenticate`] itself.
pub(crate) struct PasswordFake {
    pub(crate) handle: russh::client::Handle<ClientHandler>,
    pub spec: SshSpec,
    counts: Arc<AuthCounts>,
}

impl PasswordFake {
    pub async fn connect(secret: &str) -> PasswordFake {
        let counts = Arc::new(AuthCounts::default());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a loopback port");
        let addr = listener.local_addr().expect("bound address");

        let mut config = server::Config::default();
        config.inactivity_timeout = None;
        // Rejections are deliberately slow in the default config, and these
        // tests walk through several.
        config.auth_rejection_time = Duration::from_millis(0);
        config.auth_rejection_time_initial = Some(Duration::from_millis(0));
        config
            .keys
            .push(PrivateKey::from(Ed25519Keypair::from_seed(&[9; 32])));
        let handler = PasswordSshd {
            secret: secret.to_string(),
            counts: Arc::clone(&counts),
        };
        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.expect("accept the test client");
            let running = server::run_stream(Arc::new(config), socket, handler)
                .await
                .expect("server handshake");
            let _ = running.await;
        });

        let spec = spec_for(addr.port());
        let handler = ClientHandler {
            host: spec.host.clone(),
            port: spec.port,
            verify_host_keys: false,
            skip_banner: true,
            broker: PromptBroker::new(Box::new(|_, _| {})),
            remote_forwards: RemoteForwardTable::default(),
        };
        let handle =
            russh::client::connect(Arc::new(russh::client::Config::default()), addr, handler)
                .await
                .expect("client handshake");
        PasswordFake {
            handle,
            spec,
            counts,
        }
    }

    /// `userauth` requests the server saw, per method.
    pub fn password_attempts(&self) -> usize {
        self.counts.passwords.load(Ordering::SeqCst)
    }

    pub fn kbdint_attempts(&self) -> usize {
        self.counts.kbdint.load(Ordering::SeqCst)
    }
}
