use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::sync::{Mutex, broadcast};
use tonic::Status;
use tty7_proto::v1::{
    AgentKind, AutoGroupKey, Pane, PaneLayout, State, StateChange, StateChanges, Tab, Workspace,
    WorkspaceGroups, auto_group_key, pane_layout, server_event, state_change,
};

use crate::saved::{SavedAgent, SavedPane, SavedState};

#[derive(Clone)]
pub struct Data {
    pub state: State,
    pub saved_panes: Vec<SavedPane>,
    pub endpoint_key: Option<[u8; 32]>,
    workspaces_dirty: bool,
    pub folder_entries: HashMap<String, Option<String>>,
}

pub struct Store {
    data: Mutex<Data>,
    pub(crate) events: broadcast::Sender<server_event::Event>,
    directory: PathBuf,
    pub(crate) id: uuid::Uuid,
}

impl Store {
    pub(crate) fn new(
        state: State,
        saved_panes: Vec<SavedPane>,
        settings: crate::config::Settings,
        directory: PathBuf,
        workspaces_dirty: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            data: Mutex::new(Data {
                state,
                saved_panes,
                endpoint_key: settings.mobile.key,
                workspaces_dirty,
                folder_entries: HashMap::new(),
            }),
            events: broadcast::channel(1024).0,
            directory,
            id: settings.id,
        })
    }

    pub async fn flush(&self) -> std::io::Result<()> {
        let mut data = self.data.lock().await;
        if data.workspaces_dirty {
            tty7_common::config::write_json(
                &self.directory.join("workspaces.json"),
                &SavedState {
                    workspaces: data.state.workspaces.clone(),
                    tabs: data.state.tabs.clone(),
                    panes: data.saved_panes.clone(),
                },
                true,
            )?;
            data.workspaces_dirty = false;
        }
        Ok(())
    }

    pub async fn snapshot(&self) -> State {
        self.data.lock().await.state.clone()
    }

    pub(crate) async fn device_name(&self, id: &str) -> Result<String, Status> {
        let data = self.data.lock().await;
        let access = data.state.access.as_ref().unwrap();
        let device = access
            .devices
            .iter()
            .find(|device| device.id.as_deref() == Some(id))
            .ok_or_else(|| Status::permission_denied("device is not paired"))?;
        Ok(device.name.clone().unwrap_or_default())
    }

    pub async fn subscribe(&self) -> (State, broadcast::Receiver<server_event::Event>) {
        let data = self.data.lock().await;
        let events = self.events.subscribe();
        (data.state.clone(), events)
    }

    pub async fn saved_pane(&self, id: &str) -> Option<SavedPane> {
        self.data
            .lock()
            .await
            .saved_panes
            .iter()
            .find(|pane| pane.id == id)
            .cloned()
    }

    pub async fn edit<T: Send + 'static>(
        self: &Arc<Self>,
        persist: bool,
        edit: impl FnOnce(&mut Data) -> Result<T, Status> + Send + 'static,
    ) -> Result<T, Status> {
        let store = self.clone();
        tokio::spawn(async move {
            let mut current = store.data.lock().await;
            let mut next = current.clone();
            let result = edit(&mut next)?;
            next.order_tabs();
            if persist {
                next.save_panes();
                next.workspaces_dirty |= next.state.workspaces != current.state.workspaces
                    || next.state.tabs != current.state.tabs
                    || next.saved_panes != current.saved_panes;
            }
            let access = next.state.access.as_ref().unwrap();
            let before = current.state.access.as_ref().unwrap();
            if current.endpoint_key != next.endpoint_key
                || before.devices != access.devices
                || current.state.settings != next.state.settings
                || before.enabled != access.enabled
            {
                next.settings(store.id)
                    .save(&store.directory.join("server.json"))
                    .map_err(|error| Status::internal(error.to_string()))?;
            }
            let mut changes = changes_between(&current.state, &next.state);
            if !changes.changes.is_empty() {
                next.state.revision = current.state.revision + 1;
                changes.revision = next.state.revision;
            }
            *current = next;
            if !changes.changes.is_empty() {
                let _ = store.events.send(server_event::Event::Changes(changes));
            }
            Ok(result)
        })
        .await
        .map_err(|error| Status::internal(error.to_string()))?
    }
}

