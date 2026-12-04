use crate::ui::agent_display::AgentDisplay as _;
use alacritty_terminal::event::Event as AlacEvent;
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Direction, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::TermMode;
use gpui::component::kbd::Kbd;
use gpui::component::menu::ContextMenuExt;
use gpui::component::scroll::Scrollbar;
use gpui::component::{ActiveTheme as _, WindowExt as _, h_flex};
use gpui::{
    App, ClipboardEntry, ClipboardItem, Context, EntityId, ExternalPaths, FocusHandle, Focusable,
    Font, KeyDownEvent, Modifiers, MouseButton, MouseDownEvent, Pixels, ScrollDelta, ScrollEvent,
    Task, WeakEntity, Window, actions, div, prelude::*, px,
};
use tty7_client::v1::RemoteSession as RemoteContext;

use super::TermSize;
use super::element::{GridSnapshot, RenderCell, TerminalElement};
use super::remote::RemoteTerminal;
use super::scrollbar::{GridScroll, TerminalScrollHandle};
use super::search::{LinkTarget, SearchState};
use crate::core::actions::{
    CloseActiveTab, DecreaseFontSize, IncreaseFontSize, NewTab, SendBackTab, SendTab, SplitDown,
    SplitRight, ToggleMaximizePane,
};
use crate::core::config::{BellMode, Config, MouseRightClick, MouseZoomModifier};
use crate::ui::i18n::{L10nKey, t, t_fmt};

use tty7_client::v1::ShellLaunch;
use tty7_common::shell_quote::quote_for_shell;

mod copy_unwrap;

pub(super) const GRID_PAD_X: f32 = 8.;
pub(super) const GRID_PAD_Y: f32 = 4.;

/// Which panes are on screen right now, readable without touching the entity
/// map. The chrome (sidebar, switcher) reads every pane entity
/// while the window draws, so gpui tracks them all and `notify()` from a
/// hidden pane still dirties the window — this flag is the out-of-band answer
/// the output pump consults instead. `Tty7App::render` declares it each frame
/// for its own tabs; a pane nobody has declared yet counts as displayed, so a
/// missed path can only cost extra repaints, never a frozen grid.
///
/// A gpui `Global` rather than a `static`: entity ids are only unique within
/// one `App`, and parallel `#[gpui::test]` apps mint colliding ids — a
/// process-wide map would let one test's declarations flip another's flags.
/// In the shipped binary there is exactly one `App`, so the two are the same.
#[derive(Default)]
struct DisplayedRegistry(
    std::sync::Mutex<
        std::collections::HashMap<EntityId, std::sync::Arc<std::sync::atomic::AtomicBool>>,
    >,
);

impl gpui::Global for DisplayedRegistry {}

