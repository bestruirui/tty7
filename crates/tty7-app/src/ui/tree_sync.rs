use crate::core::server::HostId;
use crate::core::session::{WorkspaceId, WorkspaceStore};
use crate::ui::app::Tty7App;
use crate::ui::pane::{Pane, PaneSlot};
use gpui::App;
use std::sync::Arc;
use tty7_client::v1::*;

pub fn control_for(cx: &App, host: HostId) -> Option<Arc<tty7_client::Client>> {
    crate::ui::host_registry::HostRegistry::lookup(cx, host).map(|host| host.client.clone())
}

pub fn on_state(cx: &mut App, host_id: HostId, full: bool) {
    let Some(host) = crate::ui::host_registry::HostRegistry::lookup(cx, host_id) else {
        return;
    };
    let state = host.state.read().unwrap().clone();
    let before = crate::ui::machine_mirror::MachineMirrors::install(cx, host_id, state.clone());
    let full = full || before.is_none();
    let old_tabs: std::collections::HashMap<_, _> = before
        .iter()
        .flat_map(|state| &state.tabs)
        .map(|tab| (tab.id.as_deref().unwrap(), tab))
        .collect();
    let old_panes: std::collections::HashMap<_, _> = before
        .iter()
        .flat_map(|state| &state.panes)
        .map(|pane| (pane.id.as_deref().unwrap(), pane))
        .collect();
    let changed_tabs: std::collections::HashMap<_, _> = state
        .tabs
        .iter()
        .filter(|tab| old_tabs.get(tab.id.as_deref().unwrap()).copied() != Some(*tab))
        .map(|tab| (tab.id.as_deref().unwrap(), tab))
        .collect();
    let changed_panes: std::collections::HashMap<_, _> = state
        .panes
        .iter()
        .filter(|pane| old_panes.get(pane.id.as_deref().unwrap()).copied() != Some(*pane))
        .map(|pane| (pane.id.as_deref().unwrap(), pane))
        .collect();
    let config_changed = before
        .as_ref()
        .is_none_or(|before| before.config != state.config);
    let access_changed = before
        .as_ref()
        .is_none_or(|before| before.access != state.access);
    for (workspace, weak) in crate::ui::windows::WindowRegistry::open_windows(cx) {
        let owns_host = WorkspaceStore::host_of(cx, workspace) == host_id;
        let Some(window) = crate::ui::windows::WindowRegistry::window_for(cx, workspace) else {
            continue;
        };
        let target = WorkspaceStore::remote_ref(cx, workspace)
            .map_or(workspace, |remote| remote.workspace)
            .to_string();
        let current = state
            .workspaces
            .iter()
            .find(|workspace| workspace.id.as_deref() == Some(&target));
        let previous = before.as_ref().and_then(|state| {
            state
                .workspaces
                .iter()
                .find(|workspace| workspace.id.as_deref() == Some(&target))
        });
        let layout_changed = full
            || current != previous
            || current.is_some_and(|workspace| {
                workspace.tab_ids.iter().any(|id| {
                    changed_tabs.get(id.as_str()).is_some_and(|tab| {
                        old_tabs
                            .get(id.as_str())
                            .is_none_or(|old| old.layout != tab.layout)
                    })
                })
            });
        let _ = window.update(cx, |_, window, cx| {
            let _ = weak.update(cx, |app, cx| {
                if owns_host && (layout_changed || app.creation_revision.is_some()) {
                    app.apply_server_state(&state, &target, window, cx);
                } else {
                    if owns_host && !app.creating_terminal {
                        if config_changed {
                            app.server_config = state.config.clone();
                            cx.notify();
                        }
                        for tab in &mut app.tabs {
                            if let Some(data) =
                                changed_tabs.get(tab.tree_id.get().to_string().as_str())
                            {
                                tab.name = data.name.clone();
                                tab.group
                                    .set(data.group_id.as_ref().map(|id| id.parse().unwrap()));
                                *tab.auto_group.borrow_mut() = data.auto_group.clone();
                                cx.notify();
                            }
                        }
                        if !changed_panes.is_empty() {
                            for view in app.panes() {
                                let id = view.read(cx).pane_id.to_string();
                                if let Some(pane) = changed_panes.get(id.as_str()) {
                                    view.update(cx, |view, cx| {
                                        view.terminal.update_pane(pane);
                                        cx.notify();
                                    });
                                    cx.notify();
                                }
                            }
                        }
                    }
                    if access_changed && let Some(access) = &state.access {
                        app.mobile_state_changed(host_id, access, cx);
                    }
                }
                if app.switcher.is_some() {
                    if host_id.is_local() {
                        app.refresh_orphan_panes(cx);
                    }
                    cx.notify();
                }
            });
        });
    }
}

