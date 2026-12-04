use std::collections::VecDeque;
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
    Pane, PaneStart, PromptState, ServerConfig, ShellLaunch, TerminalEvent, TerminalExit,
    TerminalLeaseState, TerminalReplayEvent, TerminalSize, TerminalSnapshot, terminal_event,
    terminal_replay_event,
};

use super::osc::Osc;

pub struct Terminal {
    pub id: String,
    pub pid: u32,
    pub integration_dir: Option<std::path::PathBuf>,
    master: Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>,
    #[cfg(unix)]
    killer: Mutex<Box<dyn ChildKiller + Send + Sync>>,
    #[cfg(windows)]
    process: OwnedHandle,
    input: mpsc::Sender<(Vec<u8>, oneshot::Sender<std::io::Result<()>>)>,
    pub live: Mutex<Live>,
    pub events: broadcast::Sender<TerminalEvent>,
    pub ended: watch::Sender<bool>,
}

pub struct Live {
    pub pane: Pane,
    pub size: TerminalSize,
    pub osc: Osc,
    pub modes: tty7_common::term_modes::TerminalModes,
    pub graphics: super::kitty_graphics::GraphicsSniffer,
    pub clipboard: crate::terminal::clipboard::ClipboardSniffer,
    pub allow_clipboard: bool,
    pub controller: Option<uuid::Uuid>,
    pub lease: Option<(uuid::Uuid, String, TerminalSize)>,
    pub closed: bool,
    pub managed_exit: bool,
    replay: VecDeque<TerminalReplayEvent>,
    replay_bytes: usize,
    head_size: TerminalSize,
    head_modes: tty7_common::term_modes::TerminalModes,
}

