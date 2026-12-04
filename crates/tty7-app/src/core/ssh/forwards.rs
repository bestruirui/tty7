use std::collections::HashMap;
use std::io;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use super::{
    ForwardStatus, ManagedForward, SshConnection, SshForwardKind, SshForwardRule, SshManager,
};

type Observer = Arc<dyn Fn(String, Vec<ManagedForward>) + Send + Sync>;
static OBSERVER: Mutex<Option<Observer>> = Mutex::new(None);

pub fn set_observer(observer: Observer) {
    *OBSERVER.lock().unwrap() = Some(observer);
}

async fn accept_retrying(listener: &TcpListener) -> Option<(TcpStream, std::net::SocketAddr)> {
    let mut failures = 0u32;
    loop {
        match listener.accept().await {
            Ok(pair) => return Some(pair),
            Err(_) if failures >= 10 => return None,
            Err(_) => {
                failures += 1;
                tokio::time::sleep(std::time::Duration::from_millis(50 << failures.min(5))).await;
            }
        }
    }
}

pub(crate) struct LocalForward {
    pub port: u16,
    task: JoinHandle<()>,
}

impl LocalForward {
    pub async fn loopback(conn: Arc<SshConnection>, remote_port: u16) -> io::Result<Self> {
        let (port, task) = listen_local(
            conn,
            ("127.0.0.1", 0),
            Some(("127.0.0.1".into(), remote_port)),
            |_| {},
        )
        .await?;
        Ok(Self { port, task })
    }

    pub fn is_finished(&self) -> bool {
        self.task.is_finished()
    }
}

impl Drop for LocalForward {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn listen_local(
    conn: Arc<SshConnection>,
    bind: (&str, u16),
    target: Option<(String, u16)>,
    on_exit: impl FnOnce(LoopExit) + Send + 'static,
) -> io::Result<(u16, JoinHandle<()>)> {
    let listener = TcpListener::bind(bind).await?;
    let port = listener.local_addr()?.port();
    let task = tokio::spawn(async move {
        let mut streams = tokio::task::JoinSet::new();
        let exit = loop {
            let accepted = tokio::select! {
                accepted = accept_retrying(&listener) => accepted,
                Some(_) = streams.join_next() => continue,
            };
            let mut sock = match accepted {
                Some((sock, _)) => sock,
                None => break LoopExit::ListenerLost,
            };
            if !conn.is_alive() {
                break LoopExit::ConnectionLost;
            }
            let conn = conn.clone();
            let target = target.clone();
            streams.spawn(async move {
                let dynamic = target.is_none();
                let (host, port) = match target {
                    Some(target) => target,
                    None => match socks5_negotiate(&mut sock).await {
                        Ok(target) => target,
                        Err(error) => {
                            log::info!("dynamic forward: SOCKS5 negotiation failed: {error}");
                            return;
                        }
                    },
                };
                match conn.open_direct_tcpip(&host, port).await {
                    Ok(channel) => {
                        if dynamic && socks5_reply(&mut sock, 0x00).await.is_err() {
                            return;
                        }
                        let _ =
                            tokio::io::copy_bidirectional(&mut sock, &mut channel.into_stream())
                                .await;
                    }
                    Err(error) => {
                        if dynamic {
                            let _ = socks5_reply(&mut sock, 0x05).await;
                        }
                        log::info!("forward to {host}:{port} rejected: {error}");
                    }
                }
            });
        };
        on_exit(exit);
    });
    Ok((port, task))
}

async fn socks5_negotiate<S>(s: &mut S) -> io::Result<(String, u16)>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut head = [0u8; 2];
    s.read_exact(&mut head).await?;
    if head[0] != 0x05 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported SOCKS version (only SOCKS5 is accepted)",
        ));
    }
    let nmethods = head[1] as usize;
    let mut methods = vec![0u8; nmethods];
    s.read_exact(&mut methods).await?;
    if !methods.contains(&0x00) {
        let _ = s.write_all(&[0x05, 0xFF]).await;
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "SOCKS5 client offered no no-auth method",
        ));
    }
    s.write_all(&[0x05, 0x00]).await?;

    let mut req = [0u8; 4];
    s.read_exact(&mut req).await?;
    if req[0] != 0x05 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "SOCKS5 request had wrong version",
        ));
    }
    if req[1] != 0x01 {
        socks5_reply(s, 0x07).await?;
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "SOCKS5 command not supported (only CONNECT)",
        ));
    }
    let host = match req[3] {
        0x01 => {
            let mut a = [0u8; 4];
            s.read_exact(&mut a).await?;
            Ipv4Addr::from(a).to_string()
        }
        0x04 => {
            let mut a = [0u8; 16];
            s.read_exact(&mut a).await?;
            std::net::Ipv6Addr::from(a).to_string()
        }
        0x03 => {
            let mut len = [0u8; 1];
            s.read_exact(&mut len).await?;
            let mut name = vec![0u8; len[0] as usize];
            s.read_exact(&mut name).await?;
            String::from_utf8(name).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "SOCKS5 domain not UTF-8")
            })?
        }
        other => {
            socks5_reply(s, 0x08).await?;
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("SOCKS5 unsupported address type {other}"),
            ));
        }
    };
    let mut port = [0u8; 2];
    s.read_exact(&mut port).await?;
    Ok((host, u16::from_be_bytes(port)))
}