impl Data {
    fn settings(&self, id: uuid::Uuid) -> crate::config::Settings {
        let access = self.state.access.as_ref().unwrap();
        crate::config::Settings {
            id,
            config: self.state.settings.clone().unwrap(),
            mobile: crate::config::Mobile {
                enabled: access.enabled,
                devices: access.devices.clone(),
                key: self.endpoint_key,
            },
        }
    }

    pub fn workspace_mut(&mut self, id: &str) -> Result<&mut Workspace, Status> {
        self.state
            .workspaces
            .iter_mut()
            .find(|value| value.id.as_deref() == Some(id))
            .ok_or_else(|| Status::not_found("workspace not found"))
    }

    pub fn tab_mut(&mut self, id: &str) -> Result<&mut Tab, Status> {
        self.state
            .tabs
            .iter_mut()
            .find(|value| value.id.as_deref() == Some(id))
            .ok_or_else(|| Status::not_found("tab not found"))
    }

    pub fn pane(&self, id: &str) -> Result<&Pane, Status> {
        self.state
            .panes
            .iter()
            .find(|value| value.id.as_deref() == Some(id))
            .ok_or_else(|| Status::not_found("pane not found"))
    }

    pub fn tab_of(&self, pane: &str) -> Option<&Tab> {
        self.state
            .tabs
            .iter()
            .find(|tab| tab.layout.as_ref().unwrap().pane_ids().contains(&pane))
    }

    pub fn workspace_of(&self, tab: &str) -> &Workspace {
        self.state
            .workspaces
            .iter()
            .find(|workspace| workspace.tab_ids.iter().any(|id| id == tab))
            .unwrap()
    }

    pub fn close_tab(&mut self, id: &str) -> Result<(), Status> {
        let tab = self.tab_mut(id)?;
        let panes: Vec<String> = tab
            .layout
            .as_ref()
            .unwrap()
            .pane_ids()
            .into_iter()
            .map(str::to_owned)
            .collect();
        self.state.tabs.retain(|tab| tab.id.as_deref() != Some(id));
        for workspace in &mut self.state.workspaces {
            workspace.tab_ids.retain(|tab| tab != id);
        }
        self.state
            .panes
            .retain(|pane| !panes.contains(pane.id.as_ref().unwrap()));
        self.saved_panes.retain(|pane| !panes.contains(&pane.id));
        self.folder_entries.remove(id);
        Ok(())
    }

    pub fn close_pane(&mut self, id: &str) {
        if let Some(tab) = self.tab_of(id) {
            let tab_id = tab.id.clone().unwrap();
            let layout = self.tab_mut(&tab_id).unwrap().layout.take().unwrap();
            match remove_pane(layout, id) {
                Some(layout) => self.tab_mut(&tab_id).unwrap().layout = Some(layout),
                None => {
                    self.state
                        .tabs
                        .retain(|tab| tab.id.as_deref() != Some(&tab_id));
                    for workspace in &mut self.state.workspaces {
                        workspace.tab_ids.retain(|tab| tab != &tab_id);
                    }
                    self.folder_entries.remove(&tab_id);
                }
            }
        }
        self.state
            .panes
            .retain(|pane| pane.id.as_deref() != Some(id));
        self.saved_panes.retain(|pane| pane.id != id);
    }

