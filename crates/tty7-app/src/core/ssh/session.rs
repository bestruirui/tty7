use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use super::known_hosts::{self, HostKeyStatus};
use crate::core::ssh::{AuthPromptKind, AuthResponse};
use russh::Channel;
use russh::client::{ChannelOpenHandle, Msg, Session};
use russh::keys::{PublicKey, PublicKeyOrCertificate};

use super::{ConnectionKey, PromptBroker};
use crate::core::ssh::SshSpec;

/// How long a channel open may wait for the server's answer before the
/// connection it was asked on is written off. Only for the opens the server
/// answers by itself (session) — not direct-tcpip, whose
/// answer waits on a connect of the server's own.
///
/// One round trip on a healthy link. A connection whose peer stopped
/// answering — a stalled path, a host that rebooted under it — never answers
/// and never errors either: its TCP socket stays established for as long as
/// nothing is sent on it, and russh waits on the confirmation for ever. Every
/// open on such a connection used to hang, the cache kept handing it out, and
/// the link it backed showed "connected" while nothing could reach the
/// machine.
#[cfg(not(test))]
const CHANNEL_OPEN_TIMEOUT: Duration = Duration::from_secs(20);
#[cfg(test)]
const CHANNEL_OPEN_TIMEOUT: Duration = Duration::from_secs(2);

pub struct SshConnection {
    /// Not behind a lock. Every request on it takes `&self` and waits on a
    /// reply of its own, and a lock held across that wait — a full network
    /// round trip — made every pane on the connection open its channel after
    /// the one before it: a workspace of twenty tabs on a 300ms link took ten
    /// seconds to come back, one tab at a time.
    handle: russh::client::Handle<ClientHandler>,
    key: ConnectionKey,
    remote_forwards: RemoteForwardTable,
    alive: AtomicBool,
}

impl SshConnection {
    pub(super) fn new(
        handle: russh::client::Handle<ClientHandler>,
        key: ConnectionKey,
        remote_forwards: RemoteForwardTable,
    ) -> Arc<Self> {
        Arc::new(Self {
            handle,
            key,
            remote_forwards,
            alive: AtomicBool::new(true),
        })
    }

    pub fn key(&self) -> &ConnectionKey {
        &self.key
    }

    pub fn is_alive(&self) -> bool {
        if !self.alive.load(Ordering::SeqCst) {
            return false;
        }
        !self.handle.is_closed()
    }

    pub(super) fn mark_dead(&self) {
        self.alive.store(false, Ordering::SeqCst);
    }

    pub async fn open_session_channel(&self) -> Result<Channel<Msg>, russh::Error> {
        match tokio::time::timeout(CHANNEL_OPEN_TIMEOUT, self.handle.channel_open_session()).await {
            Ok(result) => result,
            Err(_) => {
                self.mark_dead();
                Err(russh::Error::ConnectionTimeout)
            }
        }
    }

    /// Not bounded by [`CHANNEL_OPEN_TIMEOUT`]: the server answers a
    /// direct-tcpip open only once its own connect to `host:port` succeeds or
    /// fails, and a target that drops SYNs keeps it waiting a TCP connect
    /// timeout — a minute or more — on a perfectly healthy link. Writing the
    /// connection off then would stop every forward on it (they quit once it
    /// reads dead) and send the next pane to dial and authenticate afresh. A
    /// peer that really has stopped answering is caught by the keepalive,
    /// which fails this open along with the session.
    pub async fn open_direct_tcpip(
        &self,
        host: &str,
        port: u16,
    ) -> Result<Channel<Msg>, russh::Error> {
        self.handle
            .channel_open_direct_tcpip(
                host.to_string(),
                u32::from(port),
                "127.0.0.1".to_string(),
                0,
            )
            .await
    }