async fn socks5_reply<S>(s: &mut S, rep: u8) -> io::Result<()>
where
    S: AsyncWrite + Unpin,
{
    s.write_all(&[0x05, rep, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
        .await
}

enum ForwardCancel {
    Task(JoinHandle<()>),
    Remote {
        conn: Weak<SshConnection>,
        bind_host: String,
        bind_port: u16,
        task: JoinHandle<()>,
    },
    None,
}

/// A forward's status, shared with the task that serves it.
///
/// The status used to be a plain field written once when the forward was set
/// up and never again, so a forward whose accept loop had already exited went
/// on reporting `Listening` for as long as the pane stayed open — which is
/// forever, because a pane is deliberately not closed when its SSH connection
/// dies. The task that discovers the truth is the one that has to be able to
/// record it.
type SharedStatus = Arc<Mutex<ForwardStatus>>;

/// Why a forward's accept loop stopped.
enum LoopExit {
    /// `accept()` failed over and over: the listening socket is no longer
    /// usable, so nothing can even reach the forward any more.
    ListenerLost,
    /// The SSH transport went away under it. The port may still be bound —
    /// a connection to it is accepted and then dropped — but there is nothing
    /// on the far side of it.
    ConnectionLost,
}

/// The failure reported after a forward's accept loop exits.
fn loop_exit_status(exit: LoopExit) -> ForwardStatus {
    ForwardStatus::Error(
        match exit {
            LoopExit::ListenerLost => "stopped: the listening socket closed",
            LoopExit::ConnectionLost => "stopped: the SSH connection went away",
        }
        .to_string(),
    )
}

/// The reason a just-started forward is not listening, if it is not.
///
/// Only ever a bind failure at this point: everything else that can stop a
/// forward happens later, in the accept loop.
fn bind_error(status: &SharedStatus) -> Option<String> {
    match &*status.lock().unwrap() {
        ForwardStatus::Error(e) => Some(e.clone()),
        ForwardStatus::Listening => None,
    }
}

/// A forward that never got as far as a listening socket. It has no task, so
/// nothing will ever move it off this status.
fn bind_failed(rule: &SshForwardRule, e: io::Error) -> SharedStatus {
    Arc::new(Mutex::new(ForwardStatus::Error(format!(
        "bind {}:{} failed: {e}",
        rule.bind_host, rule.bind_port
    ))))
}

/// Disabled entries stay listed without a listener; the UI uses `enabled`
/// to distinguish them from forwards that failed.
fn disabled_status() -> SharedStatus {
    Arc::new(Mutex::new(ForwardStatus::Error("disabled".to_string())))
}

/// Whether two forwards would want the same listening socket: the same port,
/// on the same side of the connection. Local and dynamic forwards both listen
/// here; a remote forward listens on the far host.
fn same_socket(a: SshForwardKind, a_port: u16, b: SshForwardKind, b_port: u16) -> bool {
    let far = |k| k == SshForwardKind::Remote;
    a_port != 0 && a_port == b_port && far(a) == far(b)
}

struct ForwardEntry {
    id: u64,
    kind: SshForwardKind,
    bind_host: String,
    bind_port: u16,
    /// The port the rule asked for, which `bind_port` is not when that was 0
    /// and the OS picked one. Switching the forward back on asks again for
    /// this, not for whatever it happened to get last time.
    requested_port: u16,
    target_host: String,
    target_port: u16,
    description: Option<String>,
    status: SharedStatus,
    cancel: ForwardCancel,
    auto_local: bool,
    /// Switched off: the entry, and the rule in it, stay listed, but nothing
    /// is bound and `cancel` is `None`.
    enabled: bool,
}

impl ForwardEntry {
    fn to_managed(&self) -> ManagedForward {
        ManagedForward {
            id: self.id,
            kind: self.kind,
            bind_host: self.bind_host.clone(),
            bind_port: self.bind_port,
            target_host: self.target_host.clone(),
            target_port: self.target_port,
            description: self.description.clone(),
            status: self.status.lock().unwrap().clone(),
            enabled: self.enabled,
        }
    }

    fn rule(&self) -> SshForwardRule {
        SshForwardRule {
            kind: self.kind,
            bind_host: self.bind_host.clone(),
            bind_port: self.requested_port,
            target_host: self.target_host.clone(),
            target_port: self.target_port,
            description: self.description.clone(),
            enabled: self.enabled,
        }
    }
}

#[derive(Default)]
pub struct SshForwardRegistry {
    owners: Mutex<HashMap<String, Vec<ForwardEntry>>>,
    next_id: AtomicU64,
}

impl SshForwardRegistry {
    pub fn saved_rules(&self, owner: &str) -> Vec<SshForwardRule> {
        self.owners
            .lock()
            .unwrap()
            .get(owner)
            .into_iter()
            .flatten()
            .filter(|entry| !entry.auto_local)
            .map(ForwardEntry::rule)
            .collect()
    }

    pub async fn establish_host(
        &self,
        owner: &str,
        conn: Arc<SshConnection>,
        rule: &SshForwardRule,
    ) -> Vec<ManagedForward> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (bind_port, status, cancel) = if rule.enabled {
            self.start(&conn, rule).await
        } else {
            (rule.bind_port, disabled_status(), ForwardCancel::None)
        };
        let entry = ForwardEntry {
            id,
            kind: rule.kind,
            bind_host: rule.bind_host.clone(),
            bind_port,
            requested_port: rule.bind_port,
            target_host: rule.target_host.clone(),
            target_port: rule.target_port,
            description: rule.description.clone(),
            status,
            cancel,
            auto_local: false,
            enabled: rule.enabled,
        };
        self.owners
            .lock()
            .unwrap()
            .entry(owner.to_string())
            .or_default()
            .push(entry);
        self.publish(owner)
    }

    fn publish(&self, owner: &str) -> Vec<ManagedForward> {
        let forwards = self.list_host(owner);
        if let Some(observer) = OBSERVER.lock().unwrap().as_ref() {
            observer(owner.to_string(), forwards.clone());
        }
        forwards
    }

    fn publish_status(&self, status: &SharedStatus) {
        let owners: Vec<_> = self
            .owners
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, entries)| {
                entries
                    .iter()
                    .any(|entry| Arc::ptr_eq(&entry.status, status))
            })
            .map(|(owner, _)| owner.clone())
            .collect();
        for owner in owners {
            self.publish(&owner);
        }
    }

    pub fn list_host(&self, owner: &str) -> Vec<ManagedForward> {
        let owners = self.owners.lock().unwrap();
        let mut list: Vec<_> = owners
            .get(owner)
            .into_iter()
            .flatten()
            .map(|e| e.to_managed())
            .collect();
        list.sort_by_key(|m| m.id);
        list
    }

    pub async fn remove_host(&self, owner: &str, forward_id: u64) -> Vec<ManagedForward> {
        let removed = {
            let mut owners = self.owners.lock().unwrap();
            owners.get_mut(owner).and_then(|entries| {
                let pos = entries.iter().position(|e| e.id == forward_id)?;
                Some(entries.remove(pos))
            })
        };
        if let Some(entry) = removed {
            Self::cancel(entry.cancel).await;
        }
        self.publish(owner)
    }

    /// Switch one forward off or back on, keeping its entry — and so its
    /// place in the list and the rule it was made from — either way.
    ///
    /// Switching on refuses, rather than fails at bind time with whatever the
    /// OS says, when another switched-on forward of the same owner already
    /// holds the port: the answer then names that forward, which is the one
    /// the user has to switch off first. A forward that cannot be started for
    /// any other reason stays off, with the reason as the error.
    pub async fn set_enabled_host(
        &self,
        owner: &str,
        conn: Arc<SshConnection>,
        forward_id: u64,
        enabled: bool,
    ) -> Result<Vec<ManagedForward>, String> {
        if !enabled {
            let cancel = {
                let mut owners = self.owners.lock().unwrap();
                let entry = Self::entry_mut(&mut owners, owner, forward_id)?;
                entry.enabled = false;
                entry.status = disabled_status();
                std::mem::replace(&mut entry.cancel, ForwardCancel::None)
            };
            Self::cancel(cancel).await;
            return Ok(self.publish(owner));
        }

        let Some(rule) = self.enable_plan(owner, forward_id)? else {
            return Ok(self.publish(owner));
        };
        let (bound, status, cancel) = self.start(&conn, &rule).await;
        if let Some(e) = bind_error(&status) {
            Self::cancel(cancel).await;
            return Err(e);
        }
        let leftover = self.finish_enable(owner, forward_id, bound, status, cancel);
        Self::cancel(leftover).await;
        Ok(self.publish(owner))
    }

    fn entry_mut<'a>(
        owners: &'a mut HashMap<String, Vec<ForwardEntry>>,
        owner: &str,
        forward_id: u64,
    ) -> Result<&'a mut ForwardEntry, String> {
        owners
            .get_mut(owner)
            .and_then(|entries| entries.iter_mut().find(|e| e.id == forward_id))
            .ok_or_else(|| format!("no forward {forward_id}"))
    }

    /// The rule to start for switching `forward_id` on, `None` when it is on
    /// already, or why it may not be switched on.
    fn enable_plan(&self, owner: &str, forward_id: u64) -> Result<Option<SshForwardRule>, String> {
        let mut owners = self.owners.lock().unwrap();
        let entry = Self::entry_mut(&mut owners, owner, forward_id)?;
        if entry.enabled {
            return Ok(None);
        }
        let rule = SshForwardRule {
            enabled: true,
            ..entry.rule()
        };
        let holder = owners.get(owner).into_iter().flatten().find(|e| {
            e.id != forward_id
                && e.enabled
                && same_socket(e.kind, e.bind_port, rule.kind, rule.bind_port)
        });
        if let Some(h) = holder {
            let what = match h.kind {
                SshForwardKind::Dynamic => "a SOCKS forward".to_string(),
                _ => format!("the forward to {}:{}", h.target_host, h.target_port),
            };
            return Err(format!(
                "port {} is already used by {what}; switch that one off first",
                rule.bind_port
            ));
        }
        Ok(Some(rule))
    }

    /// Record a started forward as switched on. Hands `cancel` back when the
    /// entry is no longer there to take it.
    fn finish_enable(
        &self,
        owner: &str,
        forward_id: u64,
        bound: u16,
        status: SharedStatus,
        cancel: ForwardCancel,
    ) -> ForwardCancel {
        let mut owners = self.owners.lock().unwrap();
        let Ok(entry) = Self::entry_mut(&mut owners, owner, forward_id) else {
            return cancel;
        };
        entry.enabled = true;
        entry.bind_port = bound;
        entry.status = status;
        // Anything already in the slot is a second switch-on that raced this
        // one; it is replaced, and has to be stopped rather than leaked.
        std::mem::replace(&mut entry.cancel, cancel)
    }

    async fn start(
        &self,
        conn: &Arc<SshConnection>,
        rule: &SshForwardRule,
    ) -> (u16, SharedStatus, ForwardCancel) {
        match rule.kind {
            SshForwardKind::Local | SshForwardKind::Dynamic => self.start_local(conn, rule).await,
            SshForwardKind::Remote => self.start_remote(conn, rule).await,
        }
    }

    pub async fn teardown_host(&self, owner: &str) {
        let entries = self.owners.lock().unwrap().remove(owner);
        self.publish(owner);
        for entry in entries.into_iter().flatten() {
            Self::cancel(entry.cancel).await;
        }
    }

    async fn cancel(cancel: ForwardCancel) {
        match cancel {
            ForwardCancel::Task(handle) => {
                handle.abort();
                let _ = handle.await;
            }
            ForwardCancel::Remote {
                conn,
                bind_host,
                bind_port,
                task,
            } => {
                task.abort();
                let _ = task.await;
                if let Some(conn) = conn.upgrade() {
                    conn.cancel_remote_forward(&bind_host, bind_port).await;
                }
            }
            ForwardCancel::None => {}
        }
    }

    async fn start_local(
        &self,
        conn: &Arc<SshConnection>,
        rule: &SshForwardRule,
    ) -> (u16, SharedStatus, ForwardCancel) {
        let status = Arc::new(Mutex::new(ForwardStatus::Listening));
        let report = status.clone();
        let target = (rule.kind == SshForwardKind::Local)
            .then(|| (rule.target_host.clone(), rule.target_port));
        match listen_local(
            conn.clone(),
            (&rule.bind_host, rule.bind_port),
            target,
            move |exit| {
                *report.lock().unwrap() = loop_exit_status(exit);
                registry().publish_status(&report);
            },
        )
        .await
        {
            Ok((port, task)) => (port, status, ForwardCancel::Task(task)),
            Err(error) => (
                rule.bind_port,
                bind_failed(rule, error),
                ForwardCancel::None,
            ),
        }
    }

    async fn start_remote(
        &self,
        conn: &Arc<SshConnection>,
        rule: &SshForwardRule,
    ) -> (u16, SharedStatus, ForwardCancel) {
        match conn
            .add_remote_forward(&rule.bind_host, rule.bind_port)
            .await
        {
            Ok((bound, mut channels)) => {
                let target = (rule.target_host.clone(), rule.target_port);
                let task = tokio::spawn(async move {
                    let mut streams = tokio::task::JoinSet::new();
                    loop {
                        tokio::select! {
                            channel = channels.recv() => {
                                let Some(channel) = channel else { break; };
                                let target = target.clone();
                                streams.spawn(async move {
                                    match TcpStream::connect(target).await {
                                        Ok(mut socket) => { let _ = tokio::io::copy_bidirectional(&mut channel.into_stream(), &mut socket).await; }
                                        Err(error) => log::info!("remote forward target unavailable: {error}"),
                                    }
                                });
                            }
                            Some(_) = streams.join_next() => {}
                        }
                    }
                });
                (
                    bound,
                    Arc::new(Mutex::new(ForwardStatus::Listening)),
                    ForwardCancel::Remote {
                        conn: Arc::downgrade(conn),
                        bind_host: rule.bind_host.clone(),
                        bind_port: bound,
                        task,
                    },
                )
            }
            Err(e) => (
                rule.bind_port,
                Arc::new(Mutex::new(ForwardStatus::Error(format!(
                    "remote forward request denied: {e}"
                )))),
                ForwardCancel::None,
            ),
        }
    }

    pub async fn ensure_loopback_host(
        &self,
        owner: &str,
        conn: Arc<SshConnection>,
        remote_host: &str,
        remote_port: u16,
    ) -> io::Result<u16> {
        if let Some(local_port) = self.find_auto_local(owner, remote_host, remote_port) {
            return Ok(local_port);
        }
        let mut rule = SshForwardRule {
            kind: SshForwardKind::Local,
            bind_host: "127.0.0.1".to_string(),
            // The far side's own number first. An automatic forward used to
            // always bind 0, so the remote's :3000 came out on a different
            // five-digit port every session — an address nobody could predict,
            // guess or bookmark. When the number is free here, keeping it makes
            // localhost:3000 mean what it says.
            bind_port: remote_port,
            target_host: remote_host.to_string(),
            target_port: remote_port,
            description: Some(format!("localhost link → :{remote_port}")),
            enabled: true,
        };
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (mut bind_port, mut status, mut cancel) = self.start_local(&conn, &rule).await;
        // Taken here, or a privileged port this process may not bind. Neither
        // is a reason to fail: 0 asks the OS for one that works, which is what
        // this did before it tried for the matching number.
        if let Some(e) = bind_error(&status) {
            if rule.bind_port == 0 {
                return Err(io::Error::other(e));
            }
            log::debug!(
                "loopback forward could not keep :{remote_port} locally ({e}); asking the OS for a port"
            );
            rule.bind_port = 0;
            (bind_port, status, cancel) = self.start_local(&conn, &rule).await;
            if let Some(e) = bind_error(&status) {
                return Err(io::Error::other(e));
            }
        }
        let entry = ForwardEntry {
            id,
            kind: SshForwardKind::Local,
            bind_host: rule.bind_host.clone(),
            bind_port,
            requested_port: rule.bind_port,
            target_host: rule.target_host.clone(),
            target_port: rule.target_port,
            description: rule.description.clone(),
            status,
            cancel,
            auto_local: true,
            enabled: true,
        };
        self.owners
            .lock()
            .unwrap()
            .entry(owner.to_string())
            .or_default()
            .push(entry);
        Ok(bind_port)
    }

    fn find_auto_local(&self, owner: &str, remote_host: &str, remote_port: u16) -> Option<u16> {
        let owners = self.owners.lock().unwrap();
        owners
            .get(owner)?
            .iter()
            .find(|e| {
                e.auto_local
                    && e.kind == SshForwardKind::Local
                    && e.target_host == remote_host
                    && e.target_port == remote_port
                    // Now that a dead loop says so, this stops handing out the
                    // port of a forward that no longer serves anything.
                    && matches!(*e.status.lock().unwrap(), ForwardStatus::Listening)
            })
            .map(|e| e.bind_port)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn socks5_rejects_v4() {
        let (mut client, mut server) = tokio::io::duplex(64);
        client.write_all(&[0x04, 0x01]).await.unwrap();
        let err = socks5_negotiate(&mut server).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn socks5_v5_connect_ipv4() {
        let (mut client, mut server) = tokio::io::duplex(64);
        client.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
        client
            .write_all(&[0x05, 0x01, 0x00, 0x01, 1, 2, 3, 4, 0x00, 0x50])
            .await
            .unwrap();
        let (host, port) = socks5_negotiate(&mut server).await.unwrap();
        assert_eq!(host, "1.2.3.4");
        assert_eq!(port, 80);
        let mut reply = [0u8; 2];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply, [0x05, 0x00]);
    }

    #[tokio::test]
    async fn socks5_v5_connect_domain() {
        let (mut client, mut server) = tokio::io::duplex(64);
        client.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
        let host = b"example.com";
        let mut req = vec![0x05, 0x01, 0x00, 0x03, host.len() as u8];
        req.extend_from_slice(host);
        req.extend_from_slice(&443u16.to_be_bytes());
        client.write_all(&req).await.unwrap();
        let (host, port) = socks5_negotiate(&mut server).await.unwrap();
        assert_eq!(host, "example.com");
        assert_eq!(port, 443);
        let mut reply = [0u8; 2];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply, [0x05, 0x00]);
    }

    #[tokio::test]
    async fn socks5_v5_connect_ipv6() {
        let (mut client, mut server) = tokio::io::duplex(64);
        client.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
        let mut req = vec![0x05, 0x01, 0x00, 0x04];
        req.extend_from_slice(&std::net::Ipv6Addr::LOCALHOST.octets());
        req.extend_from_slice(&22u16.to_be_bytes());
        client.write_all(&req).await.unwrap();
        let (host, port) = socks5_negotiate(&mut server).await.unwrap();
        assert_eq!(host, "::1");
        assert_eq!(port, 22);
        let mut reply = [0u8; 2];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply, [0x05, 0x00]);
    }

    #[tokio::test]
    async fn socks5_rejects_bind_command() {
        let (mut client, mut server) = tokio::io::duplex(64);
        client.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
        client
            .write_all(&[0x05, 0x02, 0x00, 0x01, 1, 2, 3, 4, 0x00, 0x50])
            .await
            .unwrap();
        let err = socks5_negotiate(&mut server).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let mut method = [0u8; 2];
        client.read_exact(&mut method).await.unwrap();
        assert_eq!(method, [0x05, 0x00]);
        let mut rep = [0u8; 10];
        client.read_exact(&mut rep).await.unwrap();
        assert_eq!(rep[1], 0x07);
    }

    #[test]
    fn a_stopped_forward_says_why_it_stopped() {
        let listener = loop_exit_status(LoopExit::ListenerLost);
        let connection = loop_exit_status(LoopExit::ConnectionLost);
        assert_ne!(
            listener, connection,
            "a socket that closed and a transport that died are different problems"
        );
        for status in [&listener, &connection] {
            assert!(
                matches!(status, ForwardStatus::Error(_)),
                "an older remote has to be able to deserialise this, so no new variant"
            );
        }
    }

    /// A forward's status used to be copied into `ManagedForward` from a field
    /// written once when the forward was set up, so a forward whose loop had
    /// long since exited answered `Listening` to every poll of the panel.
    #[tokio::test]
    async fn a_forward_whose_loop_exited_stops_reporting_listening() {
        let reg = SshForwardRegistry::default();
        push_listener(&reg, "host-a".to_string(), 0).await;
        assert!(matches!(
            reg.list_host("host-a")[0].status,
            ForwardStatus::Listening
        ));

        // What the accept loop does on its way out. The entry is already in the
        // registry by then, which is the whole reason the status is shared.
        let status = reg.owners.lock().unwrap()[&"host-a".to_string()][0]
            .status
            .clone();
        *status.lock().unwrap() = loop_exit_status(LoopExit::ConnectionLost);

        match &reg.list_host("host-a")[0].status {
            ForwardStatus::Error(msg) => assert!(
                msg.contains("SSH connection"),
                "the panel needs a reason, not just a red badge: {msg}"
            ),
            other => panic!("a dead forward still reports {other:?}"),
        }
    }

    #[tokio::test]
    async fn registry_add_list_remove_teardown_bookkeeping() {
        let reg = SshForwardRegistry::default();
        let make = |id: u64, port: u16| {
            let task = tokio::spawn(async { std::future::pending::<()>().await });
            ForwardEntry {
                id,
                kind: SshForwardKind::Local,
                bind_host: "127.0.0.1".into(),
                bind_port: port,
                requested_port: port,
                target_host: "h".into(),
                target_port: 80,
                description: None,
                status: Arc::new(Mutex::new(ForwardStatus::Listening)),
                cancel: ForwardCancel::Task(task),
                auto_local: false,
                enabled: true,
            }
        };
        {
            let mut owners = reg.owners.lock().unwrap();
            let entries = owners.entry("host-a".to_string()).or_default();
            entries.push(make(0, 8000));
            entries.push(make(1, 8001));
        }
        let list = reg.list_host("host-a");
        assert_eq!(list.iter().map(|m| m.id).collect::<Vec<_>>(), vec![0, 1]);
        assert!(reg.list_host("other").is_empty(), "other hosts see nothing");

        let remaining = reg.remove_host("host-a", 0).await;
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, 1);

        reg.teardown_host("host-a").await;
        assert!(reg.list_host("host-a").is_empty());
    }

    #[tokio::test]
    async fn remove_frees_listening_socket_synchronously() {
        async fn spawn_listener_entry(id: u64, guard: &Arc<()>) -> ForwardEntry {
            let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let guard = guard.clone();
            let handle = tokio::spawn(async move {
                let _guard = guard;
                loop {
                    if listener.accept().await.is_err() {
                        break;
                    }
                }
            });
            ForwardEntry {
                id,
                kind: SshForwardKind::Local,
                bind_host: "127.0.0.1".into(),
                bind_port: port,
                requested_port: port,
                target_host: "h".into(),
                target_port: 80,
                description: None,
                status: Arc::new(Mutex::new(ForwardStatus::Listening)),
                cancel: ForwardCancel::Task(handle),
                auto_local: false,
                enabled: true,
            }
        }

        let reg = SshForwardRegistry::default();

        let guard = Arc::new(());
        let entry = spawn_listener_entry(0, &guard).await;
        reg.owners
            .lock()
            .unwrap()
            .entry("host-a".to_string())
            .or_default()
            .push(entry);
        assert_eq!(
            Arc::strong_count(&guard),
            2,
            "task holds the socket while live"
        );
        reg.remove_host("host-a", 0).await;
        assert_eq!(
            Arc::strong_count(&guard),
            1,
            "remove() must drop the accept task (and its TcpListener) synchronously"
        );

        let guard2 = Arc::new(());
        let entry2 = spawn_listener_entry(1, &guard2).await;
        reg.owners
            .lock()
            .unwrap()
            .entry("host-b".to_string())
            .or_default()
            .push(entry2);
        reg.teardown_host("host-b").await;
        assert_eq!(
            Arc::strong_count(&guard2),
            1,
            "teardown_pane() must drop every accept task synchronously"
        );
    }

    async fn push_listener(reg: &SshForwardRegistry, owner: String, id: u64) -> Arc<()> {
        let guard = Arc::new(());
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let held = guard.clone();
        let handle = tokio::spawn(async move {
            let _held = held;
            while listener.accept().await.is_ok() {}
        });
        let entry = ForwardEntry {
            id,
            kind: SshForwardKind::Local,
            bind_host: "127.0.0.1".into(),
            bind_port: port,
            requested_port: port,
            target_host: "127.0.0.1".into(),
            target_port: 3000,
            description: None,
            status: Arc::new(Mutex::new(ForwardStatus::Listening)),
            cancel: ForwardCancel::Task(handle),
            auto_local: true,
            enabled: true,
        };
        reg.owners
            .lock()
            .unwrap()
            .entry(owner)
            .or_default()
            .push(entry);
        guard
    }

    #[tokio::test]
    async fn different_hosts_do_not_share_forwards() {
        let reg = SshForwardRegistry::default();
        let (a, b) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        push_listener(&reg, a.to_string(), 0).await;
        push_listener(&reg, b.to_string(), 1).await;

        assert!(
            reg.find_auto_local(&a.to_string(), "127.0.0.1", 3000)
                .is_some()
        );
        assert!(
            reg.find_auto_local(&"host-z".to_string(), "127.0.0.1", 3000)
                .is_none(),
            "another host does not inherit the forward"
        );

        reg.teardown_host(&a.to_string()).await;
        assert!(reg.list_host(&a.to_string()).is_empty());
        assert_eq!(
            reg.list_host(&b.to_string()).len(),
            1,
            "the other window on the same host is untouched"
        );
    }

    fn push_disabled(
        reg: &SshForwardRegistry,
        owner: String,
        id: u64,
        kind: SshForwardKind,
        port: u16,
    ) {
        reg.owners
            .lock()
            .unwrap()
            .entry(owner)
            .or_default()
            .push(ForwardEntry {
                id,
                kind,
                bind_host: "127.0.0.1".into(),
                bind_port: port,
                requested_port: port,
                target_host: "srv-b".into(),
                target_port: 80,
                description: None,
                status: disabled_status(),
                cancel: ForwardCancel::None,
                auto_local: false,
                enabled: false,
            });
    }

    /// Switching a forward off has to release what it bound — that is the
    /// point, so the port can be taken by another rule — while leaving the
    /// entry, and the rule in it, exactly where it was.
    #[tokio::test]
    async fn switching_a_forward_off_frees_its_socket_and_keeps_its_rule() {
        let ssh = crate::core::ssh::command::test_support::FakeSshd::connect(
            crate::core::ssh::command::test_support::Exec::Hangs,
            None,
        )
        .await;
        let reg = SshForwardRegistry::default();
        let guard = push_listener(&reg, "host-a".to_string(), 3).await;
        let port = reg.list_host("host-a")[0].bind_port;

        let list = reg
            .set_enabled_host("host-a", ssh.conn.clone(), 3, false)
            .await
            .unwrap();
        assert_eq!(list.len(), 1, "the forward is still listed");
        assert_eq!(list[0].id, 3);
        assert!(!list[0].enabled);
        assert_eq!(list[0].bind_port, port);
        assert_eq!(
            (list[0].target_host.as_str(), list[0].target_port),
            ("127.0.0.1", 3000)
        );
        assert!(matches!(list[0].status, ForwardStatus::Error(_)));
        assert_eq!(Arc::strong_count(&guard), 1, "…and its listener is gone");
        TcpListener::bind(("127.0.0.1", port))
            .await
            .expect("the port is free for someone else");

        // Twice is the same as once, and a forward nobody has is an error.
        assert_eq!(
            reg.set_enabled_host("host-a", ssh.conn.clone(), 3, false)
                .await
                .unwrap(),
            list
        );
        assert!(
            reg.set_enabled_host("host-a", ssh.conn.clone(), 99, false)
                .await
                .is_err()
        );

        reg.teardown_host("host-a").await;
        assert!(reg.list_host("host-a").is_empty());
    }

    /// Two rules on one local port, pointed at different targets, is the
    /// whole use of the switch. Turning the second on while the first still
    /// holds the port is refused by name, not left to fail at bind time.
    #[tokio::test]
    async fn switching_on_a_forward_whose_port_is_held_is_refused_by_name() {
        let ssh = crate::core::ssh::command::test_support::FakeSshd::connect(
            crate::core::ssh::command::test_support::Exec::Hangs,
            None,
        )
        .await;
        let reg = SshForwardRegistry::default();
        push_listener(&reg, "host-a".to_string(), 0).await;
        let port = reg.list_host("host-a")[0].bind_port;
        push_disabled(&reg, "host-a".to_string(), 1, SshForwardKind::Local, port);

        let err = reg
            .set_enabled_host("host-a", ssh.conn.clone(), 1, true)
            .await
            .unwrap_err();
        assert!(err.contains(&port.to_string()), "{err}");
        assert!(err.contains("127.0.0.1:3000"), "names the holder: {err}");
        assert!(
            !reg.list_host("host-a")[1].enabled,
            "the refused forward stays off"
        );

        // A SOCKS forward listens here too, so it collides the same way.
        push_disabled(&reg, "host-a".to_string(), 2, SshForwardKind::Dynamic, port);
        assert!(
            reg.set_enabled_host("host-a", ssh.conn.clone(), 2, true)
                .await
                .is_err()
        );

        reg.set_enabled_host("host-a", ssh.conn.clone(), 0, false)
            .await
            .unwrap();
        assert!(reg.enable_plan("host-a", 1).unwrap().is_some());
        assert!(reg.list_host("host-a").iter().all(|m| !m.enabled));

        // Another owner's forwards are not this one's business.
        push_disabled(&reg, "host-b".to_string(), 0, SshForwardKind::Local, port);
        assert!(reg.enable_plan(&"host-b".to_string(), 0).unwrap().is_some());
    }

    #[test]
    fn only_the_same_port_on_the_same_side_collides() {
        use SshForwardKind::{Dynamic, Local, Remote};
        assert!(same_socket(Local, 8080, Local, 8080));
        assert!(same_socket(Local, 8080, Dynamic, 8080));
        assert!(same_socket(Remote, 8080, Remote, 8080));
        assert!(!same_socket(Local, 8080, Remote, 8080), "different hosts");
        assert!(!same_socket(Local, 8080, Local, 8081));
        assert!(
            !same_socket(Local, 0, Local, 0),
            "0 asks the OS for a fresh one"
        );
    }

    /// Switching back on asks for the port the rule asked for, not the one
    /// the OS last picked for it, and records what it got this time.
    #[tokio::test]
    async fn switching_on_starts_from_the_rule_and_records_the_new_listener() {
        let reg = SshForwardRegistry::default();
        push_disabled(&reg, "host-a".to_string(), 0, SshForwardKind::Local, 0);
        reg.owners
            .lock()
            .unwrap()
            .get_mut(&"host-a".to_string())
            .unwrap()[0]
            .bind_port = 41000;

        let rule = reg
            .enable_plan(&"host-a".to_string(), 0)
            .unwrap()
            .expect("an off forward has something to start");
        assert_eq!(rule.bind_port, 0);
        assert!(rule.enabled);
        assert_eq!((rule.target_host.as_str(), rule.target_port), ("srv-b", 80));

        let guard = Arc::new(());
        let held = guard.clone();
        let task = tokio::spawn(async move {
            let _held = held;
            std::future::pending::<()>().await
        });
        let status: SharedStatus = Arc::new(Mutex::new(ForwardStatus::Listening));
        let leftover = reg.finish_enable(
            &"host-a".to_string(),
            0,
            42000,
            status,
            ForwardCancel::Task(task),
        );
        assert!(matches!(leftover, ForwardCancel::None));
        let now = &reg.list_host("host-a")[0];
        assert!(now.enabled);
        assert_eq!(now.bind_port, 42000);
        assert_eq!(now.status, ForwardStatus::Listening);
        assert!(
            reg.enable_plan(&"host-a".to_string(), 0).unwrap().is_none(),
            "an on forward has nothing to start"
        );

        reg.teardown_host("host-a").await;
        assert_eq!(Arc::strong_count(&guard), 1, "the new listener is owned");
    }
}