pub fn declare_displayed(cx: &App, panes: impl IntoIterator<Item = (EntityId, bool)>) {
    // No registry means no pane has ever been built in this app.
    let Some(registry) = cx.try_global::<DisplayedRegistry>() else {
        return;
    };
    let map = registry.0.lock().unwrap();
    for (id, on) in panes {
        if let Some(flag) = map.get(&id) {
            flag.store(on, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// What the registry holds for `id`: `None` when the pane never registered
/// (or already released), otherwise the flag the output gate would consult.
#[cfg(test)]
pub(crate) fn displayed_for_test(cx: &App, id: EntityId) -> Option<bool> {
    cx.try_global::<DisplayedRegistry>()?
        .0
        .lock()
        .unwrap()
        .get(&id)
        .map(|flag| flag.load(std::sync::atomic::Ordering::Relaxed))
}

actions!(
    terminal,
    [
        CopyText,
        CutText,
        UndoEdit,
        RedoEdit,
        CopyRaw,
        PasteText,
        AlternatePaste,
        SelectAll,
        FindInTerminal,
        FindNext,
        FindPrevious,
        ClearScrollback,
        ToggleComposer,
    ]
);

pub struct ChildExited;

impl gpui::EventEmitter<ChildExited> for TerminalView {}

pub struct AgentSessionChanged;

impl gpui::EventEmitter<AgentSessionChanged> for TerminalView {}

/// A coding agent started running in this pane: its foreground went from no
/// agent to this one. What quick launch counts as the agent being used.
pub struct AgentDetected(pub crate::ui::agent_display::CLIAgent);

impl gpui::EventEmitter<AgentDetected> for TerminalView {}

/// What a pane is called when nothing running in it has said otherwise.
pub(crate) const DEFAULT_TITLE: &str = "tty7";

/// What a pane is *saying* about itself, if anything — the reading behind
/// [`TerminalView::stated_title`], split out so it can be pinned without a
/// live pane.
///
/// Anything but the placeholder counts. That is wider than "arrived over OSC
/// 0/2" on purpose: an SSH pane answers to the host it dialled and a workspace
/// pane to its workspace's name, and those are names tty7 gave the pane
/// deliberately (#438) rather than the absence of one. The literal string
/// `tty7` is the only title that says nothing, because it is the app's own
/// name standing in for a pane that has never introduced itself.
#[cfg(test)]
pub(crate) fn stated_title(title: &str) -> Option<&str> {
    match title.trim() {
        "" => None,
        t if t == DEFAULT_TITLE => None,
        t => Some(t),
    }
}

pub struct ShellParts {
    pub(crate) terminal: RemoteTerminal,
    pub(crate) pane_id: uuid::Uuid,
    pub(crate) workspace: Option<crate::terminal::PaneWorkspace>,
    pub(crate) owner: Option<crate::core::session::WorkspaceId>,
}

/// What the reader was last shown of each pane's finished agent turn, kept for
/// the life of the app rather than of a view.
///
/// A view is thrown away and built again over the same daemon pane whenever a
/// workspace is switched out and back or a window is reopened from the tray,
/// and a fresh view sees a `Done` agent arrive from nothing — exactly what a
/// turn finishing live looks like. This is how the new view tells the two apart
/// (#870).
#[derive(Default)]
struct AgentReadMarks(
    std::collections::HashMap<(crate::ui::host_ops::HostId, uuid::Uuid), AgentReadMark>,
);

impl gpui::Global for AgentReadMarks {}

#[derive(Clone)]
struct AgentReadMark {
    session: (Option<String>, Option<Vec<String>>),
    /// The status the pane's last view saw. Kept for every status, not only
    /// `Done`, so that a pane with no mark at all is one this app never watched
    /// an agent in — the only case where a reattach's replayed status may be
    /// taken as a baseline (see `poll_agent_status`).
    status: Option<crate::ui::agent_display::AgentStatus>,
    turns: u64,
    unread: bool,
}

#[derive(Clone, Copy)]
struct DragScroll {
    overshoot: f32,
    col: usize,
    side: Side,
}

/// In-flight wheel animation. `remaining` is what is left to scroll, in lines,
/// relative to wherever the view happens to be — deliberately not an absolute
/// target, so output arriving mid-animation shifts the grid under us without
/// dragging the animation somewhere else.
#[derive(Clone, Copy)]
struct ScrollAnim {
    remaining: f32,
    last: std::time::Instant,
}

/// Fraction of the remaining distance consumed per [`SCROLL_ANIM_FRAME`].
const SCROLL_ANIM_SMOOTH: f32 = 0.4;
/// The frame `SCROLL_ANIM_SMOOTH` is calibrated against: one nominal 60 Hz
/// frame. Decay is scaled by real elapsed time, so the same feel holds at any
/// refresh rate.
const SCROLL_ANIM_FRAME: std::time::Duration = std::time::Duration::from_millis(16);
/// Below this much left to travel, land instead of asymptoting toward it. A
/// twentieth of a line is around a pixel — the tail of an exponential decay is
/// invisible long before it ends, and every frame of it costs a full repaint.
const SCROLL_ANIM_MIN: f32 = 0.05;
/// A jump smaller than this reads as continuous already; spreading it would
/// only put lag between the hand and the grid. Inching a wheel one detent at a
/// time lands here, and so does every event a trackpad sends.
const SCROLL_ANIM_MIN_JUMP: f32 = 1.0;
/// How long a trackpad gesture stays "live" after its last event. Long enough
/// to bridge the gaps in a momentum tail, short enough that reaching for the
/// wheel right after a swipe is not mistaken for more of the swipe.
const SCROLL_GESTURE_IDLE: std::time::Duration = std::time::Duration::from_millis(150);
/// How far a trackpad has to travel, in lines, to earn one font-size step while
/// the platform modifier is held. A wheel detent is one step on its own, so
/// this only ever applies to the continuous stream a gesture produces.
const ZOOM_SCROLL_LINES: f32 = 3.0;

fn cwd_is_on_host(pane_runs_remotely: bool, host_is_local: bool) -> bool {
    match pane_runs_remotely {
        false => host_is_local,
        true => !host_is_local,
    }
}

pub struct TerminalView {
    pub terminal: RemoteTerminal,
    terminal_events: gpui::Task<()>,
    host_id: crate::ui::host_ops::HostId,
    workspace: Option<crate::terminal::PaneWorkspace>,
    pub pane_id: uuid::Uuid,
    owner_workspace: Option<crate::core::session::WorkspaceId>,
    /// The verified remote staging directory for pasted images, once one has
    /// been prepared for this pane. `None` means "not prepared yet", never
    /// "preparation failed"; failures leave it unset so the next paste retries.
    remote_clipboard_write_in_flight: Option<u64>,
    remote_clipboard_write_generation: u64,
    pub focus_handle: FocusHandle,
    /// See [`displayed_registry`]. Shared with the registry so the app can
    /// flip it during a draw without an entity access.
    displayed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub font: Font,
    pub font_bold: Option<Font>,
    pub font_italic: Option<Font>,
    font_features: Option<gpui::FontFeatures>,
    pub font_size: Pixels,
    pub line_height_mul: f32,
    pub cell_width: Pixels,
    pub(super) line_height: Pixels,
    /// What the grid's height leaves under its last whole row: rows are
    /// drawn from the top, so this is empty space above the bottom padding.
    pub(super) grid_slack: Pixels,
    /// The grid the last frame painted, and the snapshot that went with it.
    /// A frame that cannot have the terminal lock repaints this rather than
    /// waiting on the pane's reader — see [`TerminalElement::build_grid`].
    /// Owned per pane rather than kept in one shared scratch buffer, because
    /// what makes it reusable is that it is still the *previous frame of this
    /// pane* when the next one starts.
    pub(super) grid_buf: Vec<RenderCell>,
    pub(super) grid_snap: Option<GridSnapshot>,
    /// Terminal mode and selection as of the last frame that got the lock.
    /// What the *frame* declares — the keymap context it publishes, whether it
    /// draws a selection — is read from here, so drawing never queues behind
    /// the pane's reader for two bits it can be one frame late about.
    /// Everything with a decision to make (a keystroke asking whether a
    /// full-screen program owns the screen) still asks the terminal itself.
    frame_alt_screen: bool,
    frame_has_selection: bool,
    selecting: bool,
    drag_scroll: Option<DragScroll>,
    drag_scroll_epoch: u64,
    scroll_anim: Option<ScrollAnim>,
    scroll_anim_epoch: u64,
    gesture_until: Option<std::time::Instant>,
    /// Whether the trackpad gesture in flight is zooming, latched at its first
    /// event. `None` between gestures, and never set for a wheel, which has no
    /// gesture to belong to and decides notch by notch.
    gesture_zoom: Option<bool>,
    pub title: String,
    /// A title the pane has been told about but has not adopted yet — see
    /// `set_title_when_settled`. `None` means the tab is showing the newest
    /// title there is.
    pending_title: Option<String>,
    /// What the pane is called before anything running in it says otherwise —
    /// and what it goes back to when the program resets the title or the
    /// session ends. "tty7" for a local shell; for an SSH pane it is the host
    /// it dialled, so a window full of them is still readable (#438); for a
    /// workspace pane it is the workspace's name, set in `set_workspace`.
    pub(super) default_title: String,
    /// A relink for this pane is already on the wire. Both askers set it —
    /// the machine-level reconnect and the pump's own sweep — because the
    /// daemon keeps exactly one subscriber per pane and a second `Attach`
    /// kicks the first. Without this the pump would join a dial still in
    /// flight every 250 ms, and a dial can sit for fifteen seconds waiting
    /// for the far end's verdict.
    relink_inflight: bool,
    pub marked_text: String,
    last_mouse_cell: Option<(usize, usize)>,
    /// The button whose press this pane reported to the application, until
    /// its release. The drag and release handlers listen on the whole window,
    /// so this is what keeps a drag over the title bar, the sidebar or the
    /// pane next door from reaching a program that never saw it begin (#1182).
    mouse_grab: Option<MouseButton>,
    /// Where the grid sat in the window on the last frame, so an event that
    /// arrives with nothing but a window position — the wheel — can be told
    /// which cell it is over.
    pub(super) cell_geom: Option<super::element::CellGeom>,
    /// The IME anchor this pane last asked the platform to place the
    /// candidate window at, while it had focus.
    ime_anchor: Option<gpui::Bounds<Pixels>>,
    last_hover_cell: Option<(usize, usize)>,
    link_modifier_down: bool,
    /// The verdict of `should_show_context_menu` for the most recent right
    /// mouse-down, latched so the menu builder — which gpui-component runs on a
    /// deferred callback, one turn after the click — can still see the
    /// modifiers the user actually held.
    pub(super) context_menu_allowed: bool,
    scroll_debt: f32,
    /// Lines travelled under the zoom modifier that have not yet added up to a
    /// font-size step. Kept apart from [`scroll_debt`](Self::scroll_debt) so
    /// letting go of the modifier mid-gesture cannot hand the leftovers of one
    /// to the other.
    zoom_debt: f32,
    pub(super) scroll_frac: f32,
    /// The scrollback bar's end of the grid: where it thinks the viewport is,
    /// and where it has asked for it to go. See [`super::scrollbar`].
    pub(super) scroll_handle: TerminalScrollHandle,
    pub search: Option<SearchState>,
    pub cursor_visible: bool,
    pub(super) search_focused: bool,
    /// The message box docked under an agent, once it has been asked for —
    /// see [`super::composer`].
    pub(super) composer: Option<super::composer::Composer>,
    pub(super) composer_focused: bool,
    pub(super) search_case_sensitive: bool,
    pub(super) search_regex: bool,
    pub(super) search_regex_error: bool,
    pub(super) search_last_query: String,
    /// Bumped by every wakeup that reaches an open search bar, so the pending
    /// rescan can tell "the pane went quiet" from "more output landed".
    pub(super) search_scan_epoch: u64,
    /// Whether a rescan is already waiting out the debounce. One task at a
    /// time, however fast the pane is printing.
    pub(super) search_scan_armed: bool,
    pub bell_flash: bool,
    /// Bumped by every bell, so only the timer armed by the latest one clears
    /// the flash: a burst of bells holds one steady flash instead of strobing.
    bell_epoch: u64,
    pub report_mouse: bool,
    last_at_prompt: bool,
    /// The foreground agent as of the last poll, so a new one is reported
    /// once ([`AgentDetected`]) rather than on every frame it keeps running.
    seen_agent: Option<crate::ui::agent_display::CLIAgent>,
    /// Whether an agent appearing here is news. A pane this view spawned is
    /// armed from the start; one it reattached to — an app restart, a
    /// workspace switched back to — may already be running an agent that was
    /// counted when it started, so it arms only once its shell is seen back
    /// at the prompt with no agent in front.
    agent_detection_armed: bool,
    last_agent_status: Option<crate::ui::agent_display::AgentStatus>,
    last_agent_session: (Option<String>, Option<Vec<String>>),
    agent_turn_started: Option<std::time::Instant>,
    /// The "finished" notification for a turn that just reached `Done`,
    /// waiting out [`AGENT_DONE_SETTLE`]. Dropped — and so never sent — when
    /// the status moves on first.
    pending_finish_notice: Option<Task<()>>,
    agent_was_rich: bool,
    agent_result_unread: bool,
    keep_unread_on_focus: bool,
    /// Whether this view has seen its pane's agent status move at all. The
    /// first move is where a rebuilt view consults [`AgentReadMarks`].
    agent_status_seen: bool,
    pub(super) hovered_link: Option<HoveredLink>,
    /// How opaque the pane wants this terminal painted this frame: 1.0 at
    /// rest, [`crate::ui::pane::INACTIVE_DIM`] for an unfocused pane in a
    /// split, [`crate::ui::pane::LIFTED_DIM`] while the pane is being
    /// dragged. The pane leaf computes it and stores it here, because the
    /// dim is applied by blending the terminal's own colours toward the
    /// window background instead of the pane's element opacity — an opacity
    /// style would alpha-multiply every quad and path separately, so a
    /// powerline triangle stacked over a segment quad would show the
    /// already-dimmed segment through its own (1-dim) alpha and land with a
    /// visible seam where it meets the segment. The terminal element resets
    /// the field to 1.0 at the end of every paint, so the value never
    /// outlives the frame it was written for.
    pub(super) dim: f32,
    _focus_subs: Vec<gpui::Subscription>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct HoveredLink {
    /// The cells to underline, one run per row. A link in a table cell
    /// shares its rows with other cells, so its extent is not always one
    /// stretch of the grid from a start to an end.
    pub runs: Vec<(Point, Point)>,
    /// Whether the modifier that would open this link is down.
    ///
    /// A link underlines as soon as the pointer reaches it, so the user can
    /// see there is something there without holding anything. Only once the
    /// modifier is down does it look and behave like something clickable:
    /// promising a hand cursor over a link a plain click will not follow is
    /// the kind of small lie that teaches people to stop trusting the
    /// underline.
    pub armed: bool,
}

enum LoopbackOpen {
    Forwarded(String),
    ForwardFailed(String),
    NotLoopback,
}

/// What sits under a cell, once the grid has been read.
enum GridLink {
    /// An OSC 8 hyperlink the emitter declared, with the extent it declared,
    /// one run per row.
    Hyperlink(String, Vec<(Point, Point)>),
    /// The logical line the cell belongs to, the grid point of every character
    /// in it, and which of those the cell is.
    Text(String, Vec<Point>, usize),
}

/// The outcome of asking what a cell links to.
enum LinkAt {
    /// A link, and the cells it covers as one run per row.
    Found(LinkTarget, Vec<(Point, Point)>),
    None,
}

/// What it takes to open one of a pane's loopback ports from this machine.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PortRoute {
    /// The port is already reachable here under its own number.
    Direct,
    /// A local forward has to exist first; the pane's `ForwardRoute` builds it.
    Forward,
    /// Another machine's port, with no way to reach it from here.
    #[default]
    Blocked,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum LoopbackPlan {
    Direct,
    ForwardOnWorkspace(Box<crate::terminal::PaneWorkspace>),
}

/// What a pane's loopback port takes to open, given how its links would be
/// forwarded and whether the daemon listing it is this machine's.
///
/// Deliberately not "is the pane local": a remote pane's :3000 is perfectly
/// reachable once a forward exists, and building that forward is something
/// this app already knows how to do. Answering only "local or not" is what
/// left the Ports list showing a port it then refused to open.
fn port_route_of(plan: &LoopbackPlan, local: bool) -> PortRoute {
    match plan {
        // WSL shares this machine's loopback, so its ports are already here
        // under the same number.
        LoopbackPlan::ForwardOnWorkspace(_) => PortRoute::Forward,
        // No plan and no forwarding: this machine's own ports open, and
        // another machine's do not.
        LoopbackPlan::Direct if local => PortRoute::Direct,
        LoopbackPlan::Direct => PortRoute::Blocked,
    }
}

pub(super) fn loopback_plan(
    enabled: bool,
    workspace: Option<&crate::terminal::PaneWorkspace>,
) -> LoopbackPlan {
    if !enabled {
        return LoopbackPlan::Direct;
    }
    if let Some(ws) = workspace {
        if ws.spec.is_none() {
            log::warn!("remote workspace has no connection spec; not forwarding localhost links");
            return LoopbackPlan::Direct;
        }
        return LoopbackPlan::ForwardOnWorkspace(Box::new(ws.clone()));
    }
    LoopbackPlan::Direct
}

enum CmdKey {
    Consumed,
    Bubble,
    FallThrough,
}

/// How long a title the program set has to stand before the tab adopts it.
///
/// Long enough that a command which is over almost as soon as it started never
/// reaches the label, short enough that one still running is named while the
/// wait for it is still what the reader is doing.
const TITLE_SETTLE: std::time::Duration = std::time::Duration::from_millis(400);

/// How long a turn has to stay finished before it is announced. Long enough
/// for a queued message or a `Stop` hook to start the next turn, short enough
/// that the notification still reads as the moment the agent stopped.
const AGENT_DONE_SETTLE: std::time::Duration = std::time::Duration::from_millis(1500);

/// What a pane does with a title the program just set — see
/// `TerminalView::set_title_when_settled`.
#[derive(Debug, PartialEq, Eq)]
enum TitleSettle {
    /// The tab already reads this, so whatever was waiting to replace it never
    /// has to happen. This is the case a short command lands in, and the one an
    /// agent's spinner lands in: a frame that only changes the status mark in
    /// front of the title reads the same on the tab, so it asks for no repaint.
    Revert,
    /// Hold it: a wait is already running and adopts the newest title when it
    /// elapses. Restarting the wait instead would let a program that rewrites
    /// its title faster than the wait — a download reporting progress — put
    /// off the tab's next update forever.
    Queue,
    /// Hold it and start the wait.
    QueueAndWait,
}

fn settle_title(showing: &str, waiting: bool, incoming: &str) -> TitleSettle {
    if crate::ui::tab_view::same_title_ignoring_status_mark(incoming, showing) {
        return TitleSettle::Revert;
    }
    match waiting {
        true => TitleSettle::Queue,
        false => TitleSettle::QueueAndWait,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaneBusy {
    Agent(&'static str),
    Command(uuid::Uuid),
}

/// Join whatever context a pane has into a notification title, most specific
/// part first: an agent name if one is running, otherwise the machine the pane
/// lives on, then the workspace it belongs to. Kept to two segments — Windows
/// toast titles are a single line and ellipsize anything longer.
fn compose_notification_title(
    lead: Option<String>,
    host: Option<String>,
    workspace: Option<String>,
) -> String {
    match (lead.or(host), workspace) {
        (Some(lead), Some(workspace)) => format!("{lead} · {workspace}"),
        (Some(only), None) | (None, Some(only)) => only,
        (None, None) => "tty7".to_string(),
    }
}

impl TerminalView {
    fn notify_command_finished(
        &self,
        label: &str,
        elapsed: std::time::Duration,
        cx: &mut Context<Self>,
    ) {
        let secs = elapsed.as_secs().to_string();
        let command = label.trim();
        let body = if command.is_empty() {
            t_fmt(L10nKey::NotifyCommandFinished, &[("secs", &secs)])
        } else {
            t_fmt(
                L10nKey::NotifyCommandFinishedWithCommand,
                &[("command", command), ("secs", &secs)],
            )
        };
        self.notify_pane(None, &body, cx);
    }

    fn notify_agent_finished(
        &self,
        agent: crate::ui::agent_display::CLIAgent,
        elapsed: std::time::Duration,
        cx: &mut Context<Self>,
    ) {
        let secs = elapsed.as_secs().to_string();
        let body = t_fmt(L10nKey::NotifyAgentFinished, &[("secs", &secs)]);
        self.notify_pane(Some(agent.display_name()), &body, cx);
    }

    /// Notify about this pane, with a title describing where it lives and a
    /// click that reveals it. The id has to be the pane's *gpui entity id*:
    /// that is what `TrayAction::RevealPane` matches leaves on, and it is a
    /// different number from `pane_id`, which the daemon assigns.
    fn notify_pane(&self, lead: Option<&str>, body: &str, cx: &mut Context<Self>) {
        let title = self.notification_title(lead, cx);
        super::remote::notify_desktop_for_pane(Some(&title), body, Some(cx.entity_id()));
    }

    /// Desktop notifications the program wrote (OSC 9, 99, 777), such as
    /// Claude Code's with its Notifications setting on `ghostty`, `kitty` or
    /// `iterm2`. The agent's Waiting mark on the tab is the daemon's doing.
    ///
    /// `Unfocused` holds a note back only while the reader is looking at this
    /// very pane. A pane whose agent reports through tty7's hooks already gets
    /// its Waiting and Done notices from `poll_agent_status` whenever
    /// `hooks_notify`, so the program's own copy would be a duplicate there.
    ///
    /// At most a few per pane every few seconds reach the desktop (pane output
    /// is untrusted), with one note saying the rest were not shown.
    fn show_program_notes(&self, hooks_notify: bool, window: &Window, cx: &mut Context<Self>) {
        let notes = self.terminal.take_osc_notes();
        let watched = window.is_window_active() && self.focus_handle.is_focused(window);
        let hooked = self
            .terminal
            .agent_session()
            .is_some_and(|state| state.hook_reported);
        if !cx
            .global::<Config>()
            .notify_on_command_finish
            .allows(watched)
            || hooked && hooks_notify
        {
            return;
        }
        for notification in notes {
            super::notifications::notify_desktop_for_pane(
                notification.title.as_deref(),
                notification.body.as_deref().unwrap(),
                Some(cx.entity_id()),
            );
        }
    }

    fn notification_title(&self, lead: Option<&str>, cx: &App) -> String {
        let host = self
            .workspace
            .as_ref()
            .map(|w| crate::ui::remote_connect::target_label(cx, &w.target));
        let workspace = self
            .owner_workspace
            .and_then(|id| crate::ui::machine_mirror::display_name_for(cx, id));
        compose_notification_title(lead.map(str::to_string), host, workspace)
    }
}

/// Ring the platform's alert sound, reporting whether one was actually made —
/// `Audible` falls back to a flash when it wasn't, so a silent `false` is the
/// difference between "you heard the bell" and "you saw it instead".
///
/// Linux has no equivalent worth the dependency: the desktop sound APIs
/// (libcanberra, PipeWire) are a runtime link away and X11's `XBell` does
/// nothing under Wayland, so the flash fallback stays the answer there.
fn ring_system_bell() -> bool {
    #[cfg(target_os = "macos")]
    {
        objc2_app_kit::NSBeep();
        true
    }
    #[cfg(target_os = "windows")]
    {
        // MB_OK is the "Default Beep" scheme entry, so this follows whatever
        // the user picked in Sound Settings — including "None", which is a
        // deliberate silence and still reports success. Deliberately not
        // `Beep()`, which synthesizes a fixed tone straight at the speaker and
        // ignores the scheme. Returns immediately; the sound plays async.
        use windows_sys::Win32::System::Diagnostics::Debug::MessageBeep;
        use windows_sys::Win32::UI::WindowsAndMessaging::MB_OK;
        unsafe { MessageBeep(MB_OK) != 0 }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        false
    }
}

fn paste_bytes(text: &str, bracketed: bool) -> Vec<u8> {
    crate::terminal::paste::paste_bytes(text.as_bytes(), bracketed)
}

/// A line the shell can be handed byte for byte, as if it had been typed at its
/// own prompt.
///
/// Control characters are what rule a line out. Under bracketed paste the shell
/// inserts every byte literally; delivered raw, each one runs through the line
/// editor's binding table instead, and a Tab completes, a `^U` kills, a `^C`
/// abandons the line. ESC is already stripped upstream; `is_control` covers the
/// rest, embedded newlines included — a multi-line command still goes as one
/// paste, which is what [`submit_bytes`] was built for.
///
/// Printable keys are deliberately *not* excluded, and cannot be: a line editor
/// binding one is exactly the mechanism this exists to reach. fish binds space
/// to `expand-abbr`; zsh users bind `.` to `rationalise-dot` and quotes to
/// zsh-autopair. Reaching the first means reaching the others, which is why the
/// caller keeps pasted text away from this path entirely.
///
/// The length bound is a cost ceiling, not a correctness one, and it is a
/// policy dial rather than a discontinuity in the data. A paste lands in one
/// go; raw bytes make the shell's line editor redraw as it consumes them, so
/// the added latency is linear in length from the very first byte — measured on
/// a pty it rises perfectly smoothly, with no knee to hang a bound on.
///
/// What 512 buys is a ceiling on that latency. The worst configuration measured
/// is zsh with zsh-syntax-highlighting and zsh-autosuggestions, which both
/// re-run per keystroke: ~0.26 ms per byte, so +15 ms on a typical 60-byte
/// command and +126 ms at the bound. Bare zsh is ~0.012 ms per byte (+6 ms at
/// the bound), bash is free at every length, and fish — the shell #660 is about
/// — shows no penalty this harness can resolve. Halving the bound would halve
/// the worst case; the number is a judgement about how much latency a long
/// typed line may pay, not something the curve picks out.
pub(super) fn types_cleanly(line: &str) -> bool {
    line.len() <= 512 && !line.chars().any(char::is_control)
}

fn trim_trailing_spaces(text: &str) -> String {
    text.split('\n')
        .map(|line| line.trim_end_matches([' ', '\t']))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The local files the clipboard carries — a Finder or Explorer Copy on a file
/// puts its path there, not its bytes.
fn clipboard_paths(item: &ClipboardItem) -> Vec<std::path::PathBuf> {
    item.entries()
        .iter()
        .filter_map(|e| match e {
            ClipboardEntry::ExternalPaths(paths) => Some(paths.paths()),
            _ => None,
        })
        .flatten()
        .cloned()
        .collect()
}

/// Paths as one line of shell words, trailing space included so whatever is
/// typed next starts a word of its own.
pub(super) fn pasted_paths_text(paths: &[String], shell: Option<&str>) -> String {
    let words: Vec<String> = paths.iter().map(|p| quote_for_shell(p, shell)).collect();
    format!("{} ", words.join(" "))
}

/// Whether the clipboard carries files rather than (only) text.
pub(super) fn clipboard_has_paths(item: &ClipboardItem) -> bool {
    !clipboard_paths(item).is_empty()
}

fn write_clipboard_image(img: &gpui::Image) -> Option<std::path::PathBuf> {
    use gpui::ImageFormat;
    let dir = tty7_common::paths::temp_dir().join("clipboard");
    std::fs::create_dir_all(&dir).ok()?;
    let (ext, transcoded) = match img.format {
        ImageFormat::Png => ("png", None),
        ImageFormat::Jpeg => ("jpg", None),
        ImageFormat::Gif => ("gif", None),
        ImageFormat::Webp => ("webp", None),
        other => ("png", Some(transcode_to_png(&img.bytes, other)?)),
    };
    let data: &[u8] = transcoded.as_deref().unwrap_or(&img.bytes);
    let path = dir.join(format!("paste-{:016x}.{ext}", img.id));
    std::fs::write(&path, data).ok()?;
    Some(path)
}

/// Whether a pane stages the clipboard image to a file instead of forwarding
/// SYN and letting the agent read the clipboard itself.
///
/// SYN only works because the agent shares a clipboard with the pane. That
/// holds for a local macOS pane — where it is the better path, carrying the
/// image at full fidelity — and nowhere else: off macOS Claude Code silently
/// drops raw screenshots (anthropics/claude-code#26679), and an agent in a
/// remote pane reads the clipboard of the host it runs on, which never holds
/// this machine's screenshot no matter what the local OS is.
fn stages_clipboard_image(is_remote: bool) -> bool {
    cfg!(not(target_os = "macos")) || is_remote
}

/// The Windows spelling of a WSL pane's POSIX cwd — [`wsl_path`]'s inverse,
/// for reading rather than writing: the distro's `\\wsl$` share is how a
/// local `read_dir` can list a directory this process cannot reach natively.
///
/// Everything stays on the share, `/mnt/<drive>` included. Mapping the
/// automount back to the drive letter would list faster, but an absolute
/// word completes against its *cwd's* path prefix (`resolve_dir` keeps the
/// prefix when a rooted word lands on it) — so a drive-spelled cwd would send
/// `ls /etc<Tab>` to `C:\etc` instead of the distro's `/etc`. One prefix,
/// one meaning. A distro name with a path separator cannot name a share.
fn wsl_share_path(distro: &str, posix: &str) -> Option<std::path::PathBuf> {
    if distro.is_empty() || distro.contains(['\\', '/']) {
        return None;
    }
    let rest = posix.strip_prefix('/')?;
    Some(std::path::PathBuf::from(format!(
        r"\\wsl$\{distro}\{}",
        rest.replace('/', "\\")
    )))
}

/// The distro whose `\\wsl$` share holds a pane's filesystem, or `None` when
/// the pane is not a WSL one and Tab belongs to the shell.
///
/// A local wsl.exe pane can use this machine's distro share.
/// A remote host's same-named distro belongs to that host.
fn wsl_share_distro(
    remote: Option<&tty7_client::v1::RemoteSession>,
    host_is_local: bool,
) -> Option<String> {
    match remote {
        Some(remote) => (remote.kind() == tty7_client::v1::RemoteKind::Wsl && host_is_local)
            .then(|| remote.target.clone())
            .flatten(),
        None => None,
    }
}

/// The directory used for agent file attachments, spelled so the pane's
/// host can read it — `None` when no spelling can.
///
/// A cwd the host resolves natively is used as-is. Past that, only a pane
/// whose files sit in a WSL distro on this machine has another way in: its
/// POSIX cwd goes through the distro's `\\wsl$` share (#896: handed to a
/// local `read_dir` raw, `/home/me` is `C:\home\me`). A cwd that is already a
/// Windows path came from the Windows side of the pane and is readable as it
/// stands. Anything else — a shell ssh'd onward to a machine tty7 has no link
/// to — has no spelling here, and reading it could only list nothing or the
/// wrong machine's files.
fn files_cwd(
    host_cwd: Option<std::path::PathBuf>,
    wsl_distro: Option<&str>,
    cwd: Option<std::path::PathBuf>,
) -> Option<std::path::PathBuf> {
    if host_cwd.is_some() {
        return host_cwd;
    }
    let distro = wsl_distro?;
    let cwd = cwd?;
    let spelled = cwd.to_string_lossy();
    match spelled.starts_with('/') {
        true => wsl_share_path(distro, &spelled),
        false => Some(cwd),
    }
}

fn transcode_to_png(bytes: &[u8], format: gpui::ImageFormat) -> Option<Vec<u8>> {
    use gpui::ImageFormat as G;
    let src = match format {
        G::Png => image::ImageFormat::Png,
        G::Jpeg => image::ImageFormat::Jpeg,
        G::Webp => image::ImageFormat::WebP,
        G::Gif => image::ImageFormat::Gif,
        G::Bmp => image::ImageFormat::Bmp,
        G::Tiff => image::ImageFormat::Tiff,
        G::Ico => image::ImageFormat::Ico,
        G::Pnm => image::ImageFormat::Pnm,
        G::Svg => return None,
    };
    let decoded = image::load_from_memory_with_format(bytes, src).ok()?;
    let mut out = Vec::new();
    decoded
        .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .ok()?;
    Some(out)
}

fn clipboard_response(id: Option<&str>, status: &str) -> Vec<u8> {
    let id = id
        .filter(|id| !id.is_empty())
        .map(|id| format!(":id={id}"))
        .unwrap_or_default();
    format!("\x1b]5522;type=write:status={status}{id}\x1b\\").into_bytes()
}

fn validate_remote_clipboard_image(
    write: tty7_client::v1::ClipboardWrite,
) -> Result<(gpui::Image, Option<String>), String> {
    let (gpui_format, image_format) = match write.mime.as_deref().unwrap() {
        "image/png" => (gpui::ImageFormat::Png, image::ImageFormat::Png),
        "image/jpeg" | "image/jpg" => (gpui::ImageFormat::Jpeg, image::ImageFormat::Jpeg),
        "image/gif" => (gpui::ImageFormat::Gif, image::ImageFormat::Gif),
        "image/webp" => (gpui::ImageFormat::Webp, image::ImageFormat::WebP),
        _ => return Err("unsupported image MIME type".into()),
    };
    if image::guess_format(&write.data).ok() != Some(image_format) {
        return Err("image signature does not match its MIME type".into());
    }

    let mut reader =
        image::ImageReader::with_format(std::io::Cursor::new(&write.data), image_format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(16_384);
    limits.max_image_height = Some(16_384);
    limits.max_alloc = Some(256 << 20);
    reader.limits(limits);
    reader
        .decode()
        .map_err(|e| format!("invalid or oversized image: {e}"))?;

    Ok((gpui::Image::from_bytes(gpui_format, write.data), write.id))
}

fn fallback_chain(family: &str, configured: &[String]) -> Vec<String> {
    let mut chain = configured.to_vec();
    let mut pin = |name: &str| {
        if family != name && !chain.iter().any(|f| f == name) {
            chain.push(name.to_string());
        }
    };
    for name in crate::core::config::platform_last_resort_fallbacks() {
        pin(name);
    }
    pin("Hack");
    chain
}

/// Put `chain` on the regular face and on the bold and italic ones.
///
/// Bold and italic never carry a chain of their own — `alt_font` copies theirs
/// off the regular face when they are built — so a rebuild that skipped them
/// would leave two of the three faces resolving against the old chain.
fn apply_fallback_chain(
    chain: Vec<String>,
    font: &mut Font,
    bold: &mut Option<Font>,
    italic: &mut Option<Font>,
) {
    let fallbacks = Some(gpui::FontFallbacks::from_fonts(chain));
    font.fallbacks = fallbacks.clone();
    if let Some(font) = bold {
        font.fallbacks = fallbacks.clone();
    }
    if let Some(font) = italic {
        font.fallbacks = fallbacks;
    }
}

impl TerminalView {
    pub fn from_shell_parts(
        parts: ShellParts,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut view = Self::with_terminal(parts.terminal, parts.pane_id, window, cx);
        view.owner_workspace = parts.owner;
        view.set_workspace(parts.workspace);
        view
    }

    fn watch_terminal_events(
        events: smol::channel::Receiver<AlacEvent>,
        cx: &mut Context<Self>,
    ) -> gpui::Task<()> {
        cx.spawn(async move |this, cx| {
            let mut batch = Vec::new();
            while let Ok(ev) = events.recv().await {
                batch.push(ev);
                while let Ok(ev) = events.try_recv() {
                    batch.push(ev);
                }
                // Output reaches the screen through `handle_event`'s
                // `notify()`, which gpui scopes to windows currently
                // rendering this view. A pane in a background tab must stay
                // out of the frame loop entirely: refreshing the window
                // directly from here pinned the visible tab at full frame
                // rate whenever any hidden pane was producing output.
                let res = this.update_in(cx, |view, window, cx| {
                    let mut woke = false;
                    for ev in batch.drain(..) {
                        if matches!(ev, AlacEvent::Wakeup) && std::mem::replace(&mut woke, true) {
                            continue;
                        }
                        view.handle_event(ev, cx);
                    }
                    view.poll_foreground(window, cx);
                });
                if res.is_err() {
                    break;
                }
            }
        })
    }

    fn with_terminal(
        terminal: RemoteTerminal,
        pane_id: uuid::Uuid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let config = cx.global::<Config>();
        let font_family = config.font_family.clone();
        let fallbacks = fallback_chain(&font_family, &config.font_fallbacks);
        let font_size = px(config.font_size);
        let line_height_mul = config.line_height;
        let font_features = config
            .font_features
            .as_ref()
            .map(crate::core::config::gpui_font_features);
        let report_mouse = config.mouse_reporting;
        let agent_detection_armed = !terminal.reattached();
        let mut font = gpui::font(font_family);
        font.fallbacks = Some(gpui::FontFallbacks::from_fonts(fallbacks.clone()));
        if let Some(features) = &font_features {
            font.features = features.clone();
        }
        let alt_font = |family: &Option<String>| {
            family.as_ref().map(|f| {
                let mut af = gpui::font(f.clone());
                af.fallbacks = Some(gpui::FontFallbacks::from_fonts(fallbacks.clone()));
                if let Some(features) = &font_features {
                    af.features = features.clone();
                }
                af
            })
        };
        let font_bold = alt_font(&config.font_family_bold);
        let font_italic = alt_font(&config.font_family_italic);

        let focus_handle = cx.focus_handle();

        let terminal_events = Self::watch_terminal_events(terminal.events.clone(), cx);

        let focus_subs = vec![
            cx.on_focus_in(&focus_handle, window, |view, _window, cx| {
                view.cursor_visible = true;
                if view.keep_unread_on_focus {
                    view.keep_unread_on_focus = false;
                } else {
                    view.agent_result_unread = false;
                    view.note_agent_result_unread(cx);
                }
                view.report_focus_change(true);
                cx.notify();
            }),
            cx.on_blur(&focus_handle, window, |view, _window, cx| {
                view.report_focus_change(false);
                cx.notify();
            }),
        ];

        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(530))
                    .await;
                if this
                    .update_in(cx, |view, window, cx| {
                        // A pane can be focused once while it is being built, before
                        // its leaf is attached to the window. Moving focus away in
                        // that interval does not deliver the leaf a blur callback,
                        // so no flag a callback maintains can be trusted to say
                        // which pane the reader is on. The window's handle is
                        // authoritative here, just as it is in the paint path.
                        if view.focus_handle.is_focused(window) {
                            if cx.global::<Config>().cursor_blink {
                                view.cursor_visible = !view.cursor_visible;
                                cx.notify();
                            } else if !view.cursor_visible {
                                view.cursor_visible = true;
                                cx.notify();
                            }
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();

        super::color_scheme::watch(cx);

        let displayed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let entity_id = cx.entity().entity_id();
        cx.default_global::<DisplayedRegistry>()
            .0
            .lock()
            .unwrap()
            .insert(entity_id, displayed.clone());

        cx.on_release_in(window, move |view, window, cx| {
            if let Some(registry) = cx.try_global::<DisplayedRegistry>() {
                registry.0.lock().unwrap().remove(&entity_id);
            }
            view.terminal.detach_link();
            for image in view.terminal.images().take_for_release() {
                cx.drop_image(image, Some(window));
            }
        })
        .detach();

        window.focus(&focus_handle, cx);

        Self {
            terminal,
            host_id: crate::ui::host_ops::HostId::LOCAL,
            workspace: None,
            pane_id,
            terminal_events,
            owner_workspace: None,
            remote_clipboard_write_in_flight: None,
            remote_clipboard_write_generation: 0,
            focus_handle,
            displayed,
            font,
            font_bold,
            font_italic,
            font_features,
            font_size,
            line_height_mul,
            cell_width: px(8.),
            line_height: px(17.),
            grid_slack: px(0.),
            grid_buf: Vec::new(),
            grid_snap: None,
            frame_alt_screen: false,
            frame_has_selection: false,
            selecting: false,
            drag_scroll: None,
            drag_scroll_epoch: 0,
            scroll_anim: None,
            scroll_anim_epoch: 0,
            gesture_until: None,
            gesture_zoom: None,
            title: DEFAULT_TITLE.to_string(),
            pending_title: None,
            default_title: DEFAULT_TITLE.to_string(),
            relink_inflight: false,
            marked_text: String::new(),
            last_mouse_cell: None,
            mouse_grab: None,
            cell_geom: None,
            ime_anchor: None,
            report_mouse,
            last_hover_cell: None,
            link_modifier_down: false,
            context_menu_allowed: true,
            scroll_debt: 0.,
            zoom_debt: 0.,
            scroll_frac: 0.,
            scroll_handle: TerminalScrollHandle::default(),
            search: None,
            cursor_visible: true,
            dim: 1.,
            search_focused: false,
            composer: None,
            composer_focused: false,
            search_case_sensitive: false,
            search_regex: false,
            search_regex_error: false,
            search_last_query: String::new(),
            search_scan_epoch: 0,
            search_scan_armed: false,
            bell_flash: false,
            bell_epoch: 0,
            last_at_prompt: false,
            seen_agent: None,
            agent_detection_armed,
            last_agent_status: None,
            last_agent_session: (None, None),
            agent_turn_started: None,
            pending_finish_notice: None,
            agent_was_rich: false,
            agent_result_unread: false,
            keep_unread_on_focus: false,
            agent_status_seen: false,
            hovered_link: None,
            _focus_subs: focus_subs,
        }
    }

    pub fn set_grid_size(
        &mut self,
        cols: usize,
        rows: usize,
        cell_width: Pixels,
        line_height: Pixels,
        scale: f32,
        cx: &mut Context<Self>,
    ) {
        // A column change reflows every wrapped line, and a match point is an
        // absolute (line, column) against the width it was scanned at — so
        // the highlights keep washing the *old* positions until something
        // rescans. Output rescans them (`Wakeup` → refresh), but a quiet
        // local pane has no output coming: without this the drift outlasts
        // the resize indefinitely (#586). Rescan with the output path's
        // discipline — it keeps the selection and never scrolls. Rows alone
        // reflow nothing, so a height-only drag stays cheap.
        let cols_changed = cols != self.terminal.size().cols;
        if (cols, rows) != (self.terminal.size().cols, self.terminal.size().rows) {
            self.last_hover_cell = None;
            self.hovered_link = None;
        }
        self.cell_width = cell_width;
        self.line_height = line_height;
        // Report the cell size to the child in *device* pixels (logical × display
        // scale), so `ws_xpixel`/`ws_ypixel` describe the real framebuffer. A
        // pixel-aware program like terminal-browser renders its frame at that
        // native resolution; painted back into logical-pixel bounds, gpui blits
        // it ~1:1 on the framebuffer instead of upscaling a half-resolution
        // bitmap (which looked soft and magnified on Retina). This is what
        // kitty/ghostty report. `self.cell_width` stays logical — glyph layout
        // and mouse mapping work in logical pixels.
        let scale = if scale.is_finite() && scale > 0. {
            scale
        } else {
            1.
        };
        self.terminal.resize(
            TermSize::new(cols, rows),
            (cell_width.as_f32() * scale).round().max(1.) as u16,
            (line_height.as_f32() * scale).round().max(1.) as u16,
        );
        if cols_changed && self.search.is_some() {
            self.refresh_matches_after_output(cx);
        }
    }

    pub fn cwd(&self) -> Option<std::path::PathBuf> {
        self.terminal.foreground_cwd()
    }

    /// `name` with the suffix that says how this pane ended.
    fn ended_title(&self, name: &str) -> String {
        let key = if self.workspace().is_some() && !self.terminal.child_exited() {
            L10nKey::PaneTitleDisconnected
        } else {
            L10nKey::PaneTitleProcessExited
        };
        t_fmt(key, &[("title", name)])
    }

    /// Sets how opaque the pane wants this terminal painted; the pane leaf
    /// calls this every frame while rendering, and the terminal element
    /// blends its colours toward the window background during paint (see
    /// [`Self::dim`] for why that beats an element-opacity style). The
    /// element resets the value to 1.0 at the end of every paint, so a
    /// render site that forgets to set it gets full brightness next frame —
    /// never a stale dim.
    pub(crate) fn set_dim(&mut self, dim: f32) {
        self.dim = dim;
    }

    pub fn remote_context(&self) -> Option<RemoteContext> {
        self.terminal.remote_context()
    }

    pub fn local_cwd(&self) -> Option<std::path::PathBuf> {
        self.paths_are_local().then(|| self.cwd())?
    }

    fn paths_are_local(&self) -> bool {
        self.remote_context().is_none() && self.host_id.is_local()
    }

    /// The directory a `~` in this pane's paths stands for, for anything that
    /// draws one of them shortened.
    ///
    /// The pane's own host answers, never this machine on its behalf (#580).
    /// A shell that has ssh'd somewhere gets no answer at all: the paths it
    /// reports are on a third machine tty7 has no link to, and neither this
    /// laptop's home nor the pane host's describes it — the same reason #568
    /// stopped resolving file links in those panes.
    pub fn display_home(&self, cx: &gpui::App) -> Option<std::path::PathBuf> {
        match self.remote_context().is_some() {
            true => None,
            false => crate::ui::path_display::home_for_host(cx, self.host_id),
        }
    }

    pub fn spawnable_cwd(&self) -> Option<std::path::PathBuf> {
        self.remote_context().is_none().then(|| self.cwd())?
    }

    pub fn host(&self, cx: &gpui::App) -> Option<crate::ui::host_ops::SharedHost> {
        crate::ui::host_registry::HostRegistry::lookup(cx, self.host_id)
    }

    pub fn host_id(&self) -> crate::ui::host_ops::HostId {
        self.host_id
    }

    pub fn workspace(&self) -> Option<&crate::terminal::PaneWorkspace> {
        self.workspace.as_ref()
    }

    pub fn set_workspace(&mut self, workspace: Option<crate::terminal::PaneWorkspace>) {
        self.host_id = workspace
            .as_ref()
            .map_or(crate::ui::host_ops::HostId::LOCAL, |w| w.target.host_id());
        // The pane answers to its workspace's name from here on: untitled tabs
        // show it, and a dead link's "— disconnected" suffix hangs off it
        // instead of the bare app name.
        if let Some(label) = workspace.as_ref().and_then(|w| w.label.clone()) {
            if self.title == self.default_title {
                self.title = label.clone();
            }
            self.default_title = label;
        }
        self.workspace = workspace;
    }

    fn accepts_input(&self, _cx: &gpui::App) -> bool {
        !self.terminal.exited
    }

    pub fn adopt_relink(&mut self, terminal: RemoteTerminal, cx: &mut Context<Self>) {
        self.terminal_events = Self::watch_terminal_events(terminal.events.clone(), cx);
        self.terminal = terminal;
        self.grid_snap = None;
        self.scroll_frac = 0.;
        self.relink_inflight = false;
        cx.notify();
    }

    fn cwd_is_on_host(&self) -> bool {
        cwd_is_on_host(!self.paths_are_local(), self.host_id.is_local())
    }

    pub fn agent(&self) -> Option<crate::ui::agent_display::CLIAgent> {
        self.terminal.foreground_agent()
    }

    pub fn agent_session(&self) -> Option<crate::ui::agent_display::AgentSessionState> {
        self.terminal.agent_session()
    }

    /// What this pane is in the middle of, when it can say so. `None` means
    /// either nothing is running or the shell never told us — and a terminal
    /// that guessed would raise this question on every single close.
    pub fn busy(&self) -> Option<PaneBusy> {
        use crate::ui::agent_display::AgentStatus;
        // `Done` is the opposite of busy: the turn is over, and the badge
        // saying so is exactly what sends a reader to close the tab. Only a
        // turn still in flight — running, or stopped on a question — is work
        // that closing would cut short.
        if let Some(agent) = self.agent()
            && self
                .agent_session()
                .is_some_and(|s| matches!(s.status(), AgentStatus::Working | AgentStatus::Waiting))
        {
            return Some(PaneBusy::Agent(agent.display_name()));
        }
        (self.terminal.busy() == Some(true)).then_some(PaneBusy::Command(self.pane_id))
    }

    pub fn agent_result_unread(&self) -> bool {
        self.agent_result_unread
    }

    pub fn mark_agent_result_unread(&mut self, refocus_incoming: bool, cx: &mut App) {
        self.agent_result_unread = true;
        self.keep_unread_on_focus = refocus_incoming;
        self.note_agent_result_unread(cx);
    }

    /// Leave what the reader has seen of this pane's agent where the pane's
    /// next view will look for it — see [`AgentReadMarks`]. A mark left at any
    /// status other than `Done` never vouches for a finished turn, but it still
    /// records that this app was watching: a turn that was running when the
    /// view went and finished before the next one came must badge.
    fn record_agent_read_mark(&self, turns: u64, cx: &mut App) {
        cx.default_global::<AgentReadMarks>().0.insert(
            (self.host_id, self.pane_id),
            AgentReadMark {
                session: self.last_agent_session.clone(),
                status: self.last_agent_status,
                turns,
                unread: self.agent_result_unread,
            },
        );
    }

    /// Carry a change to the badge alone into the mark the last status left.
    fn note_agent_result_unread(&self, cx: &mut App) {
        if !cx.has_global::<AgentReadMarks>() {
            return;
        }
        let key = (self.host_id, self.pane_id);
        if let Some(mark) = cx.global_mut::<AgentReadMarks>().0.get_mut(&key) {
            mark.unread = self.agent_result_unread;
        }
    }

    /// [`Self::cwd`], restricted to paths the pane's host can act
    /// on — for callers that will hand the result to a `Host` call.
    pub fn effective_host_cwd(&self) -> Option<std::path::PathBuf> {
        self.cwd_is_on_host().then(|| self.cwd())?
    }

    /// The directory the composer resolves its `/` and `@` lookups in — see
    /// [`files_cwd`].
    ///
    /// Follows a coding agent through [`Self::cwd`], including WSL
    /// panes whose paths need to be translated for the local host.
    pub fn files_cwd(&self) -> Option<std::path::PathBuf> {
        let distro = wsl_share_distro(
            self.terminal.remote_context().as_ref(),
            self.host_id.is_local(),
        );
        files_cwd(self.effective_host_cwd(), distro.as_deref(), self.cwd())
    }

    pub fn run_command_line(&self, cmd: &str) {
        self.terminal.write(format!("{cmd}\r").into_bytes());
    }

    pub fn shell_spec(&self) -> Option<ShellLaunch> {
        self.terminal.shell()
    }

    /// The shell binary this pane is running, for the path-quoting rules.
    ///
    /// `None` before the pane has resolved one, which [`quote_for_shell`]
    /// answers from the platform — PowerShell on Windows, POSIX elsewhere.
    /// The one pane that guess is wrong for is a cmd.exe pane that has not
    /// reported in yet.
    pub(super) fn shell_program(&self) -> Option<String> {
        self.terminal.shell().and_then(|shell| shell.program)
    }

    pub fn ssh_spec(&self) -> Option<Box<crate::core::ssh::SshSpec>> {
        self.workspace
            .as_ref()
            .and_then(|workspace| workspace.spec.clone())
    }

    /// Whether this pane is a workspace pane whose link died under it — the
    /// far-end session should still be alive, so the link supervisor keeps
    /// asking for it back. A child that exited is over, not disconnected, and
    /// a pane whose machine already refused the relink is past asking.
    pub fn wants_relink(&self) -> bool {
        self.terminal.exited && !self.terminal.child_exited() && !self.relink_inflight
    }

    /// Claims this pane for one relink attempt. Every path that dials for a
    /// pane calls this first, so the other paths leave it alone until the
    /// attempt reports back through `relink_settled` or `adopt_relink`.
    pub fn mark_relinking(&mut self) {
        self.relink_inflight = true;
    }

    /// Releases the claim `mark_relinking` took, for the attempts that end
    /// without a stream to adopt. A pane freed this way is up for asking
    /// again on the next sweep.
    pub fn relink_settled(&mut self) {
        self.relink_inflight = false;
    }

    /// Takes a title the program set, and gives it to the tab only once it has
    /// stood for `TITLE_SETTLE`.
    ///
    /// Nearly every prompt framework titles the tab with the command it is
    /// about to run and puts the old title back at the next prompt — that is
    /// where a tab's process name comes from. For a command that finishes in a
    /// blink both edges land within a few frames of each other, so the label
    /// flashed the command and snapped back, which reads as a rendering glitch
    /// rather than as information. Holding the change means a command has to
    /// actually still be running to name the tab.
    ///
    /// A title that reverts before it lands never happens at all: the revert
    /// matches what the tab already shows and just drops the pending one. A
    /// program that keeps rewriting its title — a download writing progress
    /// there — still updates, because the wait already in flight adopts
    /// whatever the newest title is when it elapses rather than starting over.
    fn set_title_when_settled(&mut self, title: String, cx: &mut Context<Self>) {
        match settle_title(&self.title, self.pending_title.is_some(), &title) {
            TitleSettle::Revert => self.pending_title = None,
            TitleSettle::Queue => self.pending_title = Some(title),
            TitleSettle::QueueAndWait => {
                self.pending_title = Some(title);
                cx.spawn(async move |view, cx| {
                    cx.background_executor().timer(TITLE_SETTLE).await;
                    view.update(cx, |view, cx| {
                        if let Some(title) = view.pending_title.take() {
                            view.title = title;
                            cx.notify();
                        }
                    })
                    .ok();
                })
                .detach();
            }
        }
    }

    fn poll_remote_clipboard_write(&mut self, cx: &mut Context<Self>) {
        if self.remote_clipboard_write_in_flight.is_some() {
            return;
        }
        let write = loop {
            let Some(write) = self.terminal.pop_clipboard_write() else {
                return;
            };
            if self
                .workspace
                .as_ref()
                .and_then(|workspace| workspace.spec.as_ref())
                .is_none_or(|spec| spec.remote_clipboard_write)
            {
                break write;
            }

            self.terminal
                .write(clipboard_response(write.id.as_deref(), "EPERM"));
        };

        let generation = self.remote_clipboard_write_generation;
        self.remote_clipboard_write_in_flight = Some(generation);
        let request_id = write.id.clone();
        cx.spawn(async move |view, cx| {
            let validated = cx
                .background_spawn(async move { validate_remote_clipboard_image(write) })
                .await;
            view.update(cx, |view, cx| {
                if view.remote_clipboard_write_in_flight != Some(generation) {
                    return;
                }
                view.remote_clipboard_write_in_flight = None;

                match validated {
                    Ok((image, id)) => {
                        cx.write_to_clipboard(ClipboardItem::new_image(&image));
                        view.terminal
                            .write(clipboard_response(id.as_deref(), "DONE"));
                    }
                    Err(reason) => {
                        log::warn!("refusing remote clipboard image: {reason}");
                        view.terminal
                            .write(clipboard_response(request_id.as_deref(), "EINVAL"));
                    }
                }
                view.poll_remote_clipboard_write(cx);
            })
            .ok();
        })
        .detach();
    }

    fn handle_event(&mut self, ev: AlacEvent, cx: &mut Context<Self>) {
        self.terminal.poll_exited();
        self.poll_remote_clipboard_write(cx);
        match ev {
            AlacEvent::Wakeup => {
                // The grid moved under whatever the search bar last measured.
                self.note_output_under_search(cx);
                // Only a pane that is on screen repaints on output. The
                // chrome's per-frame entity reads keep every pane in the
                // window's tracked set, so an ungated notify from a
                // background tab would dirty the window at output rate.
                if self.displayed.load(std::sync::atomic::Ordering::Relaxed) {
                    cx.notify();
                }
            }
            AlacEvent::Title(title) => self.set_title_when_settled(title, cx),
            AlacEvent::ResetTitle => self.set_title_when_settled(self.default_title.clone(), cx),
            AlacEvent::PtyWrite(text) => self.terminal.write(text.into_bytes()),
            AlacEvent::ChildExit(_) | AlacEvent::Exit => {
                self.terminal.exited = true;
                // Nothing is left to settle, and a title still waiting its turn
                // would land on top of the state below a moment from now.
                self.pending_title = None;
                // The pane keeps answering to its own name (an SSH pane's
                // host, #438) — only the state suffix is localized (#602).
                self.title = self.ended_title(&self.default_title);
                if self.terminal.child_exited() {
                    cx.emit(ChildExited);
                }
                cx.notify();
            }
            AlacEvent::ClipboardStore(_, text) => {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
            }
            AlacEvent::ClipboardLoad(_, fmt) => {
                if let Some(text) = cx.read_from_clipboard().and_then(|c| c.text()) {
                    self.terminal.write(fmt(&text).into_bytes());
                }
            }
            AlacEvent::ColorRequest(idx, fmt) => {
                let theme = cx.theme();
                let rgb = match idx {
                    256 => super::palette::hsla_to_rgb(theme.foreground),
                    257 => super::palette::hsla_to_rgb(theme.background),
                    258 => super::palette::hsla_to_rgb(theme.caret),
                    i => self.terminal.palette[i.min(255)],
                };
                self.terminal.write(fmt(rgb).into_bytes());
            }
            AlacEvent::Bell => match cx.global::<Config>().bell {
                BellMode::None => {}
                BellMode::Visual => self.flash_bell(cx),
                BellMode::Audible => {
                    if !ring_system_bell() {
                        self.flash_bell(cx);
                    }
                }
                BellMode::Both => {
                    ring_system_bell();
                    self.flash_bell(cx);
                }
            },
            AlacEvent::TextAreaSizeRequest(fmt) => {
                let size = self.terminal.size();
                let reply = fmt(alacritty_terminal::event::WindowSize {
                    num_lines: size.rows as u16,
                    num_cols: size.cols as u16,
                    cell_width: self.cell_width.as_f32().round() as u16,
                    cell_height: self.line_height.as_f32().round() as u16,
                });
                self.terminal.write(reply.into_bytes());
            }
            _ => {}
        }
    }

    fn report_focus_change(&self, focused: bool) {
        let mode = *self.terminal.term.lock().mode();
        if let Some(bytes) = focus_report_bytes(mode, focused) {
            self.terminal.write(bytes);
        }
    }

    fn on_key_down(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let link_dropped_on_a_remote_pane =
            self.workspace().is_some() && !self.terminal.child_exited();
        if self.terminal.exited && !link_dropped_on_a_remote_pane {
            return;
        }
        let reshaped = if cfg!(target_os = "macos") {
            super::input::reshape_option_keystroke(
                &ev.keystroke,
                cx.global::<Config>().macos_option_as_alt,
            )
        } else {
            None
        };
        let ks = reshaped.as_ref().unwrap_or(&ev.keystroke);
        let m = &ks.modifiers;

        if self.composer_focused {
            if ks.key == "escape" {
                self.composer_escape(window, cx);
                cx.stop_propagation();
            } else if ks.key == "c" && m.control && !m.platform && !m.alt && !m.shift {
                self.composer_interrupt(window, cx);
                cx.stop_propagation();
            }
            return;
        }

        if self.search.is_some() && self.search_focused {
            if ks.key == "escape" {
                self.close_search(window, cx);
                cx.stop_propagation();
            }
            return;
        }

        if m.platform && !m.control && !m.alt {
            match self.handle_cmd_shortcut(ks, window, cx) {
                CmdKey::Consumed => {
                    cx.stop_propagation();
                    return;
                }
                CmdKey::Bubble => return,
                CmdKey::FallThrough => {}
            }
        }

        // Ctrl+V is not here: off macOS it is the `AlternatePaste` binding,
        // which the keymap withholds on the alternate screen so a full-screen
        // program gets its SYN, and which the user can retire outright. Copy
        // stays, because it answers a selection this view owns and falls
        // through to the PTY when there is none.
        //
        // Ctrl+Shift+C/X are the keymap's alone: rebinding Copy has to retire
        // Ctrl+Shift+C, which it cannot if this path answers it too.
        if cfg!(not(target_os = "macos"))
            && m.control
            && !m.platform
            && !m.alt
            && !m.shift
            && ks.key == "c"
        {
            match self.handle_cmd_shortcut(ks, window, cx) {
                CmdKey::Consumed => {
                    cx.stop_propagation();
                    return;
                }
                CmdKey::Bubble | CmdKey::FallThrough => {}
            }
        }

        if !self.accepts_input(cx) {
            return;
        }

        #[cfg(target_os = "macos")]
        if !window.has_pending_keystrokes() && super::input::defer_to_ime(ks, self.key_flags()) {
            return;
        }

        let kitty = self.key_flags();
        if let Some(bytes) = super::input::keystroke_to_bytes(ks, kitty) {
            self.terminal.write(bytes);
            self.cursor_visible = true;
            self.jump_to_prompt();
            cx.notify();
            cx.stop_propagation();
        }
    }

    fn handle_cmd_shortcut(
        &mut self,
        ks: &gpui::Keystroke,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> CmdKey {
        let m = &ks.modifiers;
        match ks.key.as_str() {
            "c" => {
                if self.copy_contextual(m.control, false, cx) {
                    CmdKey::Consumed
                } else {
                    CmdKey::FallThrough
                }
            }
            // Cmd+V only: macOS leaves `PasteText` unbound and pastes from
            // here, and Cmd carries no control code to lose. The Ctrl+V half
            // of this key lives in the keymap as `AlternatePaste`.
            "v" => {
                self.paste_from_clipboard(cx);
                CmdKey::Consumed
            }
            "a" => {
                self.select_all_contextual(cx);
                CmdKey::Consumed
            }
            "left" => {
                if cfg!(target_os = "macos") && self.accepts_input(cx) {
                    self.send_to_pty(&[0x01], cx);
                }
                CmdKey::Consumed
            }
            "right" => {
                if cfg!(target_os = "macos") && self.accepts_input(cx) {
                    self.send_to_pty(&[0x05], cx);
                }
                CmdKey::Consumed
            }
            "backspace" => {
                if cfg!(target_os = "macos") && self.accepts_input(cx) {
                    self.send_to_pty(&[0x15], cx);
                }
                CmdKey::Consumed
            }
            "delete" => {
                if cfg!(target_os = "macos") && self.accepts_input(cx) {
                    self.send_to_pty(&[0x0b], cx);
                }
                CmdKey::Consumed
            }
            _ => CmdKey::Bubble,
        }
    }

    fn has_selection(&self) -> bool {
        self.terminal.term.lock().selection.is_some()
    }

    /// Whether *this frame* draws a selection. The grid half comes from
    /// [`Self::sync_frame_facts`] rather than the terminal, which is what keeps
    /// the draw off the lock; a selection that appears while the reader holds
    /// it is drawn one frame later.
    fn any_selection(&self) -> bool {
        self.frame_has_selection
    }

    /// The keymap context this pane declares each frame.
    ///
    /// `alt_screen` is how a binding steps aside for a full-screen program:
    /// `AlternatePaste` carries `Terminal && !alt_screen`, so Ctrl+V pastes at
    /// a prompt, reaches vim as SYN, and can still be handed the whole screen
    /// by rebinding `PasteText` onto it (#677).
    pub(super) fn key_context(&self, cx: &App) -> gpui::KeyContext {
        let mut context = gpui::KeyContext::new_with_defaults(cx.platform_info().os);
        context.add("Terminal");
        // The frame's own answer, not the terminal's. gpui matches keystrokes
        // against the context the last painted frame published, so this was
        // already a frame-old reading of the mode even when it locked; the
        // chord that must not be a frame late (`AlternatePaste`) asks the
        // terminal again in `alternate_paste`, which is what that comment
        // below is about.
        if self.frame_alt_screen {
            context.add("alt_screen");
        }
        context
    }

    /// `AlternatePaste`, with the grid asked again before it pastes.
    ///
    /// The `!alt_screen` half of the binding's context comes from the frame
    /// that was last *painted*, and gpui matches keystrokes against that frame
    /// — so a program that took the alternate screen after the last paint is
    /// still "at a prompt" as far as the keymap is concerned. One frame is
    /// enough: the keystroke that launches a full-screen program and the
    /// Ctrl+V after it can land either side of a paint. Pasting there is not a
    /// mistake the user can take back — vim in normal mode runs the clipboard
    /// as commands — so the last word belongs to the terminal mode, not to the
    /// frame. Propagating hands the chord on to `on_key_down`, which encodes it
    /// as the SYN the program is waiting for.
    fn alternate_paste(&mut self, cx: &mut Context<Self>) {
        if self.on_alt_screen() {
            cx.propagate();
            return;
        }
        self.paste_from_clipboard(cx);
    }

    pub(super) fn key_flags(&self) -> super::input::KeyFlags {
        super::input::key_flags(
            self.terminal.term.lock().mode(),
            self.terminal.is_local_conpty(),
        )
    }

    fn tab_bytes(&self, shift: bool) -> Vec<u8> {
        super::input::tab_bytes(shift, self.key_flags())
    }

    fn jump_to_prompt(&mut self) {
        self.cancel_scroll_anim();
        let mut term = self.terminal.term.lock();
        term.selection = None;
        term.scroll_display(Scroll::Bottom);
        drop(term);
        self.scroll_frac = 0.;
    }

    pub(super) fn send_to_pty(&mut self, bytes: &[u8], cx: &mut Context<Self>) {
        if self.terminal.exited || !self.accepts_input(cx) {
            return;
        }
        self.terminal.write(bytes.to_vec());
        self.cursor_visible = true;
        self.jump_to_prompt();
        cx.notify();
    }

    pub fn select_all(&mut self, cx: &mut Context<Self>) {
        let mut term = self.terminal.term.lock();
        let grid = term.grid();
        let start = Point::new(grid.topmost_line(), Column(0));
        let end = Point::new(grid.bottommost_line(), grid.last_column());
        let mut sel = Selection::new(SelectionType::Simple, start, Side::Left);
        sel.update(end, Side::Right);
        term.selection = Some(sel);
        drop(term);
        cx.notify();
    }

    pub fn select_all_contextual(&mut self, cx: &mut Context<Self>) {
        self.select_all(cx);
    }

    pub fn paste(&mut self, text: String, cx: &mut Context<Self>) {
        if !self.accepts_input(cx) {
            return;
        }
        // The agent's input is under the box, so a paste meant for it goes
        // into the box — out of sight under it, it would be sent unseen.
        if self.composer_takes_typing(&text, cx) {
            return;
        }
        let bracketed = self
            .terminal
            .term
            .lock()
            .mode()
            .contains(TermMode::BRACKETED_PASTE);
        self.send_to_pty(&paste_bytes(&text, bracketed), cx);
        cx.notify();
    }

    fn flash_bell(&mut self, cx: &mut Context<Self>) {
        self.bell_epoch += 1;
        let epoch = self.bell_epoch;
        self.bell_flash = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(150))
                .await;
            let _ = this.update(cx, |view, cx| {
                // A bell rung since this one owns the flash now. Holding
                // Backspace on an empty bash prompt rings at key-repeat rate,
                // and clearing here would blank it every few frames (#874).
                if view.bell_epoch != epoch {
                    return;
                }
                view.bell_flash = false;
                cx.notify();
            });
        })
        .detach();
    }

    /// Record where this frame anchors the IME, and say whether the platform
    /// has to be told. macOS asks for the rectangle itself whenever it needs
    /// one; Linux only takes it when it is pushed, and gpui pushes it on focus
    /// and around a preedit, never because the caret moved. A TUI moves the
    /// caret on its own — every redraw, every keystroke it echoes — so without
    /// a push the candidate window stayed wherever the last composition or
    /// the focus-in left it, or at the window's corner (#1131).
    pub(super) fn ime_anchor_moved(&mut self, anchor: Option<gpui::Bounds<Pixels>>) -> bool {
        if self.ime_anchor == anchor {
            return false;
        }
        self.ime_anchor = anchor;
        anchor.is_some()
    }

    pub fn mouse_mode(&self) -> bool {
        self.report_mouse
            && self
                .terminal
                .term
                .lock()
                .mode()
                .intersects(TermMode::MOUSE_MODE)
    }

    fn write_mouse(&self, base: u8, mods: &Modifiers, col: usize, row: usize, pressed: bool) {
        let sgr = self
            .terminal
            .term
            .lock()
            .mode()
            .contains(TermMode::SGR_MOUSE);
        if let Some(msg) = encode_mouse(sgr, base, mods, col, row, pressed) {
            self.terminal.write(msg);
        }
    }

    pub fn mouse_press(&mut self, button: MouseButton, col: usize, row: usize, mods: &Modifiers) {
        let base = match button {
            MouseButton::Left => 0,
            MouseButton::Middle => 1,
            MouseButton::Right => 2,
            _ => return,
        };
        self.last_mouse_cell = Some((col, row));
        self.mouse_grab = Some(button);
        self.write_mouse(base, mods, col, row, true);
    }

    /// Only the release of a press this pane reported: a button let go
    /// anywhere else in the window is not this program's to hear.
    pub fn mouse_release(&mut self, button: MouseButton, col: usize, row: usize, mods: &Modifiers) {
        if self.mouse_grab != Some(button) {
            return;
        }
        self.mouse_grab = None;
        let base = match button {
            MouseButton::Left => 0,
            MouseButton::Middle => 1,
            MouseButton::Right => 2,
            _ => return,
        };
        self.write_mouse(base, mods, col, row, false);
    }

    /// Only a drag that began with a press this pane reported. Once it has,
    /// the drag follows the pointer out of the grid, pinned to its edge.
    pub fn mouse_drag(&mut self, button: MouseButton, col: usize, row: usize, mods: &Modifiers) {
        if self.mouse_grab != Some(button) || self.last_mouse_cell == Some((col, row)) {
            return;
        }
        let wants = self.report_mouse
            && self
                .terminal
                .term
                .lock()
                .mode()
                .intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION);
        if !wants {
            return;
        }
        self.last_mouse_cell = Some((col, row));
        let base = match button {
            MouseButton::Left => 32,
            MouseButton::Middle => 33,
            MouseButton::Right => 34,
            _ => return,
        };
        self.write_mouse(base, mods, col, row, true);
    }

    /// No button is down, so no press is still waiting for its release —
    /// even one whose release went to another window and never came back.
    pub(super) fn drop_mouse_grab(&mut self) {
        self.mouse_grab = None;
    }

    pub fn mouse_motion(&mut self, col: usize, row: usize, mods: &Modifiers) {
        if self.last_mouse_cell == Some((col, row)) {
            return;
        }
        if !self.report_mouse
            || !self
                .terminal
                .term
                .lock()
                .mode()
                .contains(TermMode::MOUSE_MOTION)
        {
            return;
        }
        self.last_mouse_cell = Some((col, row));
        self.write_mouse(35, mods, col, row, true);
    }

    /// `at` is the cell under the pointer when the wheel turned. A wheel
    /// report has to say where it happened — tmux scrolls the pane under the
    /// pointer, or its window list — and the last click is no stand-in for
    /// that: a program asking for button events only (1002) is never told the
    /// pointer moved away from it (#1131).
    pub fn scroll(
        &mut self,
        lines: i32,
        at: Option<(usize, usize)>,
        mods: &Modifiers,
        cx: &mut Context<Self>,
    ) {
        if lines == 0 {
            return;
        }
        self.cancel_scroll_anim();
        let mut mode = *self.terminal.term.lock().mode();
        if !self.report_mouse {
            mode.remove(TermMode::MOUSE_MODE);
        }
        match wheel_route(mode, mods.shift, lines > 0) {
            WheelRoute::Report { base } => {
                let (col, row) = at.or(self.last_mouse_cell).unwrap_or((0, 0));
                for _ in 0..lines.unsigned_abs() {
                    self.write_mouse(base, mods, col, row, true);
                }
            }
            WheelRoute::Arrows { seq } => {
                let mut out = Vec::with_capacity(seq.len() * lines.unsigned_abs() as usize);
                for _ in 0..lines.unsigned_abs() {
                    out.extend_from_slice(seq);
                }
                self.terminal.write(out);
            }
            WheelRoute::Scrollback => {
                self.scroll_frac = 0.;
                self.terminal
                    .term
                    .lock()
                    .scroll_display(Scroll::Delta(lines));
                cx.notify();
            }
        }
    }

    /// `raw` copies the rows as the grid holds them. Otherwise, in a Claude
    /// pane with `copy_join_wrapped` on, the rows Claude wrapped are joined;
    /// other programs' output is never joined, since `ls` columns, separators
    /// and an editor's own wraps all look like Claude's.
    pub fn copy_selection(&mut self, raw: bool, cx: &mut Context<Self>) {
        let cfg = cx.global::<Config>();
        let join = !raw
            && cfg.copy_join_wrapped
            && self.terminal.foreground_agent() == Some(crate::ui::agent_display::CLIAgent::Claude);
        let text = {
            let term = self.terminal.term.lock();
            if join {
                copy_unwrap::joined(&term)
            } else {
                term.selection_to_string()
            }
        };
        if let Some(mut text) = text {
            if cfg.clipboard_trim_trailing_spaces {
                text = trim_trailing_spaces(&text);
            }
            if !text.is_empty() {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
            }
        }
    }

    pub fn copy_contextual(
        &mut self,
        clear_on_copy: bool,
        raw: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.has_selection() {
            self.copy_selection(raw, cx);
            if clear_on_copy {
                self.terminal.term.lock().selection = None;
                cx.notify();
            }
            return true;
        }
        false
    }

    pub fn paste_from_clipboard(&mut self, cx: &mut Context<Self>) {
        let Some(item) = cx.read_from_clipboard() else {
            return;
        };
        let paths = clipboard_paths(&item);
        if !paths.is_empty() {
            self.paste_local_paths(paths, cx);
            return;
        }
        if let Some(text) = item.text() {
            self.paste(text, cx);
            return;
        }
        if let Some(img) = item.entries().iter().find_map(|e| match e {
            ClipboardEntry::Image(img) => Some(img),
            _ => None,
        }) {
            self.paste_clipboard_image(img, cx);
        }
    }

    pub(super) fn drop_files(&mut self, paths: &ExternalPaths, cx: &mut Context<Self>) {
        self.paste_local_paths(paths.paths().to_vec(), cx);
    }

    /// Paste paths already spelled the way the pane's host reads them: into
    /// the composer as attachments when it has the keyboard, and as shell
    /// words onto the line otherwise. Every route that turns files into
    /// something to paste — a drop, a copied file, a screenshot, an upload to
    /// a remote pane — ends here.
    fn paste_paths(&mut self, spelled: Vec<String>, cx: &mut Context<Self>) {
        let Some(spelled) = self.composer_takes_paths(spelled, cx) else {
            return;
        };
        let text = pasted_paths_text(&spelled, self.shell_program().as_deref());
        self.paste(text, cx);
    }

    /// Paste files that live on this machine so the pane's program can open
    /// them: uploaded first when the pane runs on an SSH host, renamed for a
    /// WSL pane, and pasted as they are everywhere else.
    pub(super) fn paste_local_paths(
        &mut self,
        paths: Vec<std::path::PathBuf>,
        cx: &mut Context<Self>,
    ) {
        if paths.is_empty() {
            return;
        }
        // Every step of an upload is a blocking daemon round trip, which a
        // keystroke handler must not make, so a remote pane pastes from a
        // background task and this returns without touching the line.
        if self.upload_for_remote(paths.clone(), cx) {
            return;
        }
        // The upload declined: a local pane, a WSL pane, which needs a rewrite
        // rather than a transfer, or a workspace with no SSH spec to
        // piggyback on.
        let spelled = paths
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect();
        self.paste_paths(spelled, cx);
    }

    fn paste_clipboard_image(&mut self, img: &gpui::Image, cx: &mut Context<Self>) {
        // A screenshot pasted into the composer is one of its attachments,
        // shown as a chip like a copied file. Forwarded as SYN it would land
        // in the agent's own input, hidden under the box.
        if self.composer_takes_files()
            && let Some(path) = write_clipboard_image(img)
        {
            self.paste_local_paths(vec![path], cx);
            return;
        }
        if self.paste_clipboard_image_as_path(img, cx) {
            return;
        }
        self.terminal.write(vec![0x16]);
        self.terminal.term.lock().selection = None;
        cx.notify();
    }

    /// Stage the clipboard image and paste a path for it, answering whether
    /// this took the paste over. `false` leaves the caller forwarding SYN —
    /// see [`stages_clipboard_image`] for when that is the better path.
    fn paste_clipboard_image_as_path(&mut self, img: &gpui::Image, cx: &mut Context<Self>) -> bool {
        let is_remote = self
            .workspace
            .as_ref()
            .and_then(|workspace| workspace.spec.as_deref())
            .is_some();
        if !stages_clipboard_image(is_remote) {
            return false;
        }
        let Some(path) = write_clipboard_image(img) else {
            return false;
        };
        // A macOS pane only gets here when it is remote — a local one returned
        // above — so pasting a path is right on every platform, and staying
        // silent would be the very no-op this route exists to avoid.
        self.paste_local_paths(vec![path], cx);
        true
    }

    /// Upload through the workspace's server and paste the allocated paths.
    fn upload_for_remote(
        &mut self,
        sources: Vec<std::path::PathBuf>,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.paths_are_local() {
            return false;
        }
        let Some(host) = self.host(cx) else {
            return false;
        };
        let client = host.client.clone();
        let label = self
            .workspace
            .as_ref()
            .and_then(|workspace| workspace.spec.as_ref())
            .map(|spec| format!("{}@{}", spec.user, spec.host))
            .unwrap_or_else(|| format!("{:?}", host.id));
        cx.spawn(async move |this, cx| {
            let results = crate::core::server::runtime()
                .spawn(async move {
                    let mut client = (*client).clone();
                    let mut results = Vec::new();
                    for source in sources {
                        let result = async {
                            let name = source
                                .file_name()
                                .and_then(|name| name.to_str())
                                .ok_or_else(|| {
                                    std::io::Error::new(
                                        std::io::ErrorKind::InvalidInput,
                                        "file name is not UTF-8",
                                    )
                                })?;
                            let metadata = tokio::fs::metadata(&source).await?;
                            let upload = tty7_client::upload::Upload::start(
                                &mut client,
                                tty7_client::v1::UploadStart {
                                    name: Some(name.to_owned()),
                                    size: Some(if metadata.is_dir() { 0 } else { metadata.len() }),
                                    directory: metadata.is_dir(),
                                },
                            )
                            .await
                            .map_err(std::io::Error::other)?;
                            upload.send_path(&source).await
                        }
                        .await;
                        results.push((source, result));
                    }
                    results
                })
                .await
                .unwrap();
            let _ = this.update_in(cx, |view, window, cx| {
                let mut paths = Vec::new();
                for (source, result) in results {
                    match result {
                        Ok(path) => paths.push(path),
                        Err(error) => view.warn_paste_upload_failed(
                            &source,
                            &label,
                            &error.to_string(),
                            window,
                            cx,
                        ),
                    }
                }
                if !paths.is_empty() {
                    view.paste_paths(paths, cx);
                }
            });
        })
        .detach();
        true
    }

    fn warn_paste_upload_failed(
        &self,
        local: &std::path::Path,
        host: &str,
        reason: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        log::warn!(
            "pasted upload of {} to {host} failed: {reason}",
            local.display()
        );
        let name = local
            .file_name()
            .map_or_else(|| local.to_string_lossy(), |n| n.to_string_lossy());
        window.push_notification(
            crate::ui::i18n::t_fmt(
                crate::ui::i18n::L10nKey::SftpPasteUploadFailed,
                &[("name", &name), ("host", host), ("error", reason)],
            ),
            cx,
        );
    }

    pub fn clear_scrollback(&mut self, cx: &mut Context<Self>) {
        use alacritty_terminal::vte::ansi::{ClearMode, Handler as _};

        self.cancel_scroll_anim();
        // Go through `clear_screen` rather than `grid_mut().clear_history()`:
        // it drops a selection anchored in the rows we are about to discard and
        // clamps the vi cursor back into the grid, which purging the history
        // behind the term's back would leave pointing at rows that no longer
        // exist.
        self.terminal.term.lock().clear_screen(ClearMode::Saved);
        // Image placements are anchored in absolute scrollback rows, so the
        // rows we just discarded moved every anchor. Drop them; the daemon does
        // not replay out-of-band image frames, so a browser redraws on its next
        // transmit (same reasoning as the reattach path in `adopt_relink`).
        self.terminal.images().clear();
        self.scroll_frac = 0.;
        self.terminal.write(vec![0x0c_u8]);
        cx.notify();
    }

    pub fn set_font_family(&mut self, family: String, cx: &mut Context<Self>) {
        let mut font = gpui::font(family);
        if let Some(features) = &self.font_features {
            font.features = features.clone();
        }
        self.font = font;
        // Rebuild rather than carry the chain over: `fallback_chain` skips
        // pinning a last-resort face that the family already is, so the chain
        // that went with the old family can be missing a pin the new one needs.
        self.reread_fallback_chain(cx);
        cx.notify();
    }

    /// Rebuild the fallback chain from the config and put it on all three faces.
    ///
    /// The chain is built once in `with_terminal` and then only ever cloned
    /// around, so a `font_fallbacks` edit reaches new panes and no one else.
    pub fn reread_fallback_chain(&mut self, cx: &mut Context<Self>) {
        let chain = fallback_chain(&self.font.family, &cx.global::<Config>().font_fallbacks);
        apply_fallback_chain(
            chain,
            &mut self.font,
            &mut self.font_bold,
            &mut self.font_italic,
        );
    }

    pub fn set_font_family_bold(&mut self, family: Option<String>, cx: &mut Context<Self>) {
        self.font_bold = self.alt_font(family);
        cx.notify();
    }

    pub fn set_font_family_italic(&mut self, family: Option<String>, cx: &mut Context<Self>) {
        self.font_italic = self.alt_font(family);
        cx.notify();
    }

    pub fn set_font_features(
        &mut self,
        features: Option<gpui::FontFeatures>,
        cx: &mut Context<Self>,
    ) {
        self.font_features = features.clone();
        let apply = |font: &mut Font| {
            font.features = features.clone().unwrap_or_default();
        };
        apply(&mut self.font);
        if let Some(font) = &mut self.font_bold {
            apply(font);
        }
        if let Some(font) = &mut self.font_italic {
            apply(font);
        }
        cx.notify();
    }

    fn alt_font(&self, family: Option<String>) -> Option<Font> {
        family.map(|f| {
            let mut af = gpui::font(f);
            af.fallbacks = self.font.fallbacks.clone();
            if let Some(features) = &self.font_features {
                af.features = features.clone();
            }
            af
        })
    }

    fn poll_foreground(&mut self, window: &Window, cx: &mut Context<Self>) {
        let notify_allowed = cx
            .global::<Config>()
            .notify_on_command_finish
            .allows(window.is_window_active());
        // Ahead of the exit check: what a program said just before its shell
        // exited is still shown.
        self.show_program_notes(notify_allowed, window, cx);
        let at_prompt = self.terminal.at_prompt();

        if at_prompt != self.last_at_prompt {
            self.last_at_prompt = at_prompt;
            cx.notify();
        }

        for finished in self.terminal.take_command_finished() {
            if notify_allowed {
                let elapsed = std::time::Duration::from_millis(
                    finished
                        .elapsed
                        .as_ref()
                        .map(|duration| {
                            duration.seconds as u64 * 1000 + duration.nanos as u64 / 1_000_000
                        })
                        .unwrap_or(0),
                );
                match finished.agent.and_then(|agent| agent.try_into().ok()) {
                    Some(_) if self.agent_was_rich => {}
                    Some(agent) => self.notify_agent_finished(agent, elapsed, cx),
                    None if elapsed.as_secs() >= cx.global::<Config>().notify_threshold_secs => {
                        self.notify_command_finished(&finished.command, elapsed, cx);
                    }
                    None => {}
                }
            }
        }

        self.poll_agent_detection(at_prompt, cx);

        self.poll_agent_status(notify_allowed, window, cx);
    }

    fn poll_agent_detection(&mut self, at_prompt: bool, cx: &mut Context<Self>) {
        let agent = self.terminal.foreground_agent();
        if agent != self.seen_agent {
            self.seen_agent = agent;
            if let Some(agent) = agent
                && self.agent_detection_armed
            {
                cx.emit(AgentDetected(agent));
            }
        }
        if agent.is_none() && at_prompt {
            self.agent_detection_armed = true;
        }
    }

    fn poll_agent_status(
        &mut self,
        notify_allowed: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        use crate::ui::agent_display::AgentStatus;

        // Attaching to a pane the daemon kept alive — the app restarting onto
        // last session's tabs above all — has the daemon replay the pane's
        // stored agent status as an ordinary report. When this app has never
        // watched the pane, that is a baseline, not an edge: the turn it
        // describes ended before this view existed, often before this process
        // did, and reading it as "a result just landed" is what used to bring
        // every restored agent tab up wearing an unread badge for output its
        // reader had long since read.
        //
        // When an earlier view of this app did watch the pane (a workspace
        // switched out and back, a window reopened from the tray), its read
        // mark knows more than the replay does, so the replay stays an edge and
        // the mark decides below: the same finished turn takes its badge back
        // as the reader left it, anything else is news (#870).
        let adopted_baseline = match self.terminal.take_replayed_agent_status() {
            Some(restored)
                if !cx
                    .try_global::<AgentReadMarks>()
                    .is_some_and(|marks| marks.0.contains_key(&(self.host_id, self.pane_id))) =>
            {
                self.last_agent_status = restored;
                self.agent_status_seen = true;
                true
            }
            _ => false,
        };

        let session = self.terminal.agent_session();
        if session.as_ref().is_some_and(|s| s.hook_reported) {
            self.agent_was_rich = true;
        }
        if self.terminal.foreground_agent().is_none() && session.is_none() {
            self.agent_was_rich = false;
        }

        let identity = (
            session.as_ref().and_then(|s| s.session_id.clone()),
            session.as_ref().map(|s| s.launch_argv.clone()),
        );
        if identity != self.last_agent_session {
            self.last_agent_session = identity;
            cx.emit(AgentSessionChanged);
        }

        let status = session.as_ref().map(|s| s.status());
        let turns = session.as_ref().map_or(0, |s| s.completed_turns);
        if adopted_baseline {
            // From here on this app is watching the pane, so a later rebuild
            // must find a mark rather than adopt its own replay.
            self.record_agent_read_mark(turns, cx);
        }
        if status == self.last_agent_status {
            return false;
        }
        let prev = std::mem::replace(&mut self.last_agent_status, status);
        let first_sight = !std::mem::replace(&mut self.agent_status_seen, true);
        self.pending_finish_notice = None;

        // A view built over a pane that already holds a finished turn sees
        // `Done` arrive from nothing, the same as a turn finishing now. If the
        // pane's previous view left a mark for this session at this turn count,
        // it is the turn the reader was already shown: take their badge back as
        // they left it instead of raising a new one (#870). A turn that
        // finished after the old view went has no such mark, or a lower count.
        if first_sight
            && status == Some(AgentStatus::Done)
            && let Some(mark) = cx
                .try_global::<AgentReadMarks>()
                .and_then(|marks| marks.0.get(&(self.host_id, self.pane_id)))
                .filter(|mark| {
                    mark.status == Some(AgentStatus::Done)
                        && mark.session == self.last_agent_session
                        && mark.turns == turns
                })
                .cloned()
        {
            self.agent_result_unread = mark.unread && !self.focus_handle.is_focused(window);
            self.keep_unread_on_focus = false;
            self.record_agent_read_mark(turns, cx);
            cx.notify();
            return false;
        }

        let turn_finished = status == Some(AgentStatus::Done) && prev != Some(AgentStatus::Done);

        match status {
            Some(AgentStatus::Done) if prev != Some(AgentStatus::Done) => {
                // Whether the reader saw the result is a question about the
                // window's live focus, not about the last focus callback this
                // pane happened to receive. A pane focused while it was being
                // built, before its leaf was attached, never gets the blur that
                // would clear `self.focused` — trusting the cached flag there
                // drops the badge on the one pane the reader is not looking at.
                self.agent_result_unread = !self.focus_handle.is_focused(window);
                self.keep_unread_on_focus = false;
            }
            Some(AgentStatus::Done) => {}
            _ => {
                self.agent_result_unread = false;
                self.keep_unread_on_focus = false;
            }
        }
        self.record_agent_read_mark(turns, cx);

        let rich = session.as_ref().is_some_and(|s| s.hook_reported);
        let agent_name = self
            .terminal
            .foreground_agent()
            .map(|a| a.display_name())
            .unwrap_or("Agent");
        match status {
            Some(AgentStatus::Working) => {
                self.agent_turn_started = Some(std::time::Instant::now());
            }
            Some(AgentStatus::Waiting) if rich && notify_allowed => {
                let body = session
                    .as_ref()
                    .and_then(|s| s.message.clone())
                    .unwrap_or_else(|| t(L10nKey::NotifyAgentWaiting).to_string());
                self.notify_pane(Some(agent_name), &body, cx);
            }
            Some(AgentStatus::Done)
                if rich
                    && notify_allowed
                    && matches!(
                        prev,
                        Some(AgentStatus::Working) | Some(AgentStatus::Waiting)
                    ) =>
            {
                let body = match self.agent_turn_started.take() {
                    Some(start) => {
                        let secs = start.elapsed().as_secs().to_string();
                        t_fmt(L10nKey::NotifyAgentFinished, &[("secs", &secs)])
                    }
                    None => t(L10nKey::NotifyTurnFinished).to_string(),
                };
                // Held back briefly: a turn that ends only for the next one to
                // start at once — a message queued while the agent worked, a
                // `Stop` hook sending it back to work — is not finished, and
                // announcing it would be a notification about nothing.
                let agent_name = agent_name.to_string();
                self.pending_finish_notice = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(AGENT_DONE_SETTLE).await;
                    this.update(cx, |view, cx| {
                        view.pending_finish_notice = None;
                        view.notify_pane(Some(&agent_name), &body, cx);
                    })
                    .ok();
                }));
            }
            _ => {}
        }
        cx.notify();
        turn_finished
    }

    pub(crate) fn on_alt_screen(&self) -> bool {
        self.terminal
            .term
            .lock()
            .mode()
            .contains(TermMode::ALT_SCREEN)
    }

    pub fn input_text(&mut self, text: &str, cx: &mut Context<Self>) {
        self.commit_text(text, cx);
    }

    pub fn commit_text(&mut self, text: &str, cx: &mut Context<Self>) {
        if self.terminal.exited || text.is_empty() || !self.accepts_input(cx) {
            return;
        }
        if self.composer_takes_typing(text, cx) {
            return;
        }
        self.send_to_pty(text.as_bytes(), cx);
    }

    pub fn set_marked_text(&mut self, text: String, cx: &mut Context<Self>) {
        self.marked_text = text;
        cx.notify();
    }

    pub fn clear_marked_text(&mut self, cx: &mut Context<Self>) {
        if !self.marked_text.is_empty() {
            self.marked_text.clear();
            cx.notify();
        }
    }

    pub fn on_select_start(
        &mut self,
        col: usize,
        row: usize,
        left: bool,
        clicks: usize,
        shift: bool,
        cx: &mut Context<Self>,
    ) {
        let smart = cx.global::<Config>().smart_select;
        let mut term = self.terminal.term.lock();
        let display_offset = term.grid().display_offset() as i32;
        let point = Point::new(Line(row as i32 - display_offset), Column(col));
        let side = if left { Side::Left } else { Side::Right };
        if shift && clicks == 1 && term.selection.is_some() {
            if let Some(sel) = term.selection.as_mut() {
                sel.update(point, side);
            }
            drop(term);
            self.selecting = true;
            cx.notify();
            return;
        }
        let ty = match clicks {
            2 => SelectionType::Semantic,
            n if n >= 3 => SelectionType::Lines,
            _ => SelectionType::Simple,
        };
        let mut selection = Selection::new(ty, point, side);
        if clicks == 2
            && smart
            && let Some(r) = super::smart_select::grid_smart_range(&term, point)
        {
            let ty = if r.exact {
                SelectionType::Simple
            } else {
                SelectionType::Semantic
            };
            selection = Selection::new(ty, r.start, Side::Left);
            selection.update(r.end, Side::Right);
        }
        term.selection = Some(selection);
        drop(term);
        self.selecting = true;
        cx.notify();
    }

    pub fn on_select_update(&mut self, col: usize, row: usize, left: bool, cx: &mut Context<Self>) {
        if !self.selecting {
            return;
        }
        let mut term = self.terminal.term.lock();
        let display_offset = term.grid().display_offset() as i32;
        let point = Point::new(Line(row as i32 - display_offset), Column(col));
        let side = if left { Side::Left } else { Side::Right };
        if let Some(sel) = term.selection.as_mut() {
            sel.update(point, side);
        }
        drop(term);
        cx.notify();
    }

    pub fn select_autoscroll(
        &mut self,
        overshoot: f32,
        col: usize,
        left: bool,
        cx: &mut Context<Self>,
    ) {
        if !self.selecting || overshoot == 0. {
            self.drag_scroll = None;
            return;
        }
        let side = if left { Side::Left } else { Side::Right };
        let was_idle = self.drag_scroll.is_none();
        self.drag_scroll = Some(DragScroll {
            overshoot,
            col,
            side,
        });
        if !was_idle {
            return;
        }
        self.drag_scroll_epoch += 1;
        let epoch = self.drag_scroll_epoch;
        self.drag_scroll_tick(epoch, cx);
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(50))
                    .await;
                if !matches!(
                    this.update(cx, |view, cx| view.drag_scroll_tick(epoch, cx)),
                    Ok(true)
                ) {
                    break;
                }
            }
        })
        .detach();
    }

    fn drag_scroll_tick(&mut self, epoch: u64, cx: &mut Context<Self>) -> bool {
        if epoch != self.drag_scroll_epoch {
            return false;
        }
        if !self.selecting {
            self.drag_scroll = None;
        }
        let Some(ds) = self.drag_scroll else {
            return false;
        };
        self.cancel_scroll_anim();
        let mut term = self.terminal.term.lock();
        let before = term.grid().display_offset();
        term.scroll_display(Scroll::Delta(drag_scroll_step(ds.overshoot)));
        let offset = term.grid().display_offset();
        let row = if ds.overshoot > 0. {
            0
        } else {
            term.screen_lines().saturating_sub(1)
        };
        let point = Point::new(Line(row as i32 - offset as i32), Column(ds.col));
        if let Some(sel) = term.selection.as_mut() {
            sel.update(point, ds.side);
        }
        drop(term);
        if offset != before {
            self.scroll_frac = 0.;
            cx.notify();
        }
        true
    }

    pub fn on_select_end(&mut self, cx: &mut Context<Self>) {
        if cx.global::<Config>().copy_on_select && self.selecting {
            self.copy_selection(false, cx);
        }
        self.selecting = false;
        self.drag_scroll = None;
    }

    fn on_scroll(&mut self, ev: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
        let gesturing = self.track_scroll_gesture(ev.touch_phase);
        // One modifier turns the wheel into a zoom, the way it does in a
        // browser. Which one is the user's to say, because the default is the
        // platform modifier and on macOS that is a key half the world is
        // already holding for something else (#668).
        let wants_zoom = zoom_wheel(cx.global::<Config>().mouse_zoom_modifier, &ev.modifiers);
        // A trackpad gesture answers "scroll or zoom?" once, on its first
        // event, and keeps that answer until the stream dies — momentum tail
        // included. The tail is why: those events are the system's, not the
        // hand's, yet each one is stamped with whatever modifiers happen to be
        // down as it is delivered. Reaching for ⌘ during a flick's coast —
        // ⌘-Tab, ⌘-C, anything — would otherwise turn hundreds of coasting
        // lines into zoom steps and leave the font at its minimum, from a
        // gesture that was never a zoom (#912).
        // The answer is latched per gesture, not per stream: fingers going
        // back down ask it again. Carrying it over would be the same bug
        // wearing the other coat — one ⌘-zoom, and every later flick zooms
        // with nothing held at all, because `Started` keeps the gesture live
        // and would find the old answer still sitting there.
        if !gesturing || matches!(ev.touch_phase, gpui::TouchPhase::Started) {
            self.gesture_zoom = None;
            // Leftover travel belongs to the gesture that earned it; a new one
            // must not start already part-way to a step.
            self.zoom_debt = 0.;
        }
        let zoom = if gesturing {
            *self.gesture_zoom.get_or_insert(wants_zoom)
        } else {
            wants_zoom
        };
        if zoom {
            self.zoom_scroll(ev, gesturing, window, cx);
            return;
        }
        let mult = cx.global::<Config>().mouse_scroll_multiplier;
        let raw = match ev.delta {
            ScrollDelta::Lines(p) => p.y,
            ScrollDelta::Pixels(p) => p.y.as_f32() / self.line_height.as_f32(),
        };
        let delta = raw * mult;

        let quantized = !ev.modifiers.shift && {
            let mode = *self.terminal.term.lock().mode();
            mode.intersects(TermMode::MOUSE_MODE)
                || mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL)
        };
        if quantized {
            // Whole lines are what the application gets told about, so this path
            // cannot be spread over frames.
            self.cancel_scroll_anim();
            let total = self.scroll_debt + delta;
            let lines = total.trunc() as i32;
            self.scroll_debt = total - lines as f32;
            if lines != 0 {
                let at = self
                    .cell_geom
                    .map(|geom| geom.pos_to_cell(ev.position))
                    .map(|(col, row, _)| (col, row));
                self.scroll(lines, at, &ev.modifiers, cx);
            }
            return;
        }

        if self.should_animate_scroll(delta, gesturing, cx) {
            self.queue_scroll_anim(delta, window, cx);
        } else {
            self.cancel_scroll_anim();
            self.smooth_scroll(delta, cx);
        }
    }

    /// Resize the terminal font by whole steps under the platform modifier.
    ///
    /// The event never reaches the buffer, and never reaches the program
    /// running in it either: zooming is chrome, and showing a pane to someone
    /// standing behind you has to work the same whether or not what is running
    /// asked for the wheel. Steps go out as the same actions the keyboard and
    /// the View menu send, so the min/max clamp and the saved setting live in
    /// one place — [`Tty7App::change_font_size`](crate::ui::app::Tty7App).
    fn zoom_scroll(
        &mut self,
        ev: &ScrollEvent,
        gesturing: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Whatever the scrollback still had in flight is dropped: it was
        // travelling in lines of a font that is about to change size.
        self.cancel_scroll_anim();
        let lines = match ev.delta {
            ScrollDelta::Lines(p) => p.y,
            ScrollDelta::Pixels(p) => p.y.as_f32() / self.line_height.as_f32(),
        };
        let (steps, debt) = zoom_scroll_steps(lines, self.zoom_debt, gesturing);
        self.zoom_debt = debt;
        for _ in 0..steps.unsigned_abs() {
            if steps > 0 {
                window.dispatch_action(Box::new(IncreaseFontSize), cx);
            } else {
                window.dispatch_action(Box::new(DecreaseFontSize), cx);
            }
        }
    }

    /// Track whether the pointing device is mid-gesture, which is what tells a
    /// trackpad apart from a wheel.
    ///
    /// Not the delta *type*: macOS reports a wheel mouse as pixels too — one
    /// notch arrives as a single ~100px event — so `Pixels` says nothing about
    /// the device. Phase does: only devices that can gesture ever report
    /// `Started`/`Ended`, and a wheel is `Moved` forever, on every platform.
    ///
    /// The gesture is held open on a timer rather than closed on `Ended`,
    /// because lifting the fingers is not the end of the stream — the momentum
    /// tail keeps delivering `Moved` events, larger than the gesture itself,
    /// and animating those would put a second layer of smoothing on scrolling
    /// the system is already smoothing.
    fn track_scroll_gesture(&mut self, phase: gpui::TouchPhase) -> bool {
        let now = std::time::Instant::now();
        let live = matches!(phase, gpui::TouchPhase::Started)
            || self.gesture_until.is_some_and(|until| now < until);
        self.gesture_until = live.then(|| now + SCROLL_GESTURE_IDLE);
        live
    }

    fn should_animate_scroll(&self, delta: f32, gesturing: bool, cx: &App) -> bool {
        if gesturing || !cx.global::<Config>().smooth_scroll {
            return false;
        }
        // Anything already in flight keeps accumulating, or a slow notch
        // arriving mid-animation would fight the frames still to come.
        self.scroll_anim.is_some() || delta.abs() >= SCROLL_ANIM_MIN_JUMP
    }

    /// Add `delta` to the in-flight animation, starting the frame loop if it is
    /// idle. Successive notches accumulate rather than restart, so spinning the
    /// wheel fast still lands exactly where the notches asked for.
    fn queue_scroll_anim(&mut self, delta: f32, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(anim) = self.scroll_anim.as_mut() {
            anim.remaining += delta;
            return;
        }
        self.scroll_anim = Some(ScrollAnim {
            remaining: delta,
            last: std::time::Instant::now(),
        });
        self.scroll_anim_epoch += 1;
        let epoch = self.scroll_anim_epoch;
        schedule_scroll_anim_frame(cx.weak_entity(), epoch, window);
        // Ask for a frame right away: the callback chain's first step then
        // fires on the next display refresh even on a backend that only draws
        // when the window is dirty, and the callback keeps it dirty from then
        // on. Without this, a wheel notch queued on an idle, unfocused pane
        // could sit dormant instead of spreading over frames.
        cx.notify();
    }

    /// Drop whatever is left to travel. Every other way the display offset moves
    /// — jumping to a prompt, dragging a selection past the edge, the keyboard
    /// and mouse-reporting paths — has to come through here first, or the
    /// animation would keep walking away from wherever it put us.
    fn cancel_scroll_anim(&mut self) {
        if self.scroll_anim.take().is_some() {
            self.scroll_anim_epoch += 1;
        }
    }

    /// Advance the in-flight animation by the ground it covered since the
    /// previous frame. Runs at frame time — right before the next frame is
    /// drawn — so every presented frame shows exactly one decay step and no
    /// step is ever skipped or doubled against the monitor's cadence. Returns
    /// whether the animation is still going.
    fn scroll_anim_frame(&mut self, epoch: u64, cx: &mut Context<Self>) -> bool {
        if epoch != self.scroll_anim_epoch {
            return false;
        }
        let Some(anim) = self.scroll_anim.as_mut() else {
            return false;
        };
        let now = std::time::Instant::now();
        let dt = now.duration_since(anim.last);
        anim.last = now;
        let (step, last) = scroll_anim_step(anim.remaining, dt);
        anim.remaining -= step;
        if last {
            self.scroll_anim = None;
        }
        // Hitting the top or the bottom of the scrollback consumes nothing; the
        // remaining distance has nowhere to go, so stop instead of decaying it
        // against the clamp for another 100ms.
        let moved = self.smooth_scroll(step, cx);
        if !moved {
            self.cancel_scroll_anim();
            return false;
        }
        !last
    }

    /// Apply `delta` lines right now. Returns whether anything actually moved.
    fn smooth_scroll(&mut self, delta: f32, cx: &mut Context<Self>) -> bool {
        let mut term = self.terminal.term.lock();
        let offset = term.grid().display_offset();
        let max = term.grid().history_size();
        let (jump, frac) = smooth_scroll_step(offset, self.scroll_frac, delta, max);
        if jump != 0 {
            term.scroll_display(Scroll::Delta(jump));
        }
        drop(term);
        if jump != 0 || frac != self.scroll_frac {
            self.scroll_frac = frac;
            cx.notify();
            return true;
        }
        false
    }

    /// Settle up with the scrollback bar for this frame: move the viewport
    /// where a drag asked for, then tell the bar where the grid ended up.
    ///
    /// Both halves belong here rather than in the handle, so the bar — which
    /// runs from a mouse handler, with no pane to call into — never reaches
    /// into the terminal behind the pane's back.
    fn sync_scrollbar(&mut self) {
        if let Some(target) = self.scroll_handle.take_pending() {
            // Whatever the wheel had in flight was heading somewhere else.
            self.cancel_scroll_anim();
            let mut term = self.terminal.term.lock();
            let delta = target as i32 - term.grid().display_offset() as i32;
            if delta != 0 {
                term.scroll_display(Scroll::Delta(delta));
            }
            drop(term);
            // A sub-line remainder left over from a smooth wheel scroll would
            // paint the grid shifted off the row the thumb just picked.
            self.scroll_frac = 0.;
        }
        // Not worth a wait: the scrollbar is a picture of where the grid is,
        // and a frame that cannot have the lock keeps the picture it drew last
        // time rather than parking the whole window to refresh a thumb.
        let Some(term) = self.terminal.term.try_lock_unfair() else {
            return;
        };
        let grid = GridScroll {
            history: term.grid().history_size(),
            display_offset: term.grid().display_offset(),
            screen_lines: term.screen_lines(),
            line_height: self.line_height.as_f32(),
        };
        drop(term);
        self.scroll_handle.sync(grid);
    }

    /// Re-read the two things the frame itself declares — the terminal mode its
    /// keymap context is built from, and whether there is a selection to draw.
    ///
    /// One `try_lock` at the top of the frame, not one per reader: every
    /// caller inside `render` would otherwise take the lock separately, and
    /// each of those is another chance to sit behind the pane's reader with the
    /// whole window's frame in hand. Failing to get it leaves the previous
    /// frame's answers in place, which is the same bargain the grid makes in
    /// [`TerminalElement::build_grid`].
    fn sync_frame_facts(&mut self) {
        let Some(term) = self.terminal.term.try_lock_unfair() else {
            return;
        };
        self.frame_alt_screen = term.mode().contains(TermMode::ALT_SCREEN);
        self.frame_has_selection = term.selection.is_some();
    }

    /// The scrollback bar, laid down the right edge of the grid.
    ///
    /// The track is inset to the rows themselves — [`GRID_PAD_Y`] is padding
    /// the grid never scrolls through, and counting it would leave the thumb
    /// short of the ends by that much.
    fn render_scrollbar(&self) -> impl IntoElement + use<> {
        div()
            .absolute()
            .top(px(GRID_PAD_Y))
            .left_0()
            .right_0()
            .h(self.line_height * self.terminal.size().rows as f32)
            // No `scrollbar_show` override: the bar takes `cx.theme()`'s, which
            // `apply_theme` pins to `Scrolling` for every list in the app. A
            // pane disagreeing with the sidebar about when a scrollbar is worth
            // showing would be the odd one out.
            .child(
                Scrollbar::vertical(&self.scroll_handle)
                    .id("terminal-scrollbar")
                    .viewport_from_layout(),
            )
    }

    fn grid_line(
        term: &alacritty_terminal::Term<crate::terminal::remote::EventProxy>,
        row: usize,
    ) -> Option<Line> {
        let line = Line(row as i32 - term.grid().display_offset() as i32);
        (line >= term.topmost_line() && line <= term.bottommost_line()).then_some(line)
    }

    pub fn open_link_at(
        &mut self,
        col: usize,
        row: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !cx.global::<Config>().link_url {
            return false;
        }
        let include_loopback = self.can_forward_loopback(cx);
        match self.resolve_link_at(col, row, include_loopback, cx) {
            LinkAt::Found(LinkTarget::Url(url), ..) => self.open_url(&url, window, cx),
            LinkAt::None => return false,
        }
        true
    }

    fn open_url(&self, url: &str, window: &mut Window, cx: &mut Context<Self>) {
        match self.forwarded_loopback_url(url, cx) {
            LoopbackOpen::Forwarded(url) => cx.open_url(&url),
            LoopbackOpen::NotLoopback => cx.open_url(url),
            LoopbackOpen::ForwardFailed(reason) => {
                window.push_notification(reason, cx);
            }
        }
    }

    fn forwarded_loopback_url(&self, url: &str, cx: &mut Context<Self>) -> LoopbackOpen {
        let plan = self.loopback_plan(cx);
        if matches!(plan, LoopbackPlan::Direct) {
            return LoopbackOpen::NotLoopback;
        }
        let Some(loopback) = super::loopback::parse_loopback_url(url) else {
            return LoopbackOpen::NotLoopback;
        };

        let forwarded = match &plan {
            LoopbackPlan::ForwardOnWorkspace(_) => self
                .forward_route()
                .ensure_loopback(loopback.forward_host(), loopback.port),
            LoopbackPlan::Direct => unreachable!("handled above"),
        };
        match forwarded {
            Ok(port) => LoopbackOpen::Forwarded(loopback.forwarded_url(port)),
            Err(e) => {
                log::warn!("failed to forward loopback URL {url}: {e}");
                LoopbackOpen::ForwardFailed(t_fmt(
                    L10nKey::LoopbackForwardFailed,
                    &[
                        ("port", &loopback.port.to_string()),
                        ("error", &e.to_string()),
                    ],
                ))
            }
        }
    }

    /// The workspace SSH connection used by the Ports list and port watcher.
    pub(crate) fn forward_route(&self) -> crate::ui::app::ForwardRoute {
        crate::ui::app::ForwardRoute::new(self.workspace.clone())
    }

    fn loopback_plan(&self, cx: &gpui::App) -> LoopbackPlan {
        loopback_plan(
            cx.global::<Config>().ssh_loopback_forward,
            self.workspace.as_ref(),
        )
    }

    fn can_forward_loopback(&self, cx: &gpui::App) -> bool {
        !matches!(self.loopback_plan(cx), LoopbackPlan::Direct)
    }

    /// How a loopback port this pane is serving can be reached from here.
    ///
    /// The Ports list asks this about every listener it found, and it is a
    /// different question from "is this pane local": a remote pane's :3000 is
    /// perfectly reachable once a forward exists, and building that forward is
    /// something this app already knows how to do. Answering only "local or
    /// not" is what left the list showing a port it refused to open.
    pub(crate) fn port_route(&self, cx: &gpui::App) -> PortRoute {
        port_route_of(&self.loopback_plan(cx), self.host_id().is_local())
    }

    pub fn hover_link_at(
        &mut self,
        col: usize,
        row: usize,
        armed: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        // A mouse crossing a pane lands on the same cell many times over.
        // Nothing about the answer depends on where inside the cell the
        // pointer is, so the work is worth doing once.
        if self.last_hover_cell == Some((col, row)) && self.link_modifier_down == armed {
            return self.hovered_link.is_some();
        }
        self.last_hover_cell = Some((col, row));
        self.link_modifier_down = armed;
        if !cx.global::<Config>().link_url {
            self.clear_hovered_link(cx);
            return false;
        }
        // A full-screen application drew what is on the grid and is watching
        // the mouse itself, so pointing things out inside it is tty7 drawing
        // on somebody else's window. Holding the modifier says the user wants
        // tty7's reading of the screen anyway, and then it is theirs to have.
        if !armed && self.on_alt_screen() {
            if self.hovered_link.take().is_some() {
                cx.notify();
            }
            return false;
        }
        // Most of a screen is blanks, and reading one cell costs a fraction
        // of lifting a whole soft-wrapped logical line out of the grid.
        if self.cell_is_blank(col, row) {
            if self.hovered_link.take().is_some() {
                cx.notify();
            }
            return false;
        }
        let include_loopback = self.can_forward_loopback(cx);
        let next = self.link_span_at(col, row, armed, include_loopback, cx);
        if next != self.hovered_link {
            self.hovered_link = next;
            cx.notify();
        }
        self.hovered_link.is_some()
    }

    /// Whether the cell under the pointer holds anything a link could be made
    /// of.
    fn cell_is_blank(&self, col: usize, row: usize) -> bool {
        use alacritty_terminal::term::cell::Flags;

        let term = self.terminal.term.lock();
        let Some(line) = Self::grid_line(&term, row) else {
            return true;
        };
        if col >= term.columns() {
            return true;
        }
        let cell = &term.grid()[line][Column(col)];
        // The second column of a wide glyph is written as a space, and the
        // logical line hands a click there back to the character that owns it.
        // Reading it as empty would drop the underline on every other column
        // of a path spelled in CJK or emoji.
        if cell.flags.intersects(
            Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER | Flags::WIDE_CHAR,
        ) {
            return false;
        }
        cell.c.is_whitespace()
    }

    pub fn refresh_link_hover(&mut self, armed: bool, cx: &mut Context<Self>) -> bool {
        let Some((col, row)) = self.last_hover_cell else {
            self.link_modifier_down = armed;
            return false;
        };
        self.hover_link_at(col, row, armed, cx)
    }

    pub fn link_modifier_down(&self) -> bool {
        self.link_modifier_down
    }

    pub fn clear_hovered_link(&mut self, cx: &mut Context<Self>) {
        self.last_hover_cell = None;
        if self.hovered_link.take().is_some() {
            cx.notify();
        }
    }

    fn link_span_at(
        &mut self,
        col: usize,
        row: usize,
        armed: bool,
        include_loopback: bool,
        cx: &mut Context<Self>,
    ) -> Option<HoveredLink> {
        match self.resolve_link_at(col, row, include_loopback, cx) {
            LinkAt::Found(_, runs) => Some(HoveredLink { runs, armed }),
            LinkAt::None => None,
        }
    }

    fn resolve_link_at(
        &mut self,
        col: usize,
        row: usize,
        include_loopback: bool,
        _cx: &mut Context<Self>,
    ) -> LinkAt {
        let Some(line) = self.link_line_at(col, row) else {
            return LinkAt::None;
        };
        let (text, points, click_idx) = match line {
            GridLink::Hyperlink(uri, runs) => {
                return LinkAt::Found(LinkTarget::Url(uri), runs);
            }
            GridLink::Text(text, points, click_idx) => (text, points, click_idx),
        };
        let link = super::search::url_span_at(&text, click_idx).or_else(|| {
            include_loopback
                .then(|| super::loopback::loopback_url_span_at(&text, click_idx))
                .flatten()
        });
        match link {
            Some((start, end, url)) => {
                let term = self.terminal.term.lock();
                let runs = super::smart_select::row_runs(&term, &points[start..=end]);
                LinkAt::Found(LinkTarget::Url(url), runs)
            }
            None => LinkAt::None,
        }
    }
    fn link_line_at(&self, col: usize, row: usize) -> Option<GridLink> {
        let term = self.terminal.term.lock();
        let line = Self::grid_line(&term, row)?;
        if col >= term.columns() {
            return None;
        }
        let click = Point::new(line, Column(col));

        if let Some(hl) = term.grid()[line][Column(col)].hyperlink() {
            let uri = hl.uri().to_string();
            if let Some((start, end)) = super::smart_select::hyperlink_run(&term, click) {
                let runs = super::smart_select::grid_runs(start, end, term.columns());
                return Some(GridLink::Hyperlink(uri, runs));
            }
        }

        let (text, points, click_idx) = super::smart_select::logical_line_at(&term, click, true)?;
        Some(GridLink::Text(text, points, click_idx))
    }
}

impl Focusable for TerminalView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_frame_facts();
        self.sync_scrollbar();
        self.sync_composer(window, cx);
        let entity = cx.entity();
        let search_bar = self
            .search
            .as_ref()
            .map(|s| self.render_search_bar(s, window, cx));

        let (composer_docked, composer_over) = match self.render_composer(window, cx) {
            Some((el, true)) => (Some(el), None),
            Some((el, false)) => (None, Some(el)),
            None => (None, None),
        };

        let menu_focus = self.focus_handle.clone();
        let has_selection = self.any_selection();
        let menu_view = cx.entity();

        let surface = div()
            .id("terminal-surface")
            // The surface, not the grid inside it, is what carries the role:
            // a11y focus is only ever reported for a `div` that tracks a focus
            // handle *and* has a node of its own, so a terminal with no role
            // here is a window whose focused element is the window.
            .role(gpui::Role::MultilineTextInput)
            .track_focus(&self.focus_handle)
            .key_context(self.key_context(cx))
            .size_full()
            .relative()
            // A column so the composer docks under the grid and takes its rows
            // from it: the grid's laid-out height is what sizes the pty.
            .flex()
            .flex_col()
            .overflow_hidden()
            .px(px(GRID_PAD_X))
            .py(px(GRID_PAD_Y))
            .text_color(cx.theme().foreground)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_scroll(cx.listener(Self::on_scroll))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _ev: &MouseDownEvent, window, cx| {
                    if window.default_prevented() {
                        return;
                    }
                    window.focus(&this.focus_handle, cx);
                }),
            )
            // Latch the context-menu verdict for this click. gpui-component's
            // `ContextMenu` element owns the right mouse-down that opens the
            // popup and hands the builder no event to inspect, so the modifiers
            // have to be recorded here. That element wraps this one, so its
            // listener actually fires *before* this one — harmless, because it
            // only builds the menu from a `window.defer` callback that runs
            // once the whole mouse dispatch has unwound.
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                    this.context_menu_allowed =
                        should_show_context_menu(this.mouse_mode(), ev.modifiers.shift);
                    if this.context_menu_allowed
                        && cx.global::<Config>().mouse_right_click == MouseRightClick::CopyPaste
                    {
                        window.focus(&this.focus_handle, cx);
                        let has_selection = matches!(
                            this.terminal.term.lock().selection.as_ref(),
                            Some(selection) if !selection.is_empty()
                        );
                        if has_selection {
                            this.copy_contextual(true, false, cx);
                        } else {
                            this.paste_from_clipboard(cx);
                        }
                        cx.stop_propagation();
                    }
                }),
            )
            .drag_over::<ExternalPaths>(|s, _, _, cx| s.bg(cx.theme().drag_border.opacity(0.12)))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                window.focus(&this.focus_handle, cx);
                this.drop_files(paths, cx);
            }))
            .on_action(cx.listener(|this, _: &CopyText, _w, cx| {
                this.copy_contextual(false, false, cx);
            }))
            .on_action(cx.listener(|this, _: &CopyRaw, _w, cx| {
                // Nothing selected: let the chord reach the key handler.
                if !this.copy_contextual(false, true, cx) {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &PasteText, _w, cx| this.paste_from_clipboard(cx)))
            .on_action(cx.listener(|this, _: &AlternatePaste, _w, cx| this.alternate_paste(cx)))
            .on_action(cx.listener(|this, _: &SelectAll, _w, cx| this.select_all_contextual(cx)))
            .on_action(
                cx.listener(|this, _: &FindInTerminal, window, cx| this.open_search(window, cx)),
            )
            // Off macOS these two live on F3 and Shift+F3, which is also where
            // PSReadLine keeps CharacterSearch and readline users put their
            // own widgets. With no find bar open there is no next match to
            // step to, so the keystroke is given back — otherwise the action swallows the key and
            // the shell never sees it (#834).
            .on_action(cx.listener(|this, _: &FindNext, _w, cx| {
                if this.search.is_none() {
                    cx.propagate();
                    return;
                }
                this.step_match(Direction::Right, cx);
            }))
            .on_action(cx.listener(|this, _: &FindPrevious, _w, cx| {
                if this.search.is_none() {
                    cx.propagate();
                    return;
                }
                this.step_match(Direction::Left, cx);
            }))
            .on_action(cx.listener(|this, _: &ClearScrollback, _w, cx| this.clear_scrollback(cx)))
            .on_action(cx.listener(|this, _: &ToggleComposer, window, cx| {
                this.toggle_composer(window, cx);
            }))
            .on_action(cx.listener(|this, _: &SendTab, _w, cx| {
                this.send_to_pty(&this.tab_bytes(false), cx);
            }))
            .on_action(cx.listener(|this, _: &SendBackTab, _w, cx| {
                this.send_to_pty(&this.tab_bytes(true), cx);
            }))
            .child(TerminalElement::new(entity))
            .children(composer_docked)
            .child(self.render_scrollbar())
            .children(search_bar)
            .children(composer_over);

        if cx.global::<Config>().mouse_right_click == MouseRightClick::CopyPaste {
            return surface.into_any_element();
        }

        surface
            .context_menu(move |menu, _window, cx| {
                // Suppressing the popup means handing back an item-less menu:
                // gpui-component's `ContextMenu` element skips rendering the
                // anchored overlay entirely when the built menu `is_empty()`,
                // and its right mouse-down listener is registered after ours
                // (it wraps this element), so we cannot out-order it or veto it
                // any earlier. See `should_show_context_menu` for the rule.
                if !menu_view.read(cx).context_menu_allowed {
                    return menu;
                }
                let menu = menu
                    .min_w(px(240.))
                    .action_context(menu_focus.clone())
                    .menu_element_with_disabled(
                        Box::new(CopyText),
                        !has_selection,
                        menu_row_with_hint(t(L10nKey::AppMenuCopy), mac_only("secondary-c")),
                    )
                    .menu_element(
                        Box::new(PasteText),
                        menu_row_with_hint(t(L10nKey::AppMenuPaste), mac_only("secondary-v")),
                    )
                    .menu_element(
                        Box::new(SelectAll),
                        menu_row_with_hint(t(L10nKey::AppMenuSelectAll), mac_only("secondary-a")),
                    )
                    .separator()
                    .menu(t(L10nKey::AppMenuFind), Box::new(FindInTerminal))
                    // Inside the terminal, what gets cleared goes without
                    // saying; the menu bar keeps the full "Clear Scrollback".
                    .menu(t(L10nKey::TerminalContextClear), Box::new(ClearScrollback));

                menu.separator()
                    .menu(t(L10nKey::AppMenuSplitRight), Box::new(SplitRight))
                    .menu(t(L10nKey::AppMenuSplitDown), Box::new(SplitDown))
                    .menu(t(L10nKey::AppMenuZoomPane), Box::new(ToggleMaximizePane))
                    .separator()
                    .menu(t(L10nKey::AppMenuNewTab), Box::new(NewTab))
                    .menu(t(L10nKey::AppMenuClosePaneTab), Box::new(CloseActiveTab))
            })
            .into_any_element()
    }
}

