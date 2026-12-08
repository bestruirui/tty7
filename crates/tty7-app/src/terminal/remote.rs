use std::borrow::Cow;
use std::collections::VecDeque;
use std::io::{Cursor, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use super::size::TermSize;
use crate::core::ssh::SshSpec;
use parking_lot::Mutex as TerminalMutex;
use tty7_client::v1::{self as rpc, terminal_event, terminal_input};
use tty7_ghostty::*;

pub enum Event {
    Wakeup,
    Title(String),
    Bell,
    Exit,
}

struct OutputCallbacks(
    smol::channel::Sender<Event>,
    Arc<TerminalMutex<RenderState>>,
);
impl Callbacks for OutputCallbacks {
    fn bell(&mut self) {
        let _ = self.0.try_send(Event::Bell);
    }
    unsafe fn render_hold(&mut self, terminal: GhosttyTerminal, held: bool) {
        if let Err(error) = unsafe { self.1.lock().hold(terminal, held) } {
            log::warn!("terminal render hold: {error}");
        }
    }
}

struct SnapshotInput(Arc<Mutex<Cursor<Vec<u8>>>>);
impl Read for SnapshotInput {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().read(bytes)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PaneWorkspace {
    pub workspace: crate::core::session::WorkspaceId,
    pub target: crate::core::session::RemoteTarget,
    pub spec: Option<Box<SshSpec>>,
    /// The name the workspace answers to — its own label, or its machine's
    /// when it has none. A pane keeps answering to this name when its link
    /// dies (#438 gave SSH panes their host here; without this, a workspace
    /// pane fell back to the bare app name and the tab read "tty7 —
    /// disconnected").
    pub label: Option<String>,
}

impl PaneWorkspace {
    pub fn ssh_spec(&self) -> anyhow::Result<&SshSpec> {
        match self.spec.as_deref() {
            Some(spec) => Ok(spec),
            None => {
                // Deliberately not the target: a `Profile` spells itself as
                // its config UUID in `Display` and in `Debug` alike, and a
                // deleted profile is exactly what empties `spec` here. This
                // sentence is not only logged — `land_pane` hands it to the
                // pending pane, which prints the reason verbatim under
                // "could not reach {machine}", so the UUID reached the screen
                // (#485). The workspace's own name is what every other
                // surface calls this thing.
                return Err(match self.label.as_deref() {
                    Some(label) => anyhow::anyhow!(
                        "{label} has no SSH connection details, so its panes cannot be routed"
                    ),
                    None => anyhow::anyhow!(
                        "this workspace has no SSH connection details, so its panes \
                         cannot be routed"
                    ),
                });
            }
        }
    }
}

#[derive(Clone, Debug, Default)]
pub enum PaneRoute {
    #[default]
    Local,
    Remote {
        spec: Box<SshSpec>,
    },
    Unroutable(String),
}

impl PaneRoute {
    pub fn for_workspace(workspace: Option<&PaneWorkspace>) -> PaneRoute {
        match workspace {
            None => PaneRoute::Local,
            Some(ws) => match ws.ssh_spec() {
                Ok(spec) => PaneRoute::Remote {
                    spec: Box::new(spec.clone()),
                },
                Err(e) => PaneRoute::Unroutable(e.to_string()),
            },
        }
    }

    pub fn spec(&self) -> Option<&SshSpec> {
        match self {
            PaneRoute::Remote { spec, .. } => Some(spec),
            PaneRoute::Local | PaneRoute::Unroutable(_) => None,
        }
    }

    pub(crate) async fn client(&self) -> anyhow::Result<tty7_client::Client> {
        Ok(match self {
            Self::Local => tty7_client::Client::local().await?,
            Self::Remote { spec, .. } => crate::core::remote::route::existing(spec)?,
            Self::Unroutable(reason) => anyhow::bail!("{reason}"),
        })
    }
}

pub struct RemoteTerminal {
    pub term: Arc<TerminalMutex<Terminal>>,
    pub(super) render_state: Arc<TerminalMutex<RenderState>>,
    pub(super) animation_clock: std::time::Instant,
    pub events: smol::channel::Receiver<Event>,
    pub exited: bool,
    size: TermSize,
    cell: (u16, u16),
    pane: Arc<Mutex<rpc::Pane>>,
    prompt: Arc<Mutex<rpc::PromptState>>,
    commands: Arc<Mutex<Vec<rpc::CommandResult>>>,
    notes: Arc<Mutex<Vec<rpc::TerminalNotification>>>,
    clipboard: Arc<Mutex<VecDeque<rpc::ClipboardWrite>>>,
    control: Arc<Mutex<rpc::TerminalControl>>,
    input: tokio::sync::mpsc::UnboundedSender<rpc::TerminalInput>,
    task: tokio::task::JoinHandle<()>,
    closed: Arc<AtomicBool>,
    child_exited: Arc<AtomicBool>,
    notifier: smol::channel::Sender<Event>,
    initial_agent: Mutex<bool>,
    reattached: bool,
    pub(super) generation: Arc<std::sync::atomic::AtomicU64>,
    history_pending: Arc<AtomicBool>,
    history_finished: Arc<AtomicBool>,
}

impl RemoteTerminal {
    #[cfg(test)]
    pub(crate) fn quiet(
        id: uuid::Uuid,
    ) -> (
        Self,
        tokio::sync::mpsc::UnboundedReceiver<rpc::TerminalInput>,
    ) {
        let (notifier, events) = smol::channel::unbounded();
        let (input, receiver) = tokio::sync::mpsc::unbounded_channel();
        let mut terminal = Terminal::new(80, 24).unwrap();
        terminal.write(b"\x1b[2 q");
        (
            Self {
                term: Arc::new(TerminalMutex::new(terminal)),
                render_state: Arc::new(TerminalMutex::new(RenderState::new().unwrap())),
                animation_clock: std::time::Instant::now(),
                events,
                exited: false,
                size: TermSize::new(80, 24),
                cell: (8, 16),
                pane: Arc::new(Mutex::new(rpc::Pane {
                    id: Some(id.to_string()),
                    ..Default::default()
                })),
                prompt: Default::default(),
                commands: Default::default(),
                notes: Default::default(),
                clipboard: Default::default(),
                control: Default::default(),
                input,
                task: crate::core::server::runtime().spawn(std::future::pending()),
                closed: Default::default(),
                child_exited: Default::default(),
                notifier,
                initial_agent: Mutex::new(false),
                reattached: false,
                generation: Default::default(),
                history_pending: Default::default(),
                history_finished: Default::default(),
            },
            receiver,
        )
    }
    pub async fn attach_on(
        mut client: tty7_client::Client,
        route: &PaneRoute,
        size: TermSize,
        pane: rpc::Pane,
    ) -> anyhow::Result<Self> {
        let session = tty7_client::terminal::Session::open(
            &mut client,
            rpc::TerminalOpen {
                target: Some(rpc::terminal_open::Target::PaneId(pane.id.clone().unwrap())),
                mode: Some(rpc::TerminalMode::Control as i32),
                allow_remote_clipboard_write: route
                    .spec()
                    .is_none_or(|spec| spec.remote_clipboard_write),
                size: Some(rpc::TerminalSize {
                    cols: Some(size.cols as u32),
                    rows: Some(size.rows as u32),
                    cell_w: 8,
                    cell_h: 16,
                }),
                resumed: true,
            },
        )
        .await?;
        Self::from_session(session, size, pane)
    }

    pub(crate) fn from_session(
        session: tty7_client::terminal::Session,
        size: TermSize,
        pane: rpc::Pane,
    ) -> anyhow::Result<Self> {
        let reattached = session.created.is_none();
        let (notifier, events) = smol::channel::unbounded();
        let source = Arc::new(Mutex::new(Cursor::new(session.snapshot.data)));
        let mut terminal = SnapshotDecoder::new(SnapshotInput(source.clone()))?.ready()?;
        for _ in 0..session.snapshot.records {
            terminal.decode_next()?;
        }
        let render_state = Arc::new(TerminalMutex::new(RenderState::new()?));
        unsafe {
            render_state.lock().hold(
                terminal.as_raw(),
                terminal.mode(GHOSTTY_MODE_SYNCHRONIZED_OUTPUT)?,
            )?;
        }
        terminal.set_callbacks(OutputCallbacks(notifier.clone(), render_state.clone()))?;
        let term = Arc::new(TerminalMutex::new(terminal));
        let prompt = Arc::new(Mutex::new(rpc::PromptState::default()));
        let commands = Arc::new(Mutex::new(Vec::new()));
        let notes = Arc::new(Mutex::new(Vec::new()));
        let clipboard = Arc::new(Mutex::new(VecDeque::new()));
        let control = Arc::new(Mutex::new(rpc::TerminalControl::default()));
        let closed = Arc::new(AtomicBool::new(false));
        let child_exited = Arc::new(AtomicBool::new(false));
        let generation = Arc::new(std::sync::atomic::AtomicU64::new(
            session.snapshot.generation,
        ));
        let history_pending = Arc::new(AtomicBool::new(false));
        let history_finished = Arc::new(AtomicBool::new(false));
        let (input, mut outgoing) = tokio::sync::mpsc::unbounded_channel::<rpc::TerminalInput>();
        let task = {
            let render_state = render_state.clone();
            let (
                term,
                prompt,
                commands,
                notes,
                clipboard,
                control,
                closed,
                child_exited,
                notifier,
                generation,
                history_pending,
                history_finished,
            ) = (
                term.clone(),
                prompt.clone(),
                commands.clone(),
                notes.clone(),
                clipboard.clone(),
                control.clone(),
                closed.clone(),
                child_exited.clone(),
                notifier.clone(),
                generation.clone(),
                history_pending.clone(),
                history_finished.clone(),
            );
            tokio::spawn(async move {
                let mut incoming = session.events;
                loop {
                    let hold_remaining = render_state.lock().hold_remaining();
                    let event = tokio::select! {
                        _ = async {
                            match hold_remaining {
                                Some(delay) => tokio::time::sleep(delay).await,
                                None => std::future::pending::<()>().await,
                            }
                        } => {
                            let mut terminal = term.lock();
                            if let Err(error) = render_state.lock().update(&mut terminal) {
                                log::warn!("terminal render hold: {error}");
                            }
                            let _ = notifier.try_send(Event::Wakeup);
                            continue;
                        }
                        input = outgoing.recv() => {
                            let Some(input) = input else { break };
                            if session.input.send(input).await.is_err() { break; }
                            continue;
                        }
                        event = incoming.message() => match event {
                            Ok(Some(event)) => event,
                            Ok(None) => break,
                            Err(error) => { log::warn!("terminal connection ended: {error}"); break; }
                        }
                    };
                    let result = (|| -> Result<(), Error> {
                        match event.event.unwrap() {
                            terminal_event::Event::Snapshot(snapshot) => {
                                *source.lock().unwrap() = Cursor::new(snapshot.data);
                                let mut restored =
                                    SnapshotDecoder::new(SnapshotInput(source.clone()))?.ready()?;
                                for _ in 0..snapshot.records {
                                    restored.decode_next()?;
                                }
                                restored.set_callbacks(OutputCallbacks(
                                    notifier.clone(),
                                    render_state.clone(),
                                ))?;
                                let mut terminal = term.lock();
                                let mut state = render_state.lock();
                                let held = restored.mode(GHOSTTY_MODE_SYNCHRONIZED_OUTPUT)?;
                                if !held || state.hold_remaining().is_none() {
                                    *state = RenderState::new()?;
                                    unsafe {
                                        state.hold(restored.as_raw(), held)?;
                                    }
                                }
                                *terminal = restored;
                                generation.store(snapshot.generation, Ordering::Release);
                                history_pending.store(false, Ordering::Release);
                                history_finished.store(false, Ordering::Release);
                            }
                            terminal_event::Event::History(part) => {
                                if part.generation != generation.load(Ordering::Acquire) {
                                    return Ok(());
                                }
                                source.lock().unwrap().get_mut().extend(part.data);
                                let mut terminal = term.lock();
                                for _ in 0..part.records.max(1) {
                                    if !terminal.decode_next()? {
                                        history_finished.store(true, Ordering::Release);
                                        break;
                                    }
                                }
                                history_pending.store(false, Ordering::Release);
                            }
                            terminal_event::Event::Output(bytes) => term.lock().write(&bytes),
                            terminal_event::Event::Size(size) => term.lock().resize(
                                size.cols.unwrap() as u16,
                                size.rows.unwrap() as u16,
                                size.cell_w,
                                size.cell_h,
                            )?,
                            terminal_event::Event::Prompt(value) => *prompt.lock().unwrap() = value,
                            terminal_event::Event::CommandFinished(value) => {
                                commands.lock().unwrap().push(value)
                            }
                            terminal_event::Event::Notification(value) => {
                                notes.lock().unwrap().push(value)
                            }
                            terminal_event::Event::ClipboardWrite(value) => {
                                clipboard.lock().unwrap().push_back(value)
                            }
                            terminal_event::Event::Control(value) => {
                                let mut control = control.lock().unwrap();
                                if !value.session.is_empty() {
                                    control.session = value.session;
                                }
                                control.leader = value.leader;
                            }
                            terminal_event::Event::Exited(_) => {
                                child_exited.store(true, Ordering::Release)
                            }
                            terminal_event::Event::Error(error) => {
                                log::warn!("terminal operation failed: {}", error.message)
                            }
                            terminal_event::Event::ShellMark(_)
                            | terminal_event::Event::Created(_) => {}
                        }
                        Ok(())
                    })();
                    if let Err(error) = result {
                        log::warn!("terminal decode failed: {error}");
                        break;
                    }
                    let _ = notifier.try_send(Event::Wakeup);
                    if child_exited.load(Ordering::Acquire) {
                        break;
                    }
                }
                {
                    let mut terminal = term.lock();
                    if let Err(error) = render_state.lock().release_hold(&mut terminal) {
                        log::warn!("terminal render hold: {error}");
                    }
                }
                closed.store(true, Ordering::Release);
                let _ = notifier.try_send(Event::Exit);
            })
        };
        Ok(Self {
            term,
            render_state,
            animation_clock: std::time::Instant::now(),
            events,
            exited: false,
            size,
            cell: (8, 16),
            pane: Arc::new(Mutex::new(pane)),
            prompt,
            commands,
            notes,
            clipboard,
            control,
            input,
            task,
            closed,
            child_exited,
            notifier,
            initial_agent: Mutex::new(true),
            reattached,
            generation,
            history_pending,
            history_finished,
        })
    }

    pub fn update_pane(&self, pane: &rpc::Pane) {
        *self.pane.lock().unwrap() = pane.clone();
        let _ = self.notifier.try_send(Event::Title(
            pane.terminal_title.clone().unwrap_or_default(),
        ));
        let _ = self.notifier.try_send(Event::Wakeup);
    }
    pub fn detach_link(&mut self) {
        self.task.abort();
        let mut terminal = self.term.lock();
        if let Err(error) = self.render_state.lock().release_hold(&mut terminal) {
            log::warn!("terminal render hold: {error}");
        }
        self.exited = true;
    }
    pub fn poll_exited(&mut self) {
        self.exited = self.closed.load(Ordering::Acquire);
    }
    pub fn child_exited(&self) -> bool {
        self.child_exited.load(Ordering::Acquire)
    }
    pub fn reattached(&self) -> bool {
        self.reattached
    }
    pub fn write<B: Into<Cow<'static, [u8]>>>(&self, bytes: B) {
        let _ = self.input.send(rpc::TerminalInput {
            payload: Some(terminal_input::Payload::Input(bytes.into().into_owned())),
        });
    }
    pub fn focus(&self, focused: bool) {
        let _ = self.input.send(rpc::TerminalInput {
            payload: Some(terminal_input::Payload::Focus(focused)),
        });
    }
    pub fn paste(&self, data: Vec<u8>) {
        let _ = self.input.send(rpc::TerminalInput {
            payload: Some(terminal_input::Payload::Paste(data)),
        });
    }
    pub fn load_history(&self) {
        if self.history_finished.load(Ordering::Acquire)
            || self.history_pending.swap(true, Ordering::AcqRel)
        {
            return;
        }
        let _ = self.input.send(rpc::TerminalInput {
            payload: Some(terminal_input::Payload::History(
                self.generation.load(Ordering::Acquire),
            )),
        });
    }
    pub fn resize(&mut self, size: TermSize, cell_w: u16, cell_h: u16) {
        if self.size == size && self.cell == (cell_w, cell_h) {
            return;
        }
        self.size = size;
        self.cell = (cell_w, cell_h);
        let _ = self.input.send(rpc::TerminalInput {
            payload: Some(terminal_input::Payload::PreferredSize(rpc::TerminalSize {
                cols: Some(size.cols as u32),
                rows: Some(size.rows as u32),
                cell_w: cell_w as u32,
                cell_h: cell_h as u32,
            })),
        });
    }
    pub fn size(&self) -> TermSize {
        let (cols, rows) = self.term.lock().size().unwrap();
        TermSize::new(cols as usize, rows as usize)
    }
    pub fn title(&self) -> Option<String> {
        self.pane.lock().unwrap().terminal_title.clone()
    }
    pub fn shell(&self) -> Option<rpc::ShellInfo> {
        self.pane.lock().unwrap().shell.clone()
    }
    pub fn cwd(&self) -> Option<String> {
        self.pane.lock().unwrap().cwd.clone()
    }
    pub fn display_cwd(&self) -> Option<String> {
        self.pane.lock().unwrap().display_cwd.clone()
    }
    pub fn foreground_agent(&self) -> Option<rpc::AgentKind> {
        self.pane
            .lock()
            .unwrap()
            .agent
            .as_ref()
            .and_then(|agent| agent.kind)
            .map(|kind| kind.try_into().unwrap())
    }
    pub fn agent_session(&self) -> Option<rpc::AgentState> {
        self.pane.lock().unwrap().agent.clone()
    }
    pub fn take_replayed_agent_status(&self) -> Option<Option<rpc::AgentStatus>> {
        if std::mem::replace(&mut *self.initial_agent.lock().unwrap(), false) {
            Some(
                self.agent_session()
                    .map(|agent| agent.status.unwrap().try_into().unwrap()),
            )
        } else {
            None
        }
    }
    pub fn at_prompt(&self) -> bool {
        self.prompt.lock().unwrap().at_prompt
    }
    pub fn busy(&self) -> Option<bool> {
        self.pane.lock().unwrap().busy
    }
    pub fn take_command_finished(&self) -> Vec<rpc::CommandResult> {
        std::mem::take(&mut *self.commands.lock().unwrap())
    }
    pub fn take_osc_notes(&self) -> Vec<rpc::TerminalNotification> {
        std::mem::take(&mut *self.notes.lock().unwrap())
    }
    pub fn pop_clipboard_write(&self) -> Option<rpc::ClipboardWrite> {
        self.clipboard.lock().unwrap().pop_front()
    }
    pub fn size_taken(&self) -> bool {
        let control = self.control.lock().unwrap();
        control.leader != control.session
    }
    pub fn take_back(&self) {
        let _ = self.input.send(rpc::TerminalInput {
            payload: Some(terminal_input::Payload::Resize(rpc::TerminalSize {
                cols: Some(self.size.cols as u32),
                rows: Some(self.size.rows as u32),
                cell_w: self.cell.0 as u32,
                cell_h: self.cell.1 as u32,
            })),
        });
    }
}

impl Drop for RemoteTerminal {
    fn drop(&mut self) {
        self.task.abort();
    }
}
