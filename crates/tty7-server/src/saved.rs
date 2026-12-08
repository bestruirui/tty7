use std::collections::HashSet;
use std::path::Path;

use serde::{Deserialize, Serialize};
use tty7_proto::v1::{PaneLayout, ShellInfo, Tab, Workspace};

#[derive(Default, Serialize, Deserialize)]
pub struct SavedState {
    pub workspaces: Vec<Workspace>,
    pub tabs: Vec<Tab>,
    pub panes: Vec<SavedPane>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedPane {
    pub id: String,
    pub cwd: Option<String>,
    pub shell: Option<ShellInfo>,
    pub agent: Option<SavedAgent>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedAgent {
    pub kind: String,
    pub session_id: Option<String>,
    pub launch_argv: Vec<String>,
}

impl SavedState {
    pub fn load(path: &Path) -> std::io::Result<Self> {
        let mut saved = tty7_common::config::read_json::<Self>(path)?.unwrap_or_default();
        saved
            .validate()
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        Ok(saved)
    }

    fn validate(&mut self) -> Result<(), String> {
        let mut workspaces = HashSet::new();
        let mut tabs = HashSet::new();
        let mut panes = HashSet::new();
        for workspace in &mut self.workspaces {
            workspace.id = Some(
                crate::state::required_id(workspace.id.take())
                    .map_err(|error| error.message().to_owned())?,
            );
            if !workspaces.insert(&workspace.id) {
                return Err("invalid workspace ID".into());
            }
            for id in &mut workspace.tab_ids {
                *id = uuid::Uuid::parse_str(id)
                    .map_err(|_| "invalid workspace tab reference")?
                    .to_string();
            }
            workspace.name = workspace
                .name
                .take()
                .map(|name| name.trim().to_owned())
                .filter(|name| !name.is_empty());
            crate::state::validate_groups(
                workspace
                    .groups
                    .as_mut()
                    .ok_or("workspace groups are required")?,
            )
            .map_err(|error| error.message().to_owned())?;
        }
        for tab in &mut self.tabs {
            tab.id = Some(
                crate::state::required_id(tab.id.take())
                    .map_err(|error| error.message().to_owned())?,
            );
            if !tabs.insert(tab.id.clone().unwrap()) {
                return Err("invalid tab ID".into());
            }
            if let Some(id) = &mut tab.group_id {
                *id = uuid::Uuid::parse_str(id)
                    .map_err(|_| "invalid tab group reference")?
                    .to_string();
            }
            tab.name = tab
                .name
                .take()
                .map(|name| name.trim().to_owned())
                .filter(|name| !name.is_empty());
            if tab
                .auto_group
                .as_ref()
                .is_some_and(|group| group.source.is_none())
            {
                return Err("auto group source is required".into());
            }
            validate_layout(tab.layout.as_mut().ok_or("tab layout is required")?)?;
        }
        for pane in &mut self.panes {
            pane.id = uuid::Uuid::parse_str(&pane.id)
                .map_err(|_| "invalid pane ID")?
                .to_string();
            if !panes.insert(pane.id.as_str()) {
                return Err("invalid pane ID".into());
            }
            if let Some(shell) = &pane.shell {
                if shell.program.as_deref().is_none_or(str::is_empty) {
                    return Err("shell program is required".into());
                }
            }
        }
        let mut assigned = HashSet::new();
        for workspace in &self.workspaces {
            for tab_id in &workspace.tab_ids {
                if !tabs.contains(tab_id) || !assigned.insert(tab_id) {
                    return Err("invalid workspace tab reference".into());
                }
                let tab = self
                    .tabs
                    .iter()
                    .find(|tab| tab.id.as_ref() == Some(tab_id))
                    .unwrap();
                if tab.group_id.as_ref().is_some_and(|id| {
                    !workspace
                        .groups
                        .as_ref()
                        .unwrap()
                        .pinned
                        .iter()
                        .any(|group| group.id.as_ref() == Some(id))
                }) {
                    return Err("invalid tab group reference".into());
                }
            }
        }
        if assigned.len() != tabs.len() {
            return Err("tab has no workspace".into());
        }
        let mut assigned = HashSet::new();
        for tab in &self.tabs {
            for id in tab.layout.as_ref().unwrap().pane_ids() {
                if !panes.contains(id) || !assigned.insert(id) {
                    return Err("invalid layout pane reference".into());
                }
            }
        }
        Ok(())
    }
}

fn validate_layout(layout: &mut PaneLayout) -> Result<(), &'static str> {
    use tty7_proto::v1::{SplitAxis, pane_layout};
    match layout.node.as_mut().ok_or("layout node is required")? {
        pane_layout::Node::PaneId(id) => {
            *id = uuid::Uuid::parse_str(id)
                .map_err(|_| "invalid layout pane ID")?
                .to_string();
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
            validate_layout(split.a.as_mut().ok_or("split A is required")?)?;
            validate_layout(split.b.as_mut().ok_or("split B is required")?)?;
        }
    }
    Ok(())
}
