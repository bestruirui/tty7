use std::collections::HashSet;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};

#[cfg(unix)]
use portable_pty::ChildKiller;
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
#[cfg(windows)]
use std::os::windows::io::{AsRawHandle, BorrowedHandle, OwnedHandle};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tonic::Status;
use tty7_proto::v1::{
    Pane, PaneStart, ServerSettings, TerminalControl, TerminalEvent, TerminalExit, TerminalSize,
    TerminalSnapshot, terminal_event,
};

pub(crate) fn set_cwd(pane: &mut Pane, path: &str) {
    let windows = cfg!(windows);
    let cwd = tty7_common::path::wire_path(path, windows);
    if pane.cwd.as_deref() == Some(cwd.as_ref()) {
        return;
    }
    pane.display_cwd = Some(tty7_common::path::display_path(
        &cwd,
        std::env::home_dir().as_deref(),
        windows,
    ));
    pane.cwd = Some(cwd.into_owned());
    pane.git = None;
}

pub struct Terminal {
    pub id: String,
    pid: u32,
    master: Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>,
    #[cfg(unix)]
    killer: Mutex<Box<dyn ChildKiller + Send + Sync>>,
    #[cfg(windows)]
    process: OwnedHandle,
    input: mpsc::Sender<(Vec<u8>, oneshot::Sender<std::io::Result<()>>)>,
    pub live: Mutex<Live>,
    pub(crate) pane_update: tokio::sync::Mutex<()>,
    pub events: broadcast::Sender<TerminalEvent>,
    pub ended: watch::Sender<bool>,
}

pub struct Live {
    pub pane: Pane,
    pub size: TerminalSize,
    pub status: super::status::Status,
    pub screen: super::screen::Screen,
    viewers: Vec<(Viewer, TerminalSize)>,
    pub(crate) focused_viewers: HashSet<uuid::Uuid>,
    desktop_size: TerminalSize,
    pub generation: u64,
    pub closed: bool,
    pub managed_exit: bool,
}

#[derive(Clone)]
pub(crate) struct Viewer {
    pub id: uuid::Uuid,
    pub clipboard: bool,
    pub mobile_name: Option<String>,
}

#[derive(PartialEq)]
pub(crate) enum SizeAction {
    Prefer(Option<TerminalSize>),
    Claim(Option<TerminalSize>),
    Release,
    Close,
}

