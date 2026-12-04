use serde::{Deserialize, Serialize};

pub use uuid::Uuid as WorkspaceId;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RemoteTarget {
    Profile {
        id: uuid::Uuid,
    },
    Direct {
        #[serde(default)]
        user: String,
        host: String,
        #[serde(default = "default_ssh_port")]
        port: u16,
    },
}

fn default_ssh_port() -> u16 {
    22
}

impl RemoteTarget {
    #[cfg(test)]
    pub fn direct(user: impl Into<String>, host: impl Into<String>, port: u16) -> RemoteTarget {
        RemoteTarget::Direct {
            user: user.into(),
            host: host.into().to_ascii_lowercase(),
            port,
        }
    }

    pub fn connection_key(&self) -> String {
        match self {
            RemoteTarget::Profile { id } => format!("ssh-profile:{id}"),
            RemoteTarget::Direct { user, host, port } => {
                format!("ssh-direct:{user}@{}:{port}", host.to_ascii_lowercase())
            }
        }
    }

    /// A profile target needs its saved configuration; direct targets carry
    /// their endpoint.
    pub fn resolvable(&self, profiles: &[crate::core::ssh::profile::SshProfile]) -> bool {
        match self {
            RemoteTarget::Profile { id } => profiles.iter().any(|p| p.id == *id),
            RemoteTarget::Direct { .. } => true,
        }
    }

    pub fn host_id(&self) -> crate::core::server::HostId {
        crate::core::server::HostId::from_connection_key(&self.connection_key())
    }
}

impl std::fmt::Display for RemoteTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RemoteTarget::Profile { id } => write!(f, "{id}"),
            RemoteTarget::Direct { user, host, port } => {
                if !user.is_empty() {
                    write!(f, "{user}@")?;
                }
                write!(f, "{host}")?;
                if *port != 22 {
                    write!(f, ":{port}")?;
                }
                Ok(())
            }
        }
    }
}

/// Who carried a workspace entry to its machine, remembered at creation and
/// refreshed on every open while the profile still exists: a `Profile`
/// target is just a config UUID, so once the profile is deleted this snapshot
/// is the only thing left that can name the entry (#485). It never drives a
/// connection — labels and the profile-deletion confirmation only.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RouteSnapshot {
    pub name: String,
    #[serde(default)]
    pub user: String,
    pub host: String,
    #[serde(default = "default_ssh_port")]
    pub port: u16,
}

impl RouteSnapshot {
    pub fn of_profile(profile: &crate::core::ssh::profile::SshProfile) -> RouteSnapshot {
        RouteSnapshot {
            name: profile.name.clone(),
            user: profile.user.clone(),
            host: profile.host.clone(),
            port: profile.port,
        }
    }

    /// The profile's display name when it has one, else the endpoint.
    pub fn label(&self) -> String {
        let name = self.name.trim();
        if !name.is_empty() {
            return name.to_string();
        }
        self.endpoint()
    }

    pub fn endpoint(&self) -> String {
        let mut out = String::new();
        if !self.user.is_empty() {
            out.push_str(&self.user);
            out.push('@');
        }
        out.push_str(&self.host);
        if self.port != 22 {
            out.push(':');
            out.push_str(&self.port.to_string());
        }
        out
    }
}

/// Identity comes from `target` + `workspace` alone: `via` is a
/// label-serving snapshot that changes as profiles are renamed or deleted,
/// and two refs to the same remote workspace must compare (and hash) equal
/// no matter how stale either snapshot is.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteRef {
    pub target: RemoteTarget,
    pub workspace: WorkspaceId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<RouteSnapshot>,
}

impl PartialEq for RemoteRef {
    fn eq(&self, other: &Self) -> bool {
        self.target == other.target && self.workspace == other.workspace
    }
}

impl Eq for RemoteRef {}

impl std::hash::Hash for RemoteRef {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&self.target, state);
        std::hash::Hash::hash(&self.workspace, state);
    }
}

impl RemoteRef {
    pub fn new(target: RemoteTarget, workspace: WorkspaceId) -> RemoteRef {
        RemoteRef {
            target,
            workspace,
            via: None,
        }
    }

    /// Refresh the remembered route from the profile it points at, while that
    /// profile still exists. Called on every (re-)open so a rename or a
    /// repoint lands before the profile can be deleted (#485).
    pub fn refresh_via(&mut self, profiles: &[crate::core::ssh::profile::SshProfile]) {
        if let RemoteTarget::Profile { id } = &self.target
            && let Some(profile) = profiles.iter().find(|p| p.id == *id)
        {
            self.via = Some(RouteSnapshot::of_profile(profile));
        }
    }

    /// The name this route can still answer to with no live config: the
    /// remembered route when there is one, the target's own spelling when
    /// that spelling is a human-readable endpoint,
    /// and — for a profile reduced to a bare UUID, the symptom of #485 — the
    /// caller's placeholder rather than that UUID.
    pub fn route_label(&self, deleted_profile: &str) -> String {
        if let Some(via) = &self.via {
            return via.label();
        }
        match &self.target {
            RemoteTarget::Profile { .. } => deleted_profile.to_string(),
            other => other.to_string(),
        }
    }

