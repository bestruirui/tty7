use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use russh_sftp::client::SftpSession;
use russh_sftp::protocol::OpenFlags;
use tokio::io::AsyncWriteExt;

use crate::core::ssh::{ConnectionKey, SshConnection, SshManager};

const CHUNK: usize = 256 * 1024;

#[cfg(test)]
use tty7_common::path::{remote_join, safe_local_name};

struct CachedSession {
    conn: Weak<SshConnection>,
    sftp: Arc<SftpSession>,
}

pub struct SftpManager {
    sessions: Mutex<HashMap<ConnectionKey, Arc<tokio::sync::Mutex<Option<CachedSession>>>>>,
}

impl SftpManager {
    pub fn global() -> &'static SftpManager {
        static MANAGER: OnceLock<SftpManager> = OnceLock::new();
        MANAGER.get_or_init(|| SftpManager {
            sessions: Mutex::new(HashMap::new()),
        })
    }

    pub fn list(&self, conn: &Arc<SshConnection>, path: &str) -> anyhow::Result<Vec<String>> {
        self.op(conn, |sftp| async move {
            Ok(sftp
                .read_dir(path)
                .await?
                .into_iter()
                .map(|entry| entry.file_name())
                .filter(|name| name != "." && name != "..")
                .collect())
        })
    }

    pub fn put_bytes(
        &self,
        conn: &Arc<SshConnection>,
        path: &str,
        bytes: &[u8],
        on_progress: &(dyn Fn(u64) + Send + Sync),
    ) -> anyhow::Result<()> {
        SshManager::global().handle().block_on(async {
            self.with_session(conn, |sftp| async move {
                let flags = OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::TRUNCATE;
                let mut file = sftp.open_with_flags(path.to_string(), flags).await?;
                let mut written = 0u64;
                for chunk in bytes.chunks(CHUNK) {
                    file.write_all(chunk).await?;
                    written += chunk.len() as u64;
                    on_progress(written);
                }
                file.flush().await?;
                file.shutdown().await?;
                Ok(())
            })
            .await
        })
    }

    pub fn op<T, F, Fut>(&self, conn: &Arc<SshConnection>, operation: F) -> anyhow::Result<T>
    where
        F: Fn(Arc<SftpSession>) -> Fut,
        Fut: Future<Output = anyhow::Result<T>>,
    {
        SshManager::global()
            .handle()
            .block_on(self.with_session(conn, operation))
    }

    async fn with_session<T, F, Fut>(&self, conn: &Arc<SshConnection>, f: F) -> anyhow::Result<T>
    where
        F: Fn(Arc<SftpSession>) -> Fut,
        Fut: Future<Output = anyhow::Result<T>>,
    {
        let sftp = self.session_for(conn).await?;
        match f(sftp).await {
            Ok(v) => Ok(v),
            Err(e) if is_transport_failure(&e) => {
                self.invalidate(conn.key());
                let sftp = self.session_for(conn).await?;
                f(sftp).await
            }
            Err(e) => Err(e),
        }
    }

    async fn session_for(&self, conn: &Arc<SshConnection>) -> anyhow::Result<Arc<SftpSession>> {
        let slot = {
            let mut map = self.sessions.lock().unwrap();
            map.entry(conn.key().clone()).or_default().clone()
        };
        let mut guard = slot.lock().await;
        if let Some(cached) = guard.as_ref() {
            let same = cached.conn.upgrade().is_some_and(|c| Arc::ptr_eq(&c, conn));
            if same && conn.is_alive() {
                return Ok(cached.sftp.clone());
            }
        }
        let sftp = open_sftp(conn).await.map_err(anyhow::Error::msg)?;
        *guard = Some(CachedSession {
            conn: Arc::downgrade(conn),
            sftp: sftp.clone(),
        });
        Ok(sftp)
    }

    fn invalidate(&self, key: &ConnectionKey) {
        self.sessions.lock().unwrap().remove(key);
    }
}

fn is_transport_failure(error: &anyhow::Error) -> bool {
    use russh_sftp::client::error::Error;
    use russh_sftp::protocol::StatusCode;
    if let Some(error) = error.downcast_ref::<Error>() {
        return match error {
            Error::IO(_)
            | Error::Timeout
            | Error::UnexpectedPacket
            | Error::UnexpectedBehavior(_) => true,
            Error::Status(status) => matches!(
                status.status_code,
                StatusCode::NoConnection | StatusCode::ConnectionLost | StatusCode::BadMessage
            ),
            Error::Limited(_) => false,
        };
    }
    error.downcast_ref::<std::io::Error>().is_some_and(|error| {
        matches!(
            error.kind(),
            std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::NotConnected
                | std::io::ErrorKind::TimedOut
                | std::io::ErrorKind::UnexpectedEof
        )
    })
}