fn menu_row_with_hint(
    label: &'static str,
    key: Option<&'static str>,
) -> impl Fn(&mut Window, &mut App) -> gpui::AnyElement {
    move |_window, cx| {
        let hint = key.map(|k| {
            Kbd::new(
                gpui::Keystroke::parse_with_os(k, cx.platform_info().os)
                    .expect("valid static keystroke"),
            )
            .p_0()
            .flex_nowrap()
            .border_0()
            .bg(gpui::transparent_white())
        });
        h_flex()
            .w_full()
            .gap_3()
            .items_center()
            .justify_between()
            .child(label)
            .children(hint)
            .into_any_element()
    }
}

#[cfg(target_os = "macos")]
fn mac_only(key: &'static str) -> Option<&'static str> {
    Some(key)
}
#[cfg(not(target_os = "macos"))]
fn mac_only(_key: &'static str) -> Option<&'static str> {
    None
}

#[derive(Debug, PartialEq)]
enum WheelRoute {
    Report { base: u8 },
    Arrows { seq: &'static [u8] },
    Scrollback,
}

fn wheel_route(mode: TermMode, shift: bool, up: bool) -> WheelRoute {
    if !shift && mode.intersects(TermMode::MOUSE_MODE) {
        return WheelRoute::Report {
            base: if up { 64 } else { 65 },
        };
    }
    if !shift && mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL) {
        let seq: &'static [u8] = match (up, mode.contains(TermMode::APP_CURSOR)) {
            (true, true) => b"\x1bOA",
            (true, false) => b"\x1b[A",
            (false, true) => b"\x1bOB",
            (false, false) => b"\x1b[B",
        };
        return WheelRoute::Arrows { seq };
    }
    WheelRoute::Scrollback
}

/// Whether a right-click belongs to tty7's own context menu rather than to the
/// terminal application.
///
/// A TUI that has turned mouse reporting on (vim with `set mouse=a`, lazygit,
/// tmux, …) draws its own right-button menus, so popping the host menu on top
/// of the application's is a double delivery of one click — #251. While
/// reporting is active the unmodified click is the application's alone; Shift
/// is the escape hatch that reaches tty7, matching how Shift already overrides
/// mouse reporting for selection (`register_mouse_handlers`) and for the wheel
/// (`wheel_route`).
///
/// This is the exact complement of the "forward the press to the app" branch in
/// `TerminalElement::register_mouse_handlers`, which is why both call it: one
/// click must never feed both consumers.
pub(super) fn should_show_context_menu(mouse_mode: bool, shift: bool) -> bool {
    !mouse_mode || shift
}

fn encode_mouse(
    sgr: bool,
    base: u8,
    mods: &Modifiers,
    col: usize,
    row: usize,
    pressed: bool,
) -> Option<Vec<u8>> {
    let mut mod_bits = 0u8;
    if mods.shift {
        mod_bits += 4;
    }
    if mods.alt {
        mod_bits += 8;
    }
    if mods.control {
        mod_bits += 16;
    }

    if sgr {
        let c = if pressed { 'M' } else { 'm' };
        let msg = format!("\x1b[<{};{};{}{}", base + mod_bits, col + 1, row + 1, c);
        Some(msg.into_bytes())
    } else {
        if col >= 223 || row >= 223 {
            return None;
        }
        let code = if pressed {
            base + mod_bits
        } else {
            3 + mod_bits
        };
        Some(vec![
            0x1b,
            b'[',
            b'M',
            32 + code,
            (32 + 1 + col) as u8,
            (32 + 1 + row) as u8,
        ])
    }
}

fn focus_report_bytes(mode: TermMode, focused: bool) -> Option<&'static [u8]> {
    if !mode.contains(TermMode::FOCUS_IN_OUT) {
        return None;
    }
    Some(if focused { b"\x1b[I" } else { b"\x1b[O" })
}

