use crate::agent::{AgentExt, AgentStateExt};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use tokio::sync::{broadcast, mpsc, watch};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status};
use tty7_proto::v1::tty7_service_server::Tty7Service;
use tty7_proto::v1::*;

use crate::state::{Store, pane_ids, required_id, validate_groups};
use crate::terminal::pane::{Terminal, validate_size};

#[derive(Clone)]
pub struct Service {
    pub store: Arc<Store>,
    operations: Arc<tokio::sync::Mutex<()>>,
    pub auth: Arc<crate::auth::Auth>,
    pub terminals: Arc<Mutex<HashMap<String, Arc<Terminal>>>>,
    pub shutdown: watch::Sender<bool>,
    pub info: ServerInfo,
    pub socket: String,
    pub started: Instant,
    pub windows: Arc<Mutex<Vec<mpsc::Sender<Result<WindowRequest, Status>>>>>,
    mobile_access: Arc<crate::mobile_access::MobileAccess>,
    pub handoff: Arc<Mutex<Option<PathBuf>>>,
}

impl Service {
    pub(crate) fn router(&self) -> tonic::transport::server::Router {
        let rpc = tty7_service_server::Tty7ServiceServer::new(self.clone())
            .max_decoding_message_size(64 * 1024 * 1024)
            .max_encoding_message_size(64 * 1024 * 1024);
        tonic::transport::Server::builder().add_service(rpc)
    }

    async fn prepare_restore(
        &self,
        saved: crate::saved::SavedPane,
        size: TerminalSize,
        snapshot: TerminalSnapshot,
    ) -> Result<(Arc<Terminal>, mpsc::Receiver<TerminalEvent>, Option<String>), Status> {
        let state = self.store.snapshot().await;
        let restore_agent = state
            .config
            .as_ref()
            .unwrap()
            .restore_agent_sessions
            .unwrap();
        let tab = state
            .tabs
            .iter()
            .find(|tab| pane_ids(tab.layout.as_ref().unwrap()).contains(&saved.id.as_str()));
        let workspace = tab
            .and_then(|tab| {
                state
                    .workspaces
                    .iter()
                    .find(|workspace| workspace.tab_ids.contains(tab.id.as_ref().unwrap()))
            })
            .and_then(|workspace| workspace.id.clone());
        let (terminal, output) = self
            .start(
                PaneStart {
                    cwd: saved.cwd,
                    shell: saved.shell,
                    size: Some(size),
                },
                workspace,
                saved.id,
            )
            .await?;
        terminal.live.lock().unwrap().restore(snapshot);
        let resume = if restore_agent {
            saved.agent.and_then(|agent| {
                let kind = agent.kind;
                let shell = terminal.live.lock().unwrap().pane.shell.clone().unwrap();
                kind.restore_command(
                    agent.session_id.as_deref()?,
                    Some(&agent.launch_argv),
                    shell.program.as_deref(),
                )
            })
        } else {
            None
        };
        Ok((terminal, output, resume))
    }

