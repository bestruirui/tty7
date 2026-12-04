use std::io::{Read, Seek, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tty7_proto::v1::{Pane, PromptState, TerminalSize, TerminalSnapshot};

use crate::terminal::pane::Terminal;

#[derive(Serialize, Deserialize)]
pub struct PaneRecord {
    pub pane: Pane,
    pub master_fd: RawFd,
    pub pid: u32,
    pub integration_dir: Option<PathBuf>,
    pub size: TerminalSize,
    pub prompt: PromptState,
    pub snapshot: TerminalSnapshot,
}

pub fn requested() -> Option<(RawFd, RawFd)> {
    let inherited = std::env::var("TTY7_HANDOFF_FDS").ok()?;
    let (blob, seat) = inherited.split_once(':')?;
    Some((blob.parse().ok()?, seat.parse().ok()?))
}

pub fn read(fd: RawFd) -> anyhow::Result<Vec<PaneRecord>> {
    // 描述符由同一进程交接，接管后关闭由 File 负责。
    let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes)?)
}

pub fn replace(exe: &Path, terminals: &[Arc<Terminal>]) -> anyhow::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::process::CommandExt;
    let path = tty7_common::paths::temp_dir().join(format!("handoff-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(path.parent().unwrap())?;
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    std::fs::remove_file(&path)?;
    let mut panes = Vec::new();
    for terminal in terminals {
        let snapshot = terminal.snapshot().0;
        let live = terminal.live.lock().unwrap();
        panes.push(PaneRecord {
            pane: live.pane.clone(),
            master_fd: terminal.master_fd(),
            pid: terminal.pid,
            integration_dir: terminal.integration_dir.clone(),
            size: live.size.clone(),
            prompt: live.osc.prompt.clone(),
            snapshot,
        });
    }
    file.write_all(&serde_json::to_vec(&panes)?)?;
    file.flush()?;
    file.seek(std::io::SeekFrom::Start(0))?;
    let seat = tty7_common::singleton::held_fd()
        .ok_or_else(|| anyhow::anyhow!("server lock is unavailable"))?;
    let descriptors: Vec<RawFd> = std::iter::once(file.as_raw_fd())
        .chain(std::iter::once(seat))
        .chain(panes.iter().map(|pane| pane.master_fd))
        .collect();
    for (at, fd) in descriptors.iter().enumerate() {
        // 只让本次交接需要的描述符跨越 exec。
        let flags = unsafe { libc::fcntl(*fd, libc::F_GETFD) };
        if flags < 0 || unsafe { libc::fcntl(*fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) } < 0 {
            let error = std::io::Error::last_os_error();
            for fd in &descriptors[..at] {
                let _ = tty7_common::proc::close_on_exec_again(*fd);
            }
            return Err(error.into());
        }
    }
    let mut command = std::process::Command::new(exe);
    command
        .arg("--daemon")
        .env("TTY7_DAEMON_CHILD", "1")
        .env("TTY7_HANDOFF_FDS", format!("{}:{seat}", file.as_raw_fd()));
    let failure = command.exec();
    for fd in descriptors {
        let _ = tty7_common::proc::close_on_exec_again(fd);
    }
    // Rust 的 exec 会恢复 SIGPIPE，失败后恢复服务端的信号处理。
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    Err(failure.into())
}