fn zoom_wheel(modifier: MouseZoomModifier, mods: &Modifiers) -> bool {
    if mods.number_of_modifiers() != 1 {
        return false;
    }
    match modifier {
        MouseZoomModifier::Platform => {
            if cfg!(target_os = "macos") {
                mods.platform
            } else {
                mods.control
            }
        }
        MouseZoomModifier::Ctrl => mods.control,
        MouseZoomModifier::Alt => mods.alt,
        MouseZoomModifier::None => false,
    }
}

/// How many font-size steps a zoom event is worth, and what is left over for
/// the next one.
///
/// A wheel detent is a discrete click of intent, so it is one step whatever the
/// platform says it covers — macOS calls a single notch five lines, and five
/// points of font per notch would be unusable. A trackpad has no detents and
/// spends a flick over dozens of events, so those accumulate and only pay out
/// once the fingers have travelled [`ZOOM_SCROLL_LINES`].
fn zoom_scroll_steps(lines: f32, debt: f32, gesturing: bool) -> (i32, f32) {
    if !gesturing {
        let step = if lines > 0. {
            1
        } else if lines < 0. {
            -1
        } else {
            0
        };
        return (step, 0.);
    }
    let total = debt + lines;
    let steps = (total / ZOOM_SCROLL_LINES).trunc();
    (steps as i32, total - steps * ZOOM_SCROLL_LINES)
}