impl Terminal {
    pub async fn spawn(
        id: String,
        start: PaneStart,
        workspace: Option<String>,
        config: ServerSettings,
    ) -> Result<(Arc<Self>, mpsc::Receiver<TerminalEvent>), Status> {
        tokio::task::spawn_blocking(move || {
            let size = start.size.unwrap();
            let terminal = config.terminal.as_ref().unwrap();
            let mut shell = start
                .shell
                .unwrap_or_else(|| crate::shells::default_launch(&config));
            shell.is_default = false;
            let program = shell.program.as_ref().unwrap();
            let directory = crate::config::working_directory(start.cwd.as_deref(), &config)?;
            let mut command = CommandBuilder::new(program);
            command.args(&shell.args);
            let integration = super::shell_integration::setup(Some(program), &shell.args);
            if let Some(integration) = &integration {
                if integration.replaces_argv {
                    command = CommandBuilder::new(program);
                }
                command.args(&integration.args);
            }
            command.cwd(&directory);
            #[cfg(unix)]
            command.env("PWD", &directory);
            #[cfg(windows)]
            for (key, value) in super::windows_env::refreshed_pane_environment() {
                command.env(key, value);
            }
            command.env_remove("ARGV0");
            if let Some(integration) = &integration {
                for (key, value) in &integration.env {
                    command.env(key, value);
                }
            }
            for (key, value) in &config.env {
                if key == "ZDOTDIR"
                    && integration
                        .as_ref()
                        .is_some_and(|integration| integration.env.contains_key("ZDOTDIR"))
                {
                    command.env("TTY7_USER_ZDOTDIR", value);
                } else {
                    command.env(key, value);
                }
            }
            #[cfg(windows)]
            if !config
                .env
                .keys()
                .any(|key| key.eq_ignore_ascii_case("COLORFGBG"))
            {
                command.env(
                    "COLORFGBG",
                    if terminal.colors.as_ref().unwrap().dark {
                        "15;0"
                    } else {
                        "0;15"
                    },
                );
            }
            command.env("TERM", "xterm-256color");
            command.env("COLORTERM", "truecolor");
            command.env("TTY7", env!("CARGO_PKG_VERSION"));
            command.env("TERM_PROGRAM", "tty7");
            command.env("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION"));
            if !config.env.contains_key("FORCE_HYPERLINK") {
                command.env("FORCE_HYPERLINK", "1");
            }
            command.env("TTY7_PANE", &id);
            if let Some(workspace) = workspace {
                command.env("TTY7_WS", workspace);
            }
            #[cfg(windows)]
            allow_ctrl_c_in_children();
            let pair = native_pty_system()
                .openpty(pty_size(&size))
                .map_err(|error| Status::internal(error.to_string()))?;
            let mut child = pair
                .slave
                .spawn_command(command)
                .map_err(|error| Status::failed_precondition(error.to_string()))?;
            drop(pair.slave);
            let screen = super::screen::Screen::new(
                &size,
                terminal.max_scrollback_lines as usize,
                terminal.into(),
            )
            .map_err(|error| Status::internal(error.to_string()))?;
            let cleanup_dir = integration.and_then(|integration| integration.dir);
            let pid = child.process_id().unwrap();
            #[cfg(unix)]
            let killer = child.clone_killer();
            #[cfg(windows)]
            let process = unsafe { BorrowedHandle::borrow_raw(child.as_raw_handle().unwrap()) }
                .try_clone_to_owned()
                .map_err(|error| Status::internal(error.to_string()))?;
            let mut reader = pair
                .master
                .try_clone_reader()
                .map_err(|error| Status::internal(error.to_string()))?;
            let mut writer = pair
                .master
                .take_writer()
                .map_err(|error| Status::internal(error.to_string()))?;
            let master = Arc::new(Mutex::new(Some(pair.master)));
            let (input, mut writes) =
                mpsc::channel::<(Vec<u8>, oneshot::Sender<std::io::Result<()>>)>(32);
            std::thread::Builder::new()
                .name("tty7-pty-input".into())
                .spawn(move || {
                    while let Some((data, reply)) = writes.blocking_recv() {
                        let result = writer.write_all(&data).and_then(|()| writer.flush());
                        let failed = result.is_err();
                        let _ = reply.send(result);
                        if failed {
                            break;
                        }
                    }
                })
                .map_err(|error| Status::internal(error.to_string()))?;
            let (output, received) = mpsc::channel(32);
            #[cfg(windows)]
            let drained = {
                let (drained, reader_done) = oneshot::channel::<()>();
                let master = master.clone();
                let output = output.clone();
                tokio::spawn(async move {
                    let status = tokio::task::spawn_blocking(move || child.wait()).await;
                    tokio::task::spawn_blocking(move || {
                        let console = master.lock().unwrap().take();
                        drop(console);
                    });
                    let _ =
                        tokio::time::timeout(std::time::Duration::from_secs(2), reader_done).await;
                    let exit_code = status
                        .ok()
                        .and_then(Result::ok)
                        .map(|status| status.exit_code() as i32);
                    let _ = output
                        .send(TerminalEvent {
                            event: Some(terminal_event::Event::Exited(TerminalExit { exit_code })),
                        })
                        .await;
                });
                drained
            };
            std::thread::Builder::new()
                .name("tty7-pty-output".into())
                .spawn(move || {
                    let mut bytes = vec![0; 64 * 1024];
                    loop {
                        match reader.read(&mut bytes) {
                            Ok(0) => break,
                            Ok(count) => {
                                if output
                                    .blocking_send(TerminalEvent {
                                        event: Some(terminal_event::Event::Output(
                                            bytes[..count].to_vec(),
                                        )),
                                    })
                                    .is_err()
                                {
                                    #[cfg(unix)]
                                    let _ = child.kill();
                                    break;
                                }
                            }
                            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {
                                continue;
                            }
                            Err(_) => break,
                        }
                    }
                    drop(reader);
                    #[cfg(windows)]
                    let _ = drained.send(());
                    #[cfg(unix)]
                    {
                        let exit_code = child.wait().ok().map(|status| status.exit_code() as i32);
                        let _ = output.blocking_send(TerminalEvent {
                            event: Some(terminal_event::Event::Exited(TerminalExit { exit_code })),
                        });
                    }
                    if let Some(directory) = cleanup_dir {
                        let _ = std::fs::remove_dir_all(directory);
                    }
                })
                .map_err(|error| Status::internal(error.to_string()))?;
            let mut pane = Pane {
                id: Some(id.clone()),
                shell: Some(shell),
                ..Default::default()
            };
            set_cwd(&mut pane, &directory.to_string_lossy());
            Ok((
                Arc::new(Self {
                    id,
                    pid,
                    master,
                    input,
                    pane_update: tokio::sync::Mutex::new(()),
                    #[cfg(unix)]
                    killer: Mutex::new(killer),
                    #[cfg(windows)]
                    process,
                    live: Mutex::new(Live::new(pane, size, screen)),
                    events: broadcast::channel(1024).0,
                    ended: watch::channel(false).0,
                }),
                received,
            ))
        })
        .await
        .map_err(|error| Status::internal(error.to_string()))?
    }

    pub async fn write(&self, data: Vec<u8>) -> Result<(), Status> {
        let (reply, done) = oneshot::channel();
        self.input
            .send((data, reply))
            .await
            .map_err(|_| Status::failed_precondition("terminal exited"))?;
        done.await
            .map_err(|_| Status::failed_precondition("terminal exited"))?
            .map_err(|error| Status::internal(error.to_string()))
    }

    pub async fn paste(&self, data: &[u8]) -> Result<(), Status> {
        let bytes = {
            let mut live = self.live.lock().unwrap();
            live.screen
                .terminal
                .paste_text(tty7_ghostty::GHOSTTY_PASTE_SOURCE_CLIPBOARD, data, true)
                .map_err(|error| Status::internal(error.to_string()))?;
            let bytes = std::mem::take(&mut live.screen.effects.lock().unwrap().replies);
            bytes
        };
        if !bytes.is_empty() {
            self.write(bytes).await?;
        }
        Ok(())
    }

    pub(crate) async fn update_size(
        self: &Arc<Self>,
        viewer: &Viewer,
        action: SizeAction,
    ) -> Result<(), Status> {
        if let SizeAction::Prefer(Some(size)) | SizeAction::Claim(Some(size)) = action {
            validate_size(Some(size))?;
        }
        let terminal = self.clone();
        let viewer = viewer.clone();
        let replies = tokio::task::spawn_blocking(move || {
            let mut live = terminal.live.lock().unwrap();
            let previous_owner = live.size_owner();
            let index = live.viewers.iter().position(|(v, _)| v.id == viewer.id);
            match action {
                SizeAction::Prefer(size) => {
                    if viewer.mobile_name.is_some() && index.is_none() {
                        return Ok(Vec::new());
                    }
                    let size = size.unwrap_or(live.desktop_size);
                    if live.viewers.is_empty() || index == Some(0) {
                        terminal.resize(&mut live, size)?;
                    }
                    if let Some(index) = index {
                        live.viewers[index].1 = size;
                    } else {
                        live.viewers.push((viewer, size));
                    }
                }
                SizeAction::Claim(size) => {
                    let size = size.unwrap_or(live.desktop_size);
                    terminal.resize(&mut live, size)?;
                    live.viewers
                        .retain(|(v, _)| v.mobile_name.is_none() && v.id != viewer.id);
                    live.viewers.insert(0, (viewer, size));
                }
                SizeAction::Release | SizeAction::Close => {
                    let Some(index) = index else {
                        return Ok(Vec::new());
                    };
                    if index == 0 {
                        let size = live
                            .viewers
                            .get(1)
                            .map_or(live.desktop_size, |(_, size)| *size);
                        if let Err(error) = terminal.resize(&mut live, size) {
                            if action == SizeAction::Release {
                                return Err(error);
                            }
                            log::warn!("could not restore terminal size on disconnect: {error}");
                        }
                    }
                    if action == SizeAction::Close || viewer.mobile_name.is_some() {
                        live.viewers.remove(index);
                    } else if index == 0 {
                        live.viewers.rotate_left(1);
                    }
                }
            }
            if let Some((_, size)) = live.viewers.iter().find(|(v, _)| v.mobile_name.is_none()) {
                live.desktop_size = *size;
            }
            if live.size_owner() != previous_owner {
                live.screen.effects.lock().unwrap().clipboard =
                    live.viewers.first().is_some_and(|(v, _)| v.clipboard);
                let _ = terminal.events.send(TerminalEvent {
                    event: Some(terminal_event::Event::Control(Default::default())),
                });
            }
            let replies = std::mem::take(&mut live.screen.effects.lock().unwrap().replies);
            Ok::<_, Status>(replies)
        })
        .await
        .map_err(|error| Status::internal(error.to_string()))??;
        if !replies.is_empty() {
            self.write(replies).await?;
        }
        Ok(())
    }

    fn resize(&self, live: &mut Live, size: TerminalSize) -> Result<(), Status> {
        if live.size == size {
            return Ok(());
        }
        let width_changed = live.size.cols != size.cols;
        {
            let master = self.master.lock().unwrap();
            let pty = master
                .as_ref()
                .ok_or_else(|| Status::failed_precondition("terminal exited"))?;
            pty.resize(pty_size(&size))
                .map_err(|error| Status::internal(error.to_string()))?;
            if let Err(error) = live.screen.resize(&size) {
                let _ = pty.resize(pty_size(&live.size));
                let _ = live.screen.resize(&live.size);
                return Err(Status::internal(error.to_string()));
            }
        }
        live.size = size;
        let _ = self.events.send(TerminalEvent {
            event: Some(terminal_event::Event::Size(size)),
        });
        if width_changed {
            match live.snapshot() {
                Ok(snapshot) => {
                    let _ = self.events.send(TerminalEvent {
                        event: Some(terminal_event::Event::Snapshot(snapshot)),
                    });
                }
                Err(error) => log::warn!("could not snapshot resized terminal: {error}"),
            }
        }
        Ok(())
    }

    pub fn processes(&self) -> tty7_proto::v1::PaneProcesses {
        #[cfg(unix)]
        let foreground = self
            .master
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|master| master.process_group_leader());
        #[cfg(not(unix))]
        let foreground = None;
        super::process::snapshot(self.pid, foreground)
    }

    pub async fn kill(self: &Arc<Self>) -> Result<(), Status> {
        let terminal = self.clone();
        tokio::task::spawn_blocking(move || terminal.terminate_process())
            .await
            .map_err(|error| Status::internal(error.to_string()))?
            .map_err(|error| Status::internal(error.to_string()))
    }

    #[cfg(unix)]
    fn terminate_process(&self) -> std::io::Result<()> {
        let shell = self.pid as libc::pid_t;
        let foreground = self
            .master
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|master| master.process_group_leader());
        let signal_groups = |signal| unsafe {
            libc::killpg(shell, signal);
            if let Some(group) = foreground.filter(|&group| group > 0 && group != shell) {
                libc::killpg(group, signal);
            }
        };
        signal_groups(libc::SIGHUP);
        let result = self.killer.lock().unwrap().kill();
        signal_groups(libc::SIGKILL);
        match result {
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => Ok(()),
            other => other,
        }
    }

    #[cfg(windows)]
    fn terminate_process(&self) -> std::io::Result<()> {
        use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
        use windows_sys::Win32::System::Threading::{TerminateProcess, WaitForSingleObject};
        let handle = self.process.as_raw_handle();
        super::process::terminate_descendants(self.pid)?;
        if unsafe { TerminateProcess(handle, 1) } != 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if unsafe { WaitForSingleObject(handle, 0) } == WAIT_OBJECT_0 {
            Ok(())
        } else {
            Err(error)
        }
    }

    pub async fn wait_exit(&self) {
        let _ = self.ended.subscribe().wait_for(|ended| *ended).await;
    }
}

