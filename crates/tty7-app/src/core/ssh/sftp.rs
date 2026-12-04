use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use russh_sftp::client::SftpSession;
use russh_sftp::protocol::{FileAttributes, OpenFlags};
use tokio::io::AsyncWriteExt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SftpEntryKind {
    File,
    Dir,
    Symlink,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SftpEntry {
    pub name: String,
    pub kind: SftpEntryKind,
    pub permissions: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SftpOp {
    Stat { path: String },
    Mkdir { path: String },
    RemoveFile { path: String },
    Rename { from: String, to: String },
    Chmod { path: String, mode: u32 },
    Realpath { path: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SftpOpResult {
    Done,
    Stat(SftpEntry),
    Link(String),
}

use crate::core::ssh::{ConnectionKey, SshConnection, SshManager};

const CHUNK: usize = 256 * 1024;

#[cfg(test)]
use tty7_common::path_spelling::{remote_join, safe_local_name};

pub fn remote_basename(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return "/".to_string();
    }
    match trimmed.rfind('/') {
        Some(idx) => trimmed[idx + 1..].to_string(),
        None => trimmed.to_string(),
    }
}

fn classify(attrs: &FileAttributes) -> SftpEntryKind {
    if attrs.is_symlink() {
        SftpEntryKind::Symlink
    } else if attrs.is_dir() {
        SftpEntryKind::Dir
    } else {
        SftpEntryKind::File
    }
}

fn entry_from_attrs(name: &str, attrs: &FileAttributes) -> SftpEntry {
    SftpEntry {
        name: name.to_string(),
        kind: classify(attrs),
        permissions: attrs.permissions.unwrap_or(0),
    }
}

struct SessionSlot {
    inner: tokio::sync::Mutex<Option<CachedSession>>,
}

struct CachedSession {
    conn: Weak<SshConnection>,
    sftp: Arc<SftpSession>,
}

pub struct SftpManager {
    sessions: Mutex<HashMap<ConnectionKey, Arc<SessionSlot>>>,
}

impl SftpManager {
    pub fn global() -> &'static SftpManager {
        static MANAGER: OnceLock<SftpManager> = OnceLock::new();
        MANAGER.get_or_init(|| SftpManager {
            sessions: Mutex::new(HashMap::new()),
        })
    }

    pub fn list(&self, conn: &Arc<SshConnection>, path: &str) -> Result<Vec<SftpEntry>, String> {
        SshManager::global().handle().block_on(async {
            self.with_session(conn, |sftp| async move { list_dir(&sftp, path).await })
                .await
        })
    }

    pub fn put_bytes(
        &self,
        conn: &Arc<SshConnection>,
        path: &str,
        bytes: &[u8],
        on_progress: &(dyn Fn(u64) + Send + Sync),
    ) -> Result<(), String> {
        SshManager::global().handle().block_on(async {
            self.with_session(conn, |sftp| async move {
                let flags = OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::TRUNCATE;
                let mut file = sftp
                    .open_with_flags(path.to_string(), flags)
                    .await
                    .map_err(|e| format!("{e}"))?;
                let mut written = 0u64;
                for chunk in bytes.chunks(CHUNK) {
                    file.write_all(chunk).await.map_err(|e| format!("{e}"))?;
                    written += chunk.len() as u64;
                    on_progress(written);
                }
                file.flush().await.map_err(|e| format!("{e}"))?;
                file.shutdown().await.map_err(|e| format!("{e}"))?;
                Ok(())
            })
            .await
        })
    }

    pub fn op(&self, conn: &Arc<SshConnection>, op: &SftpOp) -> Result<SftpOpResult, String> {
        SshManager::global().handle().block_on(async {
            self.with_session(conn, |sftp| async move { run_op(&sftp, op).await })
                .await
        })
    }

    async fn with_session<T, F, Fut>(&self, conn: &Arc<SshConnection>, f: F) -> Result<T, String>
    where
        F: Fn(Arc<SftpSession>) -> Fut,
        Fut: Future<Output = Result<T, String>>,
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

    async fn session_for(&self, conn: &Arc<SshConnection>) -> Result<Arc<SftpSession>, String> {
        let slot = {
            let mut map = self.sessions.lock().unwrap();
            map.entry(conn.key().clone())
                .or_insert_with(|| {
                    Arc::new(SessionSlot {
                        inner: tokio::sync::Mutex::new(None),
                    })
                })
                .clone()
        };
        let mut guard = slot.inner.lock().await;
        if let Some(cached) = guard.as_ref() {
            let same = cached.conn.upgrade().is_some_and(|c| Arc::ptr_eq(&c, conn));
            if same && conn.is_alive() {
                return Ok(cached.sftp.clone());
            }
        }
        let sftp = open_sftp(conn).await?;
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

fn is_transport_failure(msg: &str) -> bool {
    const MARKERS: &[&str] = &[
        "I/O:",
        "Unexpected EOF",
        "Timeout",
        "Unexpected packet",
        "SendError",
        "RecvError",
    ];
    MARKERS.iter().any(|m| msg.contains(m))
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

async fn list_dir(sftp: &SftpSession, path: &str) -> Result<Vec<SftpEntry>, String> {
    let read_dir = sftp.read_dir(path).await.map_err(|e| format!("{e}"))?;
    let mut out = Vec::new();
    for entry in read_dir {
        let name = entry.file_name();
        if name == "." || name == ".." {
            continue;
        }
        let attrs = entry.metadata();
        out.push(entry_from_attrs(&name, &attrs));
    }
    Ok(out)
}

async fn run_op(sftp: &SftpSession, op: &SftpOp) -> Result<SftpOpResult, String> {
    Ok(match op {
        SftpOp::Stat { path } => {
            let attrs = sftp
                .metadata(path.clone())
                .await
                .map_err(|e| format!("{e}"))?;
            SftpOpResult::Stat(entry_from_attrs(&remote_basename(path), &attrs))
        }
        SftpOp::Mkdir { path } => {
            sftp.create_dir(path.clone())
                .await
                .map_err(|e| format!("{e}"))?;
            SftpOpResult::Done
        }
        SftpOp::RemoveFile { path } => {
            sftp.remove_file(path.clone())
                .await
                .map_err(|e| format!("{e}"))?;
            SftpOpResult::Done
        }
        SftpOp::Rename { from, to } => {
            sftp.rename(from.clone(), to.clone())
                .await
                .map_err(|e| format!("rename failed: {e}"))?;
            SftpOpResult::Done
        }
        SftpOp::Chmod { path, mode } => {
            let mut attrs = FileAttributes::empty();
            attrs.permissions = Some(*mode);
            sftp.set_metadata(path.clone(), attrs)
                .await
                .map_err(|e| format!("{e}"))?;
            SftpOpResult::Done
        }
        SftpOp::Realpath { path } => {
            let resolved = sftp
                .canonicalize(path.clone())
                .await
                .map_err(|e| format!("{e}"))?;
            SftpOpResult::Link(resolved)
        }
    })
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
    fn remote_basename_extracts_final_component() {
        assert_eq!(remote_basename("/a/b/c"), "c");
        assert_eq!(remote_basename("/a/b/"), "b");
        assert_eq!(remote_basename("/"), "/");
        assert_eq!(remote_basename("/项目/子"), "子");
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
        assert!(is_transport_failure("I/O: broken pipe"));
        assert!(is_transport_failure("rename failed: I/O: connection reset"));
        assert!(is_transport_failure("Unexpected EOF on stream"));
        assert!(is_transport_failure("Timeout"));
        assert!(is_transport_failure("SendError: channel closed"));
        assert!(!is_transport_failure("3: Permission denied"));
        assert!(!is_transport_failure("2: No such file or directory"));
        assert!(!is_transport_failure(
            "remote path is a directory (enable recursive)"
        ));
    }

    #[test]
    fn classify_prefers_symlink_over_regular_bit() {
        let mut link = FileAttributes::empty();
        link.permissions = Some(0o120777);
        assert_eq!(classify(&link), SftpEntryKind::Symlink);

        let mut dir = FileAttributes::empty();
        dir.permissions = Some(0o040755);
        assert_eq!(classify(&dir), SftpEntryKind::Dir);

        let mut file = FileAttributes::empty();
        file.permissions = Some(0o100644);
        assert_eq!(classify(&file), SftpEntryKind::File);

        assert_eq!(classify(&FileAttributes::empty()), SftpEntryKind::File);
    }

    #[test]
    fn entry_from_attrs_maps_fields() {
        let mut attrs = FileAttributes::empty();
        attrs.mtime = Some(1_700_000_000);
        attrs.permissions = Some(0o100644);
        let e = entry_from_attrs("readme", &attrs);
        assert_eq!(e.name, "readme");
        assert_eq!(e.kind, SftpEntryKind::File);
        assert_eq!(e.permissions, 0o100644);
    }
}