fn smooth_scroll_step(offset: usize, frac: f32, delta: f32, max: usize) -> (i32, f32) {
    let pos = (offset as f32 + frac + delta).clamp(0., max as f32);
    let new_offset = pos.floor();
    (new_offset as i32 - offset as i32, pos - new_offset)
}

/// Advance the in-flight scroll animation once per presented frame.
///
/// Registered from [`TerminalView::queue_scroll_anim`]: gpui runs the callback
/// immediately before the next frame is drawn, and it re-registers itself as
/// long as the animation lives. Stepping at frame time instead of on a
/// free-running timer keeps the decay steps locked to the monitor's vblank
/// cadence — a 16 ms timer drifting against a 16.67 ms vblank makes some
/// presented frames show twice the movement of their neighbours and others
/// none, which reads as stutter. Frame-aligned stepping shows every frame
/// exactly the ground it covered. The weak handle and the epoch guard make the
/// chain die quietly when the pane is closed or the animation is cancelled.
fn schedule_scroll_anim_frame(view: WeakEntity<TerminalView>, epoch: u64, window: &mut Window) {
    window.on_next_frame(move |window, cx| {
        let Some(view) = view.upgrade() else {
            return;
        };
        if view.update(cx, |view, cx| view.scroll_anim_frame(epoch, cx)) {
            schedule_scroll_anim_frame(view.downgrade(), epoch, window);
        }
    });
}