    pub async fn add_remote_forward(
        &self,
        bind_host: &str,
        bind_port: u16,
    ) -> Result<(u16, tokio::sync::mpsc::UnboundedReceiver<Channel<Msg>>), String> {
        let (send, receive) = tokio::sync::mpsc::unbounded_channel();
        if !self.remote_forwards.register(bind_host, bind_port, send) {
            return Err(format!(
                "remote forward {bind_host}:{bind_port} already exists on this connection"
            ));
        }
        let requested = self
            .handle
            .tcpip_forward(bind_host.to_string(), u32::from(bind_port))
            .await;
        match requested {
            Ok(assigned) => {
                let real = if bind_port == 0 {
                    assigned as u16
                } else {
                    bind_port
                };
                if real != bind_port {
                    self.remote_forwards.rekey(bind_host, bind_port, real);
                }
                Ok((real, receive))
            }
            Err(e) => {
                self.remote_forwards.unregister(bind_host, bind_port);
                Err(format!("{e}"))
            }
        }
    }

    pub async fn cancel_remote_forward(&self, bind_host: &str, bind_port: u16) {
        self.remote_forwards.unregister(bind_host, bind_port);
        let _ = self
            .handle
            .cancel_tcpip_forward(bind_host.to_string(), u32::from(bind_port))
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::ssh::test_support::FakeSshd;

    #[tokio::test]
    async fn an_open_the_peer_never_answers_retires_the_connection() {
        let sshd = FakeSshd::connect_unanswering().await;
        assert!(sshd.conn.is_alive());

        let opened =
            tokio::time::timeout(CHANNEL_OPEN_TIMEOUT * 2, sshd.conn.open_session_channel())
                .await
                .expect("the open waited on a peer that will never answer");
        assert!(
            matches!(opened, Err(russh::Error::ConnectionTimeout)),
            "the open must give up: {opened:?}"
        );
        assert!(
            !sshd.conn.is_alive(),
            "a connection that stopped answering must not be handed out again"
        );
    }

    /// A direct-tcpip open waits on the server's own connect to the target,
    /// which can outlast the open timeout on a healthy link. Retiring the
    /// connection for that would stop every forward on it.
    #[tokio::test]
    async fn a_slow_forward_target_does_not_retire_the_connection() {
        let sshd = FakeSshd::connect_unanswering().await;

        let opened = tokio::time::timeout(
            CHANNEL_OPEN_TIMEOUT * 2,
            sshd.conn.open_direct_tcpip("10.255.255.1", 80),
        )
        .await;
        assert!(opened.is_err(), "the open is still waiting on the target");
        assert!(
            sshd.conn.is_alive(),
            "a forward target that is slow to answer says nothing about the link"
        );
    }
}

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

pub struct SshManager {
    conns: Mutex<HashMap<ConnectionKey, Arc<tokio::sync::Mutex<Weak<SshConnection>>>>>,
}

impl SshManager {
    pub fn global() -> &'static SshManager {
        static MANAGER: OnceLock<SshManager> = OnceLock::new();
        MANAGER.get_or_init(|| SshManager {
            conns: Mutex::new(HashMap::new()),
        })
    }

    pub fn handle(&self) -> tokio::runtime::Handle {
        crate::core::server::runtime().handle().clone()
    }

    pub async fn connect(
        &self,
        spec: &SshSpec,
        auth: Arc<dyn super::auth::AuthResponder>,
    ) -> io::Result<Arc<SshConnection>> {
        let broker_slot = Arc::new(OnceLock::<Weak<PromptBroker>>::new());
        let responses = broker_slot.clone();
        let target = spec.clone();
        let broker = PromptBroker::new(Box::new(move |request_id, prompt| {
            let (auth, target, responses) = (auth.clone(), target.clone(), responses.clone());
            std::thread::spawn(move || {
                let response = auth.respond(&target, &prompt);
                if let Some(broker) = responses.get().and_then(Weak::upgrade) {
                    broker.deliver(request_id, response);
                }
            });
        }));
        let _ = broker_slot.set(Arc::downgrade(&broker));
        self.open_connection(spec, &broker)
            .await
            .map_err(io::Error::other)
    }

