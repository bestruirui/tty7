use crate::core::server::HostId;
use crate::core::session::{WindowView, WorkspaceId, WorkspaceStore};
use crate::ui::i18n::{L10nKey, t};
use gpui::{App, Global};
use std::collections::HashMap;
use std::sync::Arc;
use tty7_client::v1::{State, Workspace};

#[derive(Default)]
pub struct MachineMirrors {
    states: HashMap<HostId, Arc<State>>,
}
impl Global for MachineMirrors {}
impl MachineMirrors {
    pub fn machine(cx: &App, host: HostId) -> Option<&State> {
        cx.try_global::<Self>()?
            .states
            .get(&host)
            .map(AsRef::as_ref)
    }
    pub fn install(cx: &mut App, host: HostId, state: Arc<State>) -> Option<Arc<State>> {
        cx.default_global::<Self>().states.insert(host, state)
    }
}

pub fn display_name_of(workspace: &Workspace, state: &State) -> String {
    workspace
        .name
        .clone()
        .or_else(|| {
            subject_pane(workspace, state)
                .and_then(|pane| pane.cwd.as_deref())
                .and_then(tty7_common::path::file_name)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| t(L10nKey::WindowUntitled).to_owned())
}

fn subject_pane<'a>(workspace: &Workspace, state: &'a State) -> Option<&'a tty7_client::v1::Pane> {
    workspace
        .tab_ids
        .iter()
        .map(|id| {
            state
                .tabs
                .iter()
                .find(|tab| tab.id.as_ref() == Some(id))
                .unwrap()
        })
        .flat_map(|tab| tab.layout.as_ref().unwrap().pane_ids())
        .find_map(|id| {
            state
                .panes
                .iter()
                .find(|pane| pane.id.as_deref() == Some(id) && pane.cwd.is_some())
        })
}

fn view_of<'a>(cx: &'a App, entry: &WindowView) -> Option<(&'a Workspace, &'a State)> {
    let state = MachineMirrors::machine(cx, entry.host_id())?;
    let id = entry
        .host
        .as_ref()
        .map_or(entry.id, |host| host.workspace)
        .to_string();
    Some((
        state
            .workspaces
            .iter()
            .find(|workspace| workspace.id.as_ref() == Some(&id))?,
        state,
    ))
}

pub fn display_name(cx: &App, entry: &WindowView) -> Option<String> {
    view_of(cx, entry)
        .map(|(workspace, state)| display_name_of(workspace, state))
        .or_else(|| entry.label.clone())
}
pub fn display_name_for(cx: &App, workspace: WorkspaceId) -> Option<String> {
    display_name(cx, WorkspaceStore::all(cx).get(workspace)?)
}
pub fn subject_path(cx: &App, entry: &WindowView) -> Option<String> {
    view_of(cx, entry)
        .and_then(|(workspace, state)| subject_pane(workspace, state)?.display_cwd.clone())
        .or_else(|| entry.subject.clone())
}
pub fn display_hint(cx: &App, entry: &WindowView) -> Option<(String, Option<String>)> {
    Some((display_name(cx, entry)?, subject_path(cx, entry)))
}
pub struct UnclaimedWorkspace {
    pub id: WorkspaceId,
    pub name: String,
    pub path: Option<String>,
    pub last_active: u64,
    pub live: bool,
}
pub fn unclaimed_local_workspaces(cx: &App) -> Vec<UnclaimedWorkspace> {
    let Some(state) = MachineMirrors::machine(cx, HostId::LOCAL) else {
        return Vec::new();
    };
    state
        .workspaces
        .iter()
        .filter(|workspace| {
            WorkspaceStore::all(cx)
                .get(workspace.id.as_ref().unwrap().parse().unwrap())
                .is_none()
        })
        .map(|workspace| UnclaimedWorkspace {
            id: workspace.id.as_ref().unwrap().parse().unwrap(),
            name: display_name_of(workspace, state),
            path: subject_pane(workspace, state).and_then(|pane| pane.display_cwd.clone()),
            last_active: 0,
            live: !workspace.tab_ids.is_empty(),
        })
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Liveness {
    Alive,
    Stopped,
    Unknown,
}
pub fn liveness_of(cx: &App, entry: &WindowView) -> Liveness {
    if crate::ui::host_registry::HostRegistry::lookup(cx, entry.host_id()).is_none() {
        return Liveness::Unknown;
    }
    match view_of(cx, entry) {
        Some((workspace, _)) if !workspace.tab_ids.is_empty() => Liveness::Alive,
        _ => Liveness::Stopped,
    }
}
pub fn pane_ids<'a>(cx: &'a App, entry: &WindowView) -> Option<Vec<&'a str>> {
    let (workspace, state) = view_of(cx, entry)?;
    Some(
        workspace
            .tab_ids
            .iter()
            .flat_map(|id| {
                state
                    .tabs
                    .iter()
                    .find(|tab| tab.id.as_ref() == Some(id))
                    .unwrap()
                    .layout
                    .as_ref()
                    .unwrap()
                    .pane_ids()
            })
            .collect(),
    )
}
pub fn pane_count(cx: &App, entry: &WindowView) -> Option<usize> {
    pane_ids(cx, entry).map(|ids| ids.len())
}