/// How much of `remaining` to consume this frame, and whether this is the last
/// one. Decay is scaled by the real elapsed time so a dropped frame covers the
/// ground it missed instead of stretching the animation out.
fn scroll_anim_step(remaining: f32, dt: std::time::Duration) -> (f32, bool) {
    if remaining.abs() <= SCROLL_ANIM_MIN {
        return (remaining, true);
    }
    let frames = (dt.as_secs_f32() / SCROLL_ANIM_FRAME.as_secs_f32()).clamp(0.1, 8.);
    let consumed = 1. - (1. - SCROLL_ANIM_SMOOTH).powf(frames);
    let step = remaining * consumed;
    if (remaining - step).abs() <= SCROLL_ANIM_MIN {
        (remaining, true)
    } else {
        (step, false)
    }
}

fn drag_scroll_step(overshoot: f32) -> i32 {
    let lines = overshoot.abs().ceil().clamp(1., 8.) as i32;
    if overshoot < 0. { -lines } else { lines }
}

#[cfg(test)]
mod tests {

    /// What the label ladder asks a pane: are you showing a name of your own,
    /// or still standing under the app's? (#740)
    #[test]
    fn a_pane_states_a_title_whenever_it_is_not_the_placeholder() {
        use super::stated_title;

        // Nothing has spoken — this is the pane a directory stands in for.
        assert_eq!(stated_title("tty7"), None);
        assert_eq!(stated_title("  tty7  "), None);
        assert_eq!(stated_title("   "), None);

        // A title from the program running in it.
        assert_eq!(stated_title("vim — main.rs"), Some("vim — main.rs"));
        assert_eq!(stated_title(" user@host:~/repo "), Some("user@host:~/repo"));
        // A default tty7 chose for the pane itself is a name, not the absence
        // of one: an SSH pane answers to its host (#438) and a workspace pane
        // to its workspace, and neither gives way to a directory.
        assert_eq!(stated_title("prod-web"), Some("prod-web"));
        // So does the state a finished pane is left showing.
        assert_eq!(
            stated_title("tty7 — process exited"),
            Some("tty7 — process exited")
        );
    }

