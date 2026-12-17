use crate::agent::{AgentExt, AgentStateExt};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio::sync::{broadcast, mpsc, watch};
use tokio_stream::wrappers::ReceiverStream;
use tonic::codegen::http;
use tonic::service::{InterceptorLayer, LayerExt};
use tonic::{Request, Response, Status};
use tty7_proto::v1::tty7_service_server::Tty7Service;
use tty7_proto::v1::*;

use crate::notifications::Publisher;
use crate::state::{Store, required_id, validate_groups};
use crate::terminal::pane::{SizeAction, Terminal, Viewer, set_cwd, validate_size};

#[derive(Clone)]
pub struct Service {
    pub store: Arc<Store>,
    operations: Arc<tokio::sync::Mutex<()>>,
    pub auth: Arc<crate::auth::Auth>,
    pub terminals: Arc<Mutex<HashMap<String, Arc<Terminal>>>>,
    pub shutdown: watch::Sender<bool>,
    mobile_access: Arc<crate::mobile_access::MobileAccess>,
}

impl Service {
    pub(crate) fn router(&self) -> tonic::transport::server::Router {
        let rpc = tty7_service_server::Tty7ServiceServer::new(self.clone())
            .max_decoding_message_size(64 * 1024 * 1024)
            .max_encoding_message_size(64 * 1024 * 1024);
        let auth = self.auth.clone();
        let rpc = tower::ServiceBuilder::new()
            .map_request(|mut request: http::Request<tonic::body::Body>| {
                let uri = request.uri().clone();
                request.extensions_mut().insert(uri);
                request
            })
            .layer(InterceptorLayer::new(move |mut request: Request<()>| {
                if request
                    .extensions_mut()
                    .remove::<http::Uri>()
                    .unwrap()
                    .path()
                    != "/tty7.v1.Tty7Service/Pair"
                {
                    auth.authorize(&request)?;
                }
                Ok(request)
            }))
            .named_layer(rpc);
        tonic::transport::Server::builder().add_service(rpc)
    }