pub fn pane_ids(layout: &PaneLayout) -> Vec<uuid::Uuid> {
    match layout.node.as_ref().unwrap() {
        pane_layout::Node::PaneId(id) => vec![uuid::Uuid::parse_str(id).unwrap()],
        pane_layout::Node::Split(split) => {
            let mut ids = pane_ids(split.a.as_ref().unwrap());
            ids.extend(pane_ids(split.b.as_ref().unwrap()));
            ids
        }
    }
}

impl Tty7App {
    pub fn apply_server_state(
        &mut self,
        state: &State,
        workspace_id: &str,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) {
        if self.creating_terminal {
            return;
        }
        if let Some((server, revision)) = &self.creation_revision {
            if state.revision < *revision
                && crate::ui::host_registry::HostRegistry::lookup(cx, self.spawn_host(cx))
                    .is_some_and(|host| host.info.instance.as_ref() == Some(server))
            {
                return;
            }
            self.creation_revision = None;
        }
        self.server_config = state.config.clone();
        if let Some(access) = &state.access {
            self.mobile_state_changed(self.spawn_host(cx), access, cx);
        }
        let Some(workspace) = state
            .workspaces
            .iter()
            .find(|workspace| workspace.id.as_deref() == Some(workspace_id))
        else {
            self.tabs.clear();
            self.active = 0;
            self.maximized = None;
            cx.notify();
            return;
        };
        let selected = self.tabs.get(self.active).map(|tab| tab.tree_id.get());
        let mut existing = std::collections::HashMap::new();
        for tab in &self.tabs {
            for slot in tab.pane.leaves() {
                existing.insert(slot.pane_id(cx).unwrap(), slot);
            }
        }
        let mut previous: std::collections::HashMap<_, _> = std::mem::take(&mut self.tabs)
            .into_iter()
            .map(|tab| (tab.tree_id.get().to_string(), tab))
            .collect();
        let mut tabs = Vec::new();
        for id in &workspace.tab_ids {
            let data = state
                .tabs
                .iter()
                .find(|tab| tab.id.as_ref() == Some(id))
                .unwrap();
            let mut tab = previous
                .remove(id)
                .unwrap_or_else(|| crate::ui::app::Tab::new(Pane::Empty));
            let old = std::mem::replace(&mut tab.pane, Pane::Empty);
            tab.pane = self.server_layout(
                data.layout.as_ref().unwrap(),
                old,
                &mut existing,
                state,
                window,
                cx,
            );
            tab.tree_id.set(id.parse().unwrap());
            tab.name = data.name.clone();
            tab.group
                .set(data.group_id.as_ref().map(|id| id.parse().unwrap()));
            *tab.auto_group.borrow_mut() = data.auto_group.clone();
            tabs.push(tab);
        }
        self.tabs = tabs;
        self.active = selected
            .and_then(|id| self.tabs.iter().position(|tab| tab.tree_id.get() == id))
            .unwrap_or(0);
        self.sidebar_groups = workspace.groups.clone().unwrap();
        for tab in &self.tabs {
            for view in tab.pane.terminals() {
                let id = view.read(cx).pane_id.to_string();
                if let Some(pane) = state
                    .panes
                    .iter()
                    .find(|pane| pane.id.as_ref() == Some(&id))
                {
                    view.update(cx, |view, cx| {
                        view.terminal.update_pane(pane);
                        cx.notify();
                    });
                }
            }
        }
        cx.notify();
    }

    pub(crate) fn save_split_ratios(&self, cx: &mut gpui::Context<Self>) {
        let host = self.spawn_host(cx);
        let Some(client) = control_for(cx, host) else {
            return;
        };
        let Some(state) = crate::ui::machine_mirror::MachineMirrors::machine(cx, host) else {
            return;
        };
        let mut requests = Vec::new();
        for tab in &self.tabs {
            let id = tab.tree_id.get().to_string();
            let Some(server) = state.tabs.iter().find(|tab| tab.id.as_ref() == Some(&id)) else {
                continue;
            };
            let mut nodes = vec![(&tab.pane, server.layout.as_ref().unwrap(), Vec::new())];
            while let Some((local, server, path)) = nodes.pop() {
                if let (Pane::Split { a, b, ratio, .. }, Some(pane_layout::Node::Split(split))) =
                    (local, &server.node)
                {
                    if ratio.get() != split.ratio.unwrap() {
                        requests.push(SetSplitRatioRequest {
                            tab_id: Some(id.clone()),
                            path: path.clone(),
                            ratio: Some(ratio.get()),
                        });
                    }
                    let mut child = path.clone();
                    child.push(LayoutSide::A as i32);
                    nodes.push((a, split.a.as_ref().unwrap(), child));
                    let mut child = path;
                    child.push(LayoutSide::B as i32);
                    nodes.push((b, split.b.as_ref().unwrap(), child));
                }
            }
        }
        if requests.is_empty() {
            return;
        }
        crate::core::server::runtime().spawn(async move {
            if let Err(error) = client
                .rpc
                .clone()
                .set_split_ratios(SetSplitRatiosRequest { changes: requests })
                .await
            {
                log::warn!("split resize failed: {error}");
            }
        });
    }