    pub fn open_connection<'a>(
        &'a self,
        spec: &'a SshSpec,
        broker: &'a Arc<PromptBroker>,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<Arc<SshConnection>>> + Send + 'a>> {
        Box::pin(async move {
            let key = ConnectionKey::from_spec(spec);
            let slot = {
                let mut map = self.conns.lock().unwrap();
                map.entry(key.clone()).or_default().clone()
            };
            let mut guard = slot.lock_owned().await;
            if let Some(conn) = guard.upgrade()
                && conn.is_alive()
            {
                return Ok(conn);
            }

            let has_proxy_command = matches!(&spec.proxy, crate::core::ssh::SshProxy::Command(_));
            let jump = match &spec.jump {
                Some(jump_spec) if !has_proxy_command => {
                    Some(self.open_connection(jump_spec, broker).await?)
                }
                _ => None,
            };

            let budget = spec
                .connect_timeout_s
                .filter(|v| *v > 0)
                .map(|v| Duration::from_secs(u64::from(v)))
                .unwrap_or(DEFAULT_CONNECT_TIMEOUT);
            let remote_forwards = RemoteForwardTable::default();
            let handler = ClientHandler {
                host: spec.host.clone(),
                port: spec.port,
                verify_host_keys: spec.verify_host_keys,
                skip_banner: spec.skip_banner,
                broker: broker.clone(),
                remote_forwards: remote_forwards.clone(),
            };
            let mut handshake = std::pin::pin!(super::connect::handshake(spec, jump, handler));
            let mut remaining = budget;
            const TICK: Duration = Duration::from_millis(200);
            let mut handle = loop {
                match tokio::time::timeout(TICK, handshake.as_mut()).await {
                    Ok(Ok(h)) => break h,
                    Ok(Err(e)) => return Err(e),
                    Err(_) if broker.has_pending() => {}
                    Err(_) => {
                        remaining = remaining.saturating_sub(TICK);
                        if remaining.is_zero() {
                            return Err(anyhow::anyhow!("connection timed out"));
                        }
                    }
                }
            };

            super::auth::authenticate(&mut handle, spec, broker)
                .await
                .map_err(anyhow::Error::msg)?;

            let conn = SshConnection::new(handle, key, remote_forwards);
            *guard = Arc::downgrade(&conn);
            drop(guard);
            Ok(conn)
        })
    }
}

#[cfg(test)]
mod manager_tests {
    use super::*;
    use crate::core::ssh::SshProxy;
    use crate::core::ssh::test_support::base_spec;

    #[test]
    fn connection_key_distinguishes_user_host_port_and_proxy() {
        let a = ConnectionKey::from_spec(&base_spec());
        let mut b = base_spec();
        b.user = "other".into();
        assert_ne!(a, ConnectionKey::from_spec(&b));

        let mut c = base_spec();
        c.proxy = SshProxy::Socks {
            host: "p".into(),
            port: 1080,
        };
        assert_ne!(a, ConnectionKey::from_spec(&c));

        assert_eq!(a, ConnectionKey::from_spec(&base_spec()));
    }

    #[test]
    fn the_key_string_names_the_whole_chain() {
        assert_eq!(ConnectionKey::from_spec(&base_spec()).as_str(), "u@h:22");

        let mut jumped = base_spec();
        let mut bastion = base_spec();
        bastion.host = "bastion".into();
        jumped.jump = Some(Box::new(bastion));
        assert_eq!(
            ConnectionKey::from_spec(&jumped).as_str(),
            "u@h:22|jump:u@bastion:22"
        );
    }

    #[test]
    fn connection_key_includes_jump_chain() {
        let mut with_jump = base_spec();
        with_jump.jump = Some(Box::new(base_spec()));
        assert_ne!(
            ConnectionKey::from_spec(&base_spec()),
            ConnectionKey::from_spec(&with_jump)
        );
    }
}

#[derive(Clone, Default)]
pub struct RemoteForwardTable {
    inner: Arc<Mutex<HashMap<(String, u16), tokio::sync::mpsc::UnboundedSender<Channel<Msg>>>>>,
}

impl RemoteForwardTable {
    pub(super) fn register(
        &self,
        bind_host: &str,
        bind_port: u16,
        sender: tokio::sync::mpsc::UnboundedSender<Channel<Msg>>,
    ) -> bool {
        match self
            .inner
            .lock()
            .unwrap()
            .entry((bind_host.to_string(), bind_port))
        {
            std::collections::hash_map::Entry::Occupied(_) => false,
            std::collections::hash_map::Entry::Vacant(v) => {
                v.insert(sender);
                true
            }
        }
    }