#[cfg(windows)]
fn allow_ctrl_c_in_children() {
    // SAFETY: A NULL handler routine is the documented spelling of "stop
    // ignoring Ctrl+C"; there is no handler list entry to keep alive.
    unsafe {
        windows_sys::Win32::System::Console::SetConsoleCtrlHandler(None, 0);
    }
}

#[cfg(all(test, windows))]
mod ctrl_c_tests {
    use std::io::{Read as _, Write as _};
    use std::os::windows::process::CommandExt as _;
    use std::process::Command;
    use std::time::{Duration, Instant};

    use portable_pty::{CommandBuilder, PtySize, native_pty_system};

    const RESULT_ENV: &str = "TTY7_CTRL_C_INHERITED_IGNORE_RESULT";
    const TEST_NAME: &str =
        "terminal::pane::ctrl_c_tests::a_pane_survives_an_inherited_ignore_ctrl_c";

    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    /// The reported bug (#451, #314): nothing in a tty7 pane could be
    /// interrupted, so `go run` and `npm install` ran on after Ctrl+C.
    ///
    /// The keystroke path was never at fault — the pane does write 0x03 into the
    /// pty, and conhost does turn it into a keypress. What never happened was
    /// the CTRL_C_EVENT, because the daemon carried Windows' "ignore Ctrl+C"
    /// process state and every ConPTY child inherits it.
    ///
    /// So the state has to be *inherited* here rather than switched on in
    /// place — that is the shape the daemon was in, and it is the only version a
    /// single `SetConsoleCtrlHandler(NULL, FALSE)` has to be able to undo. An
    /// intermediate process created exactly as the daemon used to be supplies
    /// it, and then runs both arms: a pane spawned without the fix must hang,
    /// and a pane spawned after it must not. Testing only the second arm would
    /// pass on its own on a machine whose runner never had the bit set.
    #[test]
    fn a_pane_survives_an_inherited_ignore_ctrl_c() {
        if let Some(result) = std::env::var_os(RESULT_ENV) {
            let unfixed = interruptible();
            super::allow_ctrl_c_in_children();
            let fixed = interruptible();
            std::fs::write(result, format!("{unfixed} {fixed}")).expect("write the arms' verdict");
            return;
        }

        let result =
            std::env::temp_dir().join(format!("tty7-pane-ctrl-c-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&result);
        let status = Command::new(std::env::current_exe().expect("locate the test executable"))
            .args(["--exact", TEST_NAME, "--nocapture"])
            .env(RESULT_ENV, &result)
            // Exactly how the daemon used to be created. CREATE_NEW_PROCESS_GROUP
            // is what leaves the inherited ignore behind.
            .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("run the arms in a process that inherits the ignore");
        assert!(status.success(), "the inner test process must finish");

        let verdict = std::fs::read_to_string(&result).unwrap_or_else(|_| "MISSING".into());
        let _ = std::fs::remove_file(&result);
        assert_eq!(
            verdict.trim(),
            "false true",
            "a pane spawned under an inherited ignore must be interruptible only after \
             allow_ctrl_c_in_children (got `{}`); `true true` means the ignore never took \
             hold and the test proves nothing, `false false` is the bug in #451 and #314",
            verdict.trim()
        );
    }

    /// Runs a shell in a pane the way `DaemonPane::spawn` does, interrupts a
    /// command that would otherwise never end, and reports whether the shell
    /// came back.
    ///
    /// The observable is the shell, not the interrupted command: after the ^C,
    /// `cmd` gets its prompt back and acts on the `exit` typed behind it. If the
    /// ^C is swallowed, `ping` still owns the console, the `exit` is never read,
    /// and the shell outlives the deadline. Nothing here reads a message, so it
    /// holds on a non-English Windows too.
    fn interruptible() -> bool {
        let pty = native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("open a pty the way a pane does");
        let mut child = pty
            .slave
            .spawn_command(CommandBuilder::new("cmd.exe"))
            .expect("spawn the shell");
        drop(pty.slave);

        // ConPTY stalls its client once the output pipe fills, so this has to
        // keep running whatever else happens. The byte count it keeps is how the
        // test paces itself instead of guessing at sleeps.
        let mut reader = pty.master.try_clone_reader().expect("clone the reader");
        let written = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = std::sync::Arc::clone(&written);
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                counter.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
            }
        });
        let bytes = || written.load(std::sync::atomic::Ordering::Relaxed);
        // Waits for `rounds` separate batches of output. Two of them means the
        // running command is producing its own lines on its own schedule, which
        // is the only reliable sign that it — not the shell — holds the console.
        // Interrupting before that reaches nobody, and would look like this bug
        // on a slow machine for a reason that has nothing to do with the fix.
        let settle = |rounds: usize| {
            let give_up = Instant::now() + Duration::from_secs(20);
            for _ in 0..rounds {
                let before = bytes();
                while bytes() == before && Instant::now() < give_up {
                    std::thread::sleep(Duration::from_millis(50));
                }
                std::thread::sleep(Duration::from_millis(300));
            }
        };