    pub fn update_pane(&mut self, pane: Pane, git_resolved: bool) {
        let id = pane.id.as_ref().unwrap();
        let Some(current) = self
            .state
            .panes
            .iter_mut()
            .find(|value| value.id.as_ref() == Some(id))
        else {
            return;
        };
        *current = pane.clone();
        let Some(tab) = self.tab_of(id) else { return };
        let tab_id = tab.id.clone().unwrap();
        if tab.layout.as_ref().unwrap().pane_ids()[0] != id {
            return;
        }
        let workspace = self.workspace_of(&tab_id);
        let groups = workspace.groups.as_ref().unwrap();
        let fixed = groups
            .pinned
            .iter()
            .filter(|group| {
                group.folder.as_deref().is_some_and(|folder| {
                    pane.cwd
                        .as_deref()
                        .is_some_and(|cwd| Path::new(cwd).starts_with(folder))
                        || pane.git.as_ref().and_then(|git| git.repo_root.as_deref())
                            == Some(folder)
                })
            })
            .max_by_key(|group| {
                Path::new(group.folder.as_ref().unwrap())
                    .components()
                    .count()
            })
            .and_then(|group| group.id.clone());
        let auto = if git_resolved {
            auto_group(&pane)
        } else {
            tab.auto_group.clone()
        };
        let previous = if git_resolved {
            self.folder_entries.insert(tab_id.clone(), fixed.clone())
        } else {
            None
        };
        let tab = self.tab_mut(&tab_id).unwrap();
        if git_resolved && tab.group_id.is_none() && previous.is_some_and(|before| before != fixed)
        {
            tab.group_id = fixed;
        }
        tab.auto_group = auto;
    }

    fn order_tabs(&mut self) {
        for workspace in &mut self.state.workspaces {
            let groups = workspace.groups.as_ref().unwrap();
            let tabs: Vec<&Tab> = workspace
                .tab_ids
                .iter()
                .map(|id| {
                    self.state
                        .tabs
                        .iter()
                        .find(|tab| tab.id.as_ref() == Some(id))
                        .unwrap()
                })
                .collect();
            let mut ordered = Vec::with_capacity(tabs.len());
            for group in &groups.pinned {
                ordered.extend(
                    tabs.iter()
                        .filter(|tab| tab.group_id == group.id)
                        .map(|tab| tab.id.clone().unwrap()),
                );
            }
            let remaining: Vec<&Tab> = tabs
                .iter()
                .copied()
                .filter(|tab| tab.group_id.is_none())
                .collect();
            if groups.auto_grouping {
                let mut automatic = Vec::new();
                for tab in &remaining {
                    if let Some(key) = &tab.auto_group
                        && !automatic.contains(&key)
                    {
                        automatic.push(key);
                    }
                }
                for key in automatic {
                    ordered.extend(
                        remaining
                            .iter()
                            .filter(|tab| tab.auto_group.as_ref() == Some(key))
                            .map(|tab| tab.id.clone().unwrap()),
                    );
                }
                ordered.extend(
                    remaining
                        .iter()
                        .filter(|tab| tab.auto_group.is_none())
                        .map(|tab| tab.id.clone().unwrap()),
                );
            } else {
                ordered.extend(remaining.iter().map(|tab| tab.id.clone().unwrap()));
            }
            workspace.tab_ids = ordered;
        }
    }

    fn save_panes(&mut self) {
        let ids: HashSet<&str> = self
            .state
            .tabs
            .iter()
            .flat_map(|tab| tab.layout.as_ref().unwrap().pane_ids())
            .collect();
        self.saved_panes
            .retain(|pane| ids.contains(pane.id.as_str()));
        for pane in self
            .state
            .panes
            .iter()
            .filter(|pane| ids.contains(pane.id.as_deref().unwrap()))
        {
            let saved = SavedPane {
                id: pane.id.clone().unwrap(),
                cwd: pane.cwd.clone(),
                shell: pane.shell.clone(),
                agent: pane.agent.as_ref().and_then(|agent| {
                    agent.kind.map(|kind| SavedAgent {
                        kind: AgentKind::try_from(kind).unwrap().as_str_name().to_owned(),
                        session_id: agent.session_id.clone(),
                        launch_argv: agent.launch_argv.clone(),
                    })
                }),
            };
            match self
                .saved_panes
                .iter_mut()
                .find(|value| value.id == saved.id)
            {
                Some(value) => *value = saved,
                None => self.saved_panes.push(saved),
            }
        }
    }
}