pub fn registry() -> &'static SshForwardRegistry {
    static REGISTRY: std::sync::OnceLock<SshForwardRegistry> = std::sync::OnceLock::new();
    REGISTRY.get_or_init(SshForwardRegistry::default)
}

impl SshForwardRegistry {
    pub fn add(
        &self,
        owner: &str,
        conn: Arc<SshConnection>,
        rule: &SshForwardRule,
    ) -> Vec<ManagedForward> {
        SshManager::global()
            .handle()
            .block_on(self.establish_host(owner, conn, rule))
    }
    pub fn remove(&self, owner: &str, id: u64) -> Vec<ManagedForward> {
        SshManager::global()
            .handle()
            .block_on(self.remove_host(owner, id))
    }
    pub fn set_enabled(
        &self,
        owner: &str,
        conn: Arc<SshConnection>,
        id: u64,
        enabled: bool,
    ) -> Result<Vec<ManagedForward>, String> {
        SshManager::global()
            .handle()
            .block_on(self.set_enabled_host(owner, conn, id, enabled))
    }
    pub fn teardown(&self, owner: &str) {
        SshManager::global()
            .handle()
            .block_on(self.teardown_host(owner))
    }
    pub fn ensure_loopback(
        &self,
        owner: &str,
        conn: Arc<SshConnection>,
        host: &str,
        port: u16,
    ) -> io::Result<u16> {
        SshManager::global()
            .handle()
            .block_on(self.ensure_loopback_host(owner, conn, host, port))
    }
}