    pub(super) fn unregister(&self, bind_host: &str, bind_port: u16) {
        self.inner
            .lock()
            .unwrap()
            .remove(&(bind_host.to_string(), bind_port));
    }

    pub(super) fn rekey(&self, bind_host: &str, from_port: u16, to_port: u16) {
        let mut map = self.inner.lock().unwrap();
        if let Some(target) = map.remove(&(bind_host.to_string(), from_port)) {
            map.insert((bind_host.to_string(), to_port), target);
        }
    }

    pub(super) fn lookup(
        &self,
        connected_address: &str,
        connected_port: u16,
    ) -> Option<tokio::sync::mpsc::UnboundedSender<Channel<Msg>>> {
        let map = self.inner.lock().unwrap();
        if let Some(t) = map.get(&(connected_address.to_string(), connected_port)) {
            return Some(t.clone());
        }
        let mut same_port = map.iter().filter(|((_, p), _)| *p == connected_port);
        match (same_port.next(), same_port.next()) {
            (Some((_, t)), None) => Some(t.clone()),
            _ => None,
        }
    }
}

#[cfg(test)]
mod remote_forward_tests {
    use super::*;
    #[test]
    fn remote_forward_table_lookup() {
        let table = RemoteForwardTable::default();
        let (send, _receive) = tokio::sync::mpsc::unbounded_channel();
        table.register("localhost", 9000, send.clone());
        assert!(table.lookup("localhost", 9000).unwrap().same_channel(&send));
        assert!(table.lookup("127.0.0.1", 9000).unwrap().same_channel(&send));
        assert!(table.lookup("localhost", 9999).is_none());
        table.unregister("localhost", 9000);
        assert!(table.lookup("localhost", 9000).is_none());
    }
    #[test]
    fn remote_forward_table_rekey() {
        let table = RemoteForwardTable::default();
        let (send, _receive) = tokio::sync::mpsc::unbounded_channel();
        table.register("", 0, send.clone());
        table.rekey("", 0, 40000);
        assert!(table.lookup("", 40000).unwrap().same_channel(&send));
        assert!(table.lookup("", 0).is_none());
    }
}

pub struct ClientHandler {
    pub host: String,
    pub port: u16,
    pub verify_host_keys: bool,
    pub skip_banner: bool,
    pub broker: Arc<PromptBroker>,
    pub remote_forwards: RemoteForwardTable,
}

/// What a host-key status calls for, before anything is asked or written.
///
/// Split out of `check_server_key` so the policy can be read and tested on its
/// own: deciding whether to trust a key needs no server, no broker and no
/// known_hosts file, and only the carrying-out does.
#[derive(Debug)]
pub(super) enum HostKeyAction {
    Accept,
    Reject,
    Ask(Box<AuthPromptKind>),
}

/// The whole host-key policy table.
///
/// `verify_host_keys = false` still rejects a revoked key: turning verification
/// off says "I do not know this host and do not care", not "ignore a key its
/// owner has published as compromised".
pub(super) fn host_key_action(
    status: HostKeyStatus,
    verify_host_keys: bool,
    host: &str,
    port: u16,
    algorithm: String,
    fingerprint_sha256: String,
) -> HostKeyAction {
    if !verify_host_keys {
        return match status {
            HostKeyStatus::Revoked => HostKeyAction::Reject,
            _ => HostKeyAction::Accept,
        };
    }
    match status {
        HostKeyStatus::Known => HostKeyAction::Accept,
        HostKeyStatus::Revoked => HostKeyAction::Reject,
        HostKeyStatus::Unknown => HostKeyAction::Ask(Box::new(AuthPromptKind::HostKeyUnknown {
            host: host.to_string(),
            port,
            algorithm,
            fingerprint_sha256,
            previously_known_as: None,
        })),
        HostKeyStatus::ChangedAlgorithm { known_algorithm } => {
            HostKeyAction::Ask(Box::new(AuthPromptKind::HostKeyUnknown {
                host: host.to_string(),
                port,
                algorithm,
                fingerprint_sha256,
                previously_known_as: Some(known_algorithm),
            }))
        }
        HostKeyStatus::Changed {
            old_fingerprint_sha256,
        } => HostKeyAction::Ask(Box::new(AuthPromptKind::HostKeyChanged {
            host: host.to_string(),
            port,
            algorithm,
            fingerprint_sha256,
            old_fingerprint_sha256,
        })),
    }
}