pub(crate) fn auto_group(pane: &Pane) -> Option<AutoGroupKey> {
    let source = if let Some(git) = &pane.git {
        auto_group_key::Source::Repo(git.repo_root.clone().unwrap())
    } else {
        auto_group_key::Source::Cwd(pane.cwd.clone()?)
    };
    Some(AutoGroupKey {
        source: Some(source),
    })
}

pub fn remove_pane(mut layout: PaneLayout, id: &str) -> Option<PaneLayout> {
    match layout.node.take().unwrap() {
        pane_layout::Node::PaneId(pane) => (pane != id).then_some(PaneLayout {
            node: Some(pane_layout::Node::PaneId(pane)),
        }),
        pane_layout::Node::Split(mut split) => {
            let a = remove_pane(*split.a.take().unwrap(), id);
            let b = remove_pane(*split.b.take().unwrap(), id);
            match (a, b) {
                (Some(a), Some(b)) => {
                    split.a = Some(Box::new(a));
                    split.b = Some(Box::new(b));
                    Some(PaneLayout {
                        node: Some(pane_layout::Node::Split(split)),
                    })
                }
                (a, b) => a.or(b),
            }
        }
    }
}

pub fn required_id(value: Option<String>) -> Result<String, Status> {
    let value = value.ok_or_else(|| Status::invalid_argument("ID is required"))?;
    uuid::Uuid::parse_str(&value)
        .map(|id| id.to_string())
        .map_err(|_| Status::invalid_argument("ID must be a UUID"))
}

pub fn validate_groups(groups: &mut WorkspaceGroups) -> Result<(), Status> {
    let mut ids = HashSet::new();
    for group in &mut groups.pinned {
        group.id = Some(required_id(group.id.take())?);
        if !ids.insert(group.id.as_ref().unwrap().clone()) {
            return Err(Status::invalid_argument("duplicate group ID"));
        }
        group.name = group
            .name
            .take()
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty());
    }
    for key in &groups.auto_collapsed {
        if key.source.is_none() {
            return Err(Status::invalid_argument(
                "automatic group source is required",
            ));
        }
    }
    Ok(())
}

fn changes_between(before: &State, after: &State) -> StateChanges {
    let mut changes = Vec::new();
    for workspace in &after.workspaces {
        if before
            .workspaces
            .iter()
            .find(|value| value.id == workspace.id)
            != Some(workspace)
        {
            changes.push(StateChange {
                change: Some(state_change::Change::Workspace(workspace.clone())),
            });
        }
    }
    for tab in &after.tabs {
        if before.tabs.iter().find(|value| value.id == tab.id) != Some(tab) {
            changes.push(StateChange {
                change: Some(state_change::Change::Tab(tab.clone())),
            });
        }
    }
    for pane in &after.panes {
        if before.panes.iter().find(|value| value.id == pane.id) != Some(pane) {
            changes.push(StateChange {
                change: Some(state_change::Change::Pane(pane.clone())),
            });
        }
    }
    for workspace in &before.workspaces {
        if !after
            .workspaces
            .iter()
            .any(|value| value.id == workspace.id)
        {
            changes.push(StateChange {
                change: Some(state_change::Change::RemovedWorkspaceId(
                    workspace.id.clone().unwrap(),
                )),
            });
        }
    }
    for tab in &before.tabs {
        if !after.tabs.iter().any(|value| value.id == tab.id) {
            changes.push(StateChange {
                change: Some(state_change::Change::RemovedTabId(tab.id.clone().unwrap())),
            });
        }
    }
    for pane in &before.panes {
        if !after.panes.iter().any(|value| value.id == pane.id) {
            changes.push(StateChange {
                change: Some(state_change::Change::RemovedPaneId(
                    pane.id.clone().unwrap(),
                )),
            });
        }
    }
    if before.settings != after.settings {
        changes.push(StateChange {
            change: Some(state_change::Change::Settings(
                after.settings.clone().unwrap(),
            )),
        });
    }
    if before.access != after.access {
        changes.push(StateChange {
            change: Some(state_change::Change::Access(after.access.clone().unwrap())),
        });
    }
    StateChanges {
        changes,
        revision: after.revision,
    }
}