    use super::{
        LoopbackPlan, PortRoute, WheelRoute, clipboard_paths, compose_notification_title,
        cwd_is_on_host, loopback_plan,
    };
    use super::{SCROLL_ANIM_FRAME, scroll_anim_step};
    use super::{
        TitleSettle, files_cwd, settle_title, stages_clipboard_image, wsl_share_distro,
        wsl_share_path,
    };
    use super::{
        drag_scroll_step, encode_mouse, fallback_chain, focus_report_bytes, paste_bytes,
        should_show_context_menu, smooth_scroll_step, trim_trailing_spaces, wheel_route,
    };
    use alacritty_terminal::term::TermMode;
    use gpui::{ClipboardEntry, ClipboardItem, ExternalPaths, Modifiers};
    use std::path::PathBuf;

    use crate::core::session::{RemoteTarget, WorkspaceId};
    use crate::terminal::PaneWorkspace;
    use tty7_client::v1::RemoteKind;

    #[test]
    fn a_title_the_tab_already_shows_drops_the_one_that_was_waiting() {
        // The revert is what cancels a flash: the pane is told the title it is
        // already displaying, and the queued command name goes away with it.
        assert_eq!(
            settle_title("~/dev", true, "~/dev"),
            TitleSettle::Revert,
            "a revert cancels the pending title rather than queueing behind it"
        );
        assert_eq!(
            settle_title("~/dev", false, "~/dev"),
            TitleSettle::Revert,
            "and asks for no wait when there was nothing pending either"
        );
        // A second title while one is already waiting rides the wait in
        // flight; restarting it is what would let a title that keeps changing
        // put the tab's next update off forever.
        assert_eq!(settle_title("~/dev", true, "wget 40%"), TitleSettle::Queue);
        assert_eq!(
            settle_title("~/dev", false, "wget 1%"),
            TitleSettle::QueueAndWait
        );
    }

    #[test]
    fn a_spinner_frame_that_only_changes_the_status_mark_asks_for_no_repaint() {
        // An agent rewrites its title every few hundred milliseconds while it
        // works, and the tab never draws the mark, so none of these may wait
        // and repaint the whole window for the same label.
        assert_eq!(
            settle_title(
                "\u{25D0} fixing the switcher",
                false,
                "\u{25D1} fixing the switcher"
            ),
            TitleSettle::Revert
        );
        assert_eq!(
            settle_title(
                "\u{25D0} fixing the switcher",
                true,
                "\u{2733} fixing the switcher"
            ),
            TitleSettle::Revert,
            "and a frame that lands while another title waits drops it, as a revert does"
        );
        assert_eq!(
            settle_title(
                "\u{25D0} fixing the switcher",
                false,
                "\u{25D1} fixing the parser"
            ),
            TitleSettle::QueueAndWait,
            "a different title still lands"
        );
    }

    #[test]
    fn a_notification_title_keeps_at_most_two_segments() {
        let ws = || Some("tty7".to_string());
        assert_eq!(
            compose_notification_title(None, Some("build-box".into()), ws()),
            "build-box · tty7"
        );
        // An agent takes the machine's place rather than adding a third part.
        assert_eq!(
            compose_notification_title(Some("Claude".into()), Some("build-box".into()), ws()),
            "Claude · tty7"
        );
        // A local pane has no machine label; a nameless workspace has no name.
        assert_eq!(compose_notification_title(None, None, ws()), "tty7");
        assert_eq!(
            compose_notification_title(Some("Claude".into()), None, None),
            "Claude"
        );
        assert_eq!(compose_notification_title(None, None, None), "tty7");
    }

    fn ws(target: RemoteTarget, with_spec: bool) -> PaneWorkspace {
        PaneWorkspace {
            workspace: WorkspaceId::new_v4(),
            target,
            spec: with_spec.then(|| {
                Box::new(
                    serde_json::from_str(
                        r#"{"host":"dev.box","port":22,"user":"me","auth_mode":"auto"}"#,
                    )
                    .unwrap(),
                )
            }),
            label: None,
        }
    }

    #[test]
    fn local_pane_opens_localhost_directly() {
        assert_eq!(loopback_plan(true, None), LoopbackPlan::Direct);
    }

    #[test]
    fn remote_workspace_pane_forwards_on_the_workspace() {
        let w = ws(RemoteTarget::direct("me", "dev.box", 22), true);
        assert_eq!(
            loopback_plan(true, Some(&w)),
            LoopbackPlan::ForwardOnWorkspace(Box::new(w.clone())),
            "no  but still forwarded"
        );
        assert_eq!(
            loopback_plan(true, Some(&w)),
            LoopbackPlan::ForwardOnWorkspace(Box::new(w))
        );
    }

    /// What the Ports list asks about every listener it found. The middle
    /// case is the one that matters: a remote pane's port is not unreachable,
    /// it is one forward away.
    #[test]
    fn a_remote_port_is_a_forward_away_rather_than_out_of_reach() {
        use super::port_route_of;
        assert_eq!(
            port_route_of(
                &LoopbackPlan::ForwardOnWorkspace(Box::new(ws(
                    RemoteTarget::direct("me", "dev.box", 22),
                    true
                ))),
                false
            ),
            PortRoute::Forward
        );

        assert_eq!(
            port_route_of(&LoopbackPlan::Direct, true),
            PortRoute::Direct,
            "this machine's ports open with no help"
        );
        assert_eq!(
            port_route_of(&LoopbackPlan::Direct, false),
            PortRoute::Blocked,
            "another machine's port with forwarding turned off is not ours to \
             open — opening it here would reach some unrelated local service"
        );
    }

    #[test]
    fn workspace_without_a_spec_does_not_forward() {
        let w = ws(RemoteTarget::direct("me", "dev.box", 22), false);
        assert_eq!(loopback_plan(true, Some(&w)), LoopbackPlan::Direct);
    }