/// Whether a prompt response accepts the key, and whether it asked for the key
/// to be written to known_hosts.
///
/// Rejecting never records: a `remember` alongside `accept: false` is the
/// dialog's checkbox state, not a request to trust the key.
pub(super) fn accepted_and_remembered(resp: &AuthResponse) -> (bool, bool) {
    match resp {
        AuthResponse::HostKeyDecision { accept, remember } => (*accept, *accept && *remember),
        _ => (false, false),
    }
}

impl ClientHandler {
    fn apply_decision(&self, resp: AuthResponse, key: &PublicKey) -> bool {
        let (accept, remember) = accepted_and_remembered(&resp);
        if !accept {
            return false;
        }
        if remember {
            // The superseded line has to go before the new one lands.
            // `known_hosts::check` answers `Known` on any same-algorithm match,
            // so an override that only appended left the key the user had just
            // rejected trusted for good. If it cannot be dropped, do not append
            // either: being asked again next time is the better half of that
            // trade.
            match known_hosts::forget_superseded(&self.host, self.port, key) {
                Ok(()) => {
                    if let Err(e) = known_hosts::append_trusted(&self.host, self.port, key) {
                        log::warn!("failed to record host key in known_hosts: {e}");
                    }
                }
                Err(e) => log::warn!(
                    "not recording host key: the superseded known_hosts line could not be removed: {e}"
                ),
            }
        }
        true
    }
}