    pub(crate) fn server_layout(
        &self,
        layout: &PaneLayout,
        old: Pane,
        existing: &mut std::collections::HashMap<uuid::Uuid, PaneSlot>,
        state: &State,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) -> Pane {
        match layout.node.as_ref().unwrap() {
            pane_layout::Node::PaneId(id) => {
                let id = uuid::Uuid::parse_str(id).unwrap();
                let slot = existing.remove(&id).unwrap_or_else(|| {
                    let pane = state
                        .panes
                        .iter()
                        .find(|pane| pane.id.as_deref() == Some(&id.to_string()))
                        .unwrap()
                        .clone();
                    crate::ui::app::attach_terminal(
                        self.window_workspace(cx),
                        self.workspace,
                        self.font_size,
                        pane,
                        window,
                        cx,
                    )
                });
                Pane::Leaf(slot)
            }
            pane_layout::Node::Split(split) => {
                let axis = match SplitAxis::try_from(split.axis.unwrap()).unwrap() {
                    SplitAxis::Horizontal => gpui::Axis::Horizontal,
                    SplitAxis::Vertical => gpui::Axis::Vertical,
                    SplitAxis::Unspecified => unreachable!(),
                };
                if let Pane::Split {
                    axis: old_axis,
                    a,
                    b,
                    ratio,
                    dragging,
                } = old
                {
                    if old_axis == axis {
                        if !dragging.get() {
                            ratio.set(split.ratio.unwrap());
                        }
                        return Pane::Split {
                            axis,
                            ratio,
                            dragging,
                            a: Box::new(self.server_layout(
                                split.a.as_ref().unwrap(),
                                *a,
                                existing,
                                state,
                                window,
                                cx,
                            )),
                            b: Box::new(self.server_layout(
                                split.b.as_ref().unwrap(),
                                *b,
                                existing,
                                state,
                                window,
                                cx,
                            )),
                        };
                    }
                }
                Pane::split_node(
                    axis,
                    split.ratio.unwrap(),
                    self.server_layout(
                        split.a.as_ref().unwrap(),
                        Pane::Empty,
                        existing,
                        state,
                        window,
                        cx,
                    ),
                    self.server_layout(
                        split.b.as_ref().unwrap(),
                        Pane::Empty,
                        existing,
                        state,
                        window,
                        cx,
                    ),
                )
            }
        }
    }
}

pub fn rename_workspace(cx: &mut App, workspace: WorkspaceId, name: Option<String>) {
    let host = WorkspaceStore::host_of(cx, workspace);
    let target =
        WorkspaceStore::remote_ref(cx, workspace).map_or(workspace, |remote| remote.workspace);
    if let Some(client) = control_for(cx, host) {
        crate::core::server::runtime().spawn(async move {
            if let Err(error) = client
                .rpc
                .clone()
                .rename_workspace(RenameWorkspaceRequest {
                    workspace_id: Some(target.to_string()),
                    name,
                })
                .await
            {
                log::warn!("rename failed: {error}");
            }
        });
    }
}

pub fn resync_after_local_daemon_change(cx: &mut App) {
    crate::ui::local_link::LocalLink::invalidate(cx);
}
pub fn workspace_is_disposable(cx: &App, workspace: WorkspaceId) -> bool {
    crate::ui::machine_mirror::MachineMirrors::machine(cx, WorkspaceStore::host_of(cx, workspace))
        .is_some_and(|state| {
            state.workspaces.iter().any(|value| {
                value.id.as_deref() == Some(&workspace.to_string()) && value.tab_ids.is_empty()
            })
        })
}

pub fn remove_workspace(cx: &mut App, workspace: WorkspaceId) {
    let host = WorkspaceStore::host_of(cx, workspace);
    let target =
        WorkspaceStore::remote_ref(cx, workspace).map_or(workspace, |remote| remote.workspace);
    if let Some(client) = control_for(cx, host) {
        crate::core::server::runtime().spawn(async move {
            if let Err(error) = client
                .rpc
                .clone()
                .remove_workspace(RemoveWorkspaceRequest {
                    workspace_id: Some(target.to_string()),
                })
                .await
            {
                log::warn!("workspace removal failed: {error}");
            }
        });
    }
}