        let mut writer = pty.master.take_writer().expect("take the writer");
        let mut type_in = |keys: &[u8]| {
            writer.write_all(keys).expect("write to the pty");
            writer.flush().expect("flush the pty");
        };
        settle(1); // the shell's banner and first prompt
        // Runs until interrupted, and holds the console while it does.
        type_in(b"ping -t 127.0.0.1\r");
        settle(3); // the echoed line, then replies on ping's own clock
        type_in(&[0x03]);
        std::thread::sleep(Duration::from_millis(500));
        type_in(b"exit\r");

        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            match child.try_wait().expect("poll the shell") {
                Some(_) => return true,
                None if Instant::now() >= deadline => {
                    // Killing the shell leaves the `ping` it never interrupted
                    // running forever, so take the subtree with it. Read the
                    // subtree while the shell is still alive: once it is gone
                    // its pid can be handed to somebody else, and a snapshot
                    // taken after that names a stranger's children.
                    if let Some(pid) = child.process_id() {
                        let _ = crate::terminal::process::terminate_descendants(pid);
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
                None => std::thread::sleep(Duration::from_millis(100)),
            }
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        if !self.live.get_mut().unwrap().closed {
            let _ = self.terminate_process();
        }
    }
}

impl Live {
    pub(super) fn new(pane: Pane, size: TerminalSize, screen: super::screen::Screen) -> Self {
        Self {
            pane,
            desktop_size: size,
            size,
            status: super::status::Status::default(),
            screen,
            viewers: Vec::new(),
            focused_viewers: HashSet::new(),
            generation: 0,
            closed: false,
            managed_exit: false,
        }
    }