impl russh::client::Handler for ClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let PublicKeyOrCertificate::PublicKey {
            key: server_public_key,
            ..
        } = server_public_key
        else {
            return Ok(false);
        };
        let status = known_hosts::check(&self.host, self.port, server_public_key);
        if !self.verify_host_keys && matches!(status, HostKeyStatus::Revoked) {
            log::warn!(
                "rejecting revoked host key for {}:{} despite verify_host_keys=false",
                self.host,
                self.port
            );
        }
        match host_key_action(
            status,
            self.verify_host_keys,
            &self.host,
            self.port,
            server_public_key.algorithm().as_str().to_string(),
            known_hosts::fingerprint_sha256(server_public_key),
        ) {
            HostKeyAction::Accept => Ok(true),
            HostKeyAction::Reject => Ok(false),
            HostKeyAction::Ask(prompt) => {
                let resp = self.broker.prompt(*prompt).await;
                Ok(self.apply_decision(resp, server_public_key))
            }
        }
    }

    async fn auth_banner(
        &mut self,
        banner: &str,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        if !self.skip_banner && !banner.is_empty() {
            self.broker.banner(banner.to_string());
        }
        Ok(())
    }

    async fn server_channel_open_forwarded_tcpip(
        &mut self,
        channel: Channel<Msg>,
        connected_address: &str,
        connected_port: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        let Some(sender) = self
            .remote_forwards
            .lookup(connected_address, connected_port as u16)
        else {
            log::info!(
                "rejecting unmatched forwarded-tcpip channel on {connected_address}:{connected_port}"
            );
            return Ok(());
        };
        if sender.is_closed() {
            return Ok(());
        }
        reply.accept().await;
        if let Err(error) = sender.send(channel) {
            let _ = error.0.close().await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod handler_tests {
    use super::*;

    fn action(status: HostKeyStatus, verify: bool) -> HostKeyAction {
        host_key_action(
            status,
            verify,
            "example.com",
            2222,
            "ssh-ed25519".to_string(),
            "SHA256:new".to_string(),
        )
    }

    #[test]
    fn a_key_already_on_file_is_accepted_without_asking() {
        assert!(matches!(
            action(HostKeyStatus::Known, true),
            HostKeyAction::Accept
        ));
    }

    #[test]
    fn a_revoked_key_is_rejected_even_with_verification_off() {
        assert!(matches!(
            action(HostKeyStatus::Revoked, true),
            HostKeyAction::Reject
        ));
        // The point of the whole arm: `verify_host_keys = false` means "I do
        // not know this host", not "ignore a key its owner has published as
        // compromised".
        assert!(matches!(
            action(HostKeyStatus::Revoked, false),
            HostKeyAction::Reject
        ));
    }

    #[test]
    fn verification_off_accepts_everything_else_without_asking() {
        for status in [
            HostKeyStatus::Known,
            HostKeyStatus::Unknown,
            HostKeyStatus::Changed {
                old_fingerprint_sha256: "SHA256:old".into(),
            },
            HostKeyStatus::ChangedAlgorithm {
                known_algorithm: "ssh-rsa".into(),
            },
        ] {
            assert!(
                matches!(action(status.clone(), false), HostKeyAction::Accept),
                "{status:?} should be accepted outright with verification off"
            );
        }
    }

    #[test]
    fn an_unknown_host_is_asked_about_with_no_prior_algorithm() {
        let HostKeyAction::Ask(prompt) = action(HostKeyStatus::Unknown, true) else {
            panic!("an unknown host has to be asked about");
        };
        let AuthPromptKind::HostKeyUnknown {
            host,
            port,
            algorithm,
            fingerprint_sha256,
            previously_known_as,
        } = *prompt
        else {
            panic!("an unknown host gets the unknown-host prompt");
        };
        assert_eq!(host, "example.com");
        assert_eq!(port, 2222);
        assert_eq!(algorithm, "ssh-ed25519");
        assert_eq!(fingerprint_sha256, "SHA256:new");
        assert_eq!(previously_known_as, None);
    }

    /// A host that grows an ed25519 key beside its ssh-rsa one has not been
    /// tampered with, so it gets the *unknown* prompt rather than the
    /// man-in-the-middle one — carrying the old algorithm so the dialog can
    /// name what the host was known by.
    #[test]
    fn a_new_algorithm_asks_the_unknown_prompt_naming_the_old_one() {
        let HostKeyAction::Ask(prompt) = action(
            HostKeyStatus::ChangedAlgorithm {
                known_algorithm: "ssh-rsa".into(),
            },
            true,
        ) else {
            panic!("a new algorithm has to be asked about");
        };
        let AuthPromptKind::HostKeyUnknown {
            previously_known_as,
            ..
        } = *prompt
        else {
            panic!("a new algorithm must not use the changed-key prompt");
        };
        assert_eq!(previously_known_as.as_deref(), Some("ssh-rsa"));
    }

    /// A key that contradicts one on file under the same algorithm is the
    /// man-in-the-middle case, and gets the louder prompt with both
    /// fingerprints.
    #[test]
    fn a_contradicting_key_asks_the_changed_prompt_with_both_fingerprints() {
        let HostKeyAction::Ask(prompt) = action(
            HostKeyStatus::Changed {
                old_fingerprint_sha256: "SHA256:old".into(),
            },
            true,
        ) else {
            panic!("a changed key has to be asked about");
        };
        let AuthPromptKind::HostKeyChanged {
            fingerprint_sha256,
            old_fingerprint_sha256,
            ..
        } = *prompt
        else {
            panic!("a changed key must use the changed-key prompt");
        };
        assert_eq!(fingerprint_sha256, "SHA256:new");
        assert_eq!(old_fingerprint_sha256, "SHA256:old");
    }

    #[test]
    fn only_an_accepting_response_trusts_the_key() {
        assert_eq!(
            accepted_and_remembered(&AuthResponse::HostKeyDecision {
                accept: true,
                remember: false
            }),
            (true, false)
        );
        assert_eq!(
            accepted_and_remembered(&AuthResponse::HostKeyDecision {
                accept: true,
                remember: true
            }),
            (true, true)
        );
        assert_eq!(
            accepted_and_remembered(&AuthResponse::Cancelled),
            (false, false)
        );
        assert_eq!(
            accepted_and_remembered(&AuthResponse::Secret("hunter2".into())),
            (false, false),
            "a secret is not an answer to a host-key question"
        );
    }

    /// Rejecting never writes to known_hosts, whatever the checkbox said.
    #[test]
    fn a_rejection_never_records_the_key() {
        assert_eq!(
            accepted_and_remembered(&AuthResponse::HostKeyDecision {
                accept: false,
                remember: true
            }),
            (false, false)
        );
    }
}