#[cfg(not(test))]
const SUBSYSTEM_REPLY_TIMEOUT: Duration = Duration::from_secs(20);
#[cfg(test)]
const SUBSYSTEM_REPLY_TIMEOUT: Duration = Duration::from_secs(2);

const SFTP_REFUSED: &str = "the server refused to start SFTP — its sshd_config needs a \
     `Subsystem sftp` line";
const SFTP_EXITED: &str = "the server's SFTP program exited before it answered — is \
     sftp-server installed where its sshd_config `Subsystem sftp` line points?";

/// SFTP failures that happen before the protocol starts all used to surface
/// as the library's request timeout, ten seconds later, as "Timeout". Each
/// has its own cause on the server and its own fix, so each is told apart
/// here: the subsystem request's answer is read instead of ignored, and the
/// first bytes back are checked to be an SFTP version reply.
async fn open_sftp(conn: &Arc<SshConnection>) -> Result<Arc<SftpSession>, String> {
    let channel = conn
        .open_session_channel()
        .await
        .map_err(|e| format!("open sftp channel failed: {e}"))?;
    let mut owner = super::command::CommandChannel::new(channel);
    owner
        .channel()
        .request_subsystem(true, "sftp")
        .await
        .map_err(|e| format!("sftp subsystem request failed: {e}"))?;
    match tokio::time::timeout(SUBSYSTEM_REPLY_TIMEOUT, subsystem_reply(owner.channel())).await {
        Ok(reply) => reply?,
        Err(_) => return Err("sftp subsystem request got no answer: Timeout".into()),
    }
    let (verdict_tx, verdict_rx) = tokio::sync::oneshot::channel();
    let stream = FirstPacketProbe::new(owner.into_stream(), verdict_tx);
    // Biased, verdict first: a rejected probe hands the library an end of
    // stream, and its own error for that must not win the race against the
    // reason the probe already sent.
    tokio::select! {
        biased;
        Ok(reason) = verdict_rx => Err(reason),
        sftp = SftpSession::new(stream) => {
            sftp.map(Arc::new).map_err(|e| format!("sftp init failed: {e}"))
        }
    }
}

async fn subsystem_reply(channel: &mut russh::Channel<russh::client::Msg>) -> Result<(), String> {
    use russh::ChannelMsg;
    loop {
        match channel.wait().await {
            Some(ChannelMsg::Success) => return Ok(()),
            Some(ChannelMsg::Failure) => return Err(SFTP_REFUSED.into()),
            Some(ChannelMsg::Data { data }) => return Err(not_sftp(&data)),
            Some(ChannelMsg::Eof | ChannelMsg::Close | ChannelMsg::ExitStatus { .. }) | None => {
                return Err(SFTP_EXITED.into());
            }
            Some(_) => {}
        }
    }
}

fn not_sftp(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let line: String = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .take(80)
        .collect();
    format!(
        "the server printed text where SFTP should start (\"{line}\") — a shell startup \
         file that prints on non-interactive logins breaks SFTP; guard it with an \
         interactive-shell check"
    )
}

/// The largest version reply worth believing: the library's own default cap
/// on a packet. Text read as a length prefix lands far above it.
const MAX_VERSION_PACKET: u32 = 256 * 1024;
const SSH_FXP_VERSION: u8 = 2;

/// Passes a channel through to the SFTP library once its first five bytes
/// read as the header of a version reply. Anything else — text, or the end
/// of the stream — is reported on `verdict` and read as end of stream, since
/// the library itself would only wait out its request timeout on it.
struct FirstPacketProbe<S> {
    inner: S,
    head: Vec<u8>,
    passed: bool,
    verdict: Option<tokio::sync::oneshot::Sender<String>>,
}

impl<S> FirstPacketProbe<S> {
    fn new(inner: S, verdict: tokio::sync::oneshot::Sender<String>) -> Self {
        Self {
            inner,
            head: Vec::new(),
            passed: false,
            verdict: Some(verdict),
        }
    }

    fn reject(&mut self, reason: String) {
        if let Some(tx) = self.verdict.take() {
            let _ = tx.send(reason);
        }
    }
}

fn is_version_header(head: &[u8]) -> bool {
    let len = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
    (1..=MAX_VERSION_PACKET).contains(&len) && head[4] == SSH_FXP_VERSION
}