impl Terminal {
    pub async fn spawn(
        id: String,
        start: PaneStart,
        workspace: Option<String>,
        config: ServerConfig,
        directory: std::path::PathBuf,
        _dark: bool,
    ) -> Result<(Arc<Self>, mpsc::Receiver<TerminalEvent>), Status> {
        tokio::task::spawn_blocking(move || {
            let size = start.size.unwrap();
            let shell = match start.shell {
                Some(shell) => shell,
                None => match &config.shell {
                    Some(shell) => ShellLaunch {
                        program: shell.program.clone(),
                        args: shell.args.clone(),
                        args_are_tty7_defaults: false,
                    },
                    None => {
                        #[cfg(windows)]
                        let program = crate::shells::windows_default_shell().to_owned();
                        #[cfg(not(windows))]
                        let program = crate::shells::login_shell();
                        ShellLaunch {
                            program: Some(program),
                            args: Vec::new(),
                            args_are_tty7_defaults: true,
                        }
                    }
                },
            };
            let program = shell.program.as_ref().unwrap();
            let remote = if program.rsplit(['/', '\\']).next().is_some_and(|program| {
                program.eq_ignore_ascii_case("wsl.exe") || program.eq_ignore_ascii_case("wsl")
            }) {
                Some(tty7_proto::v1::RemoteSession {
                    kind: Some(tty7_proto::v1::RemoteKind::Wsl as i32),
                    argv: shell.args.clone(),
                    target: Some(
                        super::shell_integration::wsl_distro(&shell.args)
                            .or_else(crate::shells::default_wsl_distro)
                            .unwrap_or_default(),
                    ),
                })
            } else {
                None
            };
            let mut command = CommandBuilder::new(program);
            command.args(&shell.args);
            let integration = super::shell_integration::setup(
                Some(program),
                &shell.args,
                !shell.args_are_tty7_defaults && !shell.args.is_empty(),
            );
            if let Some(integration) = &integration {
                if integration.replaces_argv {
                    command = CommandBuilder::new(program);
                }
                command.args(&integration.args);
            }
            command.cwd(&directory);
            #[cfg(windows)]
            for (key, value) in super::windows_env::refreshed_pane_environment(&config.env) {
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
                command.env("COLORFGBG", if _dark { "15;0" } else { "0;15" });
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
            #[cfg(unix)]
            command.env("PWD", &directory);
            #[cfg(windows)]
            allow_ctrl_c_in_children();
            let pair = native_pty_system()
                .openpty(pty_size(&size))
                .map_err(|error| Status::internal(error.to_string()))?;
            let child = pair
                .slave
                .spawn_command(command)
                .map_err(|error| Status::failed_precondition(error.to_string()))?;
            drop(pair.slave);
            Self::over_pty(
                pair.master,
                child,
                Pane {
                    id: Some(id),
                    cwd: Some(directory.to_string_lossy().into_owned()),
                    shell: Some(shell),
                    remote,
                    ..Default::default()
                },
                size,
                integration.and_then(|integration| integration.dir),
            )
        })
        .await
        .map_err(|error| Status::internal(error.to_string()))?
    }

    pub(crate) fn over_pty(
        master: Box<dyn MasterPty + Send>,
        mut child: Box<dyn portable_pty::Child + Send + Sync>,
        pane: Pane,
        size: TerminalSize,
        integration_dir: Option<std::path::PathBuf>,
    ) -> Result<(Arc<Self>, mpsc::Receiver<TerminalEvent>), Status> {
        let cleanup_dir = integration_dir.clone();
        let pid = child.process_id().unwrap();
        #[cfg(unix)]
        let killer = child.clone_killer();
        #[cfg(windows)]
        let process = unsafe { BorrowedHandle::borrow_raw(child.as_raw_handle().unwrap()) }
            .try_clone_to_owned()
            .map_err(|error| Status::internal(error.to_string()))?;
        let mut reader = master
            .try_clone_reader()
            .map_err(|error| Status::internal(error.to_string()))?;
        let mut writer = master
            .take_writer()
            .map_err(|error| Status::internal(error.to_string()))?;
        let master = Arc::new(Mutex::new(Some(master)));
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
                // 后代进程可能一直占着输出管道。给读取线程留出发送末尾输出的时间。
                let _ = tokio::time::timeout(std::time::Duration::from_secs(2), reader_done).await;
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
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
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
        let replay = VecDeque::from([TerminalReplayEvent {
            event: Some(terminal_replay_event::Event::Size(size.clone())),
        }]);
        Ok((
            Arc::new(Self {
                id: pane.id.clone().unwrap(),
                pid,
                integration_dir,
                master,
                input,
                #[cfg(unix)]
                killer: Mutex::new(killer),
                #[cfg(windows)]
                process,
                live: Mutex::new(Live {
                    pane,
                    head_size: size.clone(),
                    head_modes: Default::default(),
                    size,
                    osc: Osc::default(),
                    modes: Default::default(),
                    graphics: super::kitty_graphics::GraphicsSniffer::new_local(true),
                    clipboard: Default::default(),
                    allow_clipboard: false,
                    controller: None,
                    lease: None,
                    closed: false,
                    managed_exit: false,
                    replay,
                    replay_bytes: 0,
                }),
                events: broadcast::channel(1024).0,
                ended: watch::channel(false).0,
            }),
            received,
        ))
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

    pub async fn resize(self: &Arc<Self>, size: TerminalSize) -> Result<(), Status> {
        let terminal = self.clone();
        tokio::task::spawn_blocking(move || {
            terminal
                .master
                .lock()
                .unwrap()
                .as_ref()
                .ok_or_else(|| Status::failed_precondition("terminal exited"))?
                .resize(pty_size(&size))
                .map_err(|error| Status::internal(error.to_string()))?;
            let mut live = terminal.live.lock().unwrap();
            live.size = size.clone();
            let event = TerminalEvent {
                event: Some(terminal_event::Event::Size(size)),
            };
            live.record(&event);
            let _ = terminal.events.send(event);
            Ok(())
        })
        .await
        .map_err(|error| Status::internal(error.to_string()))?
    }

    #[cfg(unix)]
    pub fn master_fd(&self) -> std::os::fd::RawFd {
        self.master
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .as_raw_fd()
            .unwrap()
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

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn foreground_argv(&self) -> Option<Vec<String>> {
        let pid = self
            .master
            .lock()
            .unwrap()
            .as_ref()?
            .process_group_leader()?;
        super::process::foreground_argv(pid)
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

    pub fn snapshot(
        &self,
    ) -> (
        TerminalSnapshot,
        broadcast::Receiver<TerminalEvent>,
        TerminalSize,
        PromptState,
    ) {
        let live = self.live.lock().unwrap();
        let mut events = vec![TerminalReplayEvent {
            event: Some(terminal_replay_event::Event::Size(live.head_size.clone())),
        }];
        if let Some(data) = live.head_modes.restore_bytes() {
            events.push(TerminalReplayEvent {
                event: Some(terminal_replay_event::Event::Output(data)),
            });
        }
        events.extend(live.replay.iter().cloned());
        (
            TerminalSnapshot { events },
            self.events.subscribe(),
            live.size.clone(),
            live.osc.prompt.clone(),
        )
    }

    pub fn lease_state(&self) -> TerminalEvent {
        TerminalEvent {
            event: Some(terminal_event::Event::Lease(TerminalLeaseState {
                holder: self
                    .live
                    .lock()
                    .unwrap()
                    .lease
                    .as_ref()
                    .map(|(_, name, _)| name.clone()),
            })),
        }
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
    pub fn restore(&mut self, snapshot: TerminalSnapshot) {
        self.replay = snapshot.events.into();
        self.replay_bytes = self
            .replay
            .iter()
            .map(|event| match event.event.as_ref().unwrap() {
                terminal_replay_event::Event::Output(data) => data.len(),
                terminal_replay_event::Event::Image(image) => image.data.len(),
                _ => 0,
            })
            .sum();
        for event in &self.replay {
            if let Some(terminal_replay_event::Event::Output(bytes)) = &event.event {
                self.modes.feed(bytes);
            }
        }
        if self.replay_bytes > 0 {
            // 新 PTY 从屏幕原点开始；先将恢复的屏幕滚入历史，避免绝对光标定位覆盖旧输出。
            let rows = self.size.rows.unwrap() as usize;
            let mut bytes = format!("\x1b[?1049l\x1b[!p\x1b[r\x1b[{rows};1H").into_bytes();
            bytes.extend(std::iter::repeat_n(b'\n', rows));
            bytes.extend_from_slice(b"\x1b[H");
            self.modes.feed(&bytes);
            self.record(&TerminalEvent {
                event: Some(terminal_event::Event::Output(bytes)),
            });
        }
        self.modes.take_queries();
    }

    pub fn record(&mut self, event: &TerminalEvent) {
        let event = match event.event.as_ref().unwrap() {
            terminal_event::Event::Size(size) => terminal_replay_event::Event::Size(size.clone()),
            terminal_event::Event::Output(data) => {
                self.replay_bytes += data.len();
                terminal_replay_event::Event::Output(data.clone())
            }
            terminal_event::Event::ShellMark(mark) => {
                terminal_replay_event::Event::ShellMark(*mark)
            }
            terminal_event::Event::Image(image) => {
                self.replay_bytes += image.data.len();
                terminal_replay_event::Event::Image(image.clone())
            }
            terminal_event::Event::DeleteImage(selector) => {
                terminal_replay_event::Event::DeleteImage(selector.clone())
            }
            _ => return,
        };
        self.replay
            .push_back(TerminalReplayEvent { event: Some(event) });
        while self.replay_bytes > 8 * 1024 * 1024 {
            match self.replay.pop_front().unwrap().event.unwrap() {
                terminal_replay_event::Event::Output(data) => {
                    self.replay_bytes -= data.len();
                    self.head_modes.feed(&data);
                    self.head_modes.take_queries();
                }
                terminal_replay_event::Event::Size(size) => self.head_size = size,
                terminal_replay_event::Event::Image(image) => self.replay_bytes -= image.data.len(),
                _ => {}
            }
        }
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
