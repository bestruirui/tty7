use std::borrow::Cow;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

pub(crate) use super::notifications::notify_desktop_for_pane;
use super::size::TermSize;
use crate::core::ssh::SshSpec;
use crate::terminal::command_cursor::{CommandCursorStyle, CommandMark};
use alacritty_terminal::event::{Event as AlacEvent, EventListener};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::{Config, Term};
use alacritty_terminal::vte::ansi;
use tty7_client::v1::{self as rpc, terminal_event, terminal_input, terminal_replay_event};

#[derive(Clone)]
pub struct EventProxy {
    tx: smol::channel::Sender<AlacEvent>,
    replaying: Arc<AtomicBool>,
}
impl EventListener for EventProxy {
    fn send_event(&self, event: AlacEvent) {
        if matches!(event, AlacEvent::Title(_) | AlacEvent::ResetTitle) {
            return;
        }
        if self.replaying.load(Ordering::Relaxed)
            && matches!(
                event,
                AlacEvent::PtyWrite(_)
                    | AlacEvent::ColorRequest(..)
                    | AlacEvent::TextAreaSizeRequest(_)
                    | AlacEvent::ClipboardStore(..)
                    | AlacEvent::ClipboardLoad(..)
                    | AlacEvent::Bell
            )
        {
            return;
        }
        let _ = self.tx.try_send(event);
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

    pub fn is_local(&self) -> bool {
        matches!(self, PaneRoute::Local)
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
    pub term: Arc<FairMutex<Term<EventProxy>>>,
    pub events: smol::channel::Receiver<AlacEvent>,
    pub palette: [ansi::Rgb; 256],
    pub exited: bool,
    size: TermSize,
    cell: (u16, u16),
    pane: Arc<Mutex<rpc::Pane>>,
    prompt: Arc<Mutex<rpc::PromptState>>,
    commands: Arc<Mutex<Vec<rpc::CommandResult>>>,
    notes: Arc<Mutex<Vec<rpc::TerminalNotification>>>,
    clipboard: Arc<Mutex<VecDeque<rpc::ClipboardWrite>>>,
    lease: Arc<Mutex<Option<String>>>,
    input: tokio::sync::mpsc::UnboundedSender<rpc::TerminalInput>,
    task: tokio::task::JoinHandle<()>,
    closed: Arc<AtomicBool>,
    child_exited: Arc<AtomicBool>,
    images: crate::terminal::images::ImageStore,
    proxy: EventProxy,
    initial_agent: Mutex<bool>,
    local_conpty: bool,
    color_updates: Arc<AtomicBool>,
    reattached: bool,
}

impl RemoteTerminal {
    #[cfg(test)]
    pub(crate) fn quiet(
        id: uuid::Uuid,
        config: Config,
    ) -> (
        Self,
        tokio::sync::mpsc::UnboundedReceiver<rpc::TerminalInput>,
    ) {
        let (tx, events) = smol::channel::unbounded();
        let proxy = EventProxy {
            tx,
            replaying: Arc::new(AtomicBool::new(false)),
        };
        let size = TermSize::new(80, 24);
        let (input, receiver) = tokio::sync::mpsc::unbounded_channel();
        (
            Self {
                term: Arc::new(FairMutex::new(Term::new(config, &size, proxy.clone()))),
                events,
                palette: super::palette::build(),
                exited: false,
                size,
                cell: (8, 16),
                pane: Arc::new(Mutex::new(rpc::Pane {
                    id: Some(id.to_string()),
                    ..Default::default()
                })),
                prompt: Default::default(),
                commands: Default::default(),
                notes: Default::default(),
                clipboard: Default::default(),
                lease: Default::default(),
                input,
                task: crate::core::server::runtime().spawn(std::future::pending()),
                closed: Default::default(),
                child_exited: Default::default(),
                images: crate::terminal::images::ImageStore::new(),
                proxy,
                initial_agent: Mutex::new(false),
                local_conpty: cfg!(windows),
                color_updates: Default::default(),
                reattached: false,
            },
            receiver,
        )
    }

    pub async fn attach_on(
        mut client: tty7_client::Client,
        route: &PaneRoute,
        size: TermSize,
        pane: rpc::Pane,
        config: Config,
    ) -> anyhow::Result<Self> {
        let session = tty7_client::terminal::Session::open(
            &mut client,
            rpc::TerminalOpen {
                target: Some(rpc::terminal_open::Target::PaneId(pane.id.clone().unwrap())),
                mode: Some(rpc::TerminalMode::Control as i32),
                allow_remote_clipboard_write: route
                    .spec()
                    .is_none_or(|spec| spec.remote_clipboard_write),
            },
        )
        .await?;
        Ok(Self::from_session(session, route, size, pane, config))
    }

    pub(crate) fn from_session(
        session: tty7_client::terminal::Session,
        route: &PaneRoute,
        size: TermSize,
        pane: rpc::Pane,
        config: Config,
    ) -> Self {
        let reattached = session.created.is_none();
        let (tx, events) = smol::channel::unbounded();
        let proxy = EventProxy {
            tx,
            replaying: Arc::new(AtomicBool::new(reattached)),
        };
        let term = Arc::new(FairMutex::new(Term::new(config, &size, proxy.clone())));
        let prompt = Arc::new(Mutex::new(rpc::PromptState::default()));
        let commands = Arc::new(Mutex::new(Vec::new()));
        let notes = Arc::new(Mutex::new(Vec::new()));
        let clipboard = Arc::new(Mutex::new(VecDeque::new()));
        let lease = Arc::new(Mutex::new(None));
        let closed = Arc::new(AtomicBool::new(false));
        let child_exited = Arc::new(AtomicBool::new(false));
        let images = crate::terminal::images::ImageStore::new();
        let color_updates = Arc::new(AtomicBool::new(false));
        let (input, mut outgoing) = tokio::sync::mpsc::unbounded_channel::<rpc::TerminalInput>();
        let task = {
            let color_updates = color_updates.clone();
            let (
                term,
                proxy,
                prompt,
                commands,
                notes,
                clipboard,
                lease,
                closed,
                child_exited,
                images,
            ) = (
                term.clone(),
                proxy.clone(),
                prompt.clone(),
                commands.clone(),
                notes.clone(),
                clipboard.clone(),
                lease.clone(),
                closed.clone(),
                child_exited.clone(),
                images.clone(),
            );
            tokio::spawn(async move {
                let mut parser: ansi::Processor = ansi::Processor::new();
                let mut modes = tty7_common::term_modes::TerminalModes::new();
                let mut cursor = CommandCursorStyle::default();
                let mut incoming = session.events;
                let mut queued = VecDeque::from([rpc::TerminalEvent {
                    event: Some(terminal_event::Event::Snapshot(session.snapshot)),
                }]);
                loop {
                    let event = if let Some(event) = queued.pop_front() {
                        event
                    } else {
                        tokio::select! {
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
                        }
                    };
                    match event.event.unwrap() {
                        terminal_event::Event::Snapshot(snapshot) => {
                            proxy.replaying.store(reattached, Ordering::Relaxed);
                            for event in snapshot.events {
                                let event = match event.event.unwrap() {
                                    terminal_replay_event::Event::Output(bytes) => {
                                        terminal_event::Event::Output(bytes)
                                    }
                                    terminal_replay_event::Event::Size(size) => {
                                        terminal_event::Event::Size(size)
                                    }
                                    terminal_replay_event::Event::ShellMark(mark) => {
                                        terminal_event::Event::ShellMark(mark)
                                    }
                                    terminal_replay_event::Event::Image(image) => {
                                        terminal_event::Event::Image(image)
                                    }
                                    terminal_replay_event::Event::DeleteImage(image) => {
                                        terminal_event::Event::DeleteImage(image)
                                    }
                                };
                                queued.push_back(rpc::TerminalEvent { event: Some(event) });
                            }
                        }
                        terminal_event::Event::Output(bytes) => {
                            modes.feed(&bytes);
                            color_updates.store(
                                modes.is_on(tty7_common::term_modes::COLOR_SCHEME_UPDATES),
                                Ordering::Relaxed,
                            );
                            for query in modes.take_queries() {
                                if matches!(query, tty7_common::term_modes::Query::ColorScheme) {
                                    proxy.send_event(super::color_scheme::query_reply());
                                }
                            }
                            parser.advance(&mut *term.lock(), &bytes);
                        }
                        terminal_event::Event::Size(size) => {
                            term.lock().resize(TermSize::new(
                                size.cols.unwrap() as usize,
                                size.rows.unwrap() as usize,
                            ));
                        }
                        terminal_event::Event::ShellMark(mark) => {
                            match rpc::ShellMark::try_from(mark).unwrap() {
                                rpc::ShellMark::CommandStart => {
                                    cursor.apply(&mut *term.lock(), CommandMark::Started)
                                }
                                rpc::ShellMark::CommandEnd => {
                                    cursor.apply(&mut *term.lock(), CommandMark::Finished)
                                }
                                rpc::ShellMark::PromptStart | rpc::ShellMark::PromptEnd => {}
                                rpc::ShellMark::Unspecified => unreachable!(),
                            }
                        }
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
                        terminal_event::Event::Lease(value) => {
                            *lease.lock().unwrap() = value.holder
                        }
                        terminal_event::Event::Exited(_) => {
                            child_exited.store(true, Ordering::Release);
                            break;
                        }
                        terminal_event::Event::Error(error) => {
                            log::warn!("terminal operation failed: {}", error.message)
                        }
                        terminal_event::Event::Image(image) => {
                            let mut image = image;
                            if let Some((data, width_px, height_px)) =
                                crate::terminal::images::decode(&mut image)
                            {
                                use alacritty_terminal::grid::Dimensions;
                                let grid = term.lock();
                                images.place(crate::terminal::images::PlacedImage {
                                    data,
                                    anchor_row: grid.grid().history_size() as i64
                                        + grid.grid().cursor.point.line.0 as i64,
                                    anchor_col: grid.grid().cursor.point.column.0,
                                    width_px,
                                    height_px,
                                    cols: image.cols,
                                    rows: image.rows,
                                    id: image.id,
                                    placement: image.placement,
                                    painted: Arc::new(AtomicBool::new(false)),
                                });
                            }
                        }
                        terminal_event::Event::DeleteImage(image) => images.delete(&image),
                        terminal_event::Event::Created(_) => {
                            unreachable!("creation result precedes the snapshot")
                        }
                    }
                    if queued.is_empty() {
                        proxy.replaying.store(false, Ordering::Relaxed);
                    }
                    proxy.send_event(AlacEvent::Wakeup);
                }
                closed.store(true, Ordering::Release);
                proxy.send_event(AlacEvent::Exit);
            })
        };
        Self {
            term,
            events,
            palette: super::palette::build(),
            exited: false,
            size,
            cell: (8, 16),
            pane: Arc::new(Mutex::new(pane)),
            prompt,
            commands,
            notes,
            clipboard,
            lease,
            input,
            task,
            closed,
            child_exited,
            images,
            proxy,
            initial_agent: Mutex::new(true),
            local_conpty: route.is_local() && cfg!(windows),
            color_updates,
            reattached,
        }
    }

    pub fn update_pane(&self, pane: &rpc::Pane) {
        *self.pane.lock().unwrap() = pane.clone();
        let _ = self.proxy.tx.try_send(AlacEvent::Title(
            pane.terminal_title.clone().unwrap_or_default(),
        ));
        self.proxy.send_event(AlacEvent::Wakeup);
    }
    pub fn detach_link(&mut self) {
        self.task.abort();
        self.exited = true;
    }
    pub fn poll_exited(&mut self) {
        self.exited = self.closed.load(Ordering::Acquire);
    }
    pub fn child_exited(&self) -> bool {
        self.child_exited.load(Ordering::Acquire)
    }
    pub fn apply_user_config(&self, config: &crate::core::config::Config) {
        self.term
            .lock()
            .set_options(terminal_config_from_user(config));
    }
    pub fn reattached(&self) -> bool {
        self.reattached
    }
    pub fn write<B: Into<Cow<'static, [u8]>>>(&self, bytes: B) {
        let _ = self.input.send(rpc::TerminalInput {
            payload: Some(terminal_input::Payload::Input(bytes.into().into_owned())),
        });
    }
    pub fn resize(&mut self, size: TermSize, cell_w: u16, cell_h: u16) {
        if self.size == size && self.cell == (cell_w, cell_h) {
            return;
        }
        self.size = size;
        self.cell = (cell_w, cell_h);
        let _ = self.input.send(rpc::TerminalInput {
            payload: Some(terminal_input::Payload::Resize(rpc::TerminalSize {
                cols: Some(size.cols as u32),
                rows: Some(size.rows as u32),
                cell_w: cell_w as u32,
                cell_h: cell_h as u32,
            })),
        });
    }
    pub fn size(&self) -> TermSize {
        self.size
    }
    pub fn title(&self) -> Option<String> {
        self.pane.lock().unwrap().terminal_title.clone()
    }
    pub fn shell(&self) -> Option<rpc::ShellLaunch> {
        self.pane.lock().unwrap().shell.clone()
    }
    pub fn foreground_cwd(&self) -> Option<PathBuf> {
        self.pane.lock().unwrap().cwd.clone().map(Into::into)
    }
    pub fn remote_context(&self) -> Option<rpc::RemoteSession> {
        self.pane.lock().unwrap().remote.clone()
    }
    pub fn foreground_agent(&self) -> Option<rpc::AgentKind> {
        self.pane
            .lock()
            .unwrap()
            .agent
            .as_ref()
            .and_then(|agent| agent.kind.and_then(|kind| kind.try_into().ok()))
    }
    pub fn agent_session(&self) -> Option<rpc::AgentState> {
        self.pane.lock().unwrap().agent.clone()
    }
    pub fn take_replayed_agent_status(&self) -> Option<Option<rpc::AgentStatus>> {
        if std::mem::replace(&mut *self.initial_agent.lock().unwrap(), false) {
            Some(
                self.agent_session()
                    .and_then(|agent| agent.status.and_then(|status| status.try_into().ok())),
            )
        } else {
            None
        }
    }
    pub fn at_prompt(&self) -> bool {
        self.prompt.lock().unwrap().at_prompt
    }
    pub fn shell_vi_mode(&self) -> bool {
        self.prompt.lock().unwrap().vi_mode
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
    pub fn images(&self) -> crate::terminal::images::ImageStore {
        self.images.clone()
    }
    pub fn leased_by(&self) -> Option<String> {
        self.lease.lock().unwrap().clone()
    }
    pub fn take_back(&self) {
        let _ = self.input.send(rpc::TerminalInput {
            payload: Some(terminal_input::Payload::Lease(rpc::TerminalLeaseRequest {
                request: Some(rpc::terminal_lease_request::Request::TakeBack(
                    Default::default(),
                )),
            })),
        });
    }
    pub(super) fn is_local_conpty(&self) -> bool {
        self.local_conpty
    }
    pub(super) fn color_scheme_updates(&self) -> bool {
        self.color_updates.load(Ordering::Relaxed)
    }
}

impl Drop for RemoteTerminal {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(crate) fn terminal_config_from_user(user_config: &crate::core::config::Config) -> Config {
    Config {
        scrolling_history: user_config.scrollback_limit,
        default_cursor_style: ansi::CursorStyle {
            shape: match user_config.cursor_style {
                crate::core::config::CursorStyle::Block => ansi::CursorShape::Block,
                crate::core::config::CursorStyle::Bar => ansi::CursorShape::Beam,
                crate::core::config::CursorStyle::Underline => ansi::CursorShape::Underline,
            },
            blinking: user_config.cursor_blink,
        },
        semantic_escape_chars: user_config.word_separators.clone(),
        kitty_keyboard: true,
        ..Config::default()
    }
}