    async fn prepare_restore(
        &self,
        saved: crate::saved::SavedPane,
        size: TerminalSize,
        snapshot: Vec<u8>,
    ) -> Result<(Arc<Terminal>, mpsc::Receiver<TerminalEvent>, Option<String>), Status> {
        let state = self.store.snapshot().await;
        let restore_agent = state
            .settings
            .as_ref()
            .unwrap()
            .restore_agent_sessions
            .unwrap();
        let tab = state.tabs.iter().find(|tab| {
            tab.layout
                .as_ref()
                .unwrap()
                .pane_ids()
                .contains(&saved.id.as_str())
        });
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
        terminal.live.lock().unwrap().restore(snapshot)?;
        let resume = if restore_agent {
            saved.agent.and_then(|agent| {
                let kind = AgentKind::from_str_name(&agent.kind)?;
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
        for pane_id in tab.layout.as_ref().unwrap().pane_ids() {
            let saved = self.store.saved_pane(pane_id).await.unwrap();
            let result = async {
                let path =
                    tty7_common::paths::config_path(&format!("scrollback/{pane_id}.snap")).unwrap();
                let snapshot = match tokio::fs::read(path).await {
                    Ok(bytes) => bytes,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                    Err(error) => return Err(io_status(error)),
                };
                let (cols, rows) = if snapshot.is_empty() {
                    (120, 30)
                } else {
                    tty7_ghostty::SnapshotDecoder::new(std::io::Cursor::new(snapshot.clone()))
                        .and_then(|decoder| decoder.ready())
                        .and_then(|terminal| terminal.size())
                        .map_err(|error| Status::internal(error.to_string()))?
                };
                let size = validate_size(Some(TerminalSize {
                    cols: Some(cols as u32),
                    rows: Some(rows as u32),
                    cell_w: 8,
                    cell_h: 16,
                }))?;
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
        start: PaneStart,
        workspace: Option<String>,
        id: String,
    ) -> Result<(Arc<Terminal>, mpsc::Receiver<TerminalEvent>), Status> {
        let settings = self.store.snapshot().await.settings.unwrap();
        Terminal::spawn(id, start, workspace, settings).await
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
                        validate_start(start)?,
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
                    let moving_first = layout.pane_ids()[0] == pane_id;
                    if let Some(layout) = crate::state::remove_pane(layout, &pane_id) {
                        if moving_first {
                            let group = crate::state::auto_group(data.pane(layout.pane_ids()[0])?);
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
                if let Some(cwd) = cwd {
                    set_cwd(pane, &cwd);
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
            .find(|tab| {
                tab.layout
                    .as_ref()
                    .unwrap()
                    .pane_ids()
                    .contains(&id.as_str())
            })
            .ok_or_else(|| Status::failed_precondition("pane does not belong to a tab"))?;
        let tab_id = tab.id.clone().unwrap();
        let workspace = state
            .workspaces
            .iter()
            .find(|workspace| workspace.tab_ids.contains(&tab_id))
            .unwrap()
            .id
            .clone();
        let mut start = request.start.unwrap_or_default();
        if start.size.is_none() {
            start.size = Some(self.terminal(&id)?.live.lock().unwrap().size.clone());
        }
        let mut start = validate_start(start)?;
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
            let cwd = terminal.live.lock().unwrap().pane.cwd.clone();
            let Some(cwd) = cwd else {
                return;
            };
            let query = cwd.clone();
            let git = match tokio::task::spawn_blocking(move || {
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
            };
            let pane = {
                let mut live = terminal.live.lock().unwrap();
                if live.closed || live.pane.cwd.as_ref() != Some(&cwd) {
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
        let service = self.clone();
        tokio::spawn(async move {
            while let Some(event) = output.recv().await {
                {
                    match event.event.unwrap() {
                        terminal_event::Event::Output(bytes) => {
                            let state = service.store.snapshot().await;
                            let config = state.settings.as_ref().unwrap();
                            let publisher = Publisher {
                                channel: &service.store.events,
                                state: &state,
                                pane_id: &terminal.id,
                            };
                            let mut aliases = crate::agent::launch_aliases(&config.agent_launch);
                            aliases.extend(config.agent_commands.clone());
                            let parsed = (|| -> Result<_, Status> {
                                use tty7_ghostty::*;
                                let mut live = terminal.live.lock().unwrap();
                                let before = live.pane.clone();
                                for option in [
                                    GHOSTTY_TERMINAL_OPT_KITTY_IMAGE_MEDIUM_FILE,
                                    GHOSTTY_TERMINAL_OPT_KITTY_IMAGE_MEDIUM_SHARED_MEM,
                                ] {
                                    unsafe {
                                        live.screen
                                            .terminal
                                            .set_option(option, (&true as *const bool).cast())
                                    }
                                    .map_err(|error| Status::internal(error.to_string()))?;
                                }
                                let directory = std::env::temp_dir().to_string_lossy().into_owned();
                                let directory = GhosttyString {
                                    ptr: directory.as_ptr(),
                                    len: directory.len(),
                                };
                                unsafe {
                                    live.screen.terminal.set_option(
                                        GHOSTTY_TERMINAL_OPT_KITTY_IMAGE_MEDIUM_TEMP_FILE,
                                        (&directory as *const GhosttyString).cast(),
                                    )
                                }
                                .map_err(|error| Status::internal(error.to_string()))?;
                                let images = live
                                    .screen
                                    .image_generation()
                                    .map_err(|error| Status::internal(error.to_string()))?;
                                let mut at = 0;
                                let mut refresh_git = false;
                                while at < bytes.len() {
                                    let stop = live
                                        .screen
                                        .terminal
                                        .write_until(
                                            &bytes[at..],
                                            GHOSTTY_TERMINAL_BOUNDARY_OSC_END as u32,
                                        )
                                        .map_err(|error| Status::internal(error.to_string()))?;
                                    let next = at + stop.consumed;
                                    let _ = terminal.events.send(TerminalEvent {
                                        event: Some(terminal_event::Event::Output(
                                            bytes[at..next].to_vec(),
                                        )),
                                    });
                                    at = next;
                                    let prompts = std::mem::take(
                                        &mut live.screen.effects.lock().unwrap().prompts,
                                    );
                                    for (kind, command, exit) in prompts {
                                        let crate::terminal::pane::Live {
                                            pane, osc, notices, ..
                                        } = &mut *live;
                                        let hook_reported =
                                            pane.agent.as_ref().is_some_and(|a| a.hook_reported);
                                        if kind == GHOSTTY_SEMANTIC_PROMPT_OUTPUT_START {
                                            notices.command_started();
                                        }
                                        refresh_git |= kind == GHOSTTY_SEMANTIC_PROMPT_COMMAND_END;
                                        for event in
                                            osc.semantic(pane, kind, command, exit, &aliases)
                                        {
                                            if let Some(terminal_event::Event::CommandFinished(
                                                result,
                                            )) = &event.event
                                            {
                                                notices.command_finished(
                                                    &publisher,
                                                    result,
                                                    hook_reported,
                                                );
                                            }
                                            let _ = terminal.events.send(event);
                                        }
                                    }
                                    let unknown = std::mem::take(
                                        &mut live.screen.effects.lock().unwrap().unknown,
                                    );
                                    let mut notes = std::mem::take(
                                        &mut live.screen.effects.lock().unwrap().notifications,
                                    );
                                    for unknown in unknown {
                                        for event in live.osc.unknown(&unknown, &mut notes) {
                                            let _ = terminal.events.send(event);
                                        }
                                    }
                                    let agent = live.pane.agent.as_ref().and_then(|a| a.kind);
                                    for note in notes {
                                        live.notices.program(&publisher, agent, note);
                                    }
                                    for event in std::mem::take(
                                        &mut live.screen.effects.lock().unwrap().events,
                                    ) {
                                        let _ = terminal.events.send(event);
                                    }
                                }
                                let title = live
                                    .screen
                                    .string(GHOSTTY_TERMINAL_DATA_TITLE)
                                    .map_err(|error| Status::internal(error.to_string()))?;
                                live.pane.terminal_title = (!title.is_empty()).then_some(title);
                                if let Some(cwd) = live
                                    .screen
                                    .cwd(cfg!(windows))
                                    .map_err(|error| Status::internal(error.to_string()))?
                                {
                                    set_cwd(&mut live.pane, &cwd);
                                }
                                refresh_git |= before.cwd != live.pane.cwd;
                                if images
                                    != live
                                        .screen
                                        .image_generation()
                                        .map_err(|error| Status::internal(error.to_string()))?
                                {
                                    let snapshot = live.snapshot()?;
                                    let _ = terminal.events.send(TerminalEvent {
                                        event: Some(terminal_event::Event::Snapshot(snapshot)),
                                    });
                                }
                                let replies = std::mem::take(
                                    &mut live.screen.effects.lock().unwrap().replies,
                                );
                                Ok((live.pane.clone(), before != live.pane, refresh_git, replies))
                            })();
                            let (pane, changed, refresh_git, replies) = match parsed {
                                Ok(result) => result,
                                Err(error) => {
                                    log::error!("terminal parsing failed: {error}");
                                    continue;
                                }
                            };
                            if !replies.is_empty() {
                                let _ = terminal.write(replies).await;
                            }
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
                        _ => unreachable!(),
                    }
                }
            }
        });
    }
}

#[tonic::async_trait]
impl Tty7Service for Service {
    type WatchEventsStream = ReceiverStream<Result<ServerEvent, Status>>;
    type ListShellsStream =
        std::pin::Pin<Box<dyn tokio_stream::Stream<Item = Result<ShellInfo, Status>> + Send>>;
    type TerminalStream = ReceiverStream<Result<TerminalEvent, Status>>;
    type ExecuteCommandStream = ReceiverStream<Result<ExecuteCommandResponse, Status>>;
    type RunCommandStream = ReceiverStream<Result<RunCommandResponse, Status>>;
    type UploadStream = ReceiverStream<Result<UploadStarted, Status>>;

    async fn get_state(&self, _: Request<GetStateRequest>) -> Result<Response<State>, Status> {
        Ok(Response::new(self.store.snapshot().await))
    }

    async fn get_server_info(
        &self,
        _: Request<GetServerInfoRequest>,
    ) -> Result<Response<ServerInfo>, Status> {
        Ok(Response::new(ServerInfo {
            api_version: Some(tty7_proto::API_VERSION),
            version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        }))
    }

    async fn ping(&self, _: Request<PingRequest>) -> Result<Response<pbjson_types::Empty>, Status> {
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn create_workspace(
        &self,
        request: Request<CreateWorkspaceRequest>,
    ) -> Result<Response<Workspace>, Status> {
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
                tab.layout
                    .as_ref()
                    .unwrap()
                    .pane_ids()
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
        let operation = self.operations.clone().lock_owned().await;
        let id = required_id(request.into_inner().tab_id)?;
        let state = self.store.snapshot().await;
        let tab = state
            .tabs
            .iter()
            .find(|tab| tab.id.as_ref() == Some(&id))
            .ok_or_else(|| Status::not_found("tab not found"))?;
        let panes: Vec<String> = tab
            .layout
            .as_ref()
            .unwrap()
            .pane_ids()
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
        let _operation = self.operations.clone().lock_owned().await;
        let request = request.into_inner();
        let workspace = request
            .workspace_id
            .map(|id| required_id(Some(id)))
            .transpose()?;
        let start = validate_start(
            request
                .start
                .ok_or_else(|| Status::invalid_argument("start is required"))?,
        )?;
        if let Some(workspace) = &workspace {
            if !self
                .store
                .snapshot()
                .await
                .workspaces
                .iter()
                .any(|value| value.id.as_ref() == Some(workspace))
            {
                return Err(Status::not_found("workspace not found"));
            }
        }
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
        let request = request.into_inner();
        self.terminal(&required_id(request.pane_id)?)?
            .write(request.data)
            .await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn send_key(
        &self,
        request: Request<SendKeyRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let request = request.into_inner();
        let terminal = self.terminal(&required_id(request.pane_id)?)?;
        let bytes = {
            use tty7_ghostty::*;
            let key = GhosttyKey::try_from(request.key)
                .map_err(|_| Status::invalid_argument("invalid key"))?;
            let mods = GhosttyMods::try_from(request.mods)
                .map_err(|_| Status::invalid_argument("invalid key modifiers"))?;
            let mut event = KeyEvent::new(GHOSTTY_KEY_ACTION_PRESS, key, mods, &request.text)
                .map_err(|error| Status::invalid_argument(error.to_string()))?;
            let mut chars = request.text.chars();
            if let (Some(ch), None) = (chars.next(), chars.next()) {
                event
                    .set_unshifted_codepoint(ch)
                    .map_err(|error| Status::invalid_argument(error.to_string()))?;
            }
            let mut encoder =
                KeyEncoder::new().map_err(|error| Status::internal(error.to_string()))?;
            encoder
                .set_from_terminal(&terminal.live.lock().unwrap().screen.terminal)
                .map_err(|error| Status::internal(error.to_string()))?;
            unsafe {
                encoder.set_option(
                    GHOSTTY_KEY_ENCODER_OPT_MACOS_OPTION_AS_ALT,
                    (&GHOSTTY_OPTION_AS_ALT_TRUE as *const GhosttyOptionAsAlt).cast(),
                )
            }
            .map_err(|error| Status::internal(error.to_string()))?;
            let mut bytes = Vec::new();
            encoder
                .encode(&event, &mut bytes)
                .map_err(|error| Status::internal(error.to_string()))?;
            bytes
        };
        if !bytes.is_empty() {
            terminal.write(bytes).await?;
        }
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn terminal(
        &self,
        request: Request<tonic::Streaming<TerminalInput>>,
    ) -> Result<Response<Self::TerminalStream>, Status> {
        let mobile_id = request
            .extensions()
            .get::<tty7_transport::iroh::EndpointId>()
            .map(ToString::to_string);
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
        let mobile_name = match mobile_id {
            Some(id) => Some(self.store.device_name(&id).await?),
            None => None,
        };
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
        let viewer = Viewer {
            id: uuid::Uuid::new_v4(),
            mobile_name,
            clipboard: open.allow_remote_clipboard_write,
        };
        let writable = mode == TerminalMode::Control;
        let service = self.clone();
        let mut shutdown = self.shutdown.subscribe();
        let (sender, receiver) = mpsc::channel(32);
        tokio::spawn(async move {
            let start = async {
                if writable && (open.claim_size || viewer.mobile_name.is_none()) {
                    let action = if open.claim_size {
                        SizeAction::Claim(open.size)
                    } else {
                        SizeAction::Prefer(open.size)
                    };
                    terminal.update_size(&viewer, action).await?;
                }
                let mut live = terminal.live.lock().unwrap();
                let snapshot = live.snapshot()?;
                let (transfer, initial) = crate::terminal::screen::SnapshotTransfer::new(snapshot);
                let initial_events = [
                    terminal_event::Event::Snapshot(initial),
                    terminal_event::Event::Size(live.size),
                    terminal_event::Event::Prompt(live.osc.prompt.clone()),
                    terminal_event::Event::Control(live.control(viewer.id)),
                ];
                Ok::<_, Status>((terminal.events.subscribe(), transfer, initial_events))
            }
            .await;
            if let Some(output) = output {
                service.follow(terminal.clone(), output, None);
            }
            let (mut events, mut transfer, initial_events) = match start {
                Ok(initial) => initial,
                Err(error) => {
                    if writable {
                        let _ = terminal.update_size(&viewer, SizeAction::Close).await;
                    }
                    let _ = sender.send(Err(error)).await;
                    return;
                }
            };
            for event in created
                .into_iter()
                .map(terminal_event::Event::Created)
                .chain(initial_events)
            {
                if sender
                    .send(Ok(TerminalEvent { event: Some(event) }))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            let mut clear_pending = false;
            loop {
                let mut result = tokio::select! {
                    _ = sender.closed() => break,
                    _ = shutdown.changed() => break,
                    received = input.message() => {
                        match received {
                            Ok(Some(message)) => match message.payload {
                                Some(terminal_input::Payload::History(generation)) => {
                                    if let Some(part) = transfer.next(generation) {
                                        if sender.send(Ok(TerminalEvent { event: Some(terminal_event::Event::History(part)) })).await.is_err() { break; }
                                    }
                                    Ok(())
                                }
                                Some(terminal_input::Payload::Input(bytes)) if writable => {
                                    terminal.write(bytes).await
                                }
                                Some(terminal_input::Payload::Paste(bytes)) if writable => {
                                    terminal.paste(&bytes).await
                                }
                                Some(terminal_input::Payload::ClearScrollback(_)) if writable => {
                                    clear_pending = true;
                                    Ok(())
                                }
                                Some(terminal_input::Payload::ClaimSize(size)) if writable => {
                                    terminal.update_size(&viewer, SizeAction::Claim(Some(size))).await
                                }
                                Some(terminal_input::Payload::PreferredSize(size)) if writable => {
                                    terminal.update_size(&viewer, SizeAction::Prefer(Some(size))).await
                                }
                                Some(terminal_input::Payload::ReleaseSize(_)) if writable => {
                                    terminal.update_size(&viewer, SizeAction::Release).await
                                }
                                Some(terminal_input::Payload::Focus(focused)) if writable => {
                                    async {
                                        use tty7_ghostty::*;
                                        let report = {
                                            let live = terminal.live.lock().unwrap();
                                            live.size_owner() == Some(viewer.id) && live.screen.terminal.mode(GHOSTTY_MODE_FOCUS_EVENT)
                                                .map_err(|error| Status::internal(error.to_string()))?
                                        };
                                        if report {
                                            let bytes = focus_encode(if focused { GHOSTTY_FOCUS_GAINED } else { GHOSTTY_FOCUS_LOST })
                                                .map_err(|error| Status::internal(error.to_string()))?;
                                            terminal.write(bytes).await?;
                                        }
                                        Ok(())
                                    }.await
                                }
                                Some(terminal_input::Payload::AutomaticInput(bytes)) if writable => {
                                    if terminal.live.lock().unwrap().size_owner() != Some(viewer.id) { continue; }
                                    terminal.write(bytes).await
                                }
                                _ => Err(Status::permission_denied("terminal operation is not available to this viewer")),
                            },
                            Ok(None) => break,
                            Err(error) => Err(error),
                        }
                    }
                    received = events.recv() => {
                        match received {
                            Ok(mut event) => {
                                event.event = match event.event {
                                    Some(terminal_event::Event::Control(_)) => {
                                        let control = terminal.live.lock().unwrap().control(viewer.id);
                                        Some(terminal_event::Event::Control(control))
                                    }
                                    Some(terminal_event::Event::ClipboardWrite(_))
                                        if !viewer.clipboard || terminal.live.lock().unwrap().size_owner() != Some(viewer.id) => continue,
                                    Some(terminal_event::Event::Snapshot(snapshot)) => {
                                        let (replacement, initial) = crate::terminal::screen::SnapshotTransfer::new(snapshot);
                                        transfer = replacement;
                                        Some(terminal_event::Event::Snapshot(initial))
                                    }
                                    event => event,
                                };
                                let finished = matches!(event.event, Some(terminal_event::Event::Exited(_)));
                                if sender.send(Ok(event)).await.is_err() || finished { break; }
                                Ok(())
                            }
                            Err(error) => { let _ = sender.send(Err(Status::unavailable(error.to_string()))).await; break; }
                        }
                    }
                };
                if clear_pending && result.is_ok() {
                    result = clear_scrollback(&terminal, &mut clear_pending).await;
                }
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
            if writable {
                let _ = terminal.update_size(&viewer, SizeAction::Close).await;
            }
        });
        Ok(Response::new(ReceiverStream::new(receiver)))
    }

    async fn execute_command(
        &self,
        request: Request<ExecuteCommandRequest>,
    ) -> Result<Response<Self::ExecuteCommandStream>, Status> {
        let request = request.into_inner();
        let terminal = self.terminal(&required_id(request.pane_id)?)?;
        let command = request
            .command
            .ok_or_else(|| Status::invalid_argument("command is required"))?;
        let (mut events, pane) = {
            let mut live = terminal.live.lock().unwrap();
            if !live.osc.prompt.active || live.pane.busy != Some(false) {
                return Err(Status::failed_precondition(
                    "shell must be idle and report command boundaries",
                ));
            }
            live.pane.busy = Some(true);
            (terminal.events.subscribe(), live.pane.clone())
        };
        self.store
            .edit(false, move |data| {
                data.update_pane(pane, false);
                Ok(())
            })
            .await?;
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
        let config = state.settings.unwrap();
        let directory = crate::config::working_directory(request.cwd.as_deref(), &config)?;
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
        if !tty7_common::path::safe_local_name(&name) || cfg!(windows) && name.contains(':') {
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
                            if entry.path.is_empty() || entry.path.iter().any(|part| !tty7_common::path::safe_local_name(part) || cfg!(windows) && part.contains(':')) {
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
                data.tab_mut(&destination)?;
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
                    data.tab_mut(&source)?;
                    data.tab_mut(&destination)?;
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
        let path = tty7_common::paths::config_path(&format!("scrollback/{id}.snap")).unwrap();
        let snapshot = match tokio::fs::read(path).await {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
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
        let request = request.into_inner();
        let terminal = self.terminal(&required_id(request.pane_id)?)?;
        terminal.paste(&request.data).await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn watch_events(
        &self,
        _: Request<WatchEventsRequest>,
    ) -> Result<Response<Self::WatchEventsStream>, Status> {
        let (snapshot, mut events) = self.store.subscribe().await;
        let (sender, receiver) = mpsc::channel(32);
        sender
            .send(Ok(ServerEvent {
                event: Some(server_event::Event::Snapshot(snapshot)),
            }))
            .await
            .unwrap();
        let mut shutdown = self.shutdown.subscribe();
        tokio::spawn(async move {
            loop {
                let event = tokio::select! {
                    _ = sender.closed() => return,
                    _ = shutdown.changed() => return,
                    event = events.recv() => event,
                };
                match event {
                    Ok(event) => {
                        if sender
                            .send(Ok(ServerEvent { event: Some(event) }))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let _ = sender
                            .send(Err(Status::resource_exhausted(
                                "event subscriber fell behind",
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

    async fn get_server_settings(
        &self,
        _: Request<GetServerSettingsRequest>,
    ) -> Result<Response<ServerSettings>, Status> {
        Ok(Response::new(self.store.snapshot().await.settings.unwrap()))
    }

    async fn set_remote_access_enabled(
        &self,
        request: Request<SetRemoteAccessEnabledRequest>,
    ) -> Result<Response<RemoteAccessState>, Status> {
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
        _: Request<CreatePairingRequest>,
    ) -> Result<Response<PairingInfo>, Status> {
        Ok(Response::new(
            self.mobile_access.create_pairing(self).await?,
        ))
    }

    async fn cancel_pairing(
        &self,
        request: Request<CancelPairingRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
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

    async fn set_server_settings(
        &self,
        request: Request<SetServerSettingsRequest>,
    ) -> Result<Response<ServerSettings>, Status> {
        let mut settings = request
            .into_inner()
            .settings
            .ok_or_else(|| Status::invalid_argument("settings are required"))?;
        crate::config::validate(&mut settings).await?;
        let service = self.clone();
        tokio::spawn(async move {
            let _operation = service.operations.lock().await;
            let settings = service
                .store
                .edit(false, move |data| {
                    data.state.settings = Some(settings.clone());
                    Ok(settings)
                })
                .await?;
            let defaults = settings.terminal.as_ref().unwrap();
            let appearance = crate::terminal::screen::Appearance::from(defaults);
            for terminal in service.terminals.lock().unwrap().values() {
                let mut live = terminal.live.lock().unwrap();
                live.screen
                    .terminal
                    .set_scrollback_limit(defaults.max_scrollback_lines as usize)
                    .map_err(|error| Status::internal(error.to_string()))?;
                if live.screen.appearance != appearance {
                    live.screen
                        .set_appearance(appearance)
                        .map_err(|error| Status::internal(error.to_string()))?;
                    let snapshot = live.snapshot()?;
                    let _ = terminal.events.send(TerminalEvent {
                        event: Some(terminal_event::Event::Snapshot(snapshot)),
                    });
                }
            }
            Ok(Response::new(settings))
        })
        .await
        .map_err(|error| Status::internal(error.to_string()))?
    }

    async fn list_shells(
        &self,
        _: Request<ListShellsRequest>,
    ) -> Result<Response<Self::ListShellsStream>, Status> {
        let config = self.store.snapshot().await.settings.unwrap();
        let inventory = tokio::task::spawn_blocking(move || crate::shells::inventory(&config))
            .await
            .map_err(|error| Status::internal(error.to_string()))?;
        Ok(Response::new(Box::pin(tokio_stream::iter(
            inventory.into_iter().map(Ok),
        ))))
    }

    async fn list_installed_agents(
        &self,
        _: Request<ListInstalledAgentsRequest>,
    ) -> Result<Response<ListInstalledAgentsResponse>, Status> {
        let overrides = self.store.snapshot().await.settings.unwrap().agent_launch;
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
        _: Request<ListHooksRequest>,
    ) -> Result<Response<ListHooksResponse>, Status> {
        let hooks = tokio::task::spawn_blocking(|| {
            use crate::agent::hooks::{HOOK_AGENTS, HookTarget};
            let target = HookTarget::local()
                .ok_or_else(|| Status::failed_precondition("hook directory is unavailable"))?;
            let hooks = HOOK_AGENTS
                .into_iter()
                .map(|agent| AgentHook {
                    agent: Some(agent as i32),
                    status: Some(crate::agent::hooks::hooks_state(&target, agent) as i32),
                    target: Some(crate::agent::hooks::target_display(agent, &target)),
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
            use crate::agent::hooks::{HOOK_AGENTS, HookTarget};
            let target = HookTarget::local()
                .ok_or_else(|| Status::failed_precondition("hook directory is unavailable"))?;
            if !HOOK_AGENTS.contains(&agent) {
                return Err(Status::unimplemented("agent does not support hooks"));
            }
            let result = if installed {
                crate::agent::hooks::install_hooks(&target, agent)
            } else {
                crate::agent::hooks::uninstall_hooks(&target, agent)
            }
            .map_err(|error| Status::internal(error.to_string()))?;
            Ok::<_, Status>((
                result,
                AgentHook {
                    agent: Some(agent as i32),
                    status: Some(crate::agent::hooks::hooks_state(&target, agent) as i32),
                    target: Some(crate::agent::hooks::target_display(agent, &target)),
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
        _: Request<RefreshHooksRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        tokio::task::spawn_blocking(|| {
            let target = crate::agent::hooks::HookTarget::local()
                .ok_or_else(|| Status::failed_precondition("hook directory is unavailable"))?;
            crate::agent::hooks::refresh_hooks(&target);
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
        let request = request.into_inner();
        let id = required_id(request.pane_id.clone())?;
        request
            .event
            .and_then(|event| AgentEventKind::try_from(event).ok())
            .filter(|event| *event != AgentEventKind::Unspecified)
            .ok_or_else(|| Status::invalid_argument("agent event is required"))?;
        if let Some(agent) = request.agent {
            AgentKind::try_from(agent)
                .ok()
                .filter(|agent| *agent != AgentKind::Unspecified)
                .ok_or_else(|| Status::invalid_argument("invalid agent kind"))?;
        }
        let terminal = self.terminal(&id)?;
        let state = self.store.snapshot().await;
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
            let crate::terminal::pane::Live { pane, notices, .. } = &mut *live;
            let agent = pane.agent.get_or_insert_with(AgentState::default);
            let previous = agent.status();
            agent.apply_event(&request);
            let publisher = Publisher {
                channel: &self.store.events,
                state: &state,
                pane_id: &id,
            };
            notices.agent_changed(&publisher, previous, agent);
            if let Some(cwd) = request.cwd {
                set_cwd(&mut live.pane, &cwd);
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
        let terminal = self.terminal(&required_id(request.into_inner().pane_id)?)?;
        let result = tokio::task::spawn_blocking(move || terminal.processes())
            .await
            .map_err(|error| Status::internal(error.to_string()))?;
        Ok(Response::new(result))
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

fn validate_start(mut start: PaneStart) -> Result<PaneStart, Status> {
    start.size = Some(validate_size(start.size)?);
    if start
        .shell
        .as_ref()
        .is_some_and(|shell| shell.program.as_deref().is_none_or(str::is_empty))
    {
        return Err(Status::invalid_argument("shell program is required"));
    }
    Ok(start)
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

pub async fn serve() -> anyhow::Result<()> {
    #[cfg(unix)]
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let _seat = match tty7_common::singleton::claim() {
        tty7_common::singleton::Claim::Held(seat) => seat,
        tty7_common::singleton::Claim::Taken => return Ok(()),
        tty7_common::singleton::Claim::Unavailable(reason) => {
            anyhow::bail!("could not acquire server lock: {reason}")
        }
    };
    let directory = tty7_common::paths::prepare_config_dir()?;
    let config_path = directory.join("server.json");
    let mut settings =
        tty7_common::config::read_json(&config_path)?.unwrap_or_else(|| crate::config::Settings {
            id: uuid::Uuid::nil(),
            mobile: Default::default(),
            config: ServerSettings {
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
    let saved = if restore {
        crate::saved::SavedState::load(&saved_path)?
    } else {
        crate::saved::SavedState::default()
    };
    let devices = &settings.mobile.devices;
    let enabled = settings.mobile.enabled;
    let tabs_to_restore: Vec<_> = saved
        .tabs
        .iter()
        .map(|tab| tab.id.clone().unwrap())
        .collect();
    let state = State {
        server_instance_id: uuid::Uuid::new_v4().to_string(),
        revision: 0,
        workspaces: saved.workspaces,
        tabs: saved.tabs,
        panes: Vec::new(),
        settings: Some(settings.config.clone()),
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
    let (socket, listener) = tty7_transport::tcp::listen().await?;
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
            saved.panes,
            settings,
            directory.clone(),
            !restore && saved_path.exists(),
        ),
        terminals: Default::default(),
        shutdown: watch::channel(false).0,
        mobile_access: crate::mobile_access::MobileAccess::new(),
    };
    for id in tabs_to_restore {
        if let Err(error) = service.restore_tab(&id).await {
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
    let runtime_path = directory.join("runtime.json");
    tty7_common::config::write_json(
        &runtime_path,
        &tty7_common::config::ServerRuntime {
            pid: Some(std::process::id()),
            port: std::num::NonZeroU16::new(socket.port()),
            token: Some(token),
        },
        true,
    )?;
    let result: anyhow::Result<()> = async {
        if enabled {
            service.mobile_access.set_enabled(&service, true).await?;
        }
        service
            .router()
            .serve_with_incoming_shutdown(listener, async {
                #[cfg(unix)]
                {
                    let _ = terminate.recv().await;
                    service.shutdown.send_replace(true);
                }
                #[cfg(windows)]
                let _ = service
                    .shutdown
                    .subscribe()
                    .wait_for(|stopping| *stopping)
                    .await;
            })
            .await?;
        service.mobile_access.stop().await;
        let terminals: Vec<_> = service
            .terminals
            .lock()
            .unwrap()
            .values()
            .cloned()
            .collect();
        for terminal in terminals {
            let snapshot = terminal.live.lock().unwrap().snapshot()?.data;
            let path = directory.join(format!("scrollback/{}.snap", terminal.id));
            if let Some(parent) = path.parent() {
                tokio::fs::create_dir_all(parent).await?;
            }
            tokio::fs::write(path, snapshot).await?;
            terminal.live.lock().unwrap().managed_exit = true;
            terminal.kill().await?;
            terminal.wait_exit().await;
        }
        service.store.flush().await?;
        Ok(())
    }
    .await;
    let removed = std::fs::remove_file(runtime_path);
    result?;
    if let Err(error) = removed
        && error.kind() != std::io::ErrorKind::NotFound
    {
        return Err(error.into());
    }
    Ok(())
}

async fn clear_scrollback(terminal: &Terminal, pending: &mut bool) -> Result<(), Status> {
    *pending = false;
    let redraw_prompt = {
        let mut live = terminal.live.lock().unwrap();
        let screen = live
            .screen
            .terminal
            .active_screen()
            .map_err(|error| Status::internal(error.to_string()))?;
        if screen == tty7_ghostty::GHOSTTY_TERMINAL_SCREEN_ALTERNATE {
            return Ok(());
        }
        let mut ground = false;
        unsafe {
            live.screen.terminal.get(
                tty7_ghostty::GHOSTTY_TERMINAL_DATA_VT_GROUND,
                (&mut ground as *mut bool).cast(),
            )
        }
        .map_err(|error| Status::internal(error.to_string()))?;
        if !ground {
            *pending = true;
            return Ok(());
        }
        let redraw_prompt = live
            .screen
            .clear_scrollback()
            .map_err(|error| Status::internal(error.to_string()))?;
        let snapshot = live.snapshot()?;
        let _ = terminal.events.send(TerminalEvent {
            event: Some(terminal_event::Event::Snapshot(snapshot)),
        });
        redraw_prompt
    };
    let removed = remove_scrollback(&terminal.id).await;
    if redraw_prompt {
        terminal.write(vec![0x0c]).await?;
    }
    removed
}

async fn remove_scrollback(id: &str) -> Result<(), Status> {
    let path = tty7_common::paths::config_path(&format!("scrollback/{id}.snap")).unwrap();
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io_status(error)),
    }
}
