mod icon;
#[cfg(any(target_os = "macos", target_os = "windows"))]
mod native;
#[cfg(target_os = "linux")]
mod sni;

#[cfg(any(target_os = "macos", target_os = "windows"))]
use native::Backend;
#[cfg(target_os = "linux")]
use sni::Backend;

use std::sync::Mutex;

use crate::core::config::Config;
use crate::ui::agent_display::AgentStatus;
use crate::ui::host_registry::{HostId, HostRegistry};
use crate::ui::i18n::{L10nKey, t};
use gpui::App;

const POLL: std::time::Duration = std::time::Duration::from_millis(1000);

/// Handed out to callers that live outside the UI thread — notification click
/// handlers, which run on a platform callback thread and can only enqueue.
///
/// The dispatch loop is created once, for the whole process. A window can be
/// built and retired many times (the tray keeps the app alive windowless), so
/// the channel must survive as long as the app does — it does, because the
/// loop outlives every window.
static SENDER: Mutex<Option<smol::channel::Sender<TrayAction>>> = Mutex::new(None);

/// Whether an icon is actually on the bar right now.
///
/// `show_tray_icon` is a request, not an outcome: `Backend::create` can fail
/// for the whole run (a Linux session with no StatusNotifier host is the
/// ordinary case), and after `MAX_ATTEMPTS` the loop gives up and logs. Asking
/// the config alone whether closing the last window may retire the app would
/// then leave a process with no window and no icon — running, unreachable, and
/// still holding the daemon.
static ICON_UP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether the app still has a visible presence once its last window closes.
pub(crate) fn icon_is_up() -> bool {
    ICON_UP.load(std::sync::atomic::Ordering::Relaxed)
}

/// Actions awaiting the UI loop or a server snapshot containing their pane.
/// Bounded because notification clicks can arrive before either is available.
static PENDING: Mutex<std::collections::VecDeque<TrayAction>> =
    Mutex::new(std::collections::VecDeque::new());
const MAX_PENDING: usize = 8;

/// Hand `action` to the tray dispatch loop, or hold it until the loop starts.
pub(crate) fn send_or_queue(action: TrayAction) {
    // Checked under the SENDER lock, which `init` also holds while it drains
    // the queue, so an action can never land in the queue after the drain.
    let Ok(sender) = SENDER.lock() else { return };
    if let Some(tx) = sender.as_ref() {
        let _ = tx.try_send(action);
        return;
    }
    queue(action);
}