impl<S: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for FirstPacketProbe<S> {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        use std::task::Poll;
        let this = self.get_mut();
        if !this.passed {
            if this.verdict.is_none() {
                return Poll::Ready(Ok(()));
            }
            while this.head.len() < 5 {
                let mut chunk = [0u8; 512];
                let mut rb = tokio::io::ReadBuf::new(&mut chunk);
                match std::pin::Pin::new(&mut this.inner).poll_read(cx, &mut rb) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                    Poll::Ready(Ok(())) if rb.filled().is_empty() => {
                        this.reject(SFTP_EXITED.into());
                        return Poll::Ready(Ok(()));
                    }
                    Poll::Ready(Ok(())) => this.head.extend_from_slice(rb.filled()),
                }
            }
            if !is_version_header(&this.head) {
                let reason = not_sftp(&this.head);
                this.reject(reason);
                return Poll::Ready(Ok(()));
            }
            this.passed = true;
            this.verdict = None;
        }
        if !this.head.is_empty() {
            let n = this.head.len().min(buf.remaining());
            buf.put_slice(&this.head[..n]);
            this.head.drain(..n);
            return Poll::Ready(Ok(()));
        }
        std::pin::Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl<S: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for FirstPacketProbe<S> {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        data: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_write(cx, data)
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::ssh::command::test_support::{FakeSshd, Subsystem};

    /// Opens SFTP on a server that answers as `subsystem` says, giving up
    /// well inside the library's own 10s request timeout so a test that
    /// waits that long fails instead of passing on the old message.
    async fn start_sftp(subsystem: Subsystem) -> Result<Arc<SftpSession>, String> {
        let sshd = FakeSshd::with_subsystem(subsystem).await;
        tokio::time::timeout(Duration::from_secs(5), open_sftp(&sshd.conn))
            .await
            .unwrap_or_else(|_| Err("still waiting after 5s".into()))
    }

    #[tokio::test]
    async fn a_server_that_speaks_sftp_opens_a_session() {
        if let Err(e) = start_sftp(Subsystem::Sftp).await {
            panic!("a working SFTP server must open: {e}");
        }
    }

    /// #1126: sshd with no `Subsystem sftp` line answers the request with
    /// CHANNEL_FAILURE. That answer used to go unread, so the Files panel sat
    /// out the init timeout and then said only "Timeout".
    #[tokio::test]
    async fn a_refused_sftp_subsystem_is_reported_as_refused() {
        let err = start_sftp(Subsystem::Refused).await.err().expect("refused");
        assert!(err.contains("Subsystem sftp"), "{err}");
    }

    #[tokio::test]
    async fn an_sftp_server_that_exits_unanswered_is_reported_as_such() {
        let err = start_sftp(Subsystem::Exits).await.err().expect("exited");
        assert!(err.contains("sftp-server"), "{err}");
    }

    /// A startup file that prints on a non-interactive login puts its text
    /// where the SFTP version reply belongs; read as a packet length it asks
    /// for gigabytes that never come.
    #[tokio::test]
    async fn text_ahead_of_sftp_is_reported_with_the_text() {
        let err = start_sftp(Subsystem::Prints(b"Welcome to the box\r\n"))
            .await
            .err()
            .expect("garbled");
        assert!(err.contains("Welcome to the box"), "{err}");
    }

    #[test]
    fn remote_join_handles_root_and_nested_and_slashes() {
        assert_eq!(remote_join("/", "file"), "/file");
        assert_eq!(remote_join("", "file"), "/file");
        assert_eq!(remote_join("/home/deploy", "src"), "/home/deploy/src");
        assert_eq!(remote_join("/home/deploy/", "/src"), "/home/deploy/src");
        assert_eq!(remote_join("/家", "文件"), "/家/文件");
    }

    #[test]
    fn safe_local_name_rejects_traversal_and_accepts_plain_names() {
        assert!(!safe_local_name(""));
        assert!(!safe_local_name("."));
        assert!(!safe_local_name(".."));
        assert!(!safe_local_name("a/b"));
        assert!(!safe_local_name("/abs"));
        assert!(!safe_local_name("../../.ssh/authorized_keys"));
        assert!(!safe_local_name("a\\b"));
        assert!(safe_local_name("file.txt"));
        assert!(safe_local_name("项目"));
        assert!(safe_local_name("a.tar.gz"));
        assert!(safe_local_name(".hidden"));
    }

    #[test]
    fn is_transport_failure_distinguishes_channel_from_logical_errors() {
        use russh_sftp::client::error::Error;
        use russh_sftp::protocol::{Status, StatusCode};
        assert!(is_transport_failure(&Error::Timeout.into()));
        assert!(is_transport_failure(
            &std::io::Error::from(std::io::ErrorKind::BrokenPipe).into()
        ));
        for status_code in [StatusCode::NoSuchFile, StatusCode::PermissionDenied] {
            let error = Error::Status(Status {
                id: 0,
                status_code,
                error_message: "Timeout".into(),
                language_tag: String::new(),
            });
            assert!(!is_transport_failure(&error.into()));
        }
    }
}