    /// The SSH user a paste would be uploaded for, or `None` when the pane
    /// keeps the local-path behavior.
    fn remote_paste_user<'a>(
        workspace: Option<&'a crate::terminal::PaneWorkspace>,
    ) -> Option<&'a str> {
        workspace
            .and_then(|workspace| workspace.spec.as_deref())
            .map(|spec| spec.user.as_str())
    }

    #[test]
    fn local_pane_pastes_the_local_image_path() {
        assert_eq!(remote_paste_user(None), None);
    }

    #[test]
    fn ssh_workspace_panes_upload_images_for_the_ssh_user() {
        let w = ws(RemoteTarget::direct("me", "dev.box", 22), true);
        assert_eq!(remote_paste_user(Some(&w)), Some("me"));
    }

    fn wsl_context(distro: &str) -> tty7_client::v1::RemoteSession {
        tty7_client::v1::RemoteSession {
            kind: Some(RemoteKind::Wsl as i32),
            argv: Vec::new(),
            target: Some(distro.to_string()),
        }
    }

    #[test]
    fn a_wsl_exe_pane_on_this_machine_completes_over_its_own_share() {
        assert_eq!(
            wsl_share_distro(Some(&wsl_context("Ubuntu-24.04")), true),
            Some("Ubuntu-24.04".to_string())
        );
    }

    /// The same pane on a remote machine reaches that machine's distro, which
    /// no share here can list.
    #[test]
    fn a_remote_hosts_wsl_exe_pane_leaves_tab_to_the_shell() {
        assert_eq!(
            wsl_share_distro(Some(&wsl_context("Ubuntu-24.04")), false),
            None
        );
    }

    #[test]
    fn panes_with_no_distro_of_their_own_have_no_share() {
        assert_eq!(wsl_share_distro(None, false), None);
        assert_eq!(wsl_share_distro(None, true), None);
    }

    #[test]
    fn a_remote_pane_stages_its_clipboard_image_on_every_platform() {
        // The SYN path leans on the agent sharing a clipboard with the pane,
        // which a remote agent never does — it reads the clipboard of the host
        // it runs on, and this machine's screenshot is not in it.
        assert!(
            stages_clipboard_image(true),
            "a remote agent cannot see this machine's clipboard"
        );
        // Locally the platform decides: macOS hands the agent the clipboard
        // itself, which is higher fidelity than a staged file.
        assert_eq!(
            stages_clipboard_image(false),
            cfg!(not(target_os = "macos"))
        );
    }

    #[test]
    fn remote_clipboard_images_must_match_their_declared_mime() {
        let pixel = image::RgbaImage::from_pixel(1, 1, image::Rgba([4, 5, 6, 255]));
        let mut png = Vec::new();
        image::DynamicImage::ImageRgba8(pixel)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();

        let valid = tty7_client::v1::ClipboardWrite {
            mime: Some("image/png".into()),
            data: png.clone(),
            id: None,
        };
        assert!(super::validate_remote_clipboard_image(valid).is_ok());

        let mismatched = tty7_client::v1::ClipboardWrite {
            mime: Some("image/jpeg".into()),
            data: png,
            id: None,
        };
        assert!(super::validate_remote_clipboard_image(mismatched).is_err());
    }

    #[test]
    fn a_wsl_cwd_gets_a_windows_spelling() {
        let share = |posix: &str| wsl_share_path("Ubuntu-24.04", posix);

        // A distro-native path goes through the share.
        assert_eq!(
            share("/home/me/repo"),
            Some(PathBuf::from(r"\\wsl$\Ubuntu-24.04\home\me\repo"))
        );
        assert_eq!(share("/"), Some(PathBuf::from(r"\\wsl$\Ubuntu-24.04\")));

        // The automount stays on the share too: a drive-spelled cwd would
        // send an absolute word (`ls /etc<Tab>`) to `C:\etc` instead of the
        // distro's /etc, because a rooted word completes against its cwd's
        // path prefix.
        assert_eq!(
            share("/mnt/c/Users/me"),
            Some(PathBuf::from(r"\\wsl$\Ubuntu-24.04\mnt\c\Users\me"))
        );

        // No absolute POSIX path, no translation — and a distro name that
        // could break out of the share is refused outright.
        assert_eq!(share("relative/path"), None);
        assert_eq!(wsl_share_path("", "/home/me"), None);
        assert_eq!(wsl_share_path(r"evil\distro", "/home/me"), None);
        assert_eq!(wsl_share_path("evil/distro", "/home/me"), None);
    }

    /// #896: the Files panel handed a WSL pane's `/home/me` to the local
    /// `read_dir`, which on Windows is `C:\home\me`. The share is the only
    /// spelling this machine can list — and drops into the tree land there too.
    #[test]
    fn a_wsl_panes_files_root_goes_through_its_distros_share() {
        assert_eq!(
            files_cwd(None, Some("Ubuntu"), Some(PathBuf::from("/home/me/repo"))),
            Some(PathBuf::from(r"\\wsl$\Ubuntu\home\me\repo"))
        );
        assert_eq!(
            files_cwd(None, Some("Ubuntu"), Some(PathBuf::from("/mnt/c/Users/me"))),
            Some(PathBuf::from(r"\\wsl$\Ubuntu\mnt\c\Users\me"))
        );
    }

    /// A cwd the host resolves itself — a local shell, a workspace pane on its
    /// own server — is never rewritten.
    #[test]
    fn a_cwd_on_the_panes_own_host_roots_the_tree_as_is() {
        let native = Some(PathBuf::from("/home/me/repo"));
        assert_eq!(files_cwd(native.clone(), None, None), native);
        assert_eq!(
            files_cwd(
                native.clone(),
                Some("Ubuntu"),
                Some(PathBuf::from("/elsewhere"))
            ),
            native
        );
    }

    /// wsl.exe's own cwd on the Windows side is already a local path.
    #[test]
    fn a_wsl_pane_with_a_windows_cwd_keeps_it() {
        assert_eq!(
            files_cwd(None, Some("Ubuntu"), Some(PathBuf::from(r"C:\Users\me"))),
            Some(PathBuf::from(r"C:\Users\me"))
        );
    }

    /// No host spelling and no local distro — a shell ssh'd onward, or a WSL
    /// pane whose distro could not be named — roots nothing rather than a
    /// path the tree could only fail to read.
    #[test]
    fn a_cwd_no_host_can_read_roots_nothing() {
        assert_eq!(files_cwd(None, None, Some(PathBuf::from("/home/me"))), None);
        assert_eq!(
            files_cwd(None, Some(""), Some(PathBuf::from("/home/me"))),
            None
        );
        assert_eq!(files_cwd(None, Some("Ubuntu"), None), None);
    }

    #[test]
    fn the_pasted_image_name_stands_alone_as_a_remote_path_component() {
        use gpui::{Image, ImageFormat};
        use tty7_common::path_spelling::safe_local_name;

        let pixel = image::RgbaImage::from_pixel(1, 1, image::Rgba([4, 5, 6, 255]));
        let mut png = Vec::new();
        image::DynamicImage::ImageRgba8(pixel)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let path = super::write_clipboard_image(&Image::from_bytes(ImageFormat::Png, png)).unwrap();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(safe_local_name(&name), "{name} must not traverse or nest");
    }

    #[test]
    fn the_off_switch_disables_every_route() {
        let w = ws(RemoteTarget::direct("me", "dev.box", 22), true);
        assert_eq!(loopback_plan(false, Some(&w)), LoopbackPlan::Direct);
        assert_eq!(loopback_plan(false, None), LoopbackPlan::Direct);
    }

    #[test]
    fn clipboard_image_transcodes_bmp_to_png_and_passes_png_through() {
        use gpui::{Image, ImageFormat};

        let pixel = image::RgbaImage::from_pixel(1, 1, image::Rgba([1, 2, 3, 255]));
        let mut bmp = Vec::new();
        image::DynamicImage::ImageRgba8(pixel)
            .write_to(&mut std::io::Cursor::new(&mut bmp), image::ImageFormat::Bmp)
            .unwrap();
        let path = super::write_clipboard_image(&Image::from_bytes(ImageFormat::Bmp, bmp)).unwrap();
        assert_eq!(path.extension().unwrap(), "png");
        assert_eq!(&std::fs::read(&path).unwrap()[..8], b"\x89PNG\r\n\x1a\n");

        let png = std::fs::read(&path).unwrap();
        let out = super::write_clipboard_image(&Image::from_bytes(ImageFormat::Png, png.clone()))
            .unwrap();
        assert_eq!(out.extension().unwrap(), "png");
        assert_eq!(std::fs::read(&out).unwrap(), png);
    }

    /// A macOS screenshot reaches the pasteboard as TIFF, which agent vision
    /// rejects the same way it rejects a Windows BMP. The transcode depends on
    /// `image`'s TIFF decoder being compiled in — without it this fails at
    /// runtime by quietly staging nothing, which reads as "paste did nothing".
    #[test]
    fn a_macos_tiff_screenshot_is_staged_as_png() {
        use gpui::{Image, ImageFormat};

        let pixel = image::RgbaImage::from_pixel(1, 1, image::Rgba([4, 5, 6, 255]));
        let mut tiff = Vec::new();
        image::DynamicImage::ImageRgba8(pixel)
            .write_to(
                &mut std::io::Cursor::new(&mut tiff),
                image::ImageFormat::Tiff,
            )
            .unwrap();
        let path =
            super::write_clipboard_image(&Image::from_bytes(ImageFormat::Tiff, tiff)).unwrap();
        assert_eq!(path.extension().unwrap(), "png");
        assert_eq!(&std::fs::read(&path).unwrap()[..8], b"\x89PNG\r\n\x1a\n");
    }

    #[test]
    fn fallback_chain_pins_bundled_hack_last() {
        let configured = vec!["Menlo".to_string(), "Apple Color Emoji".to_string()];

        let chain = fallback_chain("JetBrains Mono", &configured);
        assert_eq!(chain[..2], ["Menlo", "Apple Color Emoji"]);
        assert_eq!(chain.last().unwrap(), "Hack");

        let chain = fallback_chain("Hack", &configured);
        assert_eq!(chain[..2], ["Menlo", "Apple Color Emoji"]);
        assert!(!chain.iter().any(|f| f == "Hack"));

        let with_hack = vec!["Hack".to_string(), "Menlo".to_string()];
        let chain = fallback_chain("SF Mono", &with_hack);
        assert_eq!(chain[..2], ["Hack", "Menlo"]);

        assert_eq!(
            fallback_chain("Hack Nerd Font", &[]).last().unwrap(),
            "Hack",
            "a Hack-prefixed family name must not suppress the bundled anchor"
        );
    }

    #[test]
    fn apply_fallback_chain_reaches_every_face_a_view_has() {
        // Bold and italic are the ones at risk: they hold a copy taken off the
        // regular face when `alt_font` built them, so a rebuild that wrote only
        // the regular face would strand them on the chain it replaced.
        let mut font = gpui::font("Hack");
        let mut bold = Some(gpui::font("Hack Bold"));
        let mut italic = Some(gpui::font("Hack Italic"));

        super::apply_fallback_chain(vec!["Menlo".to_string()], &mut font, &mut bold, &mut italic);

        for face in [&font, bold.as_ref().unwrap(), italic.as_ref().unwrap()] {
            assert_eq!(face.fallbacks.as_ref().unwrap().fallback_list(), ["Menlo"]);
        }

        // Neither is configured by default, and a view carries `None` for one
        // it was never given.
        let (mut none_bold, mut none_italic) = (None, None);
        super::apply_fallback_chain(
            vec!["Menlo".to_string()],
            &mut font,
            &mut none_bold,
            &mut none_italic,
        );
        assert_eq!(font.fallbacks.unwrap().fallback_list(), ["Menlo"]);
    }

    #[test]
    fn fallback_chain_appends_platform_stock_faces() {
        let stock = crate::core::config::platform_last_resort_fallbacks();
        assert!(!stock.is_empty(), "every platform needs a CJK last resort");

        let legacy = vec![
            "Menlo".to_string(),
            "Hasklug Nerd Font Mono".to_string(),
            "Maple Mono NF CN".to_string(),
            "Apple Color Emoji".to_string(),
        ];
        let chain = fallback_chain("Hack", &legacy);
        for name in stock {
            assert!(
                chain.iter().any(|f| f == name),
                "{name} missing from repaired chain {chain:?}"
            );
        }

        assert_eq!(chain[..legacy.len()], legacy[..]);

        let explicit = vec![stock[0].to_string()];
        let chain = fallback_chain("Hack", &explicit);
        assert_eq!(
            chain.iter().filter(|f| *f == stock[0]).count(),
            1,
            "stock face duplicated in {chain:?}"
        );

        assert!(!fallback_chain(stock[0], &[]).iter().any(|f| f == stock[0]));
    }

    #[test]
    fn wheel_routes_by_negotiated_mode_with_reporting_first() {
        let mouse = TermMode::MOUSE_REPORT_CLICK;
        assert_eq!(
            wheel_route(mouse, false, true),
            WheelRoute::Report { base: 64 }
        );
        assert_eq!(
            wheel_route(mouse, false, false),
            WheelRoute::Report { base: 65 }
        );

        let alt = TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL;
        assert_eq!(
            wheel_route(alt, false, true),
            WheelRoute::Arrows { seq: b"\x1b[A" }
        );
        assert_eq!(
            wheel_route(alt, false, false),
            WheelRoute::Arrows { seq: b"\x1b[B" }
        );
        assert_eq!(
            wheel_route(alt | TermMode::APP_CURSOR, false, true),
            WheelRoute::Arrows { seq: b"\x1bOA" }
        );
        assert_eq!(
            wheel_route(alt | TermMode::APP_CURSOR, false, false),
            WheelRoute::Arrows { seq: b"\x1bOB" }
        );

        assert_eq!(
            wheel_route(mouse | alt, false, true),
            WheelRoute::Report { base: 64 }
        );

        assert_eq!(
            wheel_route(TermMode::empty(), false, true),
            WheelRoute::Scrollback
        );
    }

    #[test]
    fn wheel_ignores_alternate_scroll_outside_the_alt_screen() {
        assert_eq!(
            wheel_route(TermMode::ALTERNATE_SCROLL, false, true),
            WheelRoute::Scrollback
        );
    }

    #[test]
    fn shift_wheel_always_scrolls_the_local_scrollback() {
        let everything = TermMode::MOUSE_MOTION
            | TermMode::ALT_SCREEN
            | TermMode::ALTERNATE_SCROLL
            | TermMode::APP_CURSOR;
        assert_eq!(wheel_route(everything, true, true), WheelRoute::Scrollback);
        assert_eq!(wheel_route(everything, true, false), WheelRoute::Scrollback);
    }

    #[test]
    fn right_click_opens_the_host_menu_when_the_app_is_not_reporting_mouse() {
        assert!(should_show_context_menu(false, false));
        assert!(should_show_context_menu(false, true));
    }

    #[test]
    fn right_click_belongs_to_the_app_while_mouse_reporting_is_active() {
        assert!(
            !should_show_context_menu(true, false),
            "an unmodified right-click in mouse mode is the application's event, \
             so tty7 must not also pop its own menu over it"
        );
    }

    #[test]
    fn shift_right_click_stays_the_escape_hatch_in_mouse_mode() {
        assert!(
            should_show_context_menu(true, true),
            "Shift is the documented way to reach tty7's own menu inside a \
             mouse-reporting TUI"
        );
    }

    #[test]
    fn context_menu_and_mouse_report_never_fire_for_the_same_click() {
        // The render-time menu gate and the mouse-down forwarder in
        // `TerminalElement` read the same predicate from opposite sides, so
        // every (mouse_mode, shift) pair must land in exactly one of them.
        for mouse_mode in [false, true] {
            for shift in [false, true] {
                let menu = should_show_context_menu(mouse_mode, shift);
                let reported = mouse_mode && !shift;
                assert_ne!(
                    menu, reported,
                    "mouse_mode={mouse_mode} shift={shift} must route to exactly one consumer"
                );
            }
        }
    }

    #[test]
    fn sgr_mouse_reports_one_based_decimal_with_modifier_bits() {
        let plain = Modifiers::default();
        assert_eq!(
            encode_mouse(true, 0, &plain, 4, 8, true).unwrap(),
            b"\x1b[<0;5;9M".to_vec()
        );
        assert_eq!(
            encode_mouse(true, 2, &plain, 4, 8, false).unwrap(),
            b"\x1b[<2;5;9m".to_vec()
        );
        let all = Modifiers {
            shift: true,
            alt: true,
            control: true,
            ..Modifiers::default()
        };
        assert_eq!(
            encode_mouse(true, 0, &all, 0, 0, true).unwrap(),
            b"\x1b[<28;1;1M".to_vec()
        );
        assert_eq!(
            encode_mouse(true, 64, &plain, 10, 3, true).unwrap(),
            b"\x1b[<64;11;4M".to_vec()
        );
        assert_eq!(
            encode_mouse(true, 35, &plain, 1, 1, true).unwrap(),
            b"\x1b[<35;2;2M".to_vec()
        );
    }

    #[test]
    fn sgr_mouse_has_no_coordinate_cap() {
        let plain = Modifiers::default();
        assert_eq!(
            encode_mouse(true, 0, &plain, 500, 300, true).unwrap(),
            b"\x1b[<0;501;301M".to_vec()
        );
    }

    #[test]
    fn x10_mouse_packs_bytes_and_drops_button_on_release() {
        let plain = Modifiers::default();
        assert_eq!(
            encode_mouse(false, 0, &plain, 4, 8, true).unwrap(),
            vec![0x1b, b'[', b'M', 32, 32 + 1 + 4, 32 + 1 + 8]
        );
        assert_eq!(
            encode_mouse(false, 2, &plain, 4, 8, false).unwrap(),
            vec![0x1b, b'[', b'M', 32 + 3, 32 + 1 + 4, 32 + 1 + 8]
        );
        let ctrl = Modifiers {
            control: true,
            ..Modifiers::default()
        };
        assert_eq!(
            encode_mouse(false, 1, &ctrl, 0, 0, true).unwrap(),
            vec![0x1b, b'[', b'M', 32 + 1 + 16, 33, 33]
        );
    }

    #[test]
    fn x10_mouse_drops_out_of_range_coordinates_whole() {
        let plain = Modifiers::default();
        assert!(encode_mouse(false, 0, &plain, 223, 0, true).is_none());
        assert!(encode_mouse(false, 0, &plain, 0, 223, true).is_none());
        let last = encode_mouse(false, 0, &plain, 222, 222, true).unwrap();
        assert_eq!(&last[4..], &[255, 255]);
    }

    #[test]
    fn focus_reports_only_when_the_app_opted_in() {
        assert_eq!(focus_report_bytes(TermMode::empty(), true), None);
        assert_eq!(focus_report_bytes(TermMode::empty(), false), None);
        let mode = TermMode::FOCUS_IN_OUT;
        assert_eq!(focus_report_bytes(mode, true), Some(b"\x1b[I".as_slice()));
        assert_eq!(focus_report_bytes(mode, false), Some(b"\x1b[O".as_slice()));
        assert_eq!(focus_report_bytes(TermMode::MOUSE_MOTION, true), None);
    }

    #[test]
    fn smooth_scroll_step_accumulates_and_clamps() {
        assert_eq!(smooth_scroll_step(0, 0.0, 0.4, 100), (0, 0.4));
        let (jump, frac) = smooth_scroll_step(0, 0.4, 0.8, 100);
        assert_eq!(jump, 1);
        assert!((frac - 0.2).abs() < 1e-4);
        let (jump, frac) = smooth_scroll_step(5, 0.2, -0.5, 100);
        assert_eq!(jump, -1);
        assert!((frac - 0.7).abs() < 1e-4);
        assert_eq!(smooth_scroll_step(3, 0.5, -10.0, 100), (-3, 0.0));
        assert_eq!(smooth_scroll_step(98, 0.0, 7.3, 100), (2, 0.0));
        assert_eq!(smooth_scroll_step(0, 0.0, 2.5, 0), (0, 0.0));
    }

    #[test]
    fn scroll_anim_step_converges_and_lands() {
        let frame = SCROLL_ANIM_FRAME;
        // A notch is spread over frames instead of being applied whole.
        let (step, last) = scroll_anim_step(3.0, frame);
        assert!(!last);
        assert!(
            step > 0. && step < 3.0,
            "took {step} of 3 lines in one frame"
        );

        // And it converges: no notch is left hanging.
        let mut remaining = 3.0_f32;
        let mut frames = 0u32;
        loop {
            let (step, last) = scroll_anim_step(remaining, frame);
            remaining -= step;
            frames += 1;
            if last {
                break;
            }
            assert!(frames < 200, "still {remaining} lines short after {frames}");
        }
        assert!(remaining.abs() < 1e-4, "landed {remaining} lines off");
        // Slow enough to read as motion, fast enough not to feel like lag.
        let ms = frames * SCROLL_ANIM_FRAME.as_millis() as u32;
        assert!((60..=200).contains(&ms), "a 3-line notch took {ms}ms");
    }

    #[test]
    fn scroll_anim_step_covers_dropped_frames() {
        // A late tick has to make up the ground it missed, or a busy pane would
        // scroll slower than an idle one.
        let (one, _) = scroll_anim_step(10.0, SCROLL_ANIM_FRAME);
        let (four, _) = scroll_anim_step(10.0, SCROLL_ANIM_FRAME * 4);
        assert!(four > one * 2., "{four} should far outpace {one}");
        // But the catch-up is capped, so a tick after a long stall never
        // overshoots what was actually asked for.
        let (stalled, _) = scroll_anim_step(10.0, std::time::Duration::from_secs(5));
        assert!(
            stalled > four && stalled <= 10.0,
            "stalled tick took {stalled}"
        );
    }

    #[test]
    fn scroll_anim_step_lands_on_a_negligible_remainder() {
        let (step, last) = scroll_anim_step(-0.005, SCROLL_ANIM_FRAME);
        assert!(last);
        assert_eq!(step, -0.005);
    }

    #[test]
    fn drag_scroll_step_scales_with_overshoot_and_caps() {
        assert_eq!(drag_scroll_step(0.2), 1);
        assert_eq!(drag_scroll_step(-0.2), -1);
        assert_eq!(drag_scroll_step(3.5), 4);
        assert_eq!(drag_scroll_step(-3.5), -4);
        assert_eq!(drag_scroll_step(50.0), 8);
        assert_eq!(drag_scroll_step(-50.0), -8);
    }

    #[test]
    fn trim_trailing_spaces_strips_per_line_and_preserves_structure() {
        assert_eq!(trim_trailing_spaces("a  \nb\t\nc"), "a\nb\nc");
        assert_eq!(trim_trailing_spaces("a  \n"), "a\n");
        assert_eq!(trim_trailing_spaces("a  "), "a");
        assert_eq!(trim_trailing_spaces("  a  "), "  a");
    }

    #[test]
    fn paste_bytes_strips_esc_to_prevent_bracketed_paste_escape() {
        assert_eq!(
            paste_bytes("ls -la", true),
            b"\x1b[200~ls -la\x1b[201~".to_vec()
        );

        let evil = "foo\x1b[201~\nrm -rf ~\n";
        let out = paste_bytes(evil, true);
        let end = b"\x1b[201~";
        let markers = out.windows(end.len()).filter(|w| *w == end).count();
        assert_eq!(markers, 1);
        let inner = &out[b"\x1b[200~".len()..out.len() - end.len()];
        assert!(!inner.contains(&0x1b));
        assert_eq!(inner, b"foo[201~\nrm -rf ~\n");

        assert_eq!(paste_bytes("a\x1b[201~b", false), b"a\x1b[201~b".to_vec());
    }

    #[test]
    fn paste_bytes_normalizes_newlines_to_cr_without_bracketed_paste() {
        assert_eq!(paste_bytes("a\nb\r\nc\n", false), b"a\rb\rc\r".to_vec());
        assert_eq!(
            paste_bytes("a\nb", true),
            b"\x1b[200~a\nb\x1b[201~".to_vec()
        );
    }

    #[test]
    fn paste_bytes_folds_crlf_so_a_windows_clipboard_pastes_like_any_other() {
        assert_eq!(
            paste_bytes("a\r\nb\r\n", true),
            b"\x1b[200~a\nb\n\x1b[201~".to_vec(),
            "CRLF must reach the app as one line break, not two"
        );
        assert_eq!(
            paste_bytes("a\r\nb", true),
            paste_bytes("a\nb", true),
            "a Windows clipboard must paste exactly like a Unix one"
        );
    }

    #[test]
    fn a_copied_file_is_pasted_by_path_quoted_and_space_joined() {
        let item = ClipboardItem {
            entries: vec![ClipboardEntry::ExternalPaths(ExternalPaths(
                vec![
                    PathBuf::from("/Users/me/My File.txt"),
                    PathBuf::from("/tmp/b.log"),
                ]
                .into(),
            ))],
        };
        let paths = clipboard_paths(&item);
        assert_eq!(
            paths,
            [
                PathBuf::from("/Users/me/My File.txt"),
                PathBuf::from("/tmp/b.log")
            ]
        );
        let spelled: Vec<String> = paths
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            super::pasted_paths_text(&spelled, Some("zsh")),
            "'/Users/me/My File.txt' /tmp/b.log "
        );

        // Text is text: nothing on the clipboard names a file.
        let text = ClipboardItem::new_string("echo hi".to_string());
        assert!(clipboard_paths(&text).is_empty());
    }

    /// Two pastes of `report.xlsx` in the same instant must not land in the
    /// same directory, or the second overwrites the file the first pasted.

    #[test]
    fn only_a_matching_host_may_answer_for_a_panes_paths() {
        assert!(cwd_is_on_host(false, true));
        assert!(cwd_is_on_host(true, false));

        assert!(!cwd_is_on_host(true, true));
        assert!(!cwd_is_on_host(false, false));
    }

    #[test]
    fn a_panes_host_is_its_workspaces_machine() {
        use crate::core::session::{RemoteTarget, WorkspaceId};
        use crate::ui::host_ops::HostId;

        let target = RemoteTarget::Direct {
            user: String::new(),
            host: "build-box".into(),
            port: 22,
        };
        let ws = PaneWorkspace {
            workspace: WorkspaceId::new_v4(),
            target: target.clone(),
            spec: None,
            label: None,
        };

        let remote = ws.target.host_id();
        assert_eq!(remote, target.host_id(), "the workspace's own machine");
        assert!(!remote.is_local(), "a remote workspace is not this machine");
        assert_eq!(
            HostId::from_connection_key("ssh-direct:@build-box:22"),
            remote,
            "the id the connection was opened under, or the registry lookup misses"
        );

        let sibling = PaneWorkspace {
            workspace: WorkspaceId::new_v4(),
            target,
            spec: None,
            label: None,
        };
        assert_eq!(sibling.target.host_id(), remote);
    }
}

/// A terminal without a network connection, for focus and layout tests.
#[cfg(test)]
pub(crate) fn quiet_test_pane(
    pane_id: u64,
    window: &mut Window,
    cx: &mut gpui::App,
) -> (
    gpui::Entity<TerminalView>,
    tokio::sync::mpsc::UnboundedReceiver<tty7_client::v1::TerminalInput>,
) {
    let id = uuid::Uuid::from_u128(pane_id as u128);
    let (terminal, input) = RemoteTerminal::quiet(
        id,
        super::remote::terminal_config_from_user(cx.global::<Config>()),
    );
    (
        cx.new(|cx| TerminalView::with_terminal(terminal, id, window, cx)),
        input,
    )
}