    async fn restore_tab(&self, id: &str) -> Result<(), Status> {
        let state = self.store.snapshot().await;
        let tab = state
            .tabs
            .iter()
            .find(|tab| tab.id.as_deref() == Some(id))
            .ok_or_else(|| Status::not_found("tab not found"))?;
        let mut started = Vec::new();
        let mut failed = Vec::new();
        let mut failure = None;
        for pane_id in pane_ids(tab.layout.as_ref().unwrap()) {
            if self.terminals.lock().unwrap().contains_key(pane_id) {
                continue;
            }
            let saved = self.store.saved_pane(pane_id).await.unwrap();
            let result = async {
                let path =
                    tty7_common::paths::config_path(&format!("scrollback/{pane_id}.json")).unwrap();
                let snapshot = match tokio::fs::read(path).await {
                    Ok(bytes) => serde_json::from_slice::<TerminalSnapshot>(&bytes)
                        .map_err(|error| Status::internal(error.to_string()))?,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        TerminalSnapshot::default()
                    }
                    Err(error) => return Err(io_status(error)),
                };
                let size = snapshot
                    .events
                    .iter()
                    .rev()
                    .find_map(|event| match event.event.as_ref() {
                        Some(terminal_replay_event::Event::Size(size)) => Some(size.clone()),
                        _ => None,
                    })
                    .unwrap_or(TerminalSize {
                        cols: Some(120),
                        rows: Some(30),
                        cell_w: 8,
                        cell_h: 16,
                    });
                self.prepare_restore(saved, size, snapshot).await
            }
            .await;
            match result {
                Ok(terminal) => started.push(terminal),
                Err(error) => {
                    log::error!("could not restore terminal {pane_id}: {error}");
                    failed.push(pane_id.to_owned());
                    failure.get_or_insert(error);
                }
            }
        }
        let panes: Vec<_> = started
            .iter()
            .map(|(terminal, _, _)| terminal.live.lock().unwrap().pane.clone())
            .collect();
        for (terminal, _, _) in &started {
            self.terminals
                .lock()
                .unwrap()
                .insert(terminal.id.clone(), terminal.clone());
        }
        let removed = failed.clone();
        let result = self
            .store
            .edit(true, move |data| {
                data.state.panes.extend(panes);
                for pane in failed {
                    data.close_pane(&pane);
                }
                Ok(())
            })
            .await;
        if result.is_err() {
            for (terminal, _, _) in &started {
                self.terminals.lock().unwrap().remove(&terminal.id);
            }
            return result;
        }
        for (terminal, output, resume) in started {
            self.follow(terminal, output, resume);
        }
        for id in removed {
            remove_scrollback(&id).await?;
        }
        if let Some(error) = failure {
            return Err(error);
        }
        result
    }

    fn terminal(&self, id: &str) -> Result<Arc<Terminal>, Status> {
        self.terminals
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or_else(|| Status::not_found("terminal not found"))
    }

    async fn start(
        &self,
        mut start: PaneStart,
        workspace: Option<String>,
        id: String,
    ) -> Result<(Arc<Terminal>, mpsc::Receiver<TerminalEvent>), Status> {
        start.size = Some(validate_size(start.size)?);
        if let Some(shell) = &start.shell {
            if shell.program.as_deref().is_none_or(str::is_empty) {
                return Err(Status::invalid_argument("shell program is required"));
            }
        }
        let state = self.store.snapshot().await;
        if let Some(workspace) = &workspace {
            if !state
                .workspaces
                .iter()
                .any(|value| value.id.as_ref() == Some(workspace))
            {
                return Err(Status::not_found("workspace not found"));
            }
        }
        let config = state.config.unwrap();
        let directory = working_directory(start.cwd.as_deref(), &config)?;
        Terminal::spawn(
            id,
            start,
            workspace,
            config,
            directory,
            self.store.dark().await,
        )
        .await
    }

    async fn create_tab(
        &self,
        request: CreateTabRequest,
    ) -> Result<
        (
            TerminalCreated,
            Option<(Arc<Terminal>, mpsc::Receiver<TerminalEvent>)>,
        ),
        Status,
    > {
        let _operation = self.operations.clone().lock_owned().await;
        let workspace = required_id(request.workspace_id)?;
        let group_id = request
            .group_id
            .map(|id| required_id(Some(id)))
            .transpose()?;
        let state = self.store.snapshot().await;
        let parent = state
            .workspaces
            .iter()
            .find(|value| value.id.as_ref() == Some(&workspace))
            .ok_or_else(|| Status::not_found("workspace not found"))?;
        if let Some(group) = &group_id {
            if !parent
                .groups
                .as_ref()
                .unwrap()
                .pinned
                .iter()
                .any(|value| value.id.as_ref() == Some(group))
            {
                return Err(Status::not_found("tab group not found"));
            }
        }
        if request
            .auto_group
            .as_ref()
            .is_some_and(|group| group.source.is_none())
        {
            return Err(Status::invalid_argument("auto group source is required"));
        }
        let source = request
            .source
            .and_then(|source| source.source)
            .ok_or_else(|| Status::invalid_argument("tab source is required"))?;
        let (pane_id, cwd, running) = match source {
            tab_source::Source::Start(start) => {
                let (terminal, output) = self
                    .start(
                        start,
                        Some(workspace.clone()),
                        uuid::Uuid::new_v4().to_string(),
                    )
                    .await?;
                (terminal.id.clone(), None, Some((terminal, output)))
            }
            tab_source::Source::Existing(existing) => {
                let id = required_id(existing.pane_id)?;
                self.terminal(&id)?;
                (id, existing.cwd, None)
            }
        };
        let started = running
            .as_ref()
            .map(|(terminal, _)| terminal.live.lock().unwrap().pane.clone());
        let result = self
            .store
            .edit(true, move |data| {
                if let Some(source) = data.tab_of(&pane_id) {
                    let source_id = source.id.clone().unwrap();
                    let layout = data.tab_mut(&source_id)?.layout.take().unwrap();
                    let moving_first = pane_ids(&layout)[0] == pane_id;
                    if let Some(layout) = crate::state::remove_pane(layout, &pane_id) {
                        if moving_first {
                            let group = crate::state::auto_group(data.pane(pane_ids(&layout)[0])?);
                            data.tab_mut(&source_id)?.auto_group = group;
                        }
                        data.tab_mut(&source_id)?.layout = Some(layout);
                    } else {
                        data.state
                            .tabs
                            .retain(|tab| tab.id.as_ref() != Some(&source_id));
                        for workspace in &mut data.state.workspaces {
                            workspace.tab_ids.retain(|tab| tab != &source_id);
                        }
                        data.folder_entries.remove(&source_id);
                    }
                }
                if let Some(pane) = started {
                    data.state.panes.push(pane);
                }
                let pane = data
                    .state
                    .panes
                    .iter_mut()
                    .find(|pane| pane.id.as_ref() == Some(&pane_id))
                    .ok_or_else(|| Status::not_found("terminal exited"))?;
                if cwd.is_some() && cwd != pane.cwd {
                    pane.cwd = cwd;
                    pane.git = None;
                }
                let pane = pane.clone();
                let tab = Tab {
                    id: Some(uuid::Uuid::new_v4().to_string()),
                    group_id,
                    auto_group: request
                        .auto_group
                        .or_else(|| crate::state::auto_group(&pane)),
                    layout: Some(PaneLayout {
                        node: Some(pane_layout::Node::PaneId(pane_id)),
                    }),
                    ..Default::default()
                };
                let parent = data.workspace_mut(&workspace)?;
                let at = request.at.map_or(parent.tab_ids.len(), |at| at as usize);
                if at > parent.tab_ids.len() {
                    return Err(Status::invalid_argument("tab position is out of range"));
                }
                parent.tab_ids.insert(at, tab.id.clone().unwrap());
                data.folder_entries.insert(tab.id.clone().unwrap(), None);
                data.state.tabs.push(tab.clone());
                Ok(TerminalCreated {
                    tab: Some(tab),
                    pane: Some(pane),
                    revision: data.state.revision + 1,
                })
            })
            .await;
        match (result, running) {
            (Ok(created), running) => Ok((created, running)),
            (Err(error), Some((terminal, _))) => {
                let _ = terminal.kill().await;
                Err(error)
            }
            (Err(error), None) => Err(error),
        }
    }

    async fn split_pane(
        &self,
        request: SplitPaneRequest,
    ) -> Result<
        (
            TerminalCreated,
            Option<(Arc<Terminal>, mpsc::Receiver<TerminalEvent>)>,
        ),
        Status,
    > {
        let _operation = self.operations.clone().lock_owned().await;
        let id = required_id(request.pane_id)?;
        let axis = request
            .axis
            .and_then(|axis| SplitAxis::try_from(axis).ok())
            .filter(|axis| *axis != SplitAxis::Unspecified)
            .ok_or_else(|| Status::invalid_argument("split axis is required"))?;
        let ratio = request
            .ratio
            .filter(|ratio| ratio.is_finite() && (0.05..=0.95).contains(ratio))
            .ok_or_else(|| Status::invalid_argument("split ratio must be between 0.05 and 0.95"))?;
        let first = request
            .first
            .ok_or_else(|| Status::invalid_argument("split side is required"))?;
        let state = self.store.snapshot().await;
        let source = state
            .panes
            .iter()
            .find(|pane| pane.id.as_deref() == Some(&id))
            .ok_or_else(|| Status::not_found("pane not found"))?;
        let tab = state
            .tabs
            .iter()
            .find(|tab| pane_ids(tab.layout.as_ref().unwrap()).contains(&id.as_str()))
            .ok_or_else(|| Status::failed_precondition("pane does not belong to a tab"))?;
        let tab_id = tab.id.clone().unwrap();
        let workspace = state
            .workspaces
            .iter()
            .find(|workspace| workspace.tab_ids.contains(&tab_id))
            .unwrap()
            .id
            .clone();
        let mut start = request
            .start
            .ok_or_else(|| Status::invalid_argument("start is required"))?;
        if start.cwd.is_none() {
            start.cwd = source.cwd.clone();
        }
        if start.shell.is_none() {
            start.shell = source.shell.clone();
        }
        let (terminal, output) = self
            .start(start, workspace, uuid::Uuid::new_v4().to_string())
            .await?;
        let pane = terminal.live.lock().unwrap().pane.clone();
        let result = self
            .store
            .edit(true, move |data| {
                let tab = data.tab_mut(&tab_id)?;
                let leaf = layout_leaf(tab.layout.as_mut().unwrap(), &id)
                    .ok_or_else(|| Status::not_found("pane is no longer in the tab"))?;
                let old = leaf.clone();
                let added = PaneLayout {
                    node: Some(pane_layout::Node::PaneId(pane.id.clone().unwrap())),
                };
                let (a, b) = if first { (added, old) } else { (old, added) };
                *leaf = PaneLayout {
                    node: Some(pane_layout::Node::Split(
                        pane_layout::Split {
                            axis: Some(axis as i32),
                            ratio: Some(ratio),
                            a: Some(a.into()),
                            b: Some(b.into()),
                        }
                        .into(),
                    )),
                };
                let tab = tab.clone();
                data.state.panes.push(pane.clone());
                Ok(TerminalCreated {
                    tab: Some(tab),
                    pane: Some(pane),
                    revision: data.state.revision + 1,
                })
            })
            .await;
        match result {
            Ok(created) => Ok((created, Some((terminal, output)))),
            Err(error) => {
                let _ = terminal.kill().await;
                Err(error)
            }
        }
    }

    fn refresh_git(&self, terminal: Arc<Terminal>) {
        let service = self.clone();
        tokio::spawn(async move {
            let (cwd, remote) = {
                let live = terminal.live.lock().unwrap();
                (live.pane.cwd.clone(), live.pane.remote.clone())
            };
            let Some(cwd) = cwd else {
                return;
            };
            let query = cwd.clone();
            let git = if remote.is_none() {
                match tokio::task::spawn_blocking(move || {
                    crate::git::query(std::path::Path::new(&query))
                })
                .await
                {
                    Ok(Ok(git)) => git,
                    Ok(Err(error)) => {
                        log::debug!("Git query failed: {error}");
                        return;
                    }
                    Err(error) => {
                        log::error!("Git query task failed: {error}");
                        return;
                    }
                }
            } else {
                None
            };
            let pane = {
                let mut live = terminal.live.lock().unwrap();
                if live.closed || live.pane.cwd.as_ref() != Some(&cwd) || live.pane.remote != remote
                {
                    return;
                }
                live.pane.git = git;
                live.pane.clone()
            };
            if let Err(error) = service
                .store
                .edit(true, move |data| {
                    data.update_pane(pane, true);
                    Ok(())
                })
                .await
            {
                log::error!("Git state update failed: {error}");
            }
        });
    }

    fn follow(
        &self,
        terminal: Arc<Terminal>,
        mut output: mpsc::Receiver<TerminalEvent>,
        resume: Option<String>,
    ) {
        if let Some(command) = resume {
            let mut ready = terminal.events.subscribe();
            let terminal = terminal.clone();
            tokio::spawn(async move {
                while let Ok(event) = ready.recv().await {
                    match event.event {
                        Some(terminal_event::Event::ShellMark(mark))
                            if mark == ShellMark::PromptEnd as i32 =>
                        {
                            if let Err(error) =
                                terminal.write(format!("{command}\r").into_bytes()).await
                            {
                                log::error!("agent restore failed: {error}");
                            }
                            break;
                        }
                        Some(terminal_event::Event::Exited(_)) => break,
                        _ => {}
                    }
                }
            });
        }
        self.terminals
            .lock()
            .unwrap()
            .insert(terminal.id.clone(), terminal.clone());
        self.refresh_git(terminal.clone());
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let service = self.clone();
            let terminal = terminal.clone();
            tokio::spawn(async move {
                let mut ended = terminal.ended.subscribe();
                loop {
                    tokio::select! {
                        _ = ended.wait_for(|ended| *ended) => return,
                        _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => {}
                    }
                    let query = terminal.clone();
                    let Ok(Some(argv)) =
                        tokio::task::spawn_blocking(move || query.foreground_argv()).await
                    else {
                        continue;
                    };
                    let config = service.store.snapshot().await.config.unwrap();
                    let mut aliases = crate::agent::launch_aliases(&config.agent_launch);
                    aliases.extend(config.agent_commands);
                    let agent = AgentKind::detect_from_argv_with(&argv, &aliases);
                    let remote = crate::terminal::process::parse_ssh_invocation(&argv);
                    let update = {
                        let mut live = terminal.live.lock().unwrap();
                        if live.closed {
                            return;
                        }
                        let before = live.pane.clone();
                        if live.pane.remote != remote {
                            live.pane.remote = remote.clone();
                            live.pane.cwd = None;
                            live.pane.git = None;
                        }
                        if remote.is_none() {
                            crate::agent::set_detected(&mut live.pane, agent, argv);
                        }
                        (live.pane != before).then(|| live.pane.clone())
                    };
                    if let Some(pane) = update {
                        if let Err(error) = service
                            .store
                            .edit(true, move |data| {
                                data.update_pane(pane, false);
                                Ok(())
                            })
                            .await
                        {
                            log::error!("process state update failed: {error}");
                        }
                        service.refresh_git(terminal.clone());
                    }
                }
            });
        }
        let service = self.clone();
        tokio::spawn(async move {
            while let Some(event) = output.recv().await {
                let mut pending = std::collections::VecDeque::from([event]);
                if let Some(terminal_event::Event::Output(bytes)) =
                    pending.front().and_then(|event| event.event.as_ref())
                {
                    use crate::terminal::kitty_graphics::{Segment, Sniffed};
                    let (segments, replies) = {
                        let mut live = terminal.live.lock().unwrap();
                        let local = live.pane.remote.is_none();
                        live.graphics.set_local(local);
                        let epoch = live.controller.map(|id| id.as_u64_pair().0);
                        let allowed = live.allow_clipboard;
                        live.clipboard.set_controller(epoch, allowed);
                        let clipboard = match live.clipboard.sniff(bytes) {
                            crate::terminal::clipboard::Sniffed::Plain(bytes) => {
                                vec![crate::terminal::clipboard::Segment::Output(bytes.to_vec())]
                            }
                            crate::terminal::clipboard::Sniffed::Segments(segments) => segments,
                        };
                        let mut segments = Vec::new();
                        let mut replies = Vec::new();
                        for segment in clipboard {
                            match segment {
                                crate::terminal::clipboard::Segment::Output(bytes) => {
                                    let graphics = match live.graphics.sniff(&bytes) {
                                        Sniffed::Plain(bytes) => {
                                            vec![Segment::Output(bytes.to_vec())]
                                        }
                                        Sniffed::Segments(segments) => segments,
                                    };
                                    for graphic in graphics {
                                        match graphic {
                                            Segment::Output(bytes) => {
                                                segments.push(TerminalEvent {
                                                    event: Some(terminal_event::Event::Output(
                                                        bytes,
                                                    )),
                                                })
                                            }
                                            Segment::Image(image) => segments.push(TerminalEvent {
                                                event: Some(terminal_event::Event::Image(image)),
                                            }),
                                            Segment::Delete(image) => {
                                                segments.push(TerminalEvent {
                                                    event: Some(
                                                        terminal_event::Event::DeleteImage(image),
                                                    ),
                                                })
                                            }
                                            Segment::Query(reply) => replies.push(reply),
                                            Segment::ImageFromMedium(medium) => {
                                                if let Some(image) = medium.resolve() {
                                                    segments.push(TerminalEvent {
                                                        event: Some(terminal_event::Event::Image(
                                                            image,
                                                        )),
                                                    });
                                                }
                                            }
                                        }
                                    }
                                }
                                crate::terminal::clipboard::Segment::Event(
                                    crate::terminal::clipboard::Event::Reply(reply),
                                ) => replies.push(reply),
                                crate::terminal::clipboard::Segment::Event(
                                    crate::terminal::clipboard::Event::Write(write),
                                ) => segments.push(TerminalEvent {
                                    event: Some(terminal_event::Event::ClipboardWrite(write)),
                                }),
                            }
                        }
                        (segments, replies)
                    };
                    pending = segments.into();
                    for reply in replies {
                        if let Err(error) = terminal.write(reply).await {
                            log::debug!("terminal protocol reply failed: {error}");
                        }
                    }
                }
                while let Some(event) = pending.pop_front() {
                    match event.event.unwrap() {
                        terminal_event::Event::Output(bytes) => {
                            let config = service.store.snapshot().await.config.unwrap();
                            let mut aliases = crate::agent::launch_aliases(&config.agent_launch);
                            aliases.extend(config.agent_commands);
                            let (pane, changed, refresh_git) = {
                                let mut live = terminal.live.lock().unwrap();
                                live.modes.feed(&bytes);
                                live.modes.take_queries();
                                let before = live.pane.clone();
                                let crate::terminal::pane::Live { pane, osc, .. } = &mut *live;
                                let events = osc.feed(pane, &bytes, &aliases);
                                let refresh_git = before.cwd != live.pane.cwd || events.iter().any(|event| {
                                matches!(event.event, Some(terminal_event::Event::ShellMark(mark)) if mark == ShellMark::CommandEnd as i32)
                            });
                                let changed = before != live.pane;
                                if before.cwd != live.pane.cwd {
                                    live.pane.git = None;
                                }
                                for event in events {
                                    live.record(&event);
                                    let _ = terminal.events.send(event);
                                }
                                (live.pane.clone(), changed, refresh_git)
                            };
                            let cwd = pane.cwd.clone();
                            if changed {
                                if let Err(error) = service
                                    .store
                                    .edit(true, move |data| {
                                        data.update_pane(pane, false);
                                        Ok(())
                                    })
                                    .await
                                {
                                    log::error!("terminal state update failed: {error}");
                                }
                            }
                            if refresh_git && cwd.is_some() {
                                service.refresh_git(terminal.clone());
                            }
                        }
                        terminal_event::Event::Exited(exit) => {
                            let managed_exit = {
                                let mut live = terminal.live.lock().unwrap();
                                live.closed = true;
                                let _ = terminal.events.send(TerminalEvent {
                                    event: Some(terminal_event::Event::Exited(exit)),
                                });
                                live.managed_exit
                            };
                            service.terminals.lock().unwrap().remove(&terminal.id);
                            let id = terminal.id.clone();
                            if !managed_exit {
                                if let Err(error) = service
                                    .store
                                    .edit(true, move |data| {
                                        data.close_pane(&id);
                                        Ok(())
                                    })
                                    .await
                                {
                                    log::error!("terminal close failed: {error}");
                                }
                                if let Err(error) = remove_scrollback(&terminal.id).await {
                                    log::error!("terminal cache cleanup failed: {error}");
                                }
                            }
                            terminal.ended.send_replace(true);
                            return;
                        }
                        event @ (terminal_event::Event::Image(_)
                        | terminal_event::Event::DeleteImage(_)
                        | terminal_event::Event::ClipboardWrite(_)) => {
                            let event = TerminalEvent { event: Some(event) };
                            let mut live = terminal.live.lock().unwrap();
                            live.record(&event);
                            let _ = terminal.events.send(event);
                        }
                        _ => unreachable!(),
                    }
                }
            }
        });
    }
}