    pub fn host_id(&self) -> crate::core::server::HostId {
        self.target.host_id()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedWindow {
    pub workspace: WorkspaceId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection: Option<RemoteTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bounds: Option<super::window_state::WindowState>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowView {
    #[serde(default)]
    pub id: WorkspaceId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<super::window_state::WindowState>,
    #[serde(default)]
    pub open: bool,
    #[serde(default)]
    pub last_active: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<RemoteRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    /// A reference mirrored off its machine's own listing at connect time —
    /// this client has never opened it. Launch restore skips these;
    /// opening one clears the mark.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub synced: bool,
}

impl Default for WindowView {
    fn default() -> Self {
        Self {
            id: WorkspaceId::new_v4(),
            window: None,
            open: true,
            last_active: now_secs(),
            host: None,
            label: None,
            subject: None,
            synced: false,
        }
    }
}

impl WindowView {
    pub fn touch(&mut self) {
        self.last_active = now_secs();
    }

    pub fn on_remote(host: RemoteRef) -> WindowView {
        WindowView {
            host: Some(host),
            ..WindowView::default()
        }
    }

    pub fn is_remote(&self) -> bool {
        self.host.is_some()
    }

    pub fn host_id(&self) -> crate::core::server::HostId {
        match &self.host {
            Some(r) => r.host_id(),
            None => crate::core::server::HostId::LOCAL,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowViews {
    pub views: Vec<WindowView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active: Option<WorkspaceId>,
}

impl WindowViews {
    pub fn get(&self, id: WorkspaceId) -> Option<&WindowView> {
        self.views.iter().find(|w| w.id == id)
    }

    pub fn get_mut(&mut self, id: WorkspaceId) -> Option<&mut WindowView> {
        self.views.iter_mut().find(|w| w.id == id)
    }

    /// Every entry routing through `Profile { id }` — the set a profile
    /// deletion forgets (#485). The caller subtracts entries with a live or
    /// in-flight link before acting on the list.
    pub fn workspaces_via_profile(&self, id: uuid::Uuid) -> Vec<WorkspaceId> {
        self.views
            .iter()
            .filter(|w| matches!(&w.host, Some(h) if h.target == RemoteTarget::Profile { id }))
            .map(|w| w.id)
            .collect()
    }

    /// The workspaces `SelectWorkspace1`…`9`, the Workspaces menu and the
    /// switcher number, in the order the numbers keep: the order this client
    /// first had each one (#760). The list is append-only apart from
    /// deletions, so a number stays with its workspace however often it is
    /// switched to, closed or reopened — the MRU order it used to follow
    /// handed slot 1 to whichever one was used last.
    ///
    /// Synced references are left out: a machine's listing mirrored at
    /// connect time is not a workspace this client has had, and letting it in
    /// would hand the next nine slots to whatever another client made there.
    /// Opening one is what [`WindowViews::mark_claimed`] numbers it for.
    pub fn numbered(&self) -> impl Iterator<Item = &WindowView> {
        self.views.iter().filter(|w| !w.synced)
    }

    /// The entry for `id` stops being a synced reference and becomes this
    /// client's own. A synced entry is moved to the end first, so it takes
    /// the next free number rather than slotting in among — and shifting —
    /// the ones already handed out.
    pub fn mark_claimed(&mut self, id: WorkspaceId) {
        let Some(at) = self.views.iter().position(|w| w.id == id) else {
            return;
        };
        if self.views[at].synced {
            let mut view = self.views.remove(at);
            view.synced = false;
            self.views.push(view);
        }
    }

    pub fn open_views(&self) -> impl Iterator<Item = &WindowView> {
        self.views.iter().filter(|w| w.open)
    }

    pub fn workspace_to_restore(&self) -> Option<WorkspaceId> {
        let focused = self
            .active
            .filter(|id| self.get(*id).is_some_and(|w| w.open));
        focused
            .or_else(|| {
                self.open_views()
                    .max_by_key(|w| w.last_active)
                    .map(|w| w.id)
            })
            .or_else(|| {
                // Never a synced reference: its clock is another client's
                // activity, and "restore" landing on a workspace this client
                // has never opened would dial a machine unasked at launch.
                self.views
                    .iter()
                    .filter(|w| !w.synced)
                    .max_by_key(|w| w.last_active)
                    .map(|w| w.id)
            })
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view() -> WindowView {
        WindowView::default()
    }

    fn remote_view(alias: &str) -> WindowView {
        WindowView::on_remote(RemoteRef::new(
            RemoteTarget::Direct {
                user: String::new(),
                host: alias.into(),
                port: 22,
            },
            WorkspaceId::new_v4(),
        ))
    }

    fn profile_view(id: uuid::Uuid) -> WindowView {
        WindowView::on_remote(RemoteRef::new(
            RemoteTarget::Profile { id },
            WorkspaceId::new_v4(),
        ))
    }

    #[test]
    fn views_saved_before_the_snapshot_existed_still_load() {
        // #485 added `RemoteRef.via`; a views file written before it has no
        // such field and must deserialize with `None`.
        let id = uuid::Uuid::new_v4();
        let ws = uuid::Uuid::new_v4();
        let json = format!(
            r#"{{"views":[{{"id":"{ws}","open":true,"last_active":1700000000,"host":{{"target":{{"kind":"profile","id":"{id}"}},"workspace":"{ws}"}}}}]}}"#
        );
        let views: WindowViews = serde_json::from_str(&json).unwrap();
        let host = views.views[0].host.as_ref().unwrap();
        assert_eq!(host.target, RemoteTarget::Profile { id });
        assert_eq!(host.via, None);
    }

    #[test]
    fn remote_ref_with_a_snapshot_round_trips() {
        let mut host = RemoteRef::new(
            RemoteTarget::Profile {
                id: uuid::Uuid::new_v4(),
            },
            WorkspaceId::new_v4(),
        );
        host.via = Some(RouteSnapshot {
            name: "lager".into(),
            user: "deploy".into(),
            host: "10.2.3.4".into(),
            port: 2222,
        });
        let back: RemoteRef = serde_json::from_str(&serde_json::to_string(&host).unwrap()).unwrap();
        assert_eq!(back, host, "equality ignores via, so compare it directly");
        assert_eq!(
            back.via.as_ref().unwrap().endpoint(),
            "deploy@10.2.3.4:2222"
        );
    }

    #[test]
    fn remote_ref_equality_ignores_the_snapshot() {
        let target = RemoteTarget::Profile {
            id: uuid::Uuid::new_v4(),
        };
        let ws = WorkspaceId::new_v4();
        let bare = RemoteRef::new(target.clone(), ws);
        let mut remembered = RemoteRef::new(target, ws);
        remembered.via = Some(RouteSnapshot {
            name: "lager".into(),
            user: String::new(),
            host: "h".into(),
            port: 22,
        });
        // `claim_remote` finds existing entries by this equality; a refreshed
        // snapshot must never read as a different route and pile up entries.
        assert_eq!(bare, remembered);
    }

    #[test]
    fn route_label_never_lands_on_a_bare_profile_uuid() {
        // The symptom of #485, pinned: a profile entry whose config is gone
        // must never render its raw UUID as a name.
        let id = uuid::Uuid::new_v4();
        let bare = RemoteRef::new(RemoteTarget::Profile { id }, WorkspaceId::new_v4());
        let label = bare.route_label("已删除的配置");
        assert_eq!(label, "已删除的配置");
        assert!(!label.contains(id.to_string().as_str()));

        let mut remembered = bare.clone();
        remembered.via = Some(RouteSnapshot {
            name: "lager".into(),
            user: "qhw".into(),
            host: "222.29.101.16".into(),
            port: 22,
        });
        assert_eq!(remembered.route_label("已删除的配置"), "lager");

        // Targets that spell themselves readably never need the placeholder.
        let alias = RemoteRef::new(
            RemoteTarget::Direct {
                user: String::new(),
                host: "build-box".into(),
                port: 22,
            },
            WorkspaceId::new_v4(),
        );
        assert_eq!(alias.route_label("已删除的配置"), "build-box");
    }

    #[test]
    fn snapshot_label_prefers_the_name_then_the_endpoint() {
        let named = RouteSnapshot {
            name: "lager".into(),
            user: "qhw".into(),
            host: "222.29.101.16".into(),
            port: 22,
        };
        assert_eq!(named.label(), "lager");
        let unnamed = RouteSnapshot {
            name: "  ".into(),
            ..named.clone()
        };
        assert_eq!(unnamed.label(), "qhw@222.29.101.16");
        assert_eq!(named.endpoint(), "qhw@222.29.101.16");
    }

    #[test]
    fn resolvable_checks_saved_profiles() {
        let id = uuid::Uuid::new_v4();
        let mut profile = crate::core::ssh::profile::SshProfile::new("lager");
        profile.id = id;
        let profiles = std::slice::from_ref(&profile);

        let by_profile = RemoteTarget::Profile { id };
        assert!(by_profile.resolvable(profiles));
        assert!(!by_profile.resolvable(&[]));

        assert!(RemoteTarget::direct("me", "box.local", 22).resolvable(&[]));
    }

    #[test]
    fn workspaces_via_profile_counts_all_and_only_its_entries() {
        let doomed = uuid::Uuid::new_v4();
        let kept = uuid::Uuid::new_v4();
        let a = profile_view(doomed);
        let b = profile_view(doomed);
        let c = profile_view(kept);
        let d = remote_view("build-box");
        let e = view();
        let views = WindowViews {
            views: vec![a.clone(), b.clone(), c, d, e],
            ..WindowViews::default()
        };
        let got = views.workspaces_via_profile(doomed);
        assert_eq!(got.len(), 2, "one machine can hold several entries (#485)");
        assert!(got.contains(&a.id) && got.contains(&b.id));
    }

    #[test]
    fn an_empty_or_partial_file_decodes_to_defaults() {
        let empty: WindowViews = serde_json::from_str("{}").unwrap();
        assert!(empty.views.is_empty());
        assert!(empty.active.is_none());
        let partial: WindowViews = serde_json::from_str(r#"{"views":[{}]}"#).unwrap();
        assert_eq!(partial.views.len(), 1);
        assert!(!partial.views[0].is_remote());
    }

    #[test]
    fn connection_keys_match_the_contract_table() {
        let uuid = uuid::Uuid::parse_str("6a8f2a1e-1c1b-4f7a-9d3e-2b5c8e4a7f01").unwrap();
        assert_eq!(
            RemoteTarget::Profile { id: uuid }.connection_key(),
            "ssh-profile:6a8f2a1e-1c1b-4f7a-9d3e-2b5c8e4a7f01"
        );
        assert_eq!(
            RemoteTarget::direct("me", "box.local", 22).connection_key(),
            "ssh-direct:me@box.local:22"
        );
        assert_eq!(
            RemoteTarget::direct("me", "box.local", 2222).connection_key(),
            "ssh-direct:me@box.local:2222"
        );
    }

    #[test]
    fn direct_target_host_keys_are_normalized() {
        let shouty = RemoteTarget::Direct {
            user: "me".into(),
            host: "BOX.LOCAL".into(),
            port: 22,
        };
        assert_eq!(
            shouty.host_id(),
            RemoteTarget::direct("me", "box.local", 22).host_id()
        );
    }

    #[test]
    fn views_on_one_box_share_a_host_id() {
        let target = RemoteTarget::Direct {
            user: String::new(),
            host: "devbox".into(),
            port: 22,
        };
        let a = WindowView::on_remote(RemoteRef::new(target.clone(), WorkspaceId::new_v4()));
        let b = WindowView::on_remote(RemoteRef::new(target.clone(), WorkspaceId::new_v4()));
        assert_ne!(
            a.host.as_ref().unwrap().workspace,
            b.host.as_ref().unwrap().workspace
        );
        assert_eq!(a.host_id(), b.host_id(), "same machine, one HostId");
        assert!(!a.host_id().is_local());

        let other = remote_view("other");
        assert_ne!(a.host_id(), other.host_id());

        assert_eq!(view().host_id(), crate::core::server::HostId::LOCAL);
    }

    #[test]
    fn open_views_partition_by_flag() {
        let mut open_one = view();
        open_one.open = true;
        let mut closed = view();
        closed.open = false;
        let open_id = open_one.id;
        let all = WindowViews {
            active: None,
            views: vec![open_one, closed],
        };
        assert_eq!(
            all.open_views().map(|w| w.id).collect::<Vec<_>>(),
            vec![open_id]
        );
    }

    #[test]
    fn launch_restore_never_lands_on_a_synced_reference() {
        // A synced entry's clock is another client's activity; restoring it
        // would dial its machine unasked at launch.
        let mut synced = view();
        synced.open = false;
        synced.synced = true;
        synced.last_active = 999;
        let mut mine = view();
        mine.open = false;
        mine.last_active = 10;
        let mine_id = mine.id;

        let all = WindowViews {
            active: None,
            views: vec![synced, mine],
        };
        assert_eq!(all.workspace_to_restore(), Some(mine_id));

        let mut only_synced = view();
        only_synced.open = false;
        only_synced.synced = true;
        let all = WindowViews {
            active: None,
            views: vec![only_synced],
        };
        assert_eq!(
            all.workspace_to_restore(),
            None,
            "nothing of this client's own to restore starts fresh instead"
        );
    }

    #[test]
    fn launch_restores_the_focused_workspace_not_the_most_recently_touched() {
        let mut focused = view();
        focused.open = true;
        focused.last_active = 100;
        let mut busier = view();
        busier.open = true;
        busier.last_active = 900;
        let (focused_id, busier_id) = (focused.id, busier.id);

        let all = WindowViews {
            active: Some(focused_id),
            views: vec![focused, busier],
        };
        assert_eq!(all.workspace_to_restore(), Some(focused_id));
        assert_eq!(
            all.open_views().count(),
            2,
            "the others stay open in the store — launch detaches them, this does not"
        );

        let all = WindowViews {
            active: None,
            ..all
        };
        assert_eq!(all.workspace_to_restore(), Some(busier_id));

        let mut closed = view();
        closed.open = false;
        let closed_id = closed.id;
        let mut open_one = view();
        open_one.open = true;
        let open_id = open_one.id;
        let all = WindowViews {
            active: Some(closed_id),
            views: vec![closed, open_one],
        };
        assert_eq!(all.workspace_to_restore(), Some(open_id));

        let mut first_closed = view();
        first_closed.open = false;
        first_closed.last_active = 100;
        let mut closed_last = view();
        closed_last.open = false;
        closed_last.last_active = 900;
        let closed_last_id = closed_last.id;
        let all = WindowViews {
            active: None,
            views: vec![first_closed, closed_last],
        };
        assert_eq!(all.workspace_to_restore(), Some(closed_last_id));

        let all = WindowViews {
            active: Some(WorkspaceId::new_v4()),
            ..all
        };
        assert_eq!(all.workspace_to_restore(), Some(closed_last_id));

        assert_eq!(WindowViews::default().workspace_to_restore(), None);
    }

    #[test]
    fn an_open_workspace_outranks_a_more_recently_touched_detached_one() {
        let mut open_one = view();
        open_one.open = true;
        open_one.last_active = 100;
        let open_id = open_one.id;
        let mut detached = view();
        detached.open = false;
        detached.last_active = 900;

        let all = WindowViews {
            active: None,
            views: vec![open_one, detached],
        };
        assert_eq!(all.workspace_to_restore(), Some(open_id));
    }

    fn numbers(views: &WindowViews) -> Vec<WorkspaceId> {
        views.numbered().map(|w| w.id).collect()
    }

    #[test]
    fn workspace_numbers_do_not_follow_use() {
        let (a, b, c) = (view(), view(), view());
        let (a_id, b_id, c_id) = (a.id, b.id, c.id);
        let mut views = WindowViews {
            views: vec![a, b, c],
            ..WindowViews::default()
        };
        // Using the third one, closing the first: the MRU order the numbers
        // used to follow would now be c, b, a (#760).
        views.get_mut(c_id).unwrap().last_active = u64::MAX;
        views.get_mut(a_id).unwrap().open = false;
        views.active = Some(c_id);
        assert_eq!(numbers(&views), vec![a_id, b_id, c_id]);
    }

    #[test]
    fn a_synced_reference_takes_no_number_until_it_is_opened() {
        let a = view();
        let mut synced = view();
        synced.synced = true;
        synced.open = false;
        let b = view();
        let (a_id, s_id, b_id) = (a.id, synced.id, b.id);
        let mut views = WindowViews {
            views: vec![a, synced, b],
            ..WindowViews::default()
        };
        assert_eq!(numbers(&views), vec![a_id, b_id]);

        // Opened, it takes the next number instead of pushing `b` along.
        views.mark_claimed(s_id);
        assert_eq!(numbers(&views), vec![a_id, b_id, s_id]);
        assert!(!views.get(s_id).unwrap().synced);

        // Claiming one that already has its number leaves it where it is.
        views.mark_claimed(a_id);
        assert_eq!(numbers(&views), vec![a_id, b_id, s_id]);
    }

    #[test]
    fn deleting_a_workspace_closes_the_gap_behind_it() {
        let (a, b, c) = (view(), view(), view());
        let (a_id, b_id, c_id) = (a.id, b.id, c.id);
        let mut views = WindowViews {
            views: vec![a, b, c],
            ..WindowViews::default()
        };
        views.views.retain(|w| w.id != b_id);
        assert_eq!(numbers(&views), vec![a_id, c_id]);
    }
}

pub use crate::core::server::HostId;

pub struct WorkspaceStore {
    views: WindowViews,
}

impl gpui::Global for WorkspaceStore {}

impl WorkspaceStore {
    pub fn init(cx: &mut gpui::App) {
        let cfg = cx.global::<super::config::Config>();
        let entries: Vec<_> = cfg
            .windows
            .iter()
            .map(|saved| {
                let mut view = match &saved.connection {
                    Some(target) => {
                        WindowView::on_remote(RemoteRef::new(target.clone(), saved.workspace))
                    }
                    None => WindowView {
                        id: saved.workspace,
                        ..Default::default()
                    },
                };
                view.window = saved.bounds.filter(|bounds| bounds.is_usable());
                view
            })
            .collect();
        let views = WindowViews {
            active: entries.last().map(|view| view.id),
            views: entries,
        };
        cx.set_global(Self { views });
    }

    #[cfg(test)]
    pub fn install_for_test(cx: &mut gpui::App, views: WindowViews) {
        cx.set_global(Self { views });
    }

    pub fn all(cx: &gpui::App) -> &WindowViews {
        static EMPTY: std::sync::OnceLock<WindowViews> = std::sync::OnceLock::new();
        match cx.try_global::<Self>() {
            Some(store) => &store.views,
            None => EMPTY.get_or_init(WindowViews::default),
        }
    }

    fn try_store(cx: &mut gpui::App) -> Option<&mut Self> {
        cx.has_global::<Self>().then(|| cx.global_mut::<Self>())
    }

    pub fn claim(cx: &mut gpui::App, id: Option<WorkspaceId>) -> WorkspaceId {
        let Some(store) = Self::try_store(cx) else {
            return WorkspaceId::new_v4();
        };
        // A synced reference being opened takes the next workspace number
        // rather than the slot it was mirrored into (#760).
        if let Some(id) = id {
            store.views.mark_claimed(id);
        }
        let view = match id {
            // A named workspace keeps its name even when this client has never
            // opened it: the CLI and other clients make workspaces too, and the
            // id in the machine's tree is the one a window has to claim. Taking
            // a fresh id here would have opened an empty stranger instead.
            Some(id) => match store.views.views.iter().position(|w| w.id == id) {
                Some(at) => &mut store.views.views[at],
                None => {
                    store.views.views.push(WindowView {
                        id,
                        ..WindowView::default()
                    });
                    store.views.views.last_mut().expect("just pushed")
                }
            },
            None => {
                store.views.views.push(WindowView::default());
                store.views.views.last_mut().expect("just pushed")
            }
        };
        view.open = true;
        view.synced = false;
        view.touch();
        let claimed = view.id;
        store.views.active = Some(claimed);
        claimed
    }

    pub fn record_geometry(
        cx: &mut gpui::App,
        id: WorkspaceId,
        window: crate::core::window_state::WindowState,
    ) {
        let hint = Self::all(cx)
            .get(id)
            .and_then(|view| crate::ui::machine_mirror::display_hint(cx, view));
        let Some(store) = Self::try_store(cx) else {
            return;
        };
        let Some(view) = store.views.get_mut(id) else {
            return;
        };
        view.window = Some(window);
        if let Some((label, subject)) = hint {
            view.label = Some(label);
            view.subject = subject;
        }
        if let Some(config) = cx.try_global::<super::config::Config>()
            && config.remember_window_size
            && config.default_window != Some(window)
        {
            cx.global_mut::<super::config::Config>().default_window = Some(window);
        }
    }

    pub fn focus(cx: &mut gpui::App, id: WorkspaceId) {
        let Some(store) = Self::try_store(cx) else {
            return;
        };
        if let Some(view) = store.views.get_mut(id) {
            view.touch();
        }
        store.views.active = Some(id);
    }

    /// Restore the one window a launch reopens, detaching every other that
    /// was open at quit. The count comes back with the id: those workspaces
    /// are still running, and silence about them is how they get forgotten
    /// (#597) — the caller is expected to say something.
    pub fn restore_one(cx: &mut gpui::App) -> Option<(WorkspaceId, usize)> {
        let store = Self::try_store(cx)?;
        let keep = store.views.workspace_to_restore()?;
        let reattaching = store.views.get(keep).is_some_and(|view| !view.open);
        let mut detached = 0usize;
        for view in &mut store.views.views {
            if view.open && view.id != keep {
                view.open = false;
                detached += 1;
            }
        }
        store.views.active = Some(keep);
        if reattaching {
            log::info!("launch: no window was open at quit; reattaching the last one closed");
        } else if detached > 0 {
            log::info!("launch: restoring 1 workspace, left {detached} detached");
        }
        Some((keep, detached))
    }

    pub fn close_window(cx: &mut gpui::App, id: WorkspaceId) {
        let hint = Self::all(cx)
            .get(id)
            .and_then(|view| crate::ui::machine_mirror::display_hint(cx, view));
        let Some(store) = Self::try_store(cx) else {
            return;
        };
        if let Some(view) = store.views.get_mut(id) {
            view.open = false;
            view.touch();
            if let Some((label, subject)) = hint {
                view.label = Some(label);
                view.subject = subject;
            }
        }
    }

    pub fn remove(cx: &mut gpui::App, id: WorkspaceId) {
        let Some(store) = Self::try_store(cx) else {
            return;
        };
        store.views.views.retain(|w| w.id != id);
        if store.views.active == Some(id) {
            store.views.active = None;
        }
    }

    pub fn host_of(cx: &gpui::App, id: WorkspaceId) -> HostId {
        host_for(Self::all(cx), id)
    }

    pub fn remote_ref(cx: &gpui::App, id: WorkspaceId) -> Option<RemoteRef> {
        Self::all(cx).get(id).and_then(|w| w.host.clone())
    }

    pub fn machine_is_connected(cx: &mut gpui::App, id: WorkspaceId) -> bool {
        let Some(host) = Self::remote_ref(cx, id) else {
            return true;
        };
        crate::ui::host_registry::HostRegistry::get(cx, host.host_id()).is_some()
    }

    pub fn claim_remote(cx: &mut gpui::App, mut host: RemoteRef) -> WorkspaceId {
        // Remember the route while it still resolves: after the profile is
        // deleted, this snapshot is the only name the entry has left (#485).
        // Every (re-)open comes through here, so a rename or a repoint is
        // picked up in time.
        if let Some(cfg) = cx.try_global::<crate::core::config::Config>() {
            host.refresh_via(&cfg.ssh_profiles);
        }
        let Some(store) = Self::try_store(cx) else {
            return WorkspaceId::new_v4();
        };
        let existing = store
            .views
            .views
            .iter_mut()
            .find(|w| w.host.as_ref() == Some(&host));
        let id = match existing {
            Some(view) => {
                // A fresh snapshot refreshes the stored one; a `None` here
                // means the profile is already gone and the stored snapshot
                // is the last name the entry has — keep it.
                if let (Some(h), Some(via)) = (view.host.as_mut(), host.via.clone()) {
                    h.via = Some(via);
                }
                view.id
            }
            None => {
                let view = WindowView::on_remote(host);
                let id = view.id;
                store.views.views.push(view);
                id
            }
        };
        // Claimed is opened: the reference stops being a mirror of someone
        // else's listing and becomes this client's own — numbered after the
        // ones it already had (#760).
        store.views.mark_claimed(id);
        id
    }

    /// Mirrors one machine's own workspace listing into the store at connect
    /// time, so the switcher still knows that machine's workspaces after a
    /// restart, link or no link. Listed workspaces the store has never seen
    /// get a reference marked `synced` (launch restore skips those); ones it
    /// has get their label refreshed; unopened references whose workspace has
    /// left the listing — deleted by another client — are dropped.
    pub fn sync_remote(
        cx: &mut gpui::App,
        target: &RemoteTarget,
        listing: &[(WorkspaceId, String)],
    ) {
        let profiles = cx
            .try_global::<crate::core::config::Config>()
            .map(|cfg| cfg.ssh_profiles.clone())
            .unwrap_or_default();
        let Some(store) = Self::try_store(cx) else {
            return;
        };
        for (ws, name) in listing {
            let label = Some(name.trim().to_string()).filter(|n| !n.is_empty());
            match store.views.views.iter_mut().find(|w| {
                w.host
                    .as_ref()
                    .is_some_and(|h| &h.target == target && h.workspace == *ws)
            }) {
                Some(view) => {
                    if !view.open && label.is_some() {
                        view.label = label;
                    }
                }
                None => {
                    let mut host = RemoteRef::new(target.clone(), *ws);
                    host.refresh_via(&profiles);
                    let mut view = WindowView::on_remote(host);
                    view.open = false;
                    view.synced = true;
                    view.label = label;
                    view.last_active = 0;
                    store.views.views.push(view);
                }
            }
        }
        let listed: std::collections::HashSet<WorkspaceId> =
            listing.iter().map(|(ws, ..)| *ws).collect();
        store.views.views.retain(|w| {
            let Some(host) = w.host.as_ref() else {
                return true;
            };
            &host.target != target || w.open || listed.contains(&host.workspace)
        });
    }
}

pub(crate) fn host_for(views: &WindowViews, id: WorkspaceId) -> HostId {
    views.get(id).map(|w| w.host_id()).unwrap_or(HostId::LOCAL)
}

#[cfg(test)]
mod store_tests {
    use super::*;

    #[test]
    fn a_window_binds_to_exactly_one_machine() {
        let build = RemoteTarget::Direct {
            user: String::new(),
            host: "build-box".into(),
            port: 22,
        };
        let gpu = RemoteTarget::direct("me", "gpu.lab", 2222);

        let local = WindowView::default();
        let build_a = WindowView::on_remote(RemoteRef::new(build.clone(), WorkspaceId::new_v4()));
        let build_b = WindowView::on_remote(RemoteRef::new(build, WorkspaceId::new_v4()));
        let gpu_a = WindowView::on_remote(RemoteRef::new(gpu, WorkspaceId::new_v4()));
        let (local_id, build_a_id, build_b_id, gpu_id) =
            (local.id, build_a.id, build_b.id, gpu_a.id);

        let views = WindowViews {
            views: vec![local, build_a, build_b, gpu_a],
            ..WindowViews::default()
        };

        let l = host_for(&views, local_id);
        let b1 = host_for(&views, build_a_id);
        let b2 = host_for(&views, build_b_id);
        let g = host_for(&views, gpu_id);
        assert_eq!(l, HostId::LOCAL);
        assert_eq!(b1, b2, "two workspaces on one box share its connection");
        assert_ne!(b1, g);
        assert_ne!(b1, l);
        assert_ne!(g, l);

        assert_eq!(host_for(&views, build_a_id), b1);

        assert_eq!(host_for(&views, WorkspaceId::new_v4()), HostId::LOCAL);
    }

    #[gpui::test]
    fn restore_one_keeps_one_window_and_reports_the_rest(cx: &mut gpui::TestAppContext) {
        // `restore_one` saves, and a test has no business writing the real views.
        let _ = tty7_common::config::set_config_dir(
            std::env::temp_dir().join(format!("tty7-session-test-{}", std::process::id())),
        );
        cx.update(|cx| {
            WorkspaceStore::install_for_test(cx, WindowViews::default());
            let first = WorkspaceStore::claim(cx, None);
            let _second = WorkspaceStore::claim(cx, None);
            let third = WorkspaceStore::claim(cx, None);

            let (kept, detached) =
                WorkspaceStore::restore_one(cx).expect("three open windows restore one");
            assert_eq!(kept, third, "the most recently active window wins");
            assert_eq!(
                detached, 2,
                "the other two are still running — the launch has to say so (#597)"
            );
            let views = WorkspaceStore::all(cx);
            assert!(!views.get(first).expect("first survives").open);
            assert!(views.get(third).expect("third survives").open);

            // Restoring again with the other two already detached reports
            // nothing: the notification is for the launch that did the
            // detaching, not every launch after it.
            let (_, detached) =
                WorkspaceStore::restore_one(cx).expect("the open window restores again");
            assert_eq!(detached, 0);
        });
    }

    #[gpui::test]
    fn claiming_a_workspace_the_store_never_saw_keeps_the_id_it_was_given(
        cx: &mut gpui::TestAppContext,
    ) {
        // `claim` saves, and a test has no business writing the real views.
        let _ = tty7_common::config::set_config_dir(
            std::env::temp_dir().join(format!("tty7-session-test-{}", std::process::id())),
        );
        cx.update(|cx| {
            WorkspaceStore::install_for_test(cx, WindowViews::default());

            // The id came off the machine tree — the CLI made this one.
            let on_the_machine = WorkspaceId::new_v4();
            assert_eq!(
                WorkspaceStore::claim(cx, Some(on_the_machine)),
                on_the_machine,
                "a fresh id here would have opened an empty stranger instead"
            );
            assert_eq!(
                WorkspaceStore::claim(cx, Some(on_the_machine)),
                on_the_machine,
                "claiming it twice finds the entry rather than piling up"
            );
            assert_eq!(WorkspaceStore::all(cx).views.len(), 1);

            let fresh = WorkspaceStore::claim(cx, None);
            assert_ne!(fresh, on_the_machine);
            assert_eq!(WorkspaceStore::all(cx).views.len(), 2);
        });
    }

    #[gpui::test]
    fn claim_remote_remembers_the_route_and_refreshes_it_while_the_profile_lives(
        cx: &mut gpui::TestAppContext,
    ) {
        // #485: the snapshot is written at creation, refreshed on every
        // re-open while the profile still exists, and — once the profile is
        // gone — kept as the last name the entry has.
        let _ = tty7_common::config::set_config_dir(
            std::env::temp_dir().join(format!("tty7-session-test-{}", std::process::id())),
        );
        cx.update(|cx| {
            let profile_id = uuid::Uuid::new_v4();
            let mut profile = crate::core::ssh::profile::SshProfile::new("lager");
            profile.id = profile_id;
            profile.user = "qhw".into();
            profile.host = "222.29.101.16".into();
            let mut cfg = crate::core::config::Config::default();
            cfg.ssh_profiles.push(profile);
            cx.set_global(cfg);
            WorkspaceStore::install_for_test(cx, WindowViews::default());

            let target = RemoteTarget::Profile { id: profile_id };
            let machine_ws = WorkspaceId::new_v4();
            let entry =
                WorkspaceStore::claim_remote(cx, RemoteRef::new(target.clone(), machine_ws));
            let via = WorkspaceStore::all(cx)
                .get(entry)
                .and_then(|w| w.host.as_ref())
                .and_then(|h| h.via.clone())
                .expect("creation writes the snapshot");
            assert_eq!(via.label(), "lager");
            assert_eq!(via.endpoint(), "qhw@222.29.101.16");

            // A rename lands on the next open, without piling up entries.
            cx.global_mut::<crate::core::config::Config>().ssh_profiles[0].name =
                "lager-renamed".into();
            let again =
                WorkspaceStore::claim_remote(cx, RemoteRef::new(target.clone(), machine_ws));
            assert_eq!(again, entry);
            assert_eq!(WorkspaceStore::all(cx).views.len(), 1);
            let via = WorkspaceStore::all(cx)
                .get(entry)
                .and_then(|w| w.host.as_ref())
                .and_then(|h| h.via.clone())
                .unwrap();
            assert_eq!(via.label(), "lager-renamed");

            // Once the profile is gone, the stored snapshot survives a
            // re-open with a via-less ref.
            cx.global_mut::<crate::core::config::Config>()
                .ssh_profiles
                .clear();
            let orphaned = WorkspaceStore::claim_remote(cx, RemoteRef::new(target, machine_ws));
            assert_eq!(orphaned, entry);
            let via = WorkspaceStore::all(cx)
                .get(entry)
                .and_then(|w| w.host.as_ref())
                .and_then(|h| h.via.clone())
                .unwrap();
            assert_eq!(via.label(), "lager-renamed", "the last name is kept");
        });
    }

    #[test]
    fn host_ids_group_by_machine_not_by_workspace() {
        let build = RemoteTarget::Direct {
            user: String::new(),
            host: "build-box".into(),
            port: 22,
        };
        let other = RemoteTarget::Direct {
            user: String::new(),
            host: "other-box".into(),
            port: 22,
        };
        let a = WindowView::on_remote(RemoteRef::new(build.clone(), WorkspaceId::new_v4()));
        let b = WindowView::on_remote(RemoteRef::new(build, WorkspaceId::new_v4()));
        let c = WindowView::on_remote(RemoteRef::new(other, WorkspaceId::new_v4()));
        let local = WindowView::default();

        assert_eq!(a.host_id(), b.host_id());
        assert_ne!(a.host_id(), c.host_id());
        assert_eq!(local.host_id(), HostId::LOCAL);
        assert_ne!(a.host_id(), HostId::LOCAL);
    }

    #[gpui::test]
    fn connect_time_sync_mirrors_the_machines_listing(cx: &mut gpui::TestAppContext) {
        // `sync_remote` saves; a test has no business writing the real views.
        let _ = tty7_common::config::set_config_dir(
            std::env::temp_dir().join(format!("tty7-session-test-{}", std::process::id())),
        );
        cx.update(|cx| {
            WorkspaceStore::install_for_test(cx, WindowViews::default());
            let target = RemoteTarget::direct("me", "devbox", 22);
            let elsewhere = RemoteTarget::direct("me", "gpu-lab", 22);
            let (a, b, c) = (
                WorkspaceId::new_v4(),
                WorkspaceId::new_v4(),
                WorkspaceId::new_v4(),
            );

            // A workspace on another machine must never be touched by this
            // machine's sync.
            let kept = WorkspaceStore::claim_remote(cx, RemoteRef::new(elsewhere, c));

            WorkspaceStore::sync_remote(cx, &target, &[(a, "api".into()), (b, "web".into())]);
            let synced: Vec<_> = WorkspaceStore::all(cx)
                .views
                .iter()
                .filter(|w| w.synced)
                .collect();
            assert_eq!(synced.len(), 2, "both listed workspaces gain a reference");
            assert!(
                synced.iter().all(|w| !w.open),
                "a mirrored reference is not an open window"
            );

            // The next listing dropped `b` (deleted by another client) and
            // renamed `a`: the reference set follows the machine.
            WorkspaceStore::sync_remote(cx, &target, &[(a, "api-v2".into())]);
            let store = WorkspaceStore::all(cx);
            let of_target: Vec<_> = store
                .views
                .iter()
                .filter(|w| w.host.as_ref().is_some_and(|h| h.workspace == a))
                .collect();
            assert_eq!(of_target.len(), 1);
            assert_eq!(of_target[0].label.as_deref(), Some("api-v2"));
            assert!(
                !store
                    .views
                    .iter()
                    .any(|w| w.host.as_ref().is_some_and(|h| h.workspace == b)),
                "a workspace the machine no longer lists is dropped"
            );
            assert!(
                store.get(kept).is_some(),
                "another machine's entries are not this sync's to prune"
            );

            // Claiming the reference makes it this client's own.
            let local = WorkspaceStore::claim_remote(cx, RemoteRef::new(target.clone(), a));
            assert!(!WorkspaceStore::all(cx).get(local).expect("claimed").synced);
            WorkspaceStore::sync_remote(cx, &target, &[(a, "api-v3".into())]);
            let view = WorkspaceStore::all(cx).get(local).expect("still there");
            assert_eq!(
                view.label.as_deref(),
                Some("api-v3"),
                "the name still follows the machine"
            );
        });
    }
}
