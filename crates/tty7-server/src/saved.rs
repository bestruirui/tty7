use std::collections::HashSet;
use std::path::Path;

use serde::{Deserialize, Serialize};
use tty7_proto::v1::{AgentKind, AutoGroupKey, PaneLayout, ShellLaunch, WorkspaceGroups};

#[derive(Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct SavedState {
    pub workspaces: Vec<SavedWorkspace>,
    pub tabs: Vec<SavedTab>,
    pub panes: Vec<SavedPane>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedWorkspace {
    pub id: String,
    pub name: Option<String>,
    pub tab_ids: Vec<String>,
    pub groups: WorkspaceGroups,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedTab {
    pub id: String,
    pub name: Option<String>,
    pub group_id: Option<String>,
    pub auto_group: Option<AutoGroupKey>,
    pub layout: PaneLayout,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedPane {
    pub id: String,
    pub cwd: Option<String>,
    pub shell: Option<ShellLaunch>,
    pub agent: Option<SavedAgent>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedAgent {
    pub kind: AgentKind,
    pub session_id: Option<String>,
    pub launch_argv: Vec<String>,
}

impl SavedState {
    pub fn load(path: &Path) -> std::io::Result<Self> {
        let saved = tty7_common::config::read_json::<Self>(path)?.unwrap_or_default();
        saved
            .validate()
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        Ok(saved)
    }

    fn validate(&self) -> Result<(), &'static str> {
        let mut workspaces = HashSet::new();
        let mut tabs = HashSet::new();
        let mut panes = HashSet::new();
        for workspace in &self.workspaces {
            if uuid::Uuid::parse_str(&workspace.id).is_err() || !workspaces.insert(&workspace.id) {
                return Err("invalid workspace ID");
            }
            let mut groups = HashSet::new();
            for group in &workspace.groups.pinned {
                let id = group.id.as_ref().ok_or("group ID is required")?;
                if uuid::Uuid::parse_str(id).is_err() || !groups.insert(id) {
                    return Err("invalid group ID");
                }
            }
        }
        for tab in &self.tabs {
            if uuid::Uuid::parse_str(&tab.id).is_err() || !tabs.insert(&tab.id) {
                return Err("invalid tab ID");
            }
            validate_layout(&tab.layout)?;
        }
        for pane in &self.panes {
            if uuid::Uuid::parse_str(&pane.id).is_err() || !panes.insert(pane.id.as_str()) {
                return Err("invalid pane ID");
            }
            if let Some(shell) = &pane.shell {
                if shell.program.as_deref().is_none_or(str::is_empty) {
                    return Err("shell program is required");
                }
            }
        }
        let mut assigned = HashSet::new();
        for workspace in &self.workspaces {
            for tab_id in &workspace.tab_ids {
                if !tabs.contains(tab_id) || !assigned.insert(tab_id) {
                    return Err("invalid workspace tab reference");
                }
                let tab = self.tabs.iter().find(|tab| &tab.id == tab_id).unwrap();
                if tab.group_id.as_ref().is_some_and(|id| {
                    !workspace
                        .groups
                        .pinned
                        .iter()
                        .any(|group| group.id.as_ref() == Some(id))
                }) {
                    return Err("invalid tab group reference");
                }
            }
        }
        if assigned.len() != tabs.len() {
            return Err("tab has no workspace");
        }
        let mut assigned = HashSet::new();
        for tab in &self.tabs {
            for id in crate::state::pane_ids(&tab.layout) {
                if !panes.contains(id) || !assigned.insert(id) {
                    return Err("invalid layout pane reference");
                }
            }
        }
        Ok(())
    }
}

fn validate_layout(layout: &PaneLayout) -> Result<(), &'static str> {
    use tty7_proto::v1::{SplitAxis, pane_layout};
    match layout.node.as_ref().ok_or("layout node is required")? {
        pane_layout::Node::PaneId(id) => {
            uuid::Uuid::parse_str(id).map_err(|_| "invalid layout pane ID")?;
        }
        pane_layout::Node::Split(split) => {
            if split
                .axis
                .and_then(|axis| SplitAxis::try_from(axis).ok())
                .is_none_or(|axis| axis == SplitAxis::Unspecified)
            {
                return Err("invalid split axis");
            }
            if !split
                .ratio
                .is_some_and(|ratio| ratio.is_finite() && (0.05..=0.95).contains(&ratio))
            {
                return Err("invalid split ratio");
            }
            validate_layout(split.a.as_ref().ok_or("split A is required")?)?;
            validate_layout(split.b.as_ref().ok_or("split B is required")?)?;
        }
    }
    Ok(())
}