#[tonic::async_trait]
impl Tty7Service for Service {
    type WatchStateStream = ReceiverStream<Result<StateEvent, Status>>;
    type WatchWindowRequestsStream = ReceiverStream<Result<WindowRequest, Status>>;
    type TerminalStream = ReceiverStream<Result<TerminalEvent, Status>>;
    type ExecuteCommandStream = ReceiverStream<Result<ExecuteCommandResponse, Status>>;
    type RunCommandStream = ReceiverStream<Result<RunCommandResponse, Status>>;
    type UploadStream = ReceiverStream<Result<UploadStarted, Status>>;

    async fn get_state(
        &self,
        request: Request<GetStateRequest>,
    ) -> Result<Response<State>, Status> {
        self.auth.authorize(&request)?;
        Ok(Response::new(self.store.snapshot().await))
    }

    async fn get_server_info(
        &self,
        request: Request<GetServerInfoRequest>,
    ) -> Result<Response<ServerInfo>, Status> {
        self.auth.authorize(&request)?;
        Ok(Response::new(self.info.clone()))
    }

    async fn get_server_stats(
        &self,
        request: Request<GetServerStatsRequest>,
    ) -> Result<Response<ServerStats>, Status> {
        self.auth.authorize(&request)?;
        let uptime = self.started.elapsed();
        Ok(Response::new(ServerStats {
            pid: Some(std::process::id()),
            uptime: Some(pbjson_types::Duration {
                seconds: uptime.as_secs() as i64,
                nanos: uptime.subsec_nanos() as i32,
            }),
            pane_count: self.terminals.lock().unwrap().len() as u64,
            socket: Some(self.socket.clone()),
        }))
    }

