use crate::core::ssh::SshConnection;
use russh::ChannelMsg;
use std::sync::Arc;

pub(super) struct CommandChannel {
    channel: Option<russh::Channel<russh::client::Msg>>,
    runtime: tokio::runtime::Handle,
}

impl CommandChannel {
    pub(super) fn new(channel: russh::Channel<russh::client::Msg>) -> Self {
        Self {
            channel: Some(channel),
            runtime: tokio::runtime::Handle::current(),
        }
    }

    pub(super) fn channel(&mut self) -> &mut russh::Channel<russh::client::Msg> {
        self.channel.as_mut().expect("owned until command ends")
    }

    pub(super) fn into_stream(mut self) -> russh::ChannelStream<russh::client::Msg> {
        self.channel
            .take()
            .expect("owned until command ends")
            .into_stream()
    }
}

impl Drop for CommandChannel {
    fn drop(&mut self) {
        if let Some(channel) = self.channel.take() {
            self.runtime.spawn(async move {
                let _ = channel.close().await;
            });
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecOutput {
    pub status: Option<u32>,
    pub stdout: String,
    pub stderr: String,
}

impl ExecOutput {
    pub fn success(&self) -> bool {
        self.status == Some(0)
    }

    pub fn failure_reason(&self) -> String {
        let stderr = self.stderr.trim();
        if !stderr.is_empty() {
            return stderr.lines().next().unwrap_or(stderr).to_string();
        }
        match self.status {
            Some(code) => format!("exit status {code}"),
            None => "the command was killed before it reported a status".to_string(),
        }
    }
}

pub async fn exec(conn: &Arc<SshConnection>, cmd: &str) -> Result<ExecOutput, String> {
    // A command timeout drops this future mid-drain
    // when the remote does not finish; the channel closes on that drop too.
    let channel = conn
        .open_session_channel()
        .await
        .map_err(|e| format!("could not open a command channel: {e}"))?;
    let mut owner = CommandChannel::new(channel);
    let channel = owner.channel();
    channel
        .exec(true, cmd)
        .await
        .map_err(|e| format!("remote exec request failed: {e}"))?;
    let _ = channel.eof().await;

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut status = None;
    while let Some(msg) = channel.wait().await {
        match msg {
            ChannelMsg::Data { data } => stdout.extend_from_slice(&data),
            ChannelMsg::ExtendedData { data, .. } => stderr.extend_from_slice(&data),
            ChannelMsg::ExitStatus { exit_status } => status = Some(exit_status),
            _ => {}
        }
    }

    Ok(ExecOutput {
        status,
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::test_support::{Exec, FakeSshd};
    use super::*;
    use std::time::Duration;

    /// `run`'s timeout drops `exec` mid-drain. The server never closes a
    /// command that never finishes, so unless the drop closes the channel it
    /// stays open on the far side for as long as the connection lives.
    #[tokio::test]
    async fn a_command_that_hangs_has_its_channel_closed_when_the_timeout_drops_it() {
        let sshd = FakeSshd::connect(Exec::Hangs, None).await;
        let outcome =
            tokio::time::timeout(Duration::from_millis(100), exec(&sshd.conn, "sleep 1d")).await;
        assert!(outcome.is_err(), "the fake never finishes a command");
        sshd.wait_for_closed(1).await;
        assert_eq!(sshd.opened(), 1);
    }

    /// sshd's stock `MaxSessions` is ten, and the reporter's eleventh
    /// unclosed channel was the one refused. Two past the limit, each
    /// abandoned to the timeout, and every open must still get a session.
    #[tokio::test]
    async fn abandoned_commands_never_pile_up_to_the_session_limit() {
        let sshd = FakeSshd::connect(Exec::Hangs, Some(10)).await;
        for n in 1..=12 {
            let _ = tokio::time::timeout(Duration::from_millis(100), exec(&sshd.conn, "sleep 1d"))
                .await;
            sshd.wait_for_closed(n).await;
        }
        assert_eq!(sshd.refused(), 0, "every open got a session");
        assert_eq!(sshd.opened(), 12);
        assert_eq!(sshd.closed(), 12, "one close per channel, no more");
    }

    #[tokio::test]
    async fn commands_that_finish_leave_nothing_open_either() {
        let sshd = FakeSshd::connect(Exec::Exits, Some(10)).await;
        for _ in 0..12 {
            let out = exec(&sshd.conn, "true").await.expect("the command runs");
            assert_eq!(out.status, Some(0));
            assert_eq!(out.stdout, "ok\n");
        }
        sshd.wait_for_closed(12).await;
        assert_eq!(sshd.refused(), 0);
        assert_eq!(sshd.opened(), 12);
        assert_eq!(sshd.closed(), 12, "each finished channel is retired once");
    }

    #[tokio::test]
    async fn a_refused_command_channel_reports_the_failure() {
        let sshd = FakeSshd::connect(Exec::Hangs, Some(0)).await;
        let err = exec(&sshd.conn, "true")
            .await
            .expect_err("nothing may open");
        assert!(
            err.starts_with("could not open a command channel: "),
            "{err}"
        );
        assert_eq!(sshd.refused(), 1, "the server refused the command channel");
        assert!(
            sshd.conn.is_alive(),
            "refusing a command must not disconnect the SSH transport"
        );
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    //! An SSH server in the test process, for what `FakeRemote` cannot see.
    //!
    //! The install layer's fake answers `RemoteOps` calls without a wire, so
    //! whether the channels behind those calls are ever closed — what sshd's
    //! `MaxSessions` counts — was outside every test. This server takes one
    //! connection, accepts session channels up to a limit, answers `exec` the way
    //! the test asks, and counts what the client opened and closed.

    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use russh::keys::PrivateKey;
    use russh::keys::ssh_key::private::Ed25519Keypair;
    use russh::server::{self, Auth, ChannelOpenHandle, Session};
    use russh::{Channel, ChannelId, ChannelOpenFailure};

    use crate::core::ssh::{SshAuthMode, SshProxy, SshSpec};

    use crate::core::ssh::{PromptBroker, SshConnection, SshManager};

    /// How the server answers an `exec` request.
    #[derive(Clone, Copy)]
    pub enum Exec {
        /// Success, a line of output, exit status 0, EOF and CLOSE: a command
        /// that ran and finished, after which the server closes first.
        Exits,
        /// Success and nothing more: a command that never finishes. The server
        /// never closes, so only the client can.
        Hangs,
    }

    /// How the server answers a request for the `sftp` subsystem.
    #[derive(Clone, Copy)]
    pub enum Subsystem {
        /// A working SFTP server behind the channel.
        Sftp,
        /// CHANNEL_FAILURE: sshd with no `Subsystem sftp` line.
        Refused,
        /// Success, then the program behind it exits without a byte: a
        /// `Subsystem` line naming an sftp-server that is not installed.
        Exits,
        /// Success, then this text ahead of anything SFTP: a shell startup file
        /// that prints on a non-interactive login.
        Prints(&'static [u8]),
    }

    #[derive(Default)]
    struct Counts {
        opened: AtomicUsize,
        closed: AtomicUsize,
        refused: AtomicUsize,
    }

    struct Sshd {
        exec: Exec,
        subsystem: Subsystem,
        channels: HashMap<ChannelId, Channel<server::Msg>>,
        max_sessions: Option<usize>,
        counts: Arc<Counts>,
        /// `Some` for a server that has stopped answering: each open is held
        /// here, neither accepted nor refused, the way a request sits when its
        /// reply can no longer get back.
        unanswered: Option<Vec<ChannelOpenHandle>>,
    }

    impl server::Handler for Sshd {
        type Error = russh::Error;

        async fn auth_none(&mut self, _user: &str) -> Result<Auth, Self::Error> {
            Ok(Auth::Accept)
        }

        async fn channel_open_session(
            &mut self,
            channel: Channel<server::Msg>,
            reply: ChannelOpenHandle,
            _session: &mut Session,
        ) -> Result<(), Self::Error> {
            if let Some(held) = self.unanswered.as_mut() {
                held.push(reply);
                return Ok(());
            }
            let open = self
                .counts
                .opened
                .load(Ordering::SeqCst)
                .saturating_sub(self.counts.closed.load(Ordering::SeqCst));
            if self.max_sessions.is_some_and(|max| open >= max) {
                self.counts.refused.fetch_add(1, Ordering::SeqCst);
                // sshd's answer once MaxSessions are all taken.
                reply.reject(ChannelOpenFailure::ConnectFailed).await;
                return Ok(());
            }
            self.counts.opened.fetch_add(1, Ordering::SeqCst);
            self.channels.insert(channel.id(), channel);
            reply.accept().await;
            Ok(())
        }

        async fn subsystem_request(
            &mut self,
            channel: ChannelId,
            _name: &str,
            session: &mut Session,
        ) -> Result<(), Self::Error> {
            match self.subsystem {
                Subsystem::Refused => session.channel_failure(channel)?,
                Subsystem::Exits => {
                    session.channel_success(channel)?;
                    session.exit_status_request(channel, 127)?;
                    session.eof(channel)?;
                    session.close(channel)?;
                }
                Subsystem::Prints(text) => {
                    session.channel_success(channel)?;
                    session.data(channel, text)?;
                }
                Subsystem::Sftp => {
                    session.channel_success(channel)?;
                    if let Some(ch) = self.channels.remove(&channel) {
                        russh_sftp::server::run(ch.into_stream(), SftpServer).await;
                    }
                }
            }
            Ok(())
        }

        /// Held the same way when the server has stopped answering — which, from
        /// the client's side, is indistinguishable from a server still waiting
        /// on its own connect to a target that drops SYNs.
        async fn channel_open_direct_tcpip(
            &mut self,
            _channel: Channel<server::Msg>,
            _host_to_connect: &str,
            _port_to_connect: u32,
            _originator_address: &str,
            _originator_port: u32,
            reply: ChannelOpenHandle,
            _session: &mut Session,
        ) -> Result<(), Self::Error> {
            if let Some(held) = self.unanswered.as_mut() {
                held.push(reply);
            }
            Ok(())
        }

        async fn exec_request(
            &mut self,
            channel: ChannelId,
            _command: &[u8],
            session: &mut Session,
        ) -> Result<(), Self::Error> {
            session.channel_success(channel)?;
            if let Exec::Exits = self.exec {
                session.data(channel, &b"ok\n"[..])?;
                session.exit_status_request(channel, 0)?;
                session.eof(channel)?;
                session.close(channel)?;
                // russh retires a locally closed channel before the peer's reply,
                // so that reply does not reach channel_close.
                if self.channels.remove(&channel).is_some() {
                    self.counts.closed.fetch_add(1, Ordering::SeqCst);
                }
            }
            Ok(())
        }

        async fn shell_request(
            &mut self,
            channel: ChannelId,
            session: &mut Session,
        ) -> Result<(), Self::Error> {
            session.channel_success(channel)?;
            session.data(channel, &b"$ "[..])?;
            Ok(())
        }

        async fn channel_close(
            &mut self,
            channel: ChannelId,
            _session: &mut Session,
        ) -> Result<(), Self::Error> {
            if self.channels.remove(&channel).is_some() {
                self.counts.closed.fetch_add(1, Ordering::SeqCst);
            }
            Ok(())
        }
    }

    struct SftpServer;

    impl russh_sftp::server::Handler for SftpServer {
        type Error = russh_sftp::protocol::StatusCode;

        fn unimplemented(&self) -> Self::Error {
            russh_sftp::protocol::StatusCode::OpUnsupported
        }
    }

    /// One connection to a server in this process, and what the server counted.
    pub struct FakeSshd {
        pub conn: Arc<SshConnection>,
        counts: Arc<Counts>,
    }

    impl FakeSshd {
        pub async fn connect(exec: Exec, max_sessions: Option<usize>) -> FakeSshd {
            Self::start(exec, Subsystem::Sftp, max_sessions, false).await
        }

        /// A server that answers the `sftp` subsystem request as `subsystem` says.
        pub async fn with_subsystem(subsystem: Subsystem) -> FakeSshd {
            Self::start(Exec::Hangs, subsystem, None, false).await
        }

        async fn start(
            exec: Exec,
            subsystem: Subsystem,
            max_sessions: Option<usize>,
            unanswering: bool,
        ) -> FakeSshd {
            let counts = Arc::new(Counts::default());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind a loopback port");
            let addr = listener.local_addr().expect("bound address");

            let mut config = server::Config::default();
            config.inactivity_timeout = None;
            config
                .keys
                .push(PrivateKey::from(Ed25519Keypair::from_seed(&[7; 32])));
            let handler = Sshd {
                exec,
                subsystem,
                channels: HashMap::new(),
                max_sessions,
                counts: Arc::clone(&counts),
                unanswered: unanswering.then(Vec::new),
            };
            tokio::spawn(async move {
                let (socket, _) = listener.accept().await.expect("accept the test client");
                let running = server::run_stream(Arc::new(config), socket, handler)
                    .await
                    .expect("server handshake");
                let _ = running.await;
            });

            let spec = spec_for(addr.port());
            let conn = SshManager::global()
                .open_connection(&spec, &PromptBroker::new(Box::new(|_, _| {})))
                .await
                .expect("connect to deployment test server");
            FakeSshd { conn, counts }
        }

        /// Session channels the server accepted.
        pub fn opened(&self) -> usize {
            self.counts.opened.load(Ordering::SeqCst)
        }

        /// Channels retired after either peer closes them.
        pub fn closed(&self) -> usize {
            self.counts.closed.load(Ordering::SeqCst)
        }

        /// Session opens the server refused at its limit.
        pub fn refused(&self) -> usize {
            self.counts.refused.load(Ordering::SeqCst)
        }

        /// Waits for the server to have retired `n` channels. A close sent on
        /// drop is queued for the client's session task, so it reaches the server
        /// a moment after the holder is gone, never before.
        pub async fn wait_for_closed(&self, n: usize) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while self.closed() < n {
                assert!(
                    Instant::now() < deadline,
                    "the server retired {} of {n} channels",
                    self.closed()
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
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
}
