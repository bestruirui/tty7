use std::path::Path;
pub use tty7_client::v1::auto_group_key::Source as AutoKey;
pub use tty7_client::v1::{AutoGroupKey, TabGroup as PinnedGroup, WorkspaceGroups};
pub type GroupId = uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum GroupKey {
    Pinned(GroupId),
    Auto(AutoKey),
}
impl GroupKey {
    pub fn pinned(&self) -> Option<GroupId> {
        if let Self::Pinned(id) = self {
            Some(*id)
        } else {
            None
        }
    }
    pub fn auto(&self) -> Option<&AutoKey> {
        if let Self::Auto(key) = self {
            Some(key)
        } else {
            None
        }
    }
}

pub trait GroupDisplay {
    fn group_id(&self) -> GroupId;
    fn label(name: impl Into<String>) -> Self;
    fn for_folder(path: &Path) -> Self;
}
impl GroupDisplay for PinnedGroup {
    fn group_id(&self) -> GroupId {
        self.id.as_ref().unwrap().parse().unwrap()
    }
    fn label(name: impl Into<String>) -> Self {
        Self {
            id: Some(uuid::Uuid::new_v4().to_string()),
            name: Some(name.into()),
            folder: None,
            collapsed: false,
        }
    }
    fn for_folder(path: &Path) -> Self {
        Self {
            id: Some(uuid::Uuid::new_v4().to_string()),
            name: None,
            folder: Some(path.to_string_lossy().into_owned()),
            collapsed: false,
        }
    }
}

pub trait GroupSettings {
    fn get(&self, id: GroupId) -> Option<&PinnedGroup>;
    fn get_mut(&mut self, id: GroupId) -> Option<&mut PinnedGroup>;
    fn is_folded(&self, key: Option<&GroupKey>) -> bool;
    fn toggle_folded(&mut self, key: Option<&GroupKey>);
}
impl GroupSettings for WorkspaceGroups {
    fn get(&self, id: GroupId) -> Option<&PinnedGroup> {
        self.pinned.iter().find(|group| group.group_id() == id)
    }
    fn get_mut(&mut self, id: GroupId) -> Option<&mut PinnedGroup> {
        self.pinned.iter_mut().find(|group| group.group_id() == id)
    }
    fn is_folded(&self, key: Option<&GroupKey>) -> bool {
        match key {
            Some(GroupKey::Pinned(id)) => self.get(*id).unwrap().collapsed,
            Some(GroupKey::Auto(key)) => self
                .auto_collapsed
                .iter()
                .any(|entry| entry.source.as_ref() == Some(key)),
            None => self.ungrouped_collapsed,
        }
    }
    fn toggle_folded(&mut self, key: Option<&GroupKey>) {
        match key {
            Some(GroupKey::Pinned(id)) => {
                let group = self.get_mut(*id).unwrap();
                group.collapsed = !group.collapsed;
            }
            Some(GroupKey::Auto(key)) => match self
                .auto_collapsed
                .iter()
                .position(|entry| entry.source.as_ref() == Some(key))
            {
                Some(at) => {
                    self.auto_collapsed.remove(at);
                }
                None => self.auto_collapsed.push(AutoGroupKey {
                    source: Some(key.clone()),
                }),
            },
            None => self.ungrouped_collapsed = !self.ungrouped_collapsed,
        }
    }
}

pub fn pinned_names(groups: &[PinnedGroup]) -> Vec<String> {
    groups
        .iter()
        .map(|group| {
            group.name.clone().unwrap_or_else(|| {
                group
                    .folder
                    .as_deref()
                    .and_then(|folder| Path::new(folder).file_name())
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default()
            })
        })
        .collect()
}
pub fn auto_names(groups: &[&AutoKey]) -> Vec<String> {
    groups
        .iter()
        .map(|group| match group {
            AutoKey::Repo(path) | AutoKey::Cwd(path) => tty7_common::path::file_name(path)
                .unwrap_or(path)
                .to_owned(),
        })
        .collect()
}