    pub(crate) fn size_owner(&self) -> Option<uuid::Uuid> {
        self.viewers.first().map(|(v, _)| v.id)
    }

    pub(crate) fn control(&self, viewer_id: uuid::Uuid) -> TerminalControl {
        TerminalControl {
            owns_size: self.size_owner() == Some(viewer_id),
            mobile_name: self
                .viewers
                .first()
                .and_then(|(v, _)| v.mobile_name.clone()),
        }
    }

    pub fn snapshot(&mut self) -> Result<TerminalSnapshot, Status> {
        self.generation += 1;
        let data = self
            .screen
            .terminal
            .snapshot()
            .map_err(|error| Status::internal(error.to_string()))?;
        Ok(TerminalSnapshot {
            data: data.as_ref().to_vec(),
            generation: self.generation,
            records: 0,
        })
    }

    pub fn restore(&mut self, data: Vec<u8>) -> Result<(), Status> {
        if data.is_empty() {
            return Ok(());
        }
        let mut history = 0usize;
        unsafe {
            self.screen.terminal.get(
                tty7_ghostty::GHOSTTY_TERMINAL_DATA_SCROLLBACK_MAX_LINES,
                (&mut history as *mut usize).cast(),
            )
        }
        .map_err(|error| Status::internal(error.to_string()))?;
        self.screen =
            super::screen::Screen::restore(data, &self.size, history, self.screen.appearance)
                .map_err(|error| Status::internal(error.to_string()))?;
        // CSI 22 J moves the primary screen into scrollback without its trailing blank rows.
        self.screen
            .terminal
            .write(b"\x1b[?1049l\x1b[!p\x1b[?9;1000;1002;1003l\x1b[22J\x1b[H");
        self.screen.effects.lock().unwrap().replies.clear();
        Ok(())
    }
}

pub fn validate_size(size: Option<TerminalSize>) -> Result<TerminalSize, Status> {
    let size = size.ok_or_else(|| Status::invalid_argument("terminal size is required"))?;
    if !size
        .cols
        .is_some_and(|value| (1..=u16::MAX as u32).contains(&value))
        || !size
            .rows
            .is_some_and(|value| (1..=u16::MAX as u32).contains(&value))
        || size.cell_w > u16::MAX as u32
        || size.cell_h > u16::MAX as u32
    {
        return Err(Status::invalid_argument("invalid terminal size"));
    }
    Ok(size)
}

fn pty_size(size: &TerminalSize) -> PtySize {
    PtySize {
        rows: size.rows.unwrap() as u16,
        cols: size.cols.unwrap() as u16,
        pixel_width: (size.cols.unwrap() * size.cell_w).min(u16::MAX as u32) as u16,
        pixel_height: (size.rows.unwrap() * size.cell_h).min(u16::MAX as u32) as u16,
    }
}
