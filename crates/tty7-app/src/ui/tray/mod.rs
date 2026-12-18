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
use crate::ui::host_registry::{HostId, HostRegistry};
use crate::ui::i18n::{L10nKey, t};
use gpui::App;
use tty7_client::v1::ProgramState;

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

fn urgency(status: ProgramState) -> u8 {
    match status {
        ProgramState::Waiting => 3,
        ProgramState::Working => 2,
        ProgramState::Done | ProgramState::Error => 1,
        ProgramState::Idle | ProgramState::Unspecified => 0,
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct PaneRow {
    pub target: (HostId, uuid::Uuid),
    pub app: String,
    pub status: ProgramState,
    pub detail: String,
    /// Whether this pane has unread notifications.
    pub unread: bool,
}

/// The terminal to reveal next when the user asks for a pane that needs attention.
///
/// Waiting panes come first, followed by panes with unread reports.
/// Pressing again from one of them moves to the next row, wrapping so every
/// row in the queue is reachable. From anywhere else, or from a pane that left
/// the queue because looking at it cleared its unread count, it starts at the
/// head.
///
/// Host and pane order break ties.
pub(crate) fn next_needing_attention(
    rows: &[PaneRow],
    current: Option<(HostId, uuid::Uuid)>,
) -> Option<(HostId, uuid::Uuid)> {
    let mut queue: Vec<&PaneRow> = rows
        .iter()
        .filter(|r| r.status == ProgramState::Waiting || r.unread)
        .collect();
    queue.sort_by_key(|r| r.status != ProgramState::Waiting);
    let at = current.and_then(|id| queue.iter().position(|r| r.target == id));
    let next = match at {
        Some(i) => queue.get(i + 1).or(queue.first()),
        None => queue.first(),
    };
    next.map(|r| r.target)
}

#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct TraySnapshot {
    pub panes: Vec<PaneRow>,
}

impl TraySnapshot {
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    pub(crate) fn attention(&self) -> bool {
        self.panes.iter().any(|a| a.status == ProgramState::Waiting)
    }

    pub(crate) fn tooltip(&self) -> String {
        let count = |s: ProgramState| self.panes.iter().filter(|a| a.status == s).count();
        let mut parts = Vec::new();
        for (n, word) in [
            (
                count(ProgramState::Waiting),
                t(crate::ui::i18n::L10nKey::PanelProgramWaiting),
            ),
            (
                count(ProgramState::Working),
                t(crate::ui::i18n::L10nKey::PanelProgramWorking),
            ),
            (
                count(ProgramState::Done) + count(ProgramState::Error),
                t(crate::ui::i18n::L10nKey::PanelProgramDone),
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
                L10nKey::TrayTooltipPanes,
                &[("parts", &parts.join(t(L10nKey::TrayProgramSep)))],
            )
        }
    }
}

pub(crate) enum SpecItem {
    Item {
        id: String,
        label: String,
        avatar: Option<String>,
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
    for a in &snap.panes {
        let state = match a.status {
            ProgramState::Waiting => t(crate::ui::i18n::L10nKey::TrayProgramNeedsInput),
            ProgramState::Working => t(crate::ui::i18n::L10nKey::PanelProgramWorking),
            ProgramState::Done | ProgramState::Error => {
                t(crate::ui::i18n::L10nKey::PanelProgramDone)
            }
            ProgramState::Idle | ProgramState::Unspecified => "",
        };
        let mut label = a.detail.clone();
        if !state.is_empty() {
            if !label.is_empty() {
                label.push_str(" — ");
            }
            label.push_str(state);
        }
        let (host, pane) = a.target;
        items.push(SpecItem::Item {
            id: format!("pane:{}:{pane}", host.0),
            label,
            avatar: Some(a.app.clone()),
        });
    }
    if !snap.panes.is_empty() {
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
            let (host, pane) = id.strip_prefix("pane:")?.split_once(':')?;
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

    fn snapshot_with_pane(status: ProgramState) -> TraySnapshot {
        TraySnapshot {
            panes: vec![PaneRow {
                target: (HostId::LOCAL, uuid::Uuid::from_u128(42)),
                app: "claude".into(),
                status,
                detail: "tty7 @ main".into(),
                unread: false,
            }],
        }
    }

    fn row(id: u128, status: ProgramState, unread: bool) -> PaneRow {
        PaneRow {
            target: (HostId::LOCAL, uuid::Uuid::from_u128(id)),
            app: "claude".into(),
            status,
            detail: String::new(),
            unread,
        }
    }

    #[test]
    fn waiting_panes_come_before_unread_results() {
        let rows = [
            row(1, ProgramState::Done, true),
            row(2, ProgramState::Waiting, false),
            row(3, ProgramState::Working, true),
            row(4, ProgramState::Waiting, false),
            row(5, ProgramState::Done, false),
            row(6, ProgramState::Idle, false),
        ];
        // From a pane outside the queue, or from nowhere: the first waiting pane.
        assert_eq!(
            next_needing_attention(&rows, Some(rows[5].target)),
            Some(rows[1].target)
        );
        assert_eq!(next_needing_attention(&rows, None), Some(rows[1].target));
        // Then the next waiting pane, followed by the unread result.
        assert_eq!(
            next_needing_attention(&rows, Some(rows[1].target)),
            Some(rows[3].target)
        );
        assert_eq!(
            next_needing_attention(&rows, Some(rows[3].target)),
            Some(rows[0].target)
        );
        assert_eq!(
            next_needing_attention(&rows, Some(rows[0].target)),
            Some(rows[2].target)
        );
        assert_eq!(
            next_needing_attention(&rows, Some(rows[2].target)),
            Some(rows[1].target)
        );
    }

    #[test]
    fn a_result_read_on_arrival_hands_back_to_the_head() {
        // Revealing pane 1 cleared its unread count, so it left the queue. The
        // next press starts again from the first waiting pane rather than stalling.
        let rows = [
            row(1, ProgramState::Done, false),
            row(2, ProgramState::Waiting, false),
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
            row(1, ProgramState::Working, false),
            row(2, ProgramState::Done, false),
        ];
        assert_eq!(next_needing_attention(&rows, None), None);
        assert_eq!(next_needing_attention(&[], Some(rows[0].target)), None);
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
        check(&menu_spec(&snapshot_with_pane(ProgramState::Waiting)));
        check(&menu_spec(&TraySnapshot::default()));
    }

    #[test]
    fn pane_rows_keep_the_host_and_pane() {
        assert_eq!(
            action_from_id(&format!("pane:7:{}", uuid::Uuid::from_u128(42))),
            Some(TrayAction::RevealSession {
                host: HostId(7),
                pane_id: uuid::Uuid::from_u128(42)
            })
        );
        assert_eq!(action_from_id("pane:nope"), None);
        assert_eq!(action_from_id("bogus"), None);
    }

    #[test]
    fn attention_follows_waiting_and_tooltip_counts() {
        crate::ui::i18n::set_locale("en");
        assert!(snapshot_with_pane(ProgramState::Waiting).attention());
        assert!(!snapshot_with_pane(ProgramState::Working).attention());
        assert!(!snapshot_with_pane(ProgramState::Done).attention());
        assert_eq!(
            snapshot_with_pane(ProgramState::Waiting).tooltip(),
            format!(
                "tty7 — 1 {}",
                t(crate::ui::i18n::L10nKey::PanelProgramWaiting)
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

        let with_pane = menu_spec(&snapshot_with_pane(ProgramState::Waiting));
        assert!(with_pane.iter().any(|i| matches!(
            i,
            SpecItem::Item { id, avatar: Some(_), .. } if *id == format!("pane:0:{}", uuid::Uuid::from_u128(42))
        )));
        assert!(with_pane.iter().all(|item| match item {
            SpecItem::Item { label, .. } => !label.contains("Claude Code"),
            SpecItem::Separator => true,
        }));
    }
}

pub(super) fn app_snapshot(cx: &mut App) -> TraySnapshot {
    let mut panes = Vec::new();
    for host in HostRegistry::ids(cx) {
        let Some(state) = crate::ui::machine_mirror::MachineMirrors::machine(cx, host) else {
            continue;
        };
        for pane in &state.panes {
            let Some(pane_id) = pane.id.as_deref().and_then(|id| id.parse().ok()) else {
                continue;
            };
            let Some(status) = &pane.status else { continue };
            let program = status.programs.iter().max_by_key(|p| urgency(p.state()));
            let unread = status.unread_count > 0;
            if program.is_none() && status.ring.is_none() && !unread {
                continue;
            }
            let state = match program {
                Some(program) => program.state(),
                None if status.ring.is_some() => ProgramState::Working,
                None => ProgramState::Done,
            };
            panes.push(PaneRow {
                target: (host, pane_id),
                app: program.and_then(|p| p.app.clone()).unwrap_or_default(),
                status: state,
                detail: pane.terminal_title.clone().unwrap_or_default(),
                unread,
            });
        }
    }
    panes.sort_by_key(|a| std::cmp::Reverse(urgency(a.status)));
    TraySnapshot { panes }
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