fn queue(action: TrayAction) {
    if let Ok(mut pending) = PENDING.lock() {
        if pending.len() == MAX_PENDING {
            pending.pop_front();
        }
        pending.push_back(action);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TrayAction {
    ShowWindow,
    RevealSession { host: HostId, pane_id: uuid::Uuid },
    OpenSettings,
    CheckForUpdates,
    Quit,
}

pub(crate) fn urgency(status: AgentStatus) -> u8 {
    match status {
        AgentStatus::Waiting => 3,
        AgentStatus::Working => 2,
        AgentStatus::Done => 1,
        AgentStatus::Idle | AgentStatus::Unspecified => 0,
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct AgentRow {
    pub target: (HostId, uuid::Uuid),
    pub agent: crate::ui::agent_display::CLIAgent,
    pub status: AgentStatus,
    pub detail: String,
    /// When the agent entered `status`, by its daemon's clock.
    pub since_ms: u64,
    /// A finished turn whose result nobody has looked at yet.
    pub unread: bool,
    /// "waiting 3m" on a waiting row, already rendered: in whole minutes, so
    /// the snapshot (and with it the menu) changes once a minute at most.
    pub waited: Option<String>,
}

/// The terminal to reveal next when the user asks for the agent that needs them.
///
/// Waiting agents come first, the one that has waited longest at the head;
/// then turns that finished with nobody looking. Pressing again from one of
/// them moves to the one after it, wrapping, so every row in the queue is
/// reached in turn. From anywhere else (a pane outside the queue, or one that
/// just left it because looking at it marked its turn read) it starts over at
/// the head, which is the most overdue row still left.
///
/// Host and pane order break ties.
pub(crate) fn next_needing_attention(
    rows: &[AgentRow],
    current: Option<(HostId, uuid::Uuid)>,
) -> Option<(HostId, uuid::Uuid)> {
    let mut queue: Vec<&AgentRow> = rows
        .iter()
        .filter(|r| match r.status {
            AgentStatus::Waiting => true,
            AgentStatus::Done => r.unread,
            AgentStatus::Working | AgentStatus::Idle | AgentStatus::Unspecified => false,
        })
        .collect();
    queue.sort_by_key(|r| (r.status != AgentStatus::Waiting, r.since_ms));
    let at = current.and_then(|id| queue.iter().position(|r| r.target == id));
    let next = match at {
        Some(i) => queue.get(i + 1).or(queue.first()),
        None => queue.first(),
    };
    next.map(|r| r.target)
}

#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct TraySnapshot {
    pub agents: Vec<AgentRow>,
}

impl TraySnapshot {
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    pub(crate) fn attention(&self) -> bool {
        self.agents.iter().any(|a| a.status == AgentStatus::Waiting)
    }

    pub(crate) fn tooltip(&self) -> String {
        let count = |s: AgentStatus| self.agents.iter().filter(|a| a.status == s).count();
        let mut parts = Vec::new();
        for (n, word) in [
            (
                count(AgentStatus::Waiting),
                t(crate::ui::i18n::L10nKey::PanelAgentWaiting),
            ),
            (
                count(AgentStatus::Working),
                t(crate::ui::i18n::L10nKey::PanelAgentWorking),
            ),
            (
                count(AgentStatus::Done),
                t(crate::ui::i18n::L10nKey::PanelAgentDone),
            ),
        ] {
            if n > 0 {
                parts.push(format!("{n} {word}"));
            }
        }
        if parts.is_empty() {
            "tty7".to_string()
        } else {
            crate::ui::i18n::t_fmt(
                L10nKey::TrayTooltipAgents,
                &[("parts", &parts.join(t(L10nKey::TrayAgentSep)))],
            )
        }
    }
}

pub(crate) enum SpecItem {
    Item {
        id: String,
        label: String,
        avatar: Option<(crate::ui::agent_display::CLIAgent, AgentStatus)>,
    },
    Separator,
}

pub(crate) fn menu_spec(snap: &TraySnapshot) -> Vec<SpecItem> {
    let item = |id: &str, label: &str| SpecItem::Item {
        id: id.to_string(),
        label: label.to_string(),
        avatar: None,
    };
    let mut items = vec![item("show", t(L10nKey::TrayShowTty7)), SpecItem::Separator];
    for a in &snap.agents {
        let state = match a.status {
            AgentStatus::Waiting => {
                let needs = t(crate::ui::i18n::L10nKey::TrayAgentNeedsInput);
                match &a.waited {
                    Some(waited) => format!(" — {needs} · {waited}"),
                    None => format!(" — {needs}"),
                }
            }
            AgentStatus::Working => {
                format!(" — {}", t(crate::ui::i18n::L10nKey::PanelAgentWorking))
            }
            AgentStatus::Done => format!(" — {}", t(crate::ui::i18n::L10nKey::PanelAgentDone)),
            AgentStatus::Idle | AgentStatus::Unspecified => String::new(),
        };
        let (host, pane) = a.target;
        items.push(SpecItem::Item {
            id: format!("agent:{}:{pane}", host.0),
            label: format!("{} · {}{state}", a.agent.display_name(), a.detail),
            avatar: Some((a.agent, a.status)),
        });
    }
    if !snap.agents.is_empty() {
        items.push(SpecItem::Separator);
    }
    items.push(item("settings", t(L10nKey::AppMenuSettings)));
    items.push(item("updates", t(L10nKey::AppMenuCheckForUpdates)));
    items.push(SpecItem::Separator);
    // One exit path with one meaning: quit the app and stop the server. The
    // window-close button is the keep-everything exit — it retires to the tray.
    items.push(item("quit", t(L10nKey::AppMenuQuit)));
    items
}

pub(crate) fn action_from_id(id: &str) -> Option<TrayAction> {
    match id {
        "show" => Some(TrayAction::ShowWindow),
        "settings" => Some(TrayAction::OpenSettings),
        "updates" => Some(TrayAction::CheckForUpdates),
        "quit" => Some(TrayAction::Quit),
        _ => {
            let (host, pane) = id.strip_prefix("agent:")?.split_once(':')?;
            Some(TrayAction::RevealSession {
                host: HostId(host.parse().ok()?),
                pane_id: pane.parse().ok()?,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot_with_agent(status: AgentStatus) -> TraySnapshot {
        TraySnapshot {
            agents: vec![AgentRow {
                target: (HostId::LOCAL, uuid::Uuid::from_u128(42)),
                agent: crate::ui::agent_display::CLIAgent::Claude,
                status,
                detail: "tty7 @ main".into(),
                since_ms: 0,
                unread: false,
                waited: None,
            }],
        }
    }

    fn row(id: u128, status: AgentStatus, since_ms: u64, unread: bool) -> AgentRow {
        AgentRow {
            target: (HostId::LOCAL, uuid::Uuid::from_u128(id)),
            agent: crate::ui::agent_display::CLIAgent::Claude,
            status,
            detail: String::new(),
            since_ms,
            unread,
            waited: None,
        }
    }

    #[test]
    fn the_longest_wait_comes_first_then_unread_results() {
        let rows = [
            row(1, AgentStatus::Done, 10, true),
            row(2, AgentStatus::Waiting, 500, false),
            row(3, AgentStatus::Working, 1, false),
            row(4, AgentStatus::Waiting, 100, false),
            row(5, AgentStatus::Done, 5, false),
            row(6, AgentStatus::Idle, 0, false),
        ];
        // From a pane outside the queue, or from nowhere: the oldest wait.
        assert_eq!(
            next_needing_attention(&rows, Some(rows[2].target)),
            Some(rows[3].target)
        );
        assert_eq!(next_needing_attention(&rows, None), Some(rows[3].target));
        // Then the newer wait, then the unread result, then around again.
        assert_eq!(
            next_needing_attention(&rows, Some(rows[3].target)),
            Some(rows[1].target)
        );
        assert_eq!(
            next_needing_attention(&rows, Some(rows[1].target)),
            Some(rows[0].target)
        );
        assert_eq!(
            next_needing_attention(&rows, Some(rows[0].target)),
            Some(rows[3].target)
        );
    }

    #[test]
    fn a_result_read_on_arrival_hands_back_to_the_head() {
        // Revealing pane 1 marked its turn read, so it left the queue. The
        // next press starts again from the oldest wait rather than stalling.
        let rows = [
            row(1, AgentStatus::Done, 10, false),
            row(2, AgentStatus::Waiting, 500, false),
        ];
        assert_eq!(
            next_needing_attention(&rows, Some(rows[0].target)),
            Some(rows[1].target)
        );
        // A queue of one stays where it is.
        assert_eq!(
            next_needing_attention(&rows, Some(rows[1].target)),
            Some(rows[1].target)
        );
    }

    #[test]
    fn nothing_to_attend_to_reveals_nothing() {
        let rows = [
            row(1, AgentStatus::Working, 1, false),
            row(2, AgentStatus::Done, 2, false),
        ];
        assert_eq!(next_needing_attention(&rows, None), None);
        assert_eq!(next_needing_attention(&[], Some(rows[0].target)), None);
    }

    #[test]
    fn a_waiting_row_says_how_long() {
        crate::ui::i18n::set_locale("en");
        let mut snap = snapshot_with_agent(AgentStatus::Waiting);
        snap.agents[0].waited = Some("waiting 3m".into());
        let label = menu_spec(&snap)
            .into_iter()
            .find_map(|i| match i {
                SpecItem::Item { id, label, .. }
                    if id == format!("agent:0:{}", uuid::Uuid::from_u128(42)) =>
                {
                    Some(label)
                }
                _ => None,
            })
            .unwrap();
        assert!(label.ends_with("needs input · waiting 3m"), "{label}");
    }

    #[test]
    fn every_menu_id_decodes_to_an_action() {
        fn check(items: &[SpecItem]) {
            for item in items {
                match item {
                    SpecItem::Item { id, label, .. } => assert!(
                        action_from_id(id).is_some(),
                        "menu item {label:?} has undecodable id {id:?}"
                    ),
                    SpecItem::Separator => {}
                }
            }
        }
        check(&menu_spec(&snapshot_with_agent(AgentStatus::Waiting)));
        check(&menu_spec(&TraySnapshot::default()));
    }

    #[test]
    fn agent_rows_keep_the_host_and_pane() {
        assert_eq!(
            action_from_id(&format!("agent:7:{}", uuid::Uuid::from_u128(42))),
            Some(TrayAction::RevealSession {
                host: HostId(7),
                pane_id: uuid::Uuid::from_u128(42)
            })
        );
        assert_eq!(action_from_id("agent:nope"), None);
        assert_eq!(action_from_id("bogus"), None);
    }

    #[test]
    fn attention_follows_waiting_and_tooltip_counts() {
        crate::ui::i18n::set_locale("en");
        assert!(snapshot_with_agent(AgentStatus::Waiting).attention());
        assert!(!snapshot_with_agent(AgentStatus::Working).attention());
        assert!(!snapshot_with_agent(AgentStatus::Done).attention());
        assert_eq!(
            snapshot_with_agent(AgentStatus::Waiting).tooltip(),
            format!(
                "tty7 — 1 {}",
                t(crate::ui::i18n::L10nKey::PanelAgentWaiting)
            )
        );
        assert_eq!(TraySnapshot::default().tooltip(), "tty7");
    }

    #[test]
    fn menu_spec_shape() {
        crate::ui::i18n::set_locale("en");
        let empty = menu_spec(&TraySnapshot::default());
        let labels: Vec<_> = empty
            .iter()
            .filter_map(|i| match i {
                SpecItem::Item { label, .. } => Some(label.as_str()),
                SpecItem::Separator => None,
            })
            .collect();
        assert_eq!(
            labels,
            [
                t(L10nKey::TrayShowTty7),
                t(L10nKey::AppMenuSettings),
                t(L10nKey::AppMenuCheckForUpdates),
                t(L10nKey::AppMenuQuit),
            ]
        );
        assert!(
            !empty
                .windows(2)
                .any(|w| matches!(w, [SpecItem::Separator, SpecItem::Separator]))
        );

        let with_agent = menu_spec(&snapshot_with_agent(AgentStatus::Waiting));
        assert!(with_agent.iter().any(|i| matches!(
            i,
            SpecItem::Item { id, avatar: Some(_), .. } if *id == format!("agent:0:{}", uuid::Uuid::from_u128(42))
        )));
    }
}

pub(super) fn app_snapshot(cx: &mut App) -> TraySnapshot {
    let now = crate::core::config::unix_now().saturating_mul(1000);
    let mut agents = Vec::new();
    for host in HostRegistry::ids(cx) {
        let Some(state) = crate::ui::machine_mirror::MachineMirrors::machine(cx, host) else {
            continue;
        };
        for pane in &state.panes {
            let Some(session) = &pane.agent else { continue };
            let Some(time) = &session.status_since else {
                continue;
            };
            let Some(pane_id) = pane.id.as_deref().and_then(|id| id.parse().ok()) else {
                continue;
            };
            let status = session.status();
            let since_ms = time.seconds as u64 * 1000 + time.nanos as u64 / 1_000_000;
            agents.push(AgentRow {
                target: (host, pane_id),
                agent: session.kind(),
                status,
                detail: pane
                    .cwd
                    .as_deref()
                    .and_then(tty7_common::path::file_name)
                    .unwrap_or_default()
                    .to_owned(),
                since_ms,
                unread: crate::terminal::view::agent_result_unread(cx, host, pane_id, session),
                waited: (status == AgentStatus::Waiting)
                    .then(|| crate::ui::home::waiting_for(now.saturating_sub(since_ms) / 1000)),
            });
        }
    }
    agents.sort_by_key(|a| std::cmp::Reverse(urgency(a.status)));
    TraySnapshot { agents }
}

fn dispatch(action: TrayAction, cx: &mut App) {
    use crate::ui::app::Tty7App;
    use crate::ui::windows::{self, WindowRegistry};

    let perform: fn(&mut Tty7App, &mut gpui::Window, &mut gpui::Context<Tty7App>) = match action {
        TrayAction::ShowWindow => return windows::reopen(cx),
        TrayAction::RevealSession { host, pane_id } => {
            if !windows::open_terminal(cx, host, pane_id) {
                windows::reopen(cx);
                queue(action);
            }
            return;
        }
        TrayAction::OpenSettings => |app, window, cx| {
            if app.settings.is_none() || app.settings_window.is_some() {
                app.toggle_settings(window, cx);
            }
        },
        TrayAction::CheckForUpdates => Tty7App::check_for_updates_now,
        TrayAction::Quit => Tty7App::quit_stop_sessions,
    };

    // Even the quit confirmation needs a window when the app is in the tray.
    let workspace = WindowRegistry::most_recent(cx)
        .or_else(|| windows::restore_target(cx, None).map(|(id, _)| id));
    windows::open_at_ready(cx, workspace, None, move |workspace, cx| {
        let Some(id) = workspace else {
            if action == TrayAction::Quit {
                cx.quit();
            }
            return;
        };
        if let Some(handle) = WindowRegistry::window_for(cx, id)
            && let Some(app) = WindowRegistry::app_for(cx, id)
        {
            let _ = handle.update(cx, |_, window, cx| {
                windows::surface_window(window, cx);
                let _ = app.update(cx, |app, cx| perform(app, window, cx));
            });
        }
    });
}

pub(crate) fn retry_pending(host: HostId, cx: &mut App) {
    if !SENDER.lock().is_ok_and(|sender| sender.is_some()) {
        return;
    }
    let pending = PENDING
        .lock()
        .map(|mut pending| std::mem::take(&mut *pending));
    if let Ok(pending) = pending {
        for action in pending {
            if let TrayAction::RevealSession {
                host: target,
                pane_id,
            } = action
                && (target != host || !crate::ui::windows::open_terminal(cx, host, pane_id))
            {
                queue(action);
            }
        }
    }
}

pub(crate) fn init(cx: &mut App) {
    let (tx, rx) = smol::channel::unbounded::<TrayAction>();
    if let Ok(mut slot) = SENDER.lock() {
        if let Ok(mut pending) = PENDING.lock() {
            for action in pending.drain(..) {
                let _ = tx.try_send(action);
            }
        }
        *slot = Some(tx.clone());
    }

    cx.spawn(async move |cx| {
        while let Ok(action) = rx.recv().await {
            cx.update(|cx| dispatch(action, cx));
        }
    })
    .detach();

    cx.spawn(async move |cx| {
        let mut backend: Option<Backend> = None;
        let mut shown: Option<TraySnapshot> = None;
        const MAX_ATTEMPTS: u32 = 10;
        const RETRY_EVERY: u32 = 30;
        let mut attempts = 0u32;
        let mut cooldown = 0u32;
        loop {
            cx.background_executor().timer(POLL).await;
            let (enabled, snap) =
                cx.update(|cx| (cx.global::<Config>().show_tray_icon, app_snapshot(cx)));
            if !enabled {
                backend = None;
                shown = None;
                attempts = 0;
                cooldown = 0;
                ICON_UP.store(false, std::sync::atomic::Ordering::Relaxed);
                // Closing the last window only keeps the app alive because the
                // tray is its window. If the icon is turned off while no
                // window is up (a config edit is the only way there), staying
                // would leave an invisible process that can never be reached.
                if cx.update(|cx| crate::ui::windows::WindowRegistry::count(cx)) == 0 {
                    let _ = cx.update(|cx| cx.quit());
                    continue;
                }
                continue;
            }
            if backend.is_none() && attempts < MAX_ATTEMPTS {
                if cooldown > 0 {
                    cooldown -= 1;
                    continue;
                }
                attempts += 1;
                backend = Backend::create(tx.clone(), cx).await;
                ICON_UP.store(backend.is_some(), std::sync::atomic::Ordering::Relaxed);
                if backend.is_none() {
                    cooldown = RETRY_EVERY;
                    if attempts == MAX_ATTEMPTS {
                        log::warn!(
                            "tray icon unavailable after {MAX_ATTEMPTS} attempts; \
                             running without one — the last window closing now quits"
                        );
                    }
                }
                shown = None;
            }
            if let Some(backend) = backend.as_mut()
                && shown.as_ref() != Some(&snap)
            {
                backend.update(&snap);
                shown = Some(snap);
            }
        }
    })
    .detach();
}