    async fn ping(
        &self,
        request: Request<PingRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        self.auth.authorize(&request)?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn create_workspace(
        &self,
        request: Request<CreateWorkspaceRequest>,
    ) -> Result<Response<Workspace>, Status> {
        self.auth.authorize(&request)?;
        let workspace = Workspace {
            id: Some(uuid::Uuid::new_v4().to_string()),
            name: request
                .into_inner()
                .name
                .map(|name| name.trim().to_owned())
                .filter(|name| !name.is_empty()),
            tab_ids: Vec::new(),
            groups: Some(WorkspaceGroups {
                auto_grouping: true,
                ..Default::default()
            }),
        };
        Ok(Response::new(
            self.store
                .edit(true, move |data| {
                    data.state.workspaces.push(workspace.clone());
                    Ok(workspace)
                })
                .await?,
        ))
    }

    async fn rename_workspace(
        &self,
        request: Request<RenameWorkspaceRequest>,
    ) -> Result<Response<Workspace>, Status> {
        self.auth.authorize(&request)?;
        let request = request.into_inner();
        let id = required_id(request.workspace_id)?;
        Ok(Response::new(
            self.store
                .edit(true, move |data| {
                    let workspace = data.workspace_mut(&id)?;
                    workspace.name = request
                        .name
                        .map(|name| name.trim().to_owned())
                        .filter(|name| !name.is_empty());
                    Ok(workspace.clone())
                })
                .await?,
        ))
    }

    async fn remove_workspace(
        &self,
        request: Request<RemoveWorkspaceRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        self.auth.authorize(&request)?;
        let operation = self.operations.clone().lock_owned().await;
        let id = required_id(request.into_inner().workspace_id)?;
        let state = self.store.snapshot().await;
        let workspace = state
            .workspaces
            .iter()
            .find(|workspace| workspace.id.as_ref() == Some(&id))
            .ok_or_else(|| Status::not_found("workspace not found"))?;
        let panes: Vec<String> = state
            .tabs
            .iter()
            .filter(|tab| workspace.tab_ids.contains(tab.id.as_ref().unwrap()))
            .flat_map(|tab| {
                pane_ids(tab.layout.as_ref().unwrap())
                    .into_iter()
                    .map(str::to_owned)
            })
            .collect();
        let service = self.clone();
        tokio::spawn(async move {
            let _operation = operation;
            let mut failure = None;
            for pane in &panes {
                if let Ok(terminal) = service.terminal(pane) {
                    if let Err(error) = terminal.kill().await {
                        failure.get_or_insert(error);
                        continue;
                    }
                    terminal.wait_exit().await;
                }
            }
            if let Some(error) = failure {
                return Err(error);
            }
            service
                .store
                .edit(true, move |data| {
                    if let Some(workspace) = data
                        .state
                        .workspaces
                        .iter()
                        .find(|workspace| workspace.id.as_ref() == Some(&id))
                    {
                        let tabs = workspace.tab_ids.clone();
                        for tab in tabs {
                            data.close_tab(&tab)?;
                        }
                        data.state
                            .workspaces
                            .retain(|workspace| workspace.id.as_ref() != Some(&id));
                    }
                    Ok(())
                })
                .await?;
            for pane in panes {
                remove_scrollback(&pane).await?;
            }
            Ok::<_, Status>(())
        })
        .await
        .map_err(|error| Status::internal(error.to_string()))??;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn set_workspace_groups(
        &self,
        request: Request<SetWorkspaceGroupsRequest>,
    ) -> Result<Response<Workspace>, Status> {
        self.auth.authorize(&request)?;
        let request = request.into_inner();
        let id = required_id(request.workspace_id)?;
        let mut groups = request
            .groups
            .ok_or_else(|| Status::invalid_argument("groups are required"))?;
        validate_groups(&mut groups)?;
        let assignments = request
            .assignments
            .into_iter()
            .map(|assignment| {
                Ok((
                    required_id(assignment.tab_id)?,
                    assignment
                        .group_id
                        .map(|id| required_id(Some(id)))
                        .transpose()?,
                ))
            })
            .collect::<Result<Vec<_>, Status>>()?;
        Ok(Response::new(
            self.store
                .edit(true, move |data| {
                    let workspace = data.workspace_mut(&id)?;
                    let tabs = workspace.tab_ids.clone();
                    workspace.groups = Some(groups.clone());
                    for tab in data
                        .state
                        .tabs
                        .iter_mut()
                        .filter(|tab| tabs.contains(tab.id.as_ref().unwrap()))
                    {
                        if tab.group_id.as_ref().is_some_and(|id| {
                            !groups
                                .pinned
                                .iter()
                                .any(|group| group.id.as_ref() == Some(id))
                        }) {
                            tab.group_id = None;
                        }
                    }
                    for (tab_id, group) in assignments {
                        if !tabs.contains(&tab_id) {
                            return Err(Status::invalid_argument(
                                "tab belongs to a different workspace",
                            ));
                        }
                        if group.as_ref().is_some_and(|id| {
                            !groups
                                .pinned
                                .iter()
                                .any(|value| value.id.as_ref() == Some(id))
                        }) {
                            return Err(Status::not_found("group not found"));
                        }
                        data.tab_mut(&tab_id)?.group_id = group;
                    }
                    Ok(data.workspace_mut(&id)?.clone())
                })
                .await?,
        ))
    }

    async fn create_tab(
        &self,
        request: Request<CreateTabRequest>,
    ) -> Result<Response<Tab>, Status> {
        self.auth.authorize(&request)?;
        let (created, running) = self.create_tab(request.into_inner()).await?;
        if let Some((terminal, output)) = running {
            self.follow(terminal, output, None);
        }
        Ok(Response::new(created.tab.unwrap()))
    }

    async fn rename_tab(
        &self,
        request: Request<RenameTabRequest>,
    ) -> Result<Response<Tab>, Status> {
        self.auth.authorize(&request)?;
        let request = request.into_inner();
        let id = required_id(request.tab_id)?;
        Ok(Response::new(
            self.store
                .edit(true, move |data| {
                    let tab = data.tab_mut(&id)?;
                    tab.name = request
                        .name
                        .map(|name| name.trim().to_owned())
                        .filter(|name| !name.is_empty());
                    Ok(tab.clone())
                })
                .await?,
        ))
    }

    async fn move_tab(
        &self,
        request: Request<MoveTabRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        self.auth.authorize(&request)?;
        let request = request.into_inner();
        let id = required_id(request.tab_id)?;
        let to = request
            .to
            .ok_or_else(|| Status::invalid_argument("tab position is required"))?
            as usize;
        self.store
            .edit(true, move |data| {
                data.tab_mut(&id)?;
                let parent = data.workspace_of(&id).id.clone().unwrap();
                let workspace = data.workspace_mut(&parent)?;
                if to >= workspace.tab_ids.len() {
                    return Err(Status::invalid_argument("tab position is out of range"));
                }
                let from = workspace.tab_ids.iter().position(|tab| tab == &id).unwrap();
                workspace.tab_ids.remove(from);
                workspace.tab_ids.insert(to, id);
                Ok(())
            })
            .await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn set_tab_order(
        &self,
        request: Request<SetTabOrderRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        self.auth.authorize(&request)?;
        let request = request.into_inner();
        let workspace = required_id(request.workspace_id)?;
        let ids = request
            .tab_ids
            .into_iter()
            .map(|id| required_id(Some(id)))
            .collect::<Result<Vec<_>, _>>()?;
        self.store
            .edit(true, move |data| {
                let workspace = data.workspace_mut(&workspace)?;
                let unique: std::collections::HashSet<_> = ids.iter().collect();
                if unique.len() != ids.len()
                    || ids.len() != workspace.tab_ids.len()
                    || workspace.tab_ids.iter().any(|id| !unique.contains(id))
                {
                    return Err(Status::failed_precondition(
                        "tab order must contain each current workspace tab once",
                    ));
                }
                workspace.tab_ids = ids;
                Ok(())
            })
            .await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn set_tab_group(
        &self,
        request: Request<SetTabGroupRequest>,
    ) -> Result<Response<Tab>, Status> {
        self.auth.authorize(&request)?;
        let request = request.into_inner();
        let id = required_id(request.tab_id)?;
        let group = request
            .group_id
            .map(|id| required_id(Some(id)))
            .transpose()?;
        Ok(Response::new(
            self.store
                .edit(true, move |data| {
                    data.tab_mut(&id)?;
                    if let Some(group) = &group {
                        if !data
                            .workspace_of(&id)
                            .groups
                            .as_ref()
                            .unwrap()
                            .pinned
                            .iter()
                            .any(|value| value.id.as_ref() == Some(group))
                        {
                            return Err(Status::not_found("group not found"));
                        }
                    }
                    let tab = data.tab_mut(&id)?;
                    tab.group_id = group;
                    Ok(tab.clone())
                })
                .await?,
        ))
    }

    async fn close_tab(
        &self,
        request: Request<CloseTabRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        self.auth.authorize(&request)?;
        let operation = self.operations.clone().lock_owned().await;
        let id = required_id(request.into_inner().tab_id)?;
        let state = self.store.snapshot().await;
        let tab = state
            .tabs
            .iter()
            .find(|tab| tab.id.as_ref() == Some(&id))
            .ok_or_else(|| Status::not_found("tab not found"))?;
        let panes: Vec<String> = pane_ids(tab.layout.as_ref().unwrap())
            .into_iter()
            .map(str::to_owned)
            .collect();
        let service = self.clone();
        tokio::spawn(async move {
            let _operation = operation;
            let mut failure = None;
            for pane in &panes {
                if let Ok(terminal) = service.terminal(pane) {
                    if let Err(error) = terminal.kill().await {
                        failure.get_or_insert(error);
                        continue;
                    }
                    terminal.wait_exit().await;
                }
            }
            if let Some(error) = failure {
                return Err(error);
            }
            service
                .store
                .edit(true, move |data| {
                    if data
                        .state
                        .tabs
                        .iter()
                        .any(|tab| tab.id.as_ref() == Some(&id))
                    {
                        data.close_tab(&id)?;
                    }
                    Ok(())
                })
                .await?;
            for pane in panes {
                remove_scrollback(&pane).await?;
            }
            Ok::<_, Status>(())
        })
        .await
        .map_err(|error| Status::internal(error.to_string()))??;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn spawn_pane(
        &self,
        request: Request<SpawnPaneRequest>,
    ) -> Result<Response<Pane>, Status> {
        self.auth.authorize(&request)?;
        let _operation = self.operations.clone().lock_owned().await;
        let request = request.into_inner();
        let workspace = request
            .workspace_id
            .map(|id| required_id(Some(id)))
            .transpose()?;
        let start = request
            .start
            .ok_or_else(|| Status::invalid_argument("start is required"))?;
        let (terminal, output) = self
            .start(start, workspace, uuid::Uuid::new_v4().to_string())
            .await?;
        let pane = terminal.live.lock().unwrap().pane.clone();
        let result = self
            .store
            .edit(false, move |data| {
                data.state.panes.push(pane.clone());
                Ok(pane)
            })
            .await;
        match result {
            Ok(pane) => {
                self.follow(terminal, output, None);
                Ok(Response::new(pane))
            }
            Err(error) => {
                let _ = terminal.kill().await;
                Err(error)
            }
        }
    }

    async fn close_pane(
        &self,
        request: Request<ClosePaneRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        self.auth.authorize(&request)?;
        let operation = self.operations.clone().lock_owned().await;
        let id = required_id(request.into_inner().pane_id)?;
        let terminal = self.terminal(&id)?;
        tokio::spawn(async move {
            let _operation = operation;
            terminal.kill().await?;
            terminal.wait_exit().await;
            remove_scrollback(&id).await
        })
        .await
        .map_err(|error| Status::internal(error.to_string()))??;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn send_input(
        &self,
        request: Request<SendInputRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        self.auth.authorize(&request)?;
        let request = request.into_inner();
        self.terminal(&required_id(request.pane_id)?)?
            .write(request.data)
            .await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn terminal(
        &self,
        request: Request<tonic::Streaming<TerminalInput>>,
    ) -> Result<Response<Self::TerminalStream>, Status> {
        self.auth.authorize(&request)?;
        let mut input = request.into_inner();
        let first = input
            .message()
            .await?
            .ok_or_else(|| Status::invalid_argument("terminal open is required"))?;
        let Some(terminal_input::Payload::Open(open)) = first.payload else {
            return Err(Status::invalid_argument(
                "first terminal message must be open",
            ));
        };
        let mode = open
            .mode
            .and_then(|mode| TerminalMode::try_from(mode).ok())
            .filter(|mode| *mode != TerminalMode::Unspecified)
            .ok_or_else(|| Status::invalid_argument("terminal mode is required"))?;
        let (terminal, created, output) = match open.target {
            Some(terminal_open::Target::PaneId(id)) => {
                (self.terminal(&required_id(Some(id))?)?, None, None)
            }
            Some(target) => {
                let (created, running) = match target {
                    terminal_open::Target::CreateTab(request) => {
                        if !matches!(
                            request
                                .source
                                .as_ref()
                                .and_then(|source| source.source.as_ref()),
                            Some(tab_source::Source::Start(_))
                        ) {
                            return Err(Status::invalid_argument(
                                "terminal creation requires a new shell",
                            ));
                        }
                        self.create_tab(request).await?
                    }
                    terminal_open::Target::SplitPane(request) => self.split_pane(request).await?,
                    terminal_open::Target::PaneId(_) => unreachable!(),
                };
                let (terminal, output) = running.unwrap();
                (terminal, Some(created), Some(output))
            }
            None => return Err(Status::invalid_argument("terminal target is required")),
        };
        let session = uuid::Uuid::new_v4();
        if mode == TerminalMode::Control {
            let mut live = terminal.live.lock().unwrap();
            live.controller = Some(session);
            live.allow_clipboard = open.allow_remote_clipboard_write;
        }
        let (snapshot, mut events, size, prompt) = terminal.snapshot();
        if terminal.live.lock().unwrap().closed {
            return Err(Status::failed_precondition("terminal exited"));
        }
        let (sender, receiver) = mpsc::channel(32);
        if let Some(created) = created {
            sender
                .send(Ok(TerminalEvent {
                    event: Some(terminal_event::Event::Created(created)),
                }))
                .await
                .unwrap();
        } else {
            sender
                .send(Ok(TerminalEvent {
                    event: Some(terminal_event::Event::Snapshot(snapshot)),
                }))
                .await
                .unwrap();
        }
        sender
            .send(Ok(TerminalEvent {
                event: Some(terminal_event::Event::Size(size)),
            }))
            .await
            .unwrap();
        sender
            .send(Ok(TerminalEvent {
                event: Some(terminal_event::Event::Prompt(prompt)),
            }))
            .await
            .unwrap();
        let _ = terminal.events.send(terminal.lease_state());
        if let Some(output) = output {
            self.follow(terminal.clone(), output, None);
        }
        let mut shutdown = self.shutdown.subscribe();
        tokio::spawn(async move {
            loop {
                let result = tokio::select! {
                    _ = sender.closed() => break,
                    _ = shutdown.changed() => break,
                    received = input.message() => {
                        match received {
                            Ok(Some(message)) => match message.payload {
                                Some(terminal_input::Payload::Input(bytes)) => {
                                    if mode == TerminalMode::Control && terminal.live.lock().unwrap().controller != Some(session) {
                                        Err(Status::failed_precondition("terminal control changed"))
                                    } else { terminal.write(bytes).await }
                                }
                                Some(terminal_input::Payload::Resize(size)) if mode == TerminalMode::Control => {
                                    if terminal.live.lock().unwrap().controller != Some(session) {
                                        Err(Status::permission_denied("terminal control changed"))
                                    } else { match validate_size(Some(size)) {
                                        Ok(size) => {
                                            let leased = {
                                                let mut live = terminal.live.lock().unwrap();
                                                if let Some((_, _, desk)) = &mut live.lease { *desk = size.clone(); true } else { false }
                                            };
                                            if leased { Ok(()) } else { terminal.resize(size).await }
                                        }
                                        Err(error) => Err(error),
                                    } }
                                }
                                Some(terminal_input::Payload::Lease(lease)) => {
                                    match lease.request {
                                        Some(terminal_lease_request::Request::Take(take)) if mode == TerminalMode::Observe => {
                                            match validate_size(take.size) {
                                                Ok(size) => {
                                                    {
                                                        let mut live = terminal.live.lock().unwrap();
                                                        let desk = live.lease.as_ref().map_or_else(|| live.size.clone(), |(_, _, desk)| desk.clone());
                                                        live.lease = Some((session, take.by.unwrap_or_default(), desk));
                                                    }
                                                    let result = terminal.resize(size).await;
                                                    let _ = terminal.events.send(terminal.lease_state());
                                                    result
                                                }
                                                Err(error) => Err(error),
                                            }
                                        }
                                        Some(terminal_lease_request::Request::Release(_)) | Some(terminal_lease_request::Request::TakeBack(_)) => {
                                            let size = {
                                                let mut live = terminal.live.lock().unwrap();
                                                if live.controller == Some(session) || live.lease.as_ref().is_some_and(|(owner, _, _)| *owner == session) {
                                                    live.lease.take().map(|(_, _, desk)| desk)
                                                } else { None }
                                            };
                                            if let Some(size) = size {
                                                let result = terminal.resize(size).await;
                                                let _ = terminal.events.send(terminal.lease_state());
                                                result
                                            } else { Ok(()) }
                                        }
                                        Some(terminal_lease_request::Request::Watch(_)) => sender.send(Ok(terminal.lease_state())).await.map_err(|_| Status::cancelled("terminal closed")),
                                        _ => Err(Status::invalid_argument("invalid terminal lease request")),
                                    }
                                }
                                _ => Err(Status::invalid_argument("invalid terminal input")),
                            },
                            Ok(None) => break,
                            Err(error) => Err(error),
                        }
                    }
                    received = events.recv() => {
                        if mode == TerminalMode::Control && terminal.live.lock().unwrap().controller != Some(session) {
                            let _ = sender.send(Err(Status::failed_precondition("terminal control changed"))).await;
                            break;
                        }
                        match received {
                            Ok(event) => {
                                if matches!(&event.event, Some(terminal_event::Event::ClipboardWrite(_)))
                                    && (mode != TerminalMode::Control || !open.allow_remote_clipboard_write)
                                { continue; }
                                let finished = matches!(&event.event, Some(terminal_event::Event::Exited(_)));
                                if sender.send(Ok(event)).await.is_err() || finished { break; }
                                Ok(())
                            }
                            Err(error) => { let _ = sender.send(Err(Status::unavailable(error.to_string()))).await; break; }
                        }
                    }
                };
                if let Err(error) = result {
                    if sender
                        .send(Ok(TerminalEvent {
                            event: Some(terminal_event::Event::Error(
                                tty7_proto::google::rpc::Status {
                                    code: error.code() as i32,
                                    message: error.message().to_owned(),
                                    details: Vec::new(),
                                },
                            )),
                        }))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
            let size = {
                let mut live = terminal.live.lock().unwrap();
                if live.controller == Some(session) {
                    live.controller = None;
                }
                if live
                    .lease
                    .as_ref()
                    .is_some_and(|(owner, _, _)| *owner == session)
                {
                    live.lease.take().map(|(_, _, desk)| desk)
                } else {
                    None
                }
            };
            if let Some(size) = size {
                let _ = terminal.resize(size).await;
                let _ = terminal.events.send(terminal.lease_state());
            }
        });
        Ok(Response::new(ReceiverStream::new(receiver)))
    }

    async fn execute_command(
        &self,
        request: Request<ExecuteCommandRequest>,
    ) -> Result<Response<Self::ExecuteCommandStream>, Status> {
        self.auth.authorize(&request)?;
        let request = request.into_inner();
        let terminal = self.terminal(&required_id(request.pane_id)?)?;
        let command = request
            .command
            .ok_or_else(|| Status::invalid_argument("command is required"))?;
        let mut events = {
            let mut live = terminal.live.lock().unwrap();
            if !live.osc.prompt.active || live.pane.busy != Some(false) {
                return Err(Status::failed_precondition(
                    "shell must be idle and report command boundaries",
                ));
            }
            live.pane.busy = Some(true);
            terminal.events.subscribe()
        };
        terminal.write(format!("{command}\r").into_bytes()).await?;
        let (sender, receiver) = mpsc::channel(32);
        let size = terminal.live.lock().unwrap().size.clone();
        sender
            .send(Ok(ExecuteCommandResponse {
                event: Some(execute_command_response::Event::Size(size)),
            }))
            .await
            .unwrap();
        let mut shutdown = self.shutdown.subscribe();
        tokio::spawn(async move {
            let mut started = false;
            loop {
                let event = tokio::select! {
                    _ = sender.closed() => return,
                    _ = shutdown.changed() => return,
                    event = events.recv() => event,
                };
                let event = match event {
                    Ok(event) => event.event.unwrap(),
                    Err(error) => {
                        let _ = sender
                            .send(Err(Status::unavailable(error.to_string())))
                            .await;
                        return;
                    }
                };
                let response = match event {
                    terminal_event::Event::ShellMark(mark)
                        if mark == ShellMark::CommandStart as i32 =>
                    {
                        started = true;
                        continue;
                    }
                    terminal_event::Event::Output(bytes) if started => {
                        execute_command_response::Event::Output(bytes)
                    }
                    terminal_event::Event::Size(size) => {
                        execute_command_response::Event::Size(size)
                    }
                    terminal_event::Event::CommandFinished(result) if started => {
                        let _ = sender
                            .send(Ok(ExecuteCommandResponse {
                                event: Some(execute_command_response::Event::Finished(
                                    ExecuteCommandResult {
                                        ran: true,
                                        exit_code: result.exit_code,
                                    },
                                )),
                            }))
                            .await;
                        return;
                    }
                    terminal_event::Event::Exited(exit) => {
                        let _ = sender
                            .send(Ok(ExecuteCommandResponse {
                                event: Some(execute_command_response::Event::Finished(
                                    ExecuteCommandResult {
                                        ran: started,
                                        exit_code: exit.exit_code,
                                    },
                                )),
                            }))
                            .await;
                        return;
                    }
                    _ => continue,
                };
                if sender
                    .send(Ok(ExecuteCommandResponse {
                        event: Some(response),
                    }))
                    .await
                    .is_err()
                {
                    return;
                }
            }
        });
        Ok(Response::new(ReceiverStream::new(receiver)))
    }

    async fn run_command(
        &self,
        request: Request<RunCommandRequest>,
    ) -> Result<Response<Self::RunCommandStream>, Status> {
        self.auth.authorize(&request)?;
        let mut request = request.into_inner();
        if request.program.as_deref().is_none_or(str::is_empty) {
            return Err(Status::invalid_argument("program is required"));
        }
        request.workspace_id = request
            .workspace_id
            .map(|id| required_id(Some(id)))
            .transpose()?;
        let state = self.store.snapshot().await;
        if let Some(id) = &request.workspace_id {
            if !state
                .workspaces
                .iter()
                .any(|workspace| workspace.id.as_ref() == Some(id))
            {
                return Err(Status::not_found("workspace not found"));
            }
        }
        let config = state.config.unwrap();
        let directory = working_directory(request.cwd.as_deref(), &config)?;
        Ok(Response::new(crate::terminal::command::run(
            request,
            &directory,
            &config.env,
            self.shutdown.subscribe(),
        )?))
    }

    async fn upload(
        &self,
        request: Request<tonic::Streaming<UploadRequest>>,
    ) -> Result<Response<Self::UploadStream>, Status> {
        use tokio::io::AsyncWriteExt;
        self.auth.authorize(&request)?;
        let mut requests = request.into_inner();
        let first = requests
            .message()
            .await?
            .ok_or_else(|| Status::invalid_argument("upload start is required"))?;
        let Some(upload_request::Request::Start(start)) = first.request else {
            return Err(Status::invalid_argument(
                "first upload message must be start",
            ));
        };
        let name = start
            .name
            .ok_or_else(|| Status::invalid_argument("upload name is required"))?;
        if !tty7_common::path_spelling::safe_local_name(&name)
            || cfg!(windows) && name.contains(':')
        {
            return Err(Status::invalid_argument("invalid upload name"));
        }
        let size = start
            .size
            .ok_or_else(|| Status::invalid_argument("upload size is required"))?;
        let container = tty7_common::paths::temp_dir()
            .join("clipboard")
            .join(format!("paste-{}", uuid::Uuid::new_v4()));
        let destination = container.join(name);
        let staging = container.join(".upload");
        tokio::fs::create_dir_all(&container)
            .await
            .map_err(io_status)?;
        let file = if start.directory {
            tokio::fs::create_dir(&staging).await.map_err(io_status)?;
            None
        } else {
            Some(
                tokio::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&staging)
                    .await
                    .map_err(io_status)?,
            )
        };
        let (sender, receiver) = mpsc::channel(32);
        sender
            .send(Ok(UploadStarted {
                path: Some(destination.to_string_lossy().into_owned()),
            }))
            .await
            .unwrap();
        let mut shutdown = self.shutdown.subscribe();
        tokio::spawn(async move {
            let mut file = file;
            let mut remaining = if start.directory { 0 } else { size };
            let result = async {
                loop {
                    let next = tokio::select! {
                        _ = sender.closed() => return Err(Status::cancelled("upload cancelled")),
                        _ = shutdown.changed() => return Err(Status::unavailable("server is stopping")),
                        next = requests.message() => next?,
                    };
                    let Some(next) = next else { break };
                    match next.request {
                        Some(upload_request::Request::Entry(entry)) if start.directory => {
                            if remaining != 0 { return Err(Status::failed_precondition("previous file is incomplete")); }
                            if let Some(mut previous) = file.take() { previous.flush().await.map_err(io_status)?; previous.sync_all().await.map_err(io_status)?; }
                            if entry.path.is_empty() || entry.path.iter().any(|part| !tty7_common::path_spelling::safe_local_name(part) || cfg!(windows) && part.contains(':')) {
                                return Err(Status::invalid_argument("invalid upload entry path"));
                            }
                            let mut path = staging.clone();
                            for part in entry.path { path.push(part); }
                            match entry.size {
                                Some(size) => {
                                    file = Some(tokio::fs::OpenOptions::new().write(true).create_new(true).open(path).await.map_err(io_status)?);
                                    remaining = size;
                                }
                                None => tokio::fs::create_dir(path).await.map_err(io_status)?,
                            }
                        }
                        Some(upload_request::Request::Chunk(bytes)) => {
                            if bytes.len() as u64 > remaining { return Err(Status::invalid_argument("upload exceeds declared file size")); }
                            file.as_mut().ok_or_else(|| Status::failed_precondition("upload has no current file"))?
                                .write_all(&bytes).await.map_err(io_status)?;
                            remaining -= bytes.len() as u64;
                        }
                        _ => return Err(Status::invalid_argument("invalid upload message")),
                    }
                }
                if remaining != 0 { return Err(Status::failed_precondition("upload is incomplete")); }
                if let Some(mut file) = file.take() { file.flush().await.map_err(io_status)?; file.sync_all().await.map_err(io_status)?; }
                tokio::fs::rename(&staging, &destination).await.map_err(io_status)?;
                Ok::<_, Status>(())
            }.await;
            if let Err(error) = result {
                drop(file);
                let _ = tokio::fs::remove_dir_all(container).await;
                let _ = sender.send(Err(error)).await;
            }
        });
        Ok(Response::new(ReceiverStream::new(receiver)))
    }

    async fn split_pane(
        &self,
        request: Request<SplitPaneRequest>,
    ) -> Result<Response<Tab>, Status> {
        self.auth.authorize(&request)?;
        let (created, running) = self.split_pane(request.into_inner()).await?;
        if let Some((terminal, output)) = running {
            self.follow(terminal, output, None);
        }
        Ok(Response::new(created.tab.unwrap()))
    }

    async fn set_split_ratios(
        &self,
        request: Request<SetSplitRatiosRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        self.auth.authorize(&request)?;
        let _operation = self.operations.clone().lock_owned().await;
        let changes = request
            .into_inner()
            .changes
            .into_iter()
            .map(|request| {
                let id = required_id(request.tab_id)?;
                let ratio = request
                    .ratio
                    .filter(|ratio| ratio.is_finite() && (0.05..=0.95).contains(ratio))
                    .ok_or_else(|| {
                        Status::invalid_argument("split ratio must be between 0.05 and 0.95")
                    })?;
                let path = request
                    .path
                    .into_iter()
                    .map(|side| {
                        LayoutSide::try_from(side)
                            .ok()
                            .filter(|side| *side != LayoutSide::Unspecified)
                            .ok_or_else(|| Status::invalid_argument("invalid layout side"))
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                Ok((id, ratio, path))
            })
            .collect::<Result<Vec<_>, Status>>()?;
        self.store
            .edit(true, move |data| {
                for (id, ratio, path) in changes {
                    let mut node = data.tab_mut(&id)?.layout.as_mut().unwrap();
                    for side in path {
                        let pane_layout::Node::Split(split) = node.node.as_mut().unwrap() else {
                            return Err(Status::not_found("split path not found"));
                        };
                        node = match side {
                            LayoutSide::A => split.a.as_mut().unwrap(),
                            LayoutSide::B => split.b.as_mut().unwrap(),
                            LayoutSide::Unspecified => unreachable!(),
                        };
                    }
                    let pane_layout::Node::Split(split) = node.node.as_mut().unwrap() else {
                        return Err(Status::failed_precondition("layout path points to a pane"));
                    };
                    split.ratio = Some(ratio);
                }
                Ok(())
            })
            .await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn move_pane(
        &self,
        request: Request<MovePaneRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        self.auth.authorize(&request)?;
        let _operation = self.operations.clone().lock_owned().await;
        let request = request.into_inner();
        let id = required_id(request.pane_id)?;
        let (target_pane, target_tab) = match request.target {
            Some(move_pane_request::Target::ToPaneId(target)) => {
                (Some(required_id(Some(target))?), None)
            }
            Some(move_pane_request::Target::ToTabId(target)) => {
                (None, Some(required_id(Some(target))?))
            }
            None => return Err(Status::invalid_argument("target is required")),
        };
        if target_pane.as_ref() == Some(&id) {
            return Err(Status::invalid_argument(
                "source and target panes must differ",
            ));
        }
        let axis = request
            .axis
            .and_then(|axis| SplitAxis::try_from(axis).ok())
            .filter(|axis| *axis != SplitAxis::Unspecified)
            .ok_or_else(|| Status::invalid_argument("split axis is required"))?;
        let first = request
            .first
            .ok_or_else(|| Status::invalid_argument("split side is required"))?;
        self.store
            .edit(true, move |data| {
                data.pane(&id)?;
                let source = data
                    .tab_of(&id)
                    .ok_or_else(|| Status::not_found("source pane not found"))?
                    .id
                    .clone()
                    .unwrap();
                let destination = match target_tab {
                    Some(id) => id,
                    None => data
                        .tab_of(target_pane.as_ref().unwrap())
                        .ok_or_else(|| Status::not_found("target pane not found"))?
                        .id
                        .clone()
                        .unwrap(),
                };
                if data.workspace_of(&source).id != data.workspace_of(&destination).id {
                    return Err(Status::invalid_argument(
                        "panes must belong to the same workspace",
                    ));
                }
                let layout = data.tab_mut(&source)?.layout.take().unwrap();
                if let Some(layout) = crate::state::remove_pane(layout, &id) {
                    data.tab_mut(&source)?.layout = Some(layout);
                } else {
                    if source == destination {
                        return Err(Status::failed_precondition("tab has no other pane"));
                    }
                    data.state
                        .tabs
                        .retain(|tab| tab.id.as_ref() != Some(&source));
                    for workspace in &mut data.state.workspaces {
                        workspace.tab_ids.retain(|id| id != &source);
                    }
                    data.folder_entries.remove(&source);
                }
                let layout = data.tab_mut(&destination)?.layout.as_mut().unwrap();
                let target = match target_pane {
                    Some(id) => layout_leaf(layout, &id).unwrap(),
                    None => layout,
                };
                let old = target.clone();
                let moved = PaneLayout {
                    node: Some(pane_layout::Node::PaneId(id)),
                };
                let (a, b) = if first { (moved, old) } else { (old, moved) };
                *target = PaneLayout {
                    node: Some(pane_layout::Node::Split(
                        pane_layout::Split {
                            axis: Some(axis as i32),
                            ratio: Some(0.5),
                            a: Some(a.into()),
                            b: Some(b.into()),
                        }
                        .into(),
                    )),
                };
                Ok(())
            })
            .await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn merge_tabs(
        &self,
        request: Request<MergeTabsRequest>,
    ) -> Result<Response<Tab>, Status> {
        self.auth.authorize(&request)?;
        let _operation = self.operations.clone().lock_owned().await;
        let request = request.into_inner();
        let source = required_id(request.tab_id)?;
        let (target_pane, target_tab) = match request.target {
            Some(merge_tabs_request::Target::ToPaneId(target)) => {
                (Some(required_id(Some(target))?), None)
            }
            Some(merge_tabs_request::Target::ToTabId(target)) => {
                (None, Some(required_id(Some(target))?))
            }
            None => return Err(Status::invalid_argument("target is required")),
        };
        let axis = request
            .axis
            .and_then(|axis| SplitAxis::try_from(axis).ok())
            .filter(|axis| *axis != SplitAxis::Unspecified)
            .ok_or_else(|| Status::invalid_argument("split axis is required"))?;
        let first = request
            .first
            .ok_or_else(|| Status::invalid_argument("split side is required"))?;
        Ok(Response::new(
            self.store
                .edit(true, move |data| {
                    let destination = match target_tab {
                        Some(id) => id,
                        None => data
                            .tab_of(target_pane.as_ref().unwrap())
                            .ok_or_else(|| Status::not_found("target pane not found"))?
                            .id
                            .clone()
                            .unwrap(),
                    };
                    if source == destination {
                        return Err(Status::invalid_argument("tabs must differ"));
                    }
                    if data.workspace_of(&source).id != data.workspace_of(&destination).id {
                        return Err(Status::invalid_argument(
                            "tabs must belong to the same workspace",
                        ));
                    }
                    let moved = data.tab_mut(&source)?.layout.take().unwrap();
                    data.state
                        .tabs
                        .retain(|tab| tab.id.as_ref() != Some(&source));
                    for workspace in &mut data.state.workspaces {
                        workspace.tab_ids.retain(|id| id != &source);
                    }
                    data.folder_entries.remove(&source);
                    let tab = data.tab_mut(&destination)?;
                    let layout = tab.layout.as_mut().unwrap();
                    let target = match target_pane {
                        Some(id) => layout_leaf(layout, &id).unwrap(),
                        None => layout,
                    };
                    let old = target.clone();
                    let (a, b) = if first { (moved, old) } else { (old, moved) };
                    *target = PaneLayout {
                        node: Some(pane_layout::Node::Split(
                            pane_layout::Split {
                                axis: Some(axis as i32),
                                ratio: Some(0.5),
                                a: Some(a.into()),
                                b: Some(b.into()),
                            }
                            .into(),
                        )),
                    };
                    Ok(tab.clone())
                })
                .await?,
        ))
    }

    async fn swap_panes(
        &self,
        request: Request<SwapPanesRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        self.auth.authorize(&request)?;
        let _operation = self.operations.clone().lock_owned().await;
        let request = request.into_inner();
        let id = required_id(request.pane_id)?;
        let other = required_id(request.other_pane_id)?;
        if id == other {
            return Err(Status::invalid_argument("panes must differ"));
        }
        self.store
            .edit(true, move |data| {
                data.pane(&id)?;
                data.pane(&other)?;
                let source = data
                    .tab_of(&id)
                    .ok_or_else(|| Status::not_found("source tab not found"))?
                    .id
                    .clone()
                    .unwrap();
                let destination = data
                    .tab_of(&other)
                    .ok_or_else(|| Status::not_found("target tab not found"))?
                    .id
                    .clone()
                    .unwrap();
                if data.workspace_of(&source).id != data.workspace_of(&destination).id {
                    return Err(Status::invalid_argument(
                        "panes must belong to the same workspace",
                    ));
                }
                for tab in data.state.tabs.iter_mut().filter(|tab| {
                    tab.id.as_ref() == Some(&source) || tab.id.as_ref() == Some(&destination)
                }) {
                    let mut nodes = vec![tab.layout.as_mut().unwrap()];
                    while let Some(node) = nodes.pop() {
                        match node.node.as_mut().unwrap() {
                            pane_layout::Node::PaneId(pane) if *pane == id => *pane = other.clone(),
                            pane_layout::Node::PaneId(pane) if *pane == other => *pane = id.clone(),
                            pane_layout::Node::PaneId(_) => {}
                            pane_layout::Node::Split(split) => {
                                nodes.push(split.a.as_mut().unwrap());
                                nodes.push(split.b.as_mut().unwrap());
                            }
                        }
                    }
                }
                Ok(())
            })
            .await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn restore_pane(
        &self,
        request: Request<RestorePaneRequest>,
    ) -> Result<Response<Pane>, Status> {
        self.auth.authorize(&request)?;
        let _operation = self.operations.clone().lock_owned().await;
        let request = request.into_inner();
        let id = required_id(request.pane_id)?;
        let size = validate_size(request.size)?;
        if self.terminals.lock().unwrap().contains_key(&id) {
            return Err(Status::already_exists("terminal is already running"));
        }
        let saved = self
            .store
            .saved_pane(&id)
            .await
            .ok_or_else(|| Status::not_found("saved pane not found"))?;
        let path = tty7_common::paths::config_path(&format!("scrollback/{id}.json")).unwrap();
        let snapshot = match tokio::fs::read(path).await {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|error| Status::internal(error.to_string()))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                TerminalSnapshot::default()
            }
            Err(error) => return Err(Status::internal(error.to_string())),
        };
        let (terminal, output, resume) = self.prepare_restore(saved, size, snapshot).await?;
        let pane = terminal.live.lock().unwrap().pane.clone();
        let result = self
            .store
            .edit(true, move |data| {
                data.state.panes.push(pane.clone());
                Ok(pane)
            })
            .await?;
        self.follow(terminal, output, resume);
        Ok(Response::new(result))
    }

    async fn paste_input(
        &self,
        request: Request<PasteInputRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        self.auth.authorize(&request)?;
        let request = request.into_inner();
        let terminal = self.terminal(&required_id(request.pane_id)?)?;
        let bracketed = terminal
            .live
            .lock()
            .unwrap()
            .modes
            .is_on(tty7_common::term_modes::BRACKETED_PASTE);
        let bytes = if bracketed {
            let mut bytes = b"\x1b[200~".to_vec();
            bytes.extend(request.data.into_iter().filter(|byte| *byte != 0x1b));
            bytes.extend_from_slice(b"\x1b[201~");
            bytes
        } else {
            request
                .data
                .into_iter()
                .filter(|byte| *byte != b'\r')
                .map(|byte| if byte == b'\n' { b'\r' } else { byte })
                .collect()
        };
        terminal.write(bytes).await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn watch_state(
        &self,
        request: Request<WatchStateRequest>,
    ) -> Result<Response<Self::WatchStateStream>, Status> {
        self.auth.authorize(&request)?;
        let (snapshot, mut changes) = self.store.subscribe().await;
        let (sender, receiver) = mpsc::channel(32);
        sender
            .send(Ok(StateEvent {
                event: Some(state_event::Event::Snapshot(snapshot)),
            }))
            .await
            .unwrap();
        let mut shutdown = self.shutdown.subscribe();
        tokio::spawn(async move {
            loop {
                let batch = tokio::select! {
                    _ = sender.closed() => return,
                    _ = shutdown.changed() => return,
                    batch = changes.recv() => batch,
                };
                match batch {
                    Ok(batch) => {
                        if sender
                            .send(Ok(StateEvent {
                                event: Some(state_event::Event::Changes(batch)),
                            }))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let _ = sender
                            .send(Err(Status::resource_exhausted(
                                "state subscriber fell behind",
                            )))
                            .await;
                        return;
                    }
                    Err(broadcast::error::RecvError::Closed) => return,
                }
            }
        });
        Ok(Response::new(ReceiverStream::new(receiver)))
    }

    async fn get_config(
        &self,
        request: Request<GetConfigRequest>,
    ) -> Result<Response<ServerConfig>, Status> {
        self.auth.authorize(&request)?;
        Ok(Response::new(self.store.snapshot().await.config.unwrap()))
    }

    async fn set_remote_access_enabled(
        &self,
        request: Request<SetRemoteAccessEnabledRequest>,
    ) -> Result<Response<RemoteAccessState>, Status> {
        self.auth.authorize(&request)?;
        let enabled = request
            .into_inner()
            .enabled
            .ok_or_else(|| Status::invalid_argument("enabled is required"))?;
        Ok(Response::new(
            self.mobile_access.set_enabled(self, enabled).await?,
        ))
    }

    async fn create_pairing(
        &self,
        request: Request<CreatePairingRequest>,
    ) -> Result<Response<PairingInfo>, Status> {
        self.auth.authorize(&request)?;
        Ok(Response::new(
            self.mobile_access.create_pairing(self).await?,
        ))
    }

    async fn cancel_pairing(
        &self,
        request: Request<CancelPairingRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        self.auth.authorize(&request)?;
        let secret = request
            .into_inner()
            .secret
            .ok_or_else(|| Status::invalid_argument("pairing secret is required"))?;
        self.mobile_access.cancel_pairing(self, &secret).await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn pair(
        &self,
        request: Request<PairRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let peer = *request
            .extensions()
            .get::<tty7_transport::iroh::EndpointId>()
            .ok_or_else(|| Status::unauthenticated("pairing requires an Iroh identity"))?;
        let request = request.into_inner();
        let secret = request
            .secret
            .ok_or_else(|| Status::invalid_argument("pairing secret is required"))?;
        let name = request
            .device_name
            .ok_or_else(|| Status::invalid_argument("device name is required"))?;
        let service = self.clone();
        tokio::spawn(async move {
            let _operation = service.operations.lock().await;
            service
                .mobile_access
                .pair(&service, peer, secret, name)
                .await
        })
        .await
        .map_err(|error| Status::internal(error.to_string()))??;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn revoke_device(
        &self,
        request: Request<RevokeDeviceRequest>,
    ) -> Result<Response<RemoteAccessState>, Status> {
        self.auth.authorize(&request)?;
        let id = request
            .into_inner()
            .device_id
            .ok_or_else(|| Status::invalid_argument("device ID is required"))?;
        let peer = id
            .parse()
            .map_err(|_| Status::invalid_argument("invalid device ID"))?;
        let service = self.clone();
        let access = tokio::spawn(async move {
            let _operation = service.operations.lock().await;
            service.mobile_access.revoke(&service, peer).await
        })
        .await
        .map_err(|error| Status::internal(error.to_string()))??;
        Ok(Response::new(access))
    }

    async fn set_config(
        &self,
        request: Request<SetConfigRequest>,
    ) -> Result<Response<ServerConfig>, Status> {
        self.auth.authorize(&request)?;
        let mut config = request
            .into_inner()
            .config
            .ok_or_else(|| Status::invalid_argument("config is required"))?;
        crate::config::validate(&mut config).await?;
        Ok(Response::new(
            self.store
                .edit(false, move |data| {
                    data.state.config = Some(config.clone());
                    Ok(config)
                })
                .await?,
        ))
    }

    async fn set_appearance(
        &self,
        request: Request<SetAppearanceRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        self.auth.authorize(&request)?;
        let dark = request
            .into_inner()
            .dark
            .ok_or_else(|| Status::invalid_argument("dark is required"))?;
        self.store
            .edit(false, move |data| {
                data.dark = dark;
                Ok(())
            })
            .await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn list_shells(
        &self,
        request: Request<ListShellsRequest>,
    ) -> Result<Response<ListShellsResponse>, Status> {
        self.auth.authorize(&request)?;
        let config = self.store.snapshot().await.config.unwrap();
        let inventory = tokio::task::spawn_blocking(move || crate::shells::inventory(&config))
            .await
            .map_err(|error| Status::internal(error.to_string()))?;
        Ok(Response::new(inventory))
    }

    async fn list_installed_agents(
        &self,
        request: Request<ListInstalledAgentsRequest>,
    ) -> Result<Response<ListInstalledAgentsResponse>, Status> {
        self.auth.authorize(&request)?;
        let overrides = self.store.snapshot().await.config.unwrap().agent_launch;
        let agents = tokio::task::spawn_blocking(move || {
            crate::agent::installed_on(&std::env::var_os("PATH").unwrap_or_default(), &overrides)
        })
        .await
        .map_err(|error| Status::internal(error.to_string()))?;
        Ok(Response::new(ListInstalledAgentsResponse {
            agents: agents.into_iter().map(|agent| agent as i32).collect(),
        }))
    }

    async fn list_hooks(
        &self,
        request: Request<ListHooksRequest>,
    ) -> Result<Response<ListHooksResponse>, Status> {
        self.auth.authorize(&request)?;
        let hooks = tokio::task::spawn_blocking(|| {
            use crate::agent_hooks::{HOOK_AGENTS, HookTarget};
            let target = HookTarget::local()
                .ok_or_else(|| Status::failed_precondition("hook directory is unavailable"))?;
            let hooks = HOOK_AGENTS
                .into_iter()
                .map(|agent| AgentHook {
                    agent: Some(agent as i32),
                    status: Some(crate::agent_hooks::hooks_state(&target, agent) as i32),
                    target: Some(crate::agent_hooks::target_display(agent, &target)),
                })
                .collect();
            Ok::<_, Status>(hooks)
        })
        .await
        .map_err(|error| Status::internal(error.to_string()))??;
        Ok(Response::new(ListHooksResponse { hooks }))
    }

    async fn set_hook(
        &self,
        request: Request<SetHookRequest>,
    ) -> Result<Response<SetHookResponse>, Status> {
        self.auth.authorize(&request)?;
        let request = request.into_inner();
        let agent = request
            .agent
            .and_then(|agent| AgentKind::try_from(agent).ok())
            .filter(|agent| *agent != AgentKind::Unspecified)
            .ok_or_else(|| Status::invalid_argument("agent is required"))?;
        let installed = request
            .installed
            .ok_or_else(|| Status::invalid_argument("installed is required"))?;
        let (result, hook) = tokio::task::spawn_blocking(move || {
            use crate::agent_hooks::{HOOK_AGENTS, HookTarget};
            let target = HookTarget::local()
                .ok_or_else(|| Status::failed_precondition("hook directory is unavailable"))?;
            if !HOOK_AGENTS.contains(&agent) {
                return Err(Status::unimplemented("agent does not support hooks"));
            }
            let result = if installed {
                crate::agent_hooks::install_hooks(&target, agent)
            } else {
                crate::agent_hooks::uninstall_hooks(&target, agent)
            }
            .map_err(|error| Status::internal(error.to_string()))?;
            Ok::<_, Status>((
                result,
                AgentHook {
                    agent: Some(agent as i32),
                    status: Some(crate::agent_hooks::hooks_state(&target, agent) as i32),
                    target: Some(crate::agent_hooks::target_display(agent, &target)),
                },
            ))
        })
        .await
        .map_err(|error| Status::internal(error.to_string()))??;
        Ok(Response::new(SetHookResponse {
            result: Some(result),
            hook: Some(hook),
        }))
    }

    async fn refresh_hooks(
        &self,
        request: Request<RefreshHooksRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        self.auth.authorize(&request)?;
        tokio::task::spawn_blocking(|| {
            let target = crate::agent_hooks::HookTarget::local()
                .ok_or_else(|| Status::failed_precondition("hook directory is unavailable"))?;
            crate::agent_hooks::refresh_hooks(&target);
            Ok::<_, Status>(())
        })
        .await
        .map_err(|error| Status::internal(error.to_string()))??;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn report_agent_event(
        &self,
        request: Request<ReportAgentEventRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        self.auth.authorize(&request)?;
        let request = request.into_inner();
        let id = required_id(request.pane_id.clone())?;
        request
            .event
            .and_then(|event| AgentEventKind::try_from(event).ok())
            .filter(|event| *event != AgentEventKind::Unspecified)
            .ok_or_else(|| Status::invalid_argument("agent event is required"))?;
        if let Some(agent) = request.agent {
            if AgentKind::try_from(agent)
                .ok()
                .is_none_or(|agent| agent == AgentKind::Unspecified)
            {
                return Err(Status::invalid_argument("invalid agent kind"));
            }
        }
        let reported = request
            .agent
            .and_then(|value| AgentKind::try_from(value).ok());
        let terminal = if matches!(reported, Some(AgentKind::Codex | AgentKind::PrimeAgent)) {
            let state = self.store.snapshot().await;
            let candidates: Vec<_> = state
                .panes
                .iter()
                .filter(|pane| pane.agent.as_ref().and_then(|agent| agent.kind) == request.agent)
                .collect();
            let owner = request.session_id.as_deref().and_then(|session| {
                candidates
                    .iter()
                    .find(|pane| {
                        pane.agent
                            .as_ref()
                            .and_then(|agent| agent.session_id.as_deref())
                            == Some(session)
                    })
                    .copied()
            });
            let owner = match owner {
                Some(owner) => owner,
                None => {
                    let cwd = request.cwd.as_deref().ok_or_else(|| {
                        Status::failed_precondition(
                            "first background hook needs a working directory",
                        )
                    })?;
                    let matches: Vec<_> = candidates
                        .into_iter()
                        .filter(|pane| pane.cwd.as_deref() == Some(cwd))
                        .collect();
                    match matches.as_slice() {
                        [owner] => *owner,
                        _ => {
                            return Err(Status::failed_precondition(
                                "background hook does not identify a unique pane",
                            ));
                        }
                    }
                }
            };
            self.terminal(owner.id.as_ref().unwrap())?
        } else {
            let terminal = self.terminal(&id)?;
            let pid = request
                .pid
                .ok_or_else(|| Status::invalid_argument("hook process ID is required"))?;
            let shell = terminal.pid;
            if !tokio::task::spawn_blocking(move || {
                crate::terminal::process::descends_from(pid, shell)
            })
            .await
            .map_err(|error| Status::internal(error.to_string()))?
            {
                return Err(Status::permission_denied(
                    "hook process does not belong to the pane",
                ));
            }
            terminal
        };
        let pane = {
            let mut live = terminal.live.lock().unwrap();
            if live.closed {
                return Err(Status::failed_precondition("terminal exited"));
            }
            if let (Some(current), Some(reported)) = (
                live.pane.agent.as_ref().and_then(|agent| agent.kind),
                request.agent,
            ) {
                if current != reported {
                    return Err(Status::failed_precondition(
                        "hook agent does not match the running agent",
                    ));
                }
            }
            let agent = live.pane.agent.get_or_insert_with(AgentState::default);
            agent.apply_event(&request);
            if let Some(cwd) = request.cwd {
                live.pane.cwd = Some(cwd);
                live.pane.git = None;
            }
            live.pane.clone()
        };
        self.store
            .edit(true, move |data| {
                data.update_pane(pane, false);
                Ok(())
            })
            .await?;
        self.refresh_git(terminal);
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn get_pane_processes(
        &self,
        request: Request<GetPaneProcessesRequest>,
    ) -> Result<Response<PaneProcesses>, Status> {
        self.auth.authorize(&request)?;
        let terminal = self.terminal(&required_id(request.into_inner().pane_id)?)?;
        let result = tokio::task::spawn_blocking(move || terminal.processes())
            .await
            .map_err(|error| Status::internal(error.to_string()))?;
        Ok(Response::new(result))
    }

    async fn watch_window_requests(
        &self,
        request: Request<WatchWindowRequestsRequest>,
    ) -> Result<Response<Self::WatchWindowRequestsStream>, Status> {
        self.auth.authorize(&request)?;
        let (sender, receiver) = mpsc::channel(32);
        let mut windows = self.windows.lock().unwrap();
        windows.retain(|sender| !sender.is_closed());
        windows.push(sender);
        Ok(Response::new(ReceiverStream::new(receiver)))
    }

    async fn open_window(
        &self,
        request: Request<OpenWindowRequest>,
    ) -> Result<Response<OpenWindowResponse>, Status> {
        self.auth.authorize(&request)?;
        let request = request.into_inner();
        let workspace_id = request
            .workspace_id
            .map(|id| required_id(Some(id)))
            .transpose()?;
        let target = {
            let mut windows = self.windows.lock().unwrap();
            windows.retain(|sender| !sender.is_closed());
            windows.last().cloned()
        };
        let delivered = match target {
            Some(target) => target
                .send(Ok(WindowRequest {
                    path: request.path,
                    workspace_id,
                }))
                .await
                .is_ok(),
            None => false,
        };
        Ok(Response::new(OpenWindowResponse { delivered }))
    }

    async fn handoff(
        &self,
        request: Request<HandoffRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        self.auth.authorize(&request)?;
        #[cfg(not(unix))]
        {
            let _ = request;
            Err(Status::unimplemented(
                "process handoff is only supported on Unix",
            ))
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let exe = request
                .into_inner()
                .exe
                .ok_or_else(|| Status::invalid_argument("executable is required"))?;
            let metadata = tokio::fs::metadata(&exe).await.map_err(io_status)?;
            if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
                return Err(Status::invalid_argument(
                    "handoff target must be executable",
                ));
            }
            *self.handoff.lock().unwrap() = Some(PathBuf::from(exe));
            let _ = self.shutdown.send(true);
            Ok(Response::new(pbjson_types::Empty {}))
        }
    }
}

fn layout_leaf<'a>(layout: &'a mut PaneLayout, id: &str) -> Option<&'a mut PaneLayout> {
    if matches!(layout.node.as_ref().unwrap(), pane_layout::Node::PaneId(pane) if pane == id) {
        return Some(layout);
    }
    match layout.node.as_mut().unwrap() {
        pane_layout::Node::PaneId(_) => None,
        pane_layout::Node::Split(split) => layout_leaf(split.a.as_mut().unwrap(), id)
            .or_else(|| layout_leaf(split.b.as_mut().unwrap(), id)),
    }
}

fn working_directory(cwd: Option<&str>, config: &ServerConfig) -> Result<PathBuf, Status> {
    if let Some(cwd) = cwd {
        return Ok(PathBuf::from(cwd));
    }
    let configured = config.working_directory.as_ref().unwrap();
    match WorkingDirectoryStrategy::try_from(configured.strategy.unwrap()).unwrap() {
        WorkingDirectoryStrategy::Inherit => {
            std::env::current_dir().map_err(|error| Status::internal(error.to_string()))
        }
        WorkingDirectoryStrategy::Home => std::env::home_dir()
            .ok_or_else(|| Status::failed_precondition("home directory is unavailable")),
        WorkingDirectoryStrategy::Custom => Ok(PathBuf::from(&configured.path)),
        WorkingDirectoryStrategy::Unspecified => unreachable!(),
    }
}

fn io_status(error: std::io::Error) -> Status {
    match error.kind() {
        std::io::ErrorKind::NotFound => Status::not_found(error.to_string()),
        std::io::ErrorKind::PermissionDenied => Status::permission_denied(error.to_string()),
        std::io::ErrorKind::AlreadyExists => Status::already_exists(error.to_string()),
        std::io::ErrorKind::InvalidInput | std::io::ErrorKind::InvalidData => {
            Status::invalid_argument(error.to_string())
        }
        std::io::ErrorKind::NotADirectory
        | std::io::ErrorKind::IsADirectory
        | std::io::ErrorKind::DirectoryNotEmpty => Status::failed_precondition(error.to_string()),
        _ => Status::internal(error.to_string()),
    }
}

pub async fn serve(
    #[cfg(unix)] inheritance: Option<(std::os::fd::RawFd, std::os::fd::RawFd)>,
) -> anyhow::Result<()> {
    #[cfg(unix)]
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    #[cfg(unix)]
    let _seat = if let Some((_, seat)) = inheritance {
        // 交接继承同一进程已持有的服务锁。
        unsafe { tty7_common::singleton::adopt(seat) }
    } else {
        match tty7_common::singleton::claim() {
            tty7_common::singleton::Claim::Held(seat) => seat,
            tty7_common::singleton::Claim::Taken => return Ok(()),
            tty7_common::singleton::Claim::Unavailable(reason) => {
                anyhow::bail!("could not acquire server lock: {reason}")
            }
        }
    };
    #[cfg(not(unix))]
    let _seat = match tty7_common::singleton::claim() {
        tty7_common::singleton::Claim::Held(seat) => seat,
        tty7_common::singleton::Claim::Taken => return Ok(()),
        tty7_common::singleton::Claim::Unavailable(reason) => {
            anyhow::bail!("could not acquire server lock: {reason}")
        }
    };
    let directory = tty7_common::paths::prepare_config_dir()?;
    let config_path = directory.join("server.json");
    let mut settings = tty7_common::config::read_json::<crate::config::Settings>(&config_path)?
        .unwrap_or_else(|| crate::config::Settings {
            id: uuid::Uuid::nil(),
            dark: false,
            mobile: Default::default(),
            config: ServerConfig {
                working_directory: Some(WorkingDirectory {
                    strategy: Some(WorkingDirectoryStrategy::Inherit as i32),
                    path: String::new(),
                }),
                restore_session: Some(true),
                restore_agent_sessions: Some(true),
                ..Default::default()
            },
        });
    crate::config::validate(&mut settings.config).await?;
    if settings.id.is_nil() {
        settings.id = uuid::Uuid::new_v4();
        settings.save(&config_path)?;
    }
    let saved_path = directory.join("workspaces.json");
    let restore = settings.config.restore_session.unwrap();
    #[cfg(unix)]
    let restore = restore || inheritance.is_some();
    let saved = if restore {
        crate::saved::SavedState::load(&saved_path)?
    } else {
        crate::saved::SavedState::default()
    };
    let devices = &settings.mobile.devices;
    let enabled = settings.mobile.enabled;
    let state = State {
        revision: 0,
        workspaces: saved
            .workspaces
            .iter()
            .map(|workspace| Workspace {
                id: Some(workspace.id.clone()),
                name: workspace.name.clone(),
                tab_ids: workspace.tab_ids.clone(),
                groups: Some(workspace.groups.clone()),
            })
            .collect(),
        tabs: saved
            .tabs
            .iter()
            .map(|tab| Tab {
                id: Some(tab.id.clone()),
                name: tab.name.clone(),
                group_id: tab.group_id.clone(),
                auto_group: tab.auto_group.clone(),
                layout: Some(tab.layout.clone()),
            })
            .collect(),
        panes: Vec::new(),
        config: Some(settings.config.clone()),
        access: Some(RemoteAccessState {
            enabled,
            devices: devices.clone(),
            status: Some(RemoteAccessStatus {
                status: Some(remote_access_status::Status::Stopped(
                    pbjson_types::Empty {},
                )),
            }),
            pairing: None,
        }),
    };
    let token = uuid::Uuid::new_v4();
    let (socket, listener) = tty7_transport::tcp::listen(0).await?;
    #[cfg(unix)]
    let mut listener = listener;
    let (shutdown, _) = watch::channel(false);
    let service = Service {
        operations: Default::default(),
        auth: Arc::new(crate::auth::Auth::new(
            token,
            devices
                .iter()
                .map(|device| {
                    device
                        .id
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("paired device ID is missing"))?
                        .parse()
                        .map_err(anyhow::Error::from)
                })
                .collect::<anyhow::Result<_>>()?,
        )),
        store: Store::new(
            state,
            saved.clone(),
            settings,
            directory.clone(),
            !restore && saved_path.exists(),
        ),
        terminals: Default::default(),
        windows: Default::default(),
        handoff: Default::default(),
        shutdown,
        socket: socket.to_string(),
        started: Instant::now(),
        info: ServerInfo {
            instance: Some(uuid::Uuid::new_v4().to_string()),
            build: Some(env!("CARGO_PKG_VERSION").to_owned()),
            api_version: Some(1),
            features: if cfg!(unix) {
                vec!["handoff".into()]
            } else {
                Vec::new()
            },
            home: std::env::home_dir().map(|path| path.to_string_lossy().into_owned()),
            separator: Some(std::path::MAIN_SEPARATOR.to_string()),
        },
        mobile_access: crate::mobile_access::MobileAccess::new(),
    };
    #[cfg(unix)]
    if let Some((fd, _)) = inheritance {
        let carried = crate::handoff::read(fd)?;
        for record in carried {
            let master = crate::terminal::inherited::AdoptedMaster::from_fd(record.master_fd)?;
            let child = crate::terminal::inherited::AdoptedChild::new(record.pid);
            let (terminal, output) = Terminal::over_pty(
                Box::new(master),
                Box::new(child),
                record.pane.clone(),
                record.size,
                record.integration_dir,
            )?;
            {
                let mut live = terminal.live.lock().unwrap();
                live.restore(record.snapshot);
                live.osc.prompt = record.prompt;
            }
            service
                .store
                .edit(false, move |data| {
                    data.state.panes.push(record.pane);
                    Ok(())
                })
                .await?;
            service.follow(terminal, output, None);
        }
    }
    for tab in &saved.tabs {
        if let Err(error) = service.restore_tab(&tab.id).await {
            log::error!("tab restoration failed: {error}");
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
        use windows_sys::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
        let name = crate::stop_event_name(std::process::id(), token);
        let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, name.as_ptr()) };
        if event.is_null() {
            return Err(std::io::Error::last_os_error().into());
        }
        let event = unsafe { OwnedHandle::from_raw_handle(event) };
        let shutdown = service.shutdown.clone();
        std::thread::Builder::new()
            .name("tty7-stop".into())
            .spawn(move || {
                if unsafe { WaitForSingleObject(event.as_raw_handle(), INFINITE) } == WAIT_OBJECT_0
                {
                    shutdown.send_replace(true);
                }
            })?;
    }
    crate::config::publish_endpoint(std::num::NonZeroU16::new(socket.port()).unwrap(), token)?;
    loop {
        let mut stopping = service.shutdown.subscribe();
        if enabled {
            service.mobile_access.set_enabled(&service, true).await?;
        }
        let windows = service.windows.clone();
        service
            .router()
            .serve_with_incoming_shutdown(listener, async {
                #[cfg(unix)]
                tokio::select! {
                    _ = terminate.recv() => { service.shutdown.send_replace(true); }
                    _ = stopping.wait_for(|stopping| *stopping) => {}
                }
                #[cfg(windows)]
                let _ = stopping.wait_for(|stopping| *stopping).await;
                windows.lock().unwrap().clear();
            })
            .await?;
        service.mobile_access.stop().await;
        #[cfg(unix)]
        if let Some(exe) = service.handoff.lock().unwrap().take() {
            service.store.flush().await?;
            let terminals: Vec<_> = service
                .terminals
                .lock()
                .unwrap()
                .values()
                .cloned()
                .collect();
            if let Err(error) = crate::handoff::replace(&exe, &terminals) {
                log::error!("process handoff failed: {error}");
            }
            service.shutdown.send_replace(false);
            (_, listener) = tty7_transport::tcp::listen(socket.port()).await?;
            continue;
        }
        break;
    }
    let terminals: Vec<_> = service
        .terminals
        .lock()
        .unwrap()
        .values()
        .cloned()
        .collect();
    for terminal in terminals {
        let snapshot = terminal.snapshot().0;
        let path = directory.join(format!("scrollback/{}.json", terminal.id));
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::write(path, serde_json::to_vec(&snapshot)?).await?;
        terminal.live.lock().unwrap().managed_exit = true;
        terminal.kill().await?;
        terminal.wait_exit().await;
    }
    service.store.flush().await?;
    crate::config::clear_endpoint()?;
    Ok(())
}

async fn remove_scrollback(id: &str) -> Result<(), Status> {
    let path = tty7_common::paths::config_path(&format!("scrollback/{id}.json")).unwrap();
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io_status(error)),
    }
}
