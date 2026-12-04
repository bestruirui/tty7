use crate::ui::agent_display::AgentTiming as _;
use gpui::component::color_picker::{ColorPickerEvent, ColorPickerState};
use gpui::component::input::{InputEvent, InputState};
use gpui::component::{ActiveTheme as _, InteractiveElementExt as _, WindowExt as _};
use gpui::{
    App, Axis, Bounds, Context, Entity, Focusable, Pixels, PromptLevel, Subscription, Window, div,
    img, point, prelude::*, px, size,
};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use crate::core::actions::*;
use crate::core::config::{
    Config, CursorStyle as ConfigCursorStyle, MouseZoomModifier, NewTabPosition, ShellConfig,
    WindowBackdrop,
};
use crate::core::session::{WorkspaceId, WorkspaceStore};
use crate::core::window_state::WindowState;
use crate::terminal::view::{ChildExited, TerminalView};
use crate::ui::forwards::{ForwardFields, added_forward, rule_of};
use crate::ui::host_registry::HostId;
use crate::ui::i18n::{L10nKey, set_locale, t, t_fmt};
use crate::ui::pane::{Dir, Pane, PaneSlot};
use crate::ui::presets::Fill;
use crate::ui::settings::{Recording, SettingsSection, SettingsState, ThemeEditor};
use crate::ui::theme::{apply_theme, set_menus};
use tty7_client::v1::ListShellsResponse as ShellInventory;
use tty7_client::v1::RemoteKind;
use tty7_client::v1::ShellLaunch;

/// Where a row taken out of the new-tab menu lands.
///
/// Windows Terminal's rule, and the reason this is a parameter rather than two
/// menus: the same list of shells and hosts serves both, and ⌥ at click time
/// picks between them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SpawnWhere {
    NewTab,
    /// Beside the pane in front of the user, on [`Axis::Horizontal`] — the
    /// side `SplitRight` already puts a pane on. Deliberately not Windows
    /// Terminal's aspect-ratio guess: a split that lands somewhere different
    /// depending on the shape of the pane cannot be aimed.
    Split,
}

impl SpawnWhere {
    /// Read off the live keyboard state at click time. The menu hands its
    /// handler a synthetic click with no modifiers on it, so there is nowhere
    /// else the ⌥ the user is holding can be found.
    pub(crate) fn from_modifiers(mods: gpui::Modifiers) -> Self {
        if mods.alt {
            SpawnWhere::Split
        } else {
            SpawnWhere::NewTab
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ThemeEdit {
    Background,
    Foreground,
    Accent,
    Cursor,
    Selection,
    Ansi(usize),
}

/// The 16 ANSI slots in the order a terminal numbers them: 0-7, then their
/// bright twins. A theme author needs to know that slot 9 is what `\e[91m`
/// paints — "Color 9" does not say that, and "Bright red" does.
const ANSI_COLOR_LABELS: [L10nKey; 16] = [
    L10nKey::AppThemeAnsiBlack,
    L10nKey::AppThemeAnsiRed,
    L10nKey::AppThemeAnsiGreen,
    L10nKey::AppThemeAnsiYellow,
    L10nKey::AppThemeAnsiBlue,
    L10nKey::AppThemeAnsiMagenta,
    L10nKey::AppThemeAnsiCyan,
    L10nKey::AppThemeAnsiWhite,
    L10nKey::AppThemeAnsiBrightBlack,
    L10nKey::AppThemeAnsiBrightRed,
    L10nKey::AppThemeAnsiBrightGreen,
    L10nKey::AppThemeAnsiBrightYellow,
    L10nKey::AppThemeAnsiBrightBlue,
    L10nKey::AppThemeAnsiBrightMagenta,
    L10nKey::AppThemeAnsiBrightCyan,
    L10nKey::AppThemeAnsiBrightWhite,
];

/// Looked up at render time, never stored: the editor outlives a language
/// change, and a label cached when it opened would stay in the old language.
pub(crate) fn theme_edit_label(edit: ThemeEdit) -> &'static str {
    t(match edit {
        ThemeEdit::Background => L10nKey::AppThemeColorBackground,
        ThemeEdit::Foreground => L10nKey::AppThemeColorForeground,
        ThemeEdit::Accent => L10nKey::AppThemeColorAccent,
        ThemeEdit::Cursor => L10nKey::AppThemeColorCursor,
        ThemeEdit::Selection => L10nKey::AppThemeColorSelection,
        ThemeEdit::Ansi(i) => ANSI_COLOR_LABELS[i.min(15)],
    })
}

fn hsla_to_u32(color: gpui::Hsla) -> u32 {
    let rgba: gpui::Rgba = color.into();
    let to = |f: f32| (f.clamp(0.0, 1.0) * 255.0).round() as u32;
    (to(rgba.r) << 16) | (to(rgba.g) << 8) | to(rgba.b)
}

// The steppers clamp to the same range `sanitize` allows, defined in
// the app configuration next to the validation: a local, narrower pair used to push a
// config-legal value the wrong way — `font_size: 50` shrank to 48 on "+",
// and the result was written back to the file (#550).
pub(crate) use crate::core::config::{
    FONT_SIZE_MAX, FONT_SIZE_MIN, LINE_HEIGHT_MAX, LINE_HEIGHT_MIN,
};

pub(crate) const FONT_SIZE_STEP: f32 = 1.0;

pub(crate) const UI_FONT_SIZE_STEP: f32 = 1.0;

pub(crate) const LINE_HEIGHT_STEP: f32 = 0.05;

/// How long ⌘⇧T waits for this window's queued edits to reach the machine
/// before asking it for the newest closed tab: polls of [`REOPEN_SETTLE_POLL`].
/// A close is one round trip; two seconds covers a slow link without making a
/// wedged one hang the keypress.

const RESIZE_STEP: f32 = 0.05;

pub(crate) const RECORD_COMMIT_DELAY_MS: u64 = 650;

/// The narrowest the terminal column may be squeezed to by the panels beside
/// it: roughly forty columns at the default font, which is a prompt with room
/// to read what it printed.
pub(crate) const TERMINAL_MIN_W: f32 = 360.;

/// Half the period of the home page's cursor, near enough the terminal's own
/// 530ms that the two do not read as different clocks.
pub(crate) const HOME_CURSOR_BLINK_MS: u64 = 600;

/// How wide one side panel may grow, given the floor under the terminal and the
/// floor under the *other* panel.
///
/// Each panel used to cap itself at half the window and know nothing about the
/// other, so the two of them could take the whole of it between them — two
/// halves leave nothing. On a 720-point window with both open the terminal was
/// left about 260 points, twenty-odd columns of the one pane the window exists
/// to show, and dragging either panel wider took the difference out of it.
/// Reserving the terminal's floor and the other panel's floor first means the
/// pane the user came for is spoken for before either panel is, and the cap
/// that comes out of it bounds the drag and the layout alike — so a panel
/// dragged to its limit stays where it was dropped instead of springing back.
///
/// The half-window cap stays, and this takes whichever of the two binds harder.
/// It is the one that binds on a wide window, where the reservation alone would
/// have *raised* the ceiling — on a 1440-point window it works out to 864, so
/// dropping it would have let a panel grow past where it could before under
/// cover of a change that is only meant to take width away from panels.
///
/// `others_floor` is the sum of the floors under every *other* column that is
/// open — the panel opposite. It is zero when that panel is closed, which is why this takes
/// floors rather than reading them: only the caller knows what is up.
pub(crate) fn side_panel_max(viewport: f32, own_floor: f32, others_floor: f32) -> f32 {
    (viewport - TERMINAL_MIN_W - others_floor)
        .min(viewport * SIDE_PANEL_MAX_RATIO)
        .max(own_floor)
}

/// The half of the window neither panel may grow past on its own.
const SIDE_PANEL_MAX_RATIO: f32 = 0.5;

pub(crate) const TITLE_BAR_HEIGHT: f32 = 48.;

/// Every title-bar row reserves the same bottom edge to keep its controls aligned.
pub(crate) const TITLE_BAR_BORDER: f32 = 1.;
pub(crate) const TITLE_BAR_CENTRE: f32 = (TITLE_BAR_HEIGHT - TITLE_BAR_BORDER) / 2.;

/// Keep the title-bar rows at the same height and align their controls.
pub(crate) trait TitleBarRow: Sized {
    fn title_bar_row(self) -> Self;
}

impl<R: gpui::Styled> TitleBarRow for R {
    fn title_bar_row(self) -> Self {
        self.h(px(TITLE_BAR_HEIGHT))
            .items_center()
            .border_b(px(TITLE_BAR_BORDER))
            .border_color(gpui::transparent_black())
    }
}

/// Work to run against the settings window once it has been built.
type SettingsFollowUp = Box<dyn FnOnce(&mut Tty7App, &mut Window, &mut Context<Tty7App>)>;

pub(crate) const TILE_SIZE: f32 = 28.;
pub(crate) const TILE_GLYPH: f32 = 16.;
pub(crate) const TILE_SIZE_XS: f32 = 18.;
pub(crate) const TILE_GLYPH_XS: f32 = 11.;

const DOCS_URL: &str = "https://github.com/bestruirui/tty7#readme";
const DISCORD_URL: &str = "https://discord.gg/s3dethqz2V";
const ISSUES_URL: &str = "https://github.com/bestruirui/tty7/issues/new";

pub(crate) const CONTENT_INSET: f32 = 12.;

pub(crate) const fn tile_trailing_inset() -> f32 {
    TITLE_BAR_CENTRE - TILE_SIZE / 2.
}

pub(crate) const TITLE_BAR_LEAD: f32 = if cfg!(target_os = "macos") {
    crate::ui::theme::TRAFFIC_LIGHTS_LEAD
} else {
    tile_trailing_inset()
};

/// The bounds to remember for reopening this window at the same place.
///
/// Under client-side decorations the window's *outer* rectangle is the whole
/// surface, shadow included, and both Linux backends put the shadow back on
/// their own once the window is up: Wayland's first sized configure adds the
/// inset to whatever geometry was asked for (`compute_outer_size`), and on X11
/// the inset travels as `_GTK_FRAME_EXTENTS`, which a window manager only
/// advertises — and gpui only turns CSD on for — when it honours those extents
/// by keeping the *visible* frame put. Save the outer rectangle either way and
/// it comes back twice the shadow larger every launch; that is the bug Zed
/// fixed in ca9cee85e1 ("linux: Fix non-maximized Zed windows growing larger
/// across sessions", #22301), whose own measurements were taken on X11.
///
/// So save the inner rectangle, exactly as Zed does, on every platform. It is
/// the visible frame, which is what the backends re-inflate back to, and it
/// costs nothing elsewhere: `inner_window_bounds` defaults to `window_bounds`
/// on the `PlatformWindow` trait, and neither the macOS nor the Windows backend
/// nor gpui's `TestWindow` overrides it. On X11 without a compositor the same
/// holds for a different reason — `window_decorations()` answers `Server`, the
/// window border never calls `set_client_inset`, and the insets stay zero.
fn window_bounds_to_remember(window: &Window) -> Bounds<Pixels> {
    window.inner_window_bounds().get_bounds()
}

pub(crate) const WINDOW_MARK_SIZE: f32 = 20.;

/// A transparent sheet that answers one question: is the pointer inside the
/// box it covers. Lay it over a region as that region's *last* child and read
/// the flag to reveal chrome only while the pointer is there.
///
/// The obvious way to write this is `group_hover` on the region itself, and it
/// does not work. Group hover asks whether the group's *hitbox* is the one
/// under the pointer, and gpui's hit test stops at the first `occlude()`d
/// element it meets on the way down. Tab rows and the chrome tiles are all
/// occluding, so the region stopped counting as hovered the instant the
/// pointer reached the very button it was revealing, and the button vanished
/// from under the cursor. Painted last, this sheet's own hitbox sits in front
/// of all of them, and it blocks nothing — it is not opaque, so the rows
/// and tiles underneath keep their clicks, cursors and tooltips.
pub(crate) fn hover_sheet(id: &'static str, flag: &Rc<Cell<bool>>) -> gpui::Stateful<gpui::Div> {
    use gpui::{InteractiveElement as _, StatefulInteractiveElement as _};
    let flag = flag.clone();
    gpui::div()
        .id(id)
        .absolute()
        .inset_0()
        .on_hover(move |over, window, _cx| {
            if flag.get() != *over {
                flag.set(*over);
                window.refresh();
            }
        })
}

/// Whether a group of title-bar tiles paints this frame: always, unless
/// `auto_hide_titlebar_buttons` is on, and then only while the pointer is over
/// the bar the group sits in.
pub(crate) fn titlebar_chrome_shown(auto_hide: bool, pointer_over_bar: bool) -> bool {
    !auto_hide || pointer_over_bar
}

/// Take the paint off a chrome tile that [`titlebar_chrome_shown`] says is
/// resting, and nothing else.
///
/// Opacity, not `invisible()`. Both keep the tile's slot, so revealing it never
/// shifts what is beside it. But gpui skips a hidden element's whole paint
/// pass, and that is where its click handler, its accessibility actions and
/// its tooltip are registered: a hidden tile still shows up to a screen reader,
/// by label, from prepaint, and then does nothing when pressed from there. At
/// zero opacity the tile is fully there and merely not drawn.
pub(crate) fn resting_chrome<E: gpui::Styled>(tile: E, shown: bool) -> E {
    match shown {
        true => tile,
        false => tile.opacity(0.),
    }
}

pub(crate) fn title_bar_drag(
    row: gpui::Stateful<gpui::Div>,
    key: &'static str,
    window: &mut gpui::Window,
    cx: &mut gpui::App,
) -> gpui::Stateful<gpui::Div> {
    window_move_gesture(row, key, window, cx).on_double_click(|_, window, _| {
        if cfg!(target_os = "linux") {
            window.zoom_window();
        } else if cfg!(target_os = "macos") {
            window.titlebar_double_click();
        }
    })
}

pub(crate) fn window_move_gesture(
    row: gpui::Stateful<gpui::Div>,
    key: &'static str,
    window: &mut gpui::Window,
    cx: &mut gpui::App,
) -> gpui::Stateful<gpui::Div> {
    let arm = window.use_keyed_state(key, cx, |_, _| false);
    row.window_control_area(gpui::WindowControlArea::Drag)
        .on_mouse_down(
            gpui::MouseButton::Left,
            window.listener_for(&arm, |arm, _: &gpui::MouseDownEvent, window, cx| {
                *arm = !window.default_prevented();
                gpui::component::GlobalState::suppress_text_selection(cx);
            }),
        )
        .on_mouse_down_out(
            window.listener_for(&arm, |arm, _: &gpui::MouseDownEvent, _, _| {
                *arm = false;
            }),
        )
        .on_mouse_up(
            gpui::MouseButton::Left,
            window.listener_for(&arm, |arm, _: &gpui::MouseUpEvent, _, _| {
                *arm = false;
            }),
        )
        .on_mouse_up_out(
            gpui::MouseButton::Left,
            window.listener_for(&arm, |arm, _: &gpui::MouseUpEvent, _, _| {
                *arm = false;
            }),
        )
        .on_mouse_move(window.listener_for(
            &arm,
            |arm, event: &gpui::MouseMoveEvent, window, cx| {
                if event.pressed_button != Some(gpui::MouseButton::Left) {
                    *arm = false;
                } else if *arm {
                    *arm = false;
                    gpui::base::TextSelection::end(window, cx);
                    cx.stop_active_drag(window);
                    window.start_window_move();
                }
            },
        ))
}

pub(crate) fn window_mark() -> Option<impl IntoElement> {
    if cfg!(target_os = "macos") {
        return None;
    }
    static LOGO: std::sync::OnceLock<Arc<gpui::Image>> = std::sync::OnceLock::new();
    let logo = LOGO
        .get_or_init(|| {
            Arc::new(gpui::Image::from_bytes(
                gpui::ImageFormat::Png,
                include_bytes!("../../../../assets/logo@256.png").to_vec(),
            ))
        })
        .clone();
    Some(img(logo).size(px(WINDOW_MARK_SIZE)).flex_shrink_0())
}

pub struct Tab {
    pub pane: Pane,
    pub name: Option<String>,
    last_focused: Option<gpui::EntityId>,
    /// The pane zoomed in this tab, stashed here by `activate` while another
    /// tab is on screen — zoom is a tab's view state, not the window's, so
    /// looking at another tab and coming back must not lose it (#599). `None`
    /// while the tab is active: then the zoom lives in `Tty7App::maximized`.
    pub(crate) zoomed: Option<Entity<TerminalView>>,
    /// The pinned sidebar group this tab was put in, by id, or `None` to
    /// leave it to auto grouping. A `Cell` because the sidebar files a tab
    /// that walks into a pinned folder while it is working out where to draw
    /// it, which it does from `&self`.
    pub(crate) group: std::cell::Cell<Option<crate::ui::groups::GroupId>>,
    /// The auto group this tab last resolved to. Stored nowhere — an auto
    /// group is derived — but remembered here so a tab whose repo probe is
    /// still in flight stays where it was instead of bouncing through
    /// Ungrouped for the frames the probe takes.
    pub(crate) auto_group: std::cell::RefCell<Option<tty7_client::v1::AutoGroupKey>>,
    /// Which pinned folder this tab was last seen inside, so it joins one only
    /// on the way *in* — see [`tty7_client::proto::group::EntryWatch`].
    pub(crate) tree_id: std::cell::Cell<uuid::Uuid>,
    /// Where a directional focus move started, keyed by the pane it landed on
    /// and the direction that undoes it, so reversing a move comes back here
    /// instead of wherever geometry ranks first (#738). Per tab because the
    /// panes are.
    ///
    /// Keyed by pane and not by direction alone: one slot per direction is
    /// overwritten by the next move the same way, so a walk of two steps left
    /// and two back right ends somewhere other than it started — the very drift
    /// this is here to stop. A pane remembering its own way in retraces the
    /// whole walk.
    ///
    /// A recorded pane only ever breaks a tie between the panes already next to
    /// the one focus is leaving, so an entry left over from an older layout — or
    /// from before a click moved focus somewhere else entirely — can at worst
    /// pick a different neighbour, never a distant one. Entries naming a pane
    /// the tab no longer holds are dropped as the next one is written, so a
    /// closed pane leaves nothing behind either.
    focus_origin: std::collections::HashMap<(gpui::EntityId, Dir), gpui::EntityId>,
}

impl Tab {
    pub(crate) fn new(pane: Pane) -> Self {
        Self {
            pane,
            name: None,
            last_focused: None,
            zoomed: None,

            group: std::cell::Cell::new(None),
            auto_group: std::cell::RefCell::new(None),
            tree_id: std::cell::Cell::new(uuid::Uuid::new_v4()),
            focus_origin: Default::default(),
        }
    }

    fn focus_target(&self) -> Option<crate::ui::pane::PaneSlot> {
        match self.last_focused {
            Some(id) => self.pane.leaf_matching_or_first(|l| l.entity_id() == id),
            None => self.pane.first_leaf(),
        }
    }

    /// The pane a move in `dir` out of `at` should return to, if it reverses
    /// the move that brought focus to `at`.
    fn focus_origin(&self, at: gpui::EntityId, dir: Dir) -> Option<gpui::EntityId> {
        self.focus_origin.get(&(at, dir)).copied()
    }

    /// Remember that a move in `dir` carried focus from `from` to `to`, so the
    /// move back out of `to` returns. `live` names the panes the tab holds now:
    /// anything the layout has moved on from is forgotten here rather than
    /// accumulating for the life of the window.
    fn remember_focus_origin(
        &mut self,
        from: gpui::EntityId,
        to: gpui::EntityId,
        dir: Dir,
        live: &[gpui::EntityId],
    ) {
        self.focus_origin
            .retain(|(at, _), origin| live.contains(at) && live.contains(origin));
        self.focus_origin.insert((to, dir.opposite()), from);
    }

    pub(crate) fn detail_pane(
        &self,
        window: &Window,
        cx: &gpui::App,
    ) -> Option<Entity<TerminalView>> {
        self.pane
            .focused_leaf(window, cx)
            .or_else(|| self.focus_target())
            .and_then(|slot| slot.terminal().cloned())
    }

    pub(crate) fn label(&self, cx: &App) -> String {
        self.name
            .clone()
            .or_else(|| {
                self.pane
                    .first_leaf()?
                    .terminal()?
                    .read(cx)
                    .terminal
                    .title()
            })
            .unwrap_or_default()
    }

    pub(crate) fn agent(&self, cx: &App) -> Option<crate::ui::agent_display::CLIAgent> {
        self.pane
            .terminals()
            .into_iter()
            .find_map(|l| l.read(cx).agent())
    }

    /// The tab's most urgent agent leaf, named and reported by that one leaf.
    ///
    /// `agent` and `agent_status` answer independently — the *first* leaf
    /// carrying an agent, and the highest urgency found *anywhere* in the tab
    /// — so reading them as a pair can put one pane's name beside another
    /// pane's state, a row no leaf ever had. Anywhere both halves are shown
    /// at once reads them from here instead (#543).
    pub(crate) fn agent_row(
        &self,
        cx: &App,
    ) -> Option<(
        crate::ui::agent_display::CLIAgent,
        crate::ui::agent_display::AgentStatus,
    )> {
        use crate::ui::agent_display::AgentStatus;
        let urgency = |s: AgentStatus| match s {
            AgentStatus::Waiting => 3,
            AgentStatus::Working => 2,
            AgentStatus::Done => 1,
            AgentStatus::Idle | AgentStatus::Unspecified => 0,
        };
        self.pane
            .terminals()
            .into_iter()
            .filter_map(|l| {
                let view = l.read(cx);
                let agent = view.agent()?;
                // A pane whose agent is running but has never reported a
                // session reads as idle, the same reading the badge has always
                // given it.
                let status = view
                    .agent_session()
                    .map(|s| s.status())
                    .unwrap_or(AgentStatus::Idle);
                Some((agent, status))
            })
            .max_by_key(|(_, status)| urgency(*status))
    }

    pub(crate) fn agent_status(&self, cx: &App) -> Option<crate::ui::agent_display::AgentStatus> {
        self.agent_row(cx).map(|(_, status)| status)
    }

    pub(crate) fn agent_unread_count(&self, cx: &App) -> usize {
        use crate::ui::agent_display::AgentStatus;
        if self.agent_status(cx) != Some(AgentStatus::Done) {
            return 0;
        }
        self.pane
            .terminals()
            .into_iter()
            .filter(|l| {
                let v = l.read(cx);
                v.agent_session().map(|s| s.status()) == Some(AgentStatus::Done)
                    && v.agent_result_unread()
            })
            .count()
    }

    /// "waiting 3m", counted from when the tab's longest-waiting agent began
    /// waiting on the user. `None` when no agent in it is waiting, or none of
    /// those that are came from a daemon that stamps the time.
    /// `now_ms` is the same clock [`Tty7App::agent_rows`] reads, so the switcher
    /// and the tray agree on the age.
    pub(crate) fn agent_waited(&self, now_ms: u64, cx: &App) -> Option<String> {
        use crate::ui::agent_display::AgentStatus;
        self.pane
            .terminals()
            .into_iter()
            .filter_map(|l| l.read(cx).agent_session())
            .filter(|s| s.status() == AgentStatus::Waiting)
            .filter_map(|s| s.status_age_secs(now_ms))
            .max()
            .map(crate::ui::home::waiting_for)
    }
}

/// What a rename box's contents mean for the tab's name.
#[derive(Debug, PartialEq, Eq)]
enum Rename {
    /// The box still holds what it was seeded with, so nothing was asked for.
    Unchanged,
    /// Emptied on purpose: the tab goes back to following its pane.
    Cleared,
    /// A name the user typed.
    Named(String),
}

/// Read a rename box against the label it was seeded with.
///
/// The box is prefilled with the label as rendered, so it is never empty when
/// it opens and a commit cannot tell "left alone" from "typed the same thing"
/// by looking at the value alone. `Blur` commits as readily as Enter does, so
/// without the comparison, opening the box and clicking away stored the label
/// as a name — and a name is a different thing from the title it was copied
/// from: it stops following the pane, freezing the tab on whatever it happened
/// to say at that moment, with no way to undo it.
fn rename_outcome(value: &str, prefill: &str) -> Rename {
    let value = value.trim();
    match value {
        v if v == prefill.trim() => Rename::Unchanged,
        "" => Rename::Cleared,
        v => Rename::Named(v.to_string()),
    }
}

pub(crate) struct Renaming {
    /// The tab being renamed, by tree id rather than index: an index drifts
    /// the moment any other tab closes or the sidebar reorders, which used to
    /// force every unrelated tab event to throw the half-typed name away —
    /// and left a window where the commit landed on the wrong tab (#598).
    pub(crate) tab: uuid::Uuid,
    pub(crate) input: Entity<InputState>,
    /// What the box was prefilled with, so a commit can tell an untouched box
    /// from a typed one. The box is seeded with the label already on screen,
    /// which means it is never empty and every commit would otherwise store a
    /// name — including the ones the user never typed.
    prefill: String,
    _subs: Vec<Subscription>,
}

pub(crate) struct WorkspaceRename {
    pub(crate) input: Entity<InputState>,
    _subs: Vec<Subscription>,
}

pub(crate) struct GroupRename {
    /// The pinned group being renamed. By id, so a rename that lands after
    /// another window reordered or renamed the groups still names this one.
    pub(crate) group: crate::ui::groups::GroupId,
    pub(crate) input: Entity<InputState>,
    pub(crate) _subs: Vec<Subscription>,
}

pub(crate) struct LoopbackForwardPanelState {
    pub(crate) form_pane_id: Option<uuid::Uuid>,
    pub(crate) managed: Vec<crate::core::ssh::ManagedForward>,
    pub(crate) mf_kind: crate::core::ssh::SshForwardKind,
    pub(crate) mf_bind_host: Entity<InputState>,
    pub(crate) mf_bind_port: Entity<InputState>,
    pub(crate) mf_target_host: Entity<InputState>,
    pub(crate) mf_target_port: Entity<InputState>,
    pub(crate) mf_description: Entity<InputState>,
    /// The rule the form is editing, whole rather than by id: an edit that
    /// fails has to be able to put back what it took out, and the id alone
    /// cannot describe the rule it named.
    pub(crate) mf_editing: Option<crate::core::ssh::ManagedForward>,
    /// Why the last Add or Save did not take, in the far side's own words.
    /// Cleared the moment the form is closed or the edit is abandoned.
    pub(crate) mf_error: Option<String>,
    /// Return, on each of the boxes. A live subscription on a hidden box
    /// would answer Return for a form that is gone.
    pub(crate) mf_subs: Vec<Subscription>,
    /// Whether the form is showing all five fields rather than the one.
    ///
    /// Almost every forward anyone builds by hand is "bring the remote's :3000
    /// over here", which is one number — and asking for five fields to collect
    /// one number is what made the panel feel like paperwork. The rest of the
    /// `ssh -L` grammar is still here, one disclosure away, for the forwards
    /// that really do need it.
    pub(crate) mf_advanced: bool,
}

pub struct Tty7App {
    pub(crate) tabs: Vec<Tab>,
    pub(crate) active: usize,
    pending_tab: Option<uuid::Uuid>,
    pub(crate) font_size: f32,
    pub(crate) line_height: f32,
    pub(crate) font_family: String,
    pub(crate) font_family_bold: Option<String>,
    pub(crate) font_family_italic: Option<String>,
    pub(crate) font_fallbacks: Vec<String>,
    pub(crate) font_features: Option<gpui::FontFeatures>,
    terminal_cursor_style: ConfigCursorStyle,
    terminal_scrollback_limit: usize,
    _config_watch: Subscription,
    _keystroke_watch: Subscription,
    _activation_watch: Subscription,
    _appearance_watch: Subscription,
    pub(crate) renaming: Option<Renaming>,
    pub(crate) maximized: Option<Entity<TerminalView>>,
    pub(crate) mod_hint_badges: bool,
    pub(crate) mod_hint_gen: u64,
    pub(crate) record_gen: u64,
    pub(crate) home_focus: gpui::FocusHandle,
    /// Whether the home page's cursor block is on this half-second.
    ///
    /// A `bool` a timer flips, not a per-frame animation — the same shape the
    /// terminal's own cursor uses. `with_animation(...).repeat()` asks for a
    /// frame sixty times a second to change one glyph's opacity twice, and the
    /// home page is otherwise perfectly still: it cost more than a live
    /// terminal did, on a window with nothing open in it.
    pub(crate) home_cursor_on: bool,
    /// The blink phase of a working agent's status dot. Driven by the same
    /// half-second tick as the home cursor, and only while some tab has an
    /// agent at work — two repaints a second, not an animation's sixty.
    pub(crate) working_dot_on: bool,
    pub(crate) shells: ShellInventory,
    pub(crate) server_config: Option<tty7_client::v1::ServerConfig>,
    pub(crate) installed_agents: Vec<crate::ui::agent_display::CLIAgent>,
    server_config_save: Option<gpui::Task<()>>,
    pub(crate) shells_host: HostId,
    pub(crate) loopback_panel: LoopbackForwardPanelState,
    pub(crate) right_panel: crate::ui::right_panel::RightPanelState,
    pub(crate) sidebar_width: Rc<Cell<f32>>,
    pub(crate) sidebar_dragging: Rc<Cell<bool>>,
    /// Whether the pointer is over the sidebar and over the title bar. With
    /// `auto_hide_titlebar_buttons` on, the chrome tiles in each — new tab and
    /// the panel toggles — are painted only while its own flag is set, so a
    /// window nobody is pointing at carries no buttons at all. The right
    /// panel's own title bar is the exception: its tiles are always painted
    /// while the panel is open. Written by [`hover_sheet`]; nobody reads them
    /// while the setting is off.
    pub(crate) sidebar_chrome_hover: Rc<Cell<bool>>,
    pub(crate) titlebar_chrome_hover: Rc<Cell<bool>>,
    /// How much width a settings row will actually get, measured once per
    /// render. `settings_row` is called from page builders that never see the
    /// window, and the answer differs per page — the SSH page spends a host
    /// list on top of the nav before the row gets anything.
    pub(crate) settings_row_width: Cell<f32>,
    /// The window width the settings chrome sized itself against, measured in
    /// the same pass. The pages that render their own chrome — the SSH host
    /// list, the theme panel — are as blind to the window as `settings_row` is.
    pub(crate) settings_viewport_w: Cell<f32>,
    /// Cleared at the top of every settings render, then set by the first row
    /// the live search matched, so exactly one row per page carries the anchor
    /// the page scrolls to.
    pub(crate) settings_hit_anchored: Cell<bool>,
    last_settings_location: (SettingsSection, gpui::Point<gpui::Pixels>),
    pub(crate) right_panel_width: Rc<Cell<f32>>,
    pub(crate) right_panel_dragging: Rc<Cell<bool>>,
    pub(crate) right_panel_visible: bool,
    pub(crate) sidebar_collapsed: bool,
    pub(crate) sidebar_scroll: gpui::ScrollHandle,
    /// The tab whose sidebar row is brought into view the next time it is
    /// drawn. Read by the row, not by `activate`: a new tab has no row yet,
    /// and the list's children are groups, so a tab index is no child index.
    /// Keyed by the tab's id, not its index, so a reorder or close in between
    /// cannot point it at another tab.
    pub(crate) sidebar_reveal: Rc<Cell<Option<uuid::Uuid>>>,
    pub(crate) reorder: Rc<RefCell<Option<crate::ui::reorder::Reorder>>>,
    /// The pane the pointer is over, so only that one offers its drag handle.
    pub(crate) pane_hover: Rc<Cell<Option<gpui::EntityId>>>,
    pub(crate) pane_drag: crate::ui::pane_drag::PaneDragState,
    /// Where a tab held over the layout would be grafted in, as the last
    /// painted frame read it. The same bargain the pane drag's landing keeps:
    /// offered only once the tree agrees it changes something, so releasing
    /// over a highlight always does what the highlight showed.
    pub(crate) tab_merge:
        Cell<Option<(uuid::Uuid, crate::ui::pane_drag::DropZone<gpui::EntityId>)>>,
    /// The pane a drag would put down as a tab of its own, and where among the
    /// tabs it would go. Read back a frame later by the drop, like the two
    /// landings above.
    pub(crate) pane_detach: Cell<Option<(gpui::EntityId, usize)>>,
    /// Sidebar row bounds from the last frame, indexed by tab. Filtered and
    /// folded tabs have no bounds and do not participate in pane drops.
    pub(crate) sidebar_slots: Rc<RefCell<Vec<Bounds<Pixels>>>>,
    /// Where each pinned group's block was drawn last frame, so a tab held
    /// over one can be told which group it is over. Only pinned groups are
    /// here: an auto group's membership is decided by cwd, so dropping a tab
    /// into one has no meaning to record.
    pub(crate) sidebar_group_slots: Rc<RefCell<Vec<(crate::ui::groups::GroupId, Bounds<Pixels>)>>>,
    /// Where the divider between the pinned groups and the rest was drawn
    /// last frame. Everything below it is auto grouping's: a tab dropped
    /// there leaves its pinned group, and an auto group's header lifted
    /// above it is pinned.
    pub(crate) sidebar_divider: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// This workspace's pinned groups and folds, as the machine tree holds
    /// them. Adopted from every pull and every `GroupsChanged`, and pushed
    /// back as one `WorkspaceSetGroups` whenever this window edits it.
    pub(crate) sidebar_groups: tty7_client::v1::WorkspaceGroups,
    /// Where the active tab's panes were last drawn, which is the frame of
    /// reference a drag's landing is worked out in.
    pub(crate) pane_area: Rc<Cell<Option<Bounds<Pixels>>>>,
    pub(crate) sidebar_search: Entity<InputState>,
    _sidebar_search_sub: Subscription,
    settings: Option<SettingsState>,
    /// The window settings are drawn in, and the workspace window that opened
    /// it (where focus goes back to on close). `None` while settings is shut —
    /// and always in tests, which keep drawing settings over the workspace so
    /// they can drive it through the one test window they have.
    pub(crate) settings_window: Option<(gpui::AnyWindowHandle, gpui::AnyWindowHandle)>,
    pub(crate) ssh_prompt: crate::ui::ssh_prompt::SshPromptState,
    /// A close question is on screen. It carries no target: the answer acts on
    /// the tab or pane captured when the question was raised, not on whatever
    /// the app happens to be pointing at by the time it is answered.
    close_prompt_open: bool,
    window_bounds: Bounds<Pixels>,
    pub(crate) workspace: WorkspaceId,
    pub(crate) workspace_rename: Option<WorkspaceRename>,
    pub(crate) group_rename: Option<GroupRename>,
    window_title: std::cell::RefCell<String>,
    pub(crate) connect: Option<crate::ui::remote_workspace::ConnectFlow>,
    pub(crate) switcher: Option<crate::ui::switcher::Switcher>,
    pub(crate) host_snapshots: std::collections::HashMap<
        crate::ui::host_registry::HostId,
        crate::ui::switcher::HostSnapshot,
    >,
    /// Errors reported for a remote host that should be shown inside that host's
    /// switcher group instead of as a global modal or toast.
    pub(crate) remote_host_errors: std::collections::HashMap<String, String>,
    /// Parked switcher groups (#485) whose notice the user dismissed by key —
    /// the entries stay, only the "will not reconnect" block is hidden.
    pub(crate) parked_dismissed: std::collections::HashSet<String>,
    /// A create asked of a machine that was not connected yet; the connect
    /// finishing is what completes it (see `Tty7App::finish_connect`).
    pub(crate) pending_create: Option<crate::ui::switcher::PendingCreate>,
    /// A create whose connect was refused for the control dialect — the state
    /// the "update server" button answers. Set aside rather than dropped, so
    /// the update the user runs next still ends in the workspace they asked
    /// for. Held apart from `pending_create` on purpose: only a connect to the
    /// same machine may spend it, and giving the machine up (dismissing the
    /// refusal, disconnecting) discards it.
    pub(crate) parked_create: Option<crate::ui::switcher::PendingCreate>,
    /// Why the window opened with no terminal in it. Shown on the home screen,
    /// which is otherwise indistinguishable from having closed everything.
    pub(crate) startup_error: Option<gpui::SharedString>,
    terminal_creation: Arc<tokio::sync::Mutex<()>>,
    pub(crate) creating_terminal: bool,
    pub(crate) creation_revision: Option<(String, u64)>,
}

/// What a raised close question is about. Tabs are named by their id, not their
/// index: a tab that exits on its own while the question is on screen shifts
/// every index after it, and answering "Close" must not then end a bystander.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CloseTarget {
    Tab(uuid::Uuid),
    Pane(uuid::Uuid),
    /// Close Other Tabs, keeping this one.
    OtherTabs(uuid::Uuid),
    /// Close tabs below this one in sidebar order.
    TabsBelow(uuid::Uuid),
}

/// Why closing needs a question first. Closing a tab is the highest-frequency
/// destructive key in any terminal, and the product's headline claim is that
/// shells outlive the app — so the one action that permanently ends one has to
/// name what it is about to end.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CloseReason {
    LiveSsh,
    Busy(crate::terminal::view::PaneBusy),
    /// Nothing is running; the user asked to be asked anyway
    /// ([`ConfirmClose::Always`](crate::core::config::ConfirmClose::Always)).
    Idle,
    /// A bulk close of this many tabs, asked about once for all of them.
    Tabs(usize),
}

/// Whether closing one pane needs a question, and which.
///
/// The SSH warning comes first and is not governed by `mode`: it is an opt-in
/// of its own, and `Never` must not quietly switch it off.
fn close_reason(
    mode: crate::core::config::ConfirmClose,
    warn_ssh: bool,
    busy: Option<crate::terminal::view::PaneBusy>,
) -> Option<CloseReason> {
    use crate::core::config::ConfirmClose;
    if warn_ssh {
        return Some(CloseReason::LiveSsh);
    }
    match mode {
        ConfirmClose::Never => None,
        ConfirmClose::WhenBusy => busy.map(CloseReason::Busy),
        ConfirmClose::Always => Some(busy.map_or(CloseReason::Idle, CloseReason::Busy)),
    }
}

/// The question to put to the user before ending work that is still going on.
fn close_prompt(
    ends_the_tab: bool,
    reason: &CloseReason,
    process: Option<&str>,
) -> (String, String) {
    use crate::terminal::view::PaneBusy;
    use crate::ui::i18n::L10nKey;
    match reason {
        CloseReason::LiveSsh => (
            t(L10nKey::CloseSshConnectionTitle).to_string(),
            t(L10nKey::CloseSshConnectionBody).to_string(),
        ),
        CloseReason::Busy(busy) => {
            let title = match ends_the_tab {
                true => t(L10nKey::CloseTabBusyTitle),
                false => t(L10nKey::ClosePaneBusyTitle),
            };
            let body = match busy {
                PaneBusy::Command(_) => match process {
                    Some(name) => t_fmt(L10nKey::CloseBusyCommandBody, &[("what", name)]),
                    None => t(L10nKey::CloseBusyUnnamedBody).to_string(),
                },
                PaneBusy::Agent(name) => t_fmt(L10nKey::CloseBusyAgentBody, &[("agent", name)]),
            };
            (title.to_string(), body)
        }
        CloseReason::Idle => {
            let title = match ends_the_tab {
                true => t(L10nKey::CloseTabBusyTitle),
                false => t(L10nKey::ClosePaneBusyTitle),
            };
            (title.to_string(), t(L10nKey::CloseIdleBody).to_string())
        }
        CloseReason::Tabs(count) => (
            crate::ui::i18n::t_plural(L10nKey::CloseTabsTitle, *count, &[]),
            t(L10nKey::CloseTabsBody).to_string(),
        ),
    }
}

pub(crate) struct TabAgentSession {
    pub(crate) session_id: Option<String>,
}

/// The name the settings backdrop menu gives a material.
#[cfg(target_os = "windows")]
pub(crate) fn window_backdrop_label_key(backdrop: WindowBackdrop) -> L10nKey {
    match backdrop {
        WindowBackdrop::Auto => L10nKey::SettingsBackdropAuto,
        WindowBackdrop::Blur => L10nKey::SettingsBackdropBlur,
        WindowBackdrop::Mica => L10nKey::SettingsBackdropMica,
        WindowBackdrop::MicaAlt => L10nKey::SettingsBackdropMicaAlt,
        WindowBackdrop::Acrylic => L10nKey::SettingsBackdropAcrylic,
        WindowBackdrop::Off => L10nKey::SettingsBackdropOff,
    }
}

/// Those overlays fill opaquely on purpose, so the OS backdrop cannot show
/// through their text — but that fill also sits on top of the background
/// image the workspace root paints, and would erase it for as long as an
/// overlay is open. So each one repaints the image, then the workspace's own
/// translucent fill over it. That second layer is what keeps the overlay
/// readable: it dims the image to exactly the strength it had when these
/// overlays were themselves translucent, before they were made opaque.
///
/// Empty when the theme has no image — then the opaque fill alone is already
/// what the overlay wants, and a second pass of the same paint buys nothing.
pub(crate) fn overlay_surface_layers(cx: &App) -> Vec<gpui::Div> {
    match window_background_image_layer(cx) {
        Some(image) => vec![
            image,
            div()
                .absolute()
                .inset_0()
                .bg(crate::ui::theme::workspace_background(cx)),
        ],
        None => Vec::new(),
    }
}

/// The theme's background image as a full-bleed layer.
pub(crate) fn window_background_image_layer(cx: &App) -> Option<gpui::Div> {
    let image = cx
        .try_global::<crate::ui::presets::ActiveBackground>()?
        .image
        .clone()?;
    Some(
        div()
            .absolute()
            .inset_0()
            .overflow_hidden()
            .opacity(image.opacity)
            .child(
                img(image.path)
                    .size_full()
                    .object_fit(gpui::ObjectFit::Cover),
            ),
    )
}

/// Clears the window overrides that are effective on the current platform.
/// `backdrop_is_local` models whether the Windows-only backdrop participates
/// in this platform's rendering and therefore belongs to its reset operation.
fn clear_window_override_values(config: &mut Config, backdrop_is_local: bool) {
    config.window_opacity = None;
    config.window_blur = None;
    if backdrop_is_local {
        config.window_backdrop = WindowBackdrop::Auto;
    }
}

/// The id the fullscreen hint is pushed under, so that entering again replaces
/// it and leaving takes it away.
struct FullscreenHint;

/// Reserve only the window buttons this platform can display.
pub(crate) fn window_controls_w(window: &Window) -> f32 {
    if cfg!(target_os = "macos")
        || window.is_fullscreen()
        || cfg!(target_family = "wasm")
        || (cfg!(target_os = "linux")
            && !matches!(
                window.window_decorations(),
                gpui::Decorations::Client { .. }
            ))
    {
        return 0.;
    }
    let supported = window.window_controls();
    let buttons = (1 + u8::from(supported.minimize) + u8::from(supported.maximize)) as f32;
    buttons * TILE_SIZE + (buttons - 1.) * 4. + tile_trailing_inset()
}

impl Tty7App {
    pub fn for_workspace_at(
        id: Option<WorkspaceId>,
        mut initial_cwd: Option<std::path::PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let workspace = id.map_or_else(WorkspaceId::new_v4, |id| {
            WorkspaceStore::claim(cx, Some(id))
        });
        let app = Self::new_view(workspace, window, cx);
        let path = initial_cwd.take();
        cx.spawn_in(window, async move |this, cx| {
            let _ = this.update_in(cx, |app, window, cx| {
                if let Some(state) =
                    crate::ui::machine_mirror::MachineMirrors::machine(cx, app.spawn_host(cx))
                        .cloned()
                {
                    let target = WorkspaceStore::remote_ref(cx, app.workspace)
                        .map_or(app.workspace, |remote| remote.workspace)
                        .to_string();
                    app.apply_server_state(&state, &target, window, cx);
                }
                if let Some(path) = path {
                    app.new_tab_at(path, window, cx);
                }
            });
        })
        .detach();
        Self::prompt_daemon_version_mismatch(window, cx);
        crate::ui::remote_connect::register();
        app.reopen_remote_at_startup(cx);
        app
    }

    fn prompt_daemon_version_mismatch(window: &mut Window, cx: &mut Context<Self>) {
        let Some(mismatch) = crate::core::launch::take_mismatched_daemon() else {
            return;
        };
        let detail = t_fmt(
            L10nKey::AppRestartServerMismatchDetail,
            &[
                ("build", mismatch.build.as_deref().unwrap()),
                ("protocol", &mismatch.api_version.unwrap().to_string()),
                ("ours", "1"),
            ],
        );
        // The one prompt here that does not use `confirm_answers`, because
        // neither answer is "leave it alone" — the app cannot carry on beside a
        // server it cannot speak to. With nothing safe to give Escape, this
        // keeps Quit at index 0 where Return lands: it arrives unasked at
        // launch, the moment a stray Return is most likely, and quitting loses
        // no sessions while restarting the server ends every one of them.
        let answer = window.prompt(
            PromptLevel::Warning,
            t(L10nKey::AppRestartServerTitle),
            Some(&detail),
            &[t(L10nKey::CmdQuitTty7), t(L10nKey::RestartServer)],
            cx,
        );
        cx.spawn(async move |this, cx| match answer.await {
            Ok(1) => {
                let _ = this.update_in(cx, |this, _window, cx| this.restart_daemon_confirmed(cx));
            }
            Ok(_) => {
                let _ = cx.update(|cx| cx.quit());
            }
            // Dismissed without an answer: the window went away before the
            // question was settled. Arm it again so the next window asks, rather
            // than letting the state this prompt exists to prevent slip through
            // the gap.
            Err(_) => crate::core::launch::note_daemon_mismatch(mismatch),
        })
        .detach();
    }

    pub(crate) fn new_view(
        workspace: WorkspaceId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (
            font_size,
            line_height,
            font_family,
            font_family_bold,
            font_family_italic,
            font_fallbacks,
            font_features,
            terminal_cursor_style,
            terminal_scrollback_limit,
        ) = {
            let cfg = cx.global::<Config>();
            (
                cfg.font_size,
                cfg.line_height,
                cfg.font_family.clone(),
                cfg.font_family_bold.clone(),
                cfg.font_family_italic.clone(),
                cfg.font_fallbacks.clone(),
                cfg.font_features
                    .as_ref()
                    .map(crate::core::config::gpui_font_features),
                cfg.cursor_style,
                cfg.scrollback_limit,
            )
        };
        let mf_bind_host = cx.new(|cx| InputState::new(window, cx).default_value("127.0.0.1"));
        let mf_bind_port = cx.new(|cx| InputState::new(window, cx).placeholder("8080"));
        let mf_target_host = cx.new(|cx| InputState::new(window, cx).placeholder("127.0.0.1"));
        let mf_target_port = cx.new(|cx| InputState::new(window, cx).placeholder("80"));
        let mf_description = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t(L10nKey::AppPlaceholderDescription))
        });
        let sidebar_width = cx.global::<Config>().sidebar_width;
        let right_panel_width = cx.global::<Config>().right_panel_width;
        let right_panel_visible = cx.global::<Config>().right_panel_visible;
        let sidebar_collapsed = cx.global::<Config>().sidebar_collapsed;
        let config_watch = cx.observe_global_in::<Config>(window, |this, window, cx| {
            this.reload_from_config(window, cx)
        });
        let this = cx.weak_entity();
        let keystroke_watch = cx.intercept_keystrokes(move |_ev, _window, cx| {
            let _ = this.update(cx, |this, cx| this.dismiss_mod_hint(cx));
        });
        let activation_watch = cx.observe_window_activation(window, |this, window, cx| {
            this.dismiss_mod_hint(cx);
            this.set_link_modifier(false, cx);
            // A modifier released over another window never reports here, so a
            // Ctrl+Tab panel would hang waiting for a commit that cannot come.
            this.switcher_release_hold(cx);
            if window.is_window_active() {
                WorkspaceStore::focus(cx, this.workspace);
                if this.active_settings().is_none() {
                    this.refresh_shells(cx);
                }
            }
        });
        let this = cx.weak_entity();
        let appearance_watch = window.observe_window_appearance(move |window, cx| {
            crate::ui::theme::note_system_appearance(window, cx);
            if !cx.global::<Config>().theme_follow_system {
                return;
            }
            apply_theme(Some(window), cx);
            let _ = this.update(cx, |this, cx| {
                this.rebuild_theme_editor(window, cx);
                cx.notify();
            });
        });
        apply_theme(Some(window), cx);
        set_menus(cx);
        let startup_error = None;
        let tabs = Vec::new();
        let active = 0;
        let sidebar_search = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t(crate::ui::i18n::L10nKey::SearchTabs))
        });
        let sidebar_search_sub =
            cx.subscribe_in(&sidebar_search, window, |_this, _i, ev, _w, cx| {
                if matches!(ev, InputEvent::Change) {
                    cx.notify();
                }
            });
        let mut app = Self {
            tabs,
            active,
            pending_tab: None,
            font_size,
            line_height,
            font_family,
            font_family_bold,
            font_family_italic,
            font_fallbacks,
            font_features,
            terminal_cursor_style,
            terminal_scrollback_limit,
            _config_watch: config_watch,
            _keystroke_watch: keystroke_watch,
            _activation_watch: activation_watch,
            _appearance_watch: appearance_watch,
            renaming: None,
            maximized: None,
            mod_hint_badges: false,
            mod_hint_gen: 0,
            record_gen: 0,
            home_focus: cx.focus_handle(),
            home_cursor_on: true,
            working_dot_on: true,
            shells: ShellInventory::default(),
            shells_host: HostId::LOCAL,
            server_config: None,
            installed_agents: Vec::new(),
            server_config_save: None,
            loopback_panel: LoopbackForwardPanelState {
                form_pane_id: None,
                managed: Vec::new(),
                mf_kind: crate::core::ssh::SshForwardKind::Local,
                mf_bind_host,
                mf_bind_port,
                mf_target_host,
                mf_target_port,
                mf_description,
                mf_editing: None,
                mf_error: None,
                mf_subs: Vec::new(),
                mf_advanced: false,
            },
            right_panel: Default::default(),
            sidebar_width: Rc::new(Cell::new(sidebar_width)),
            sidebar_dragging: Rc::new(Cell::new(false)),
            sidebar_chrome_hover: Rc::new(Cell::new(false)),
            titlebar_chrome_hover: Rc::new(Cell::new(false)),
            settings_row_width: Cell::new(f32::MAX),
            settings_viewport_w: Cell::new(f32::MAX),
            settings_hit_anchored: Cell::new(false),
            last_settings_location: (SettingsSection::General, gpui::point(px(0.), px(0.))),
            right_panel_width: Rc::new(Cell::new(right_panel_width)),
            right_panel_dragging: Rc::new(Cell::new(false)),
            right_panel_visible,
            sidebar_collapsed,
            sidebar_scroll: gpui::ScrollHandle::new(),
            sidebar_reveal: Rc::new(Cell::new(None)),
            reorder: Rc::new(RefCell::new(None)),
            pane_hover: Rc::new(Cell::new(None)),
            pane_drag: Rc::new(RefCell::new(None)),
            tab_merge: Cell::new(None),
            pane_detach: Cell::new(None),
            sidebar_slots: Rc::new(RefCell::new(Vec::new())),
            sidebar_group_slots: Rc::new(RefCell::new(Vec::new())),
            sidebar_divider: Rc::new(Cell::new(None)),
            sidebar_groups: Default::default(),
            pane_area: Rc::new(Cell::new(None)),
            sidebar_search,
            _sidebar_search_sub: sidebar_search_sub,
            settings: None,
            settings_window: None,
            ssh_prompt: crate::ui::ssh_prompt::SshPromptState::new(cx),
            close_prompt_open: false,
            window_bounds: window_bounds_to_remember(window),
            workspace,
            workspace_rename: None,
            group_rename: None,
            window_title: std::cell::RefCell::new(String::new()),
            connect: None,
            switcher: None,
            host_snapshots: std::collections::HashMap::new(),
            remote_host_errors: std::collections::HashMap::new(),
            parked_dismissed: std::collections::HashSet::new(),
            pending_create: None,
            parked_create: None,
            startup_error,
            terminal_creation: Default::default(),
            creating_terminal: false,
            creation_revision: None,
        };
        if !cfg!(test) && crate::ui::windows::WindowRegistry::count(cx) == 0 {
            crate::ui::tray::init(cx);
        }
        app.refresh_shells(cx);
        cx.observe_window_bounds(window, |this, window, cx| {
            this.window_bounds = window_bounds_to_remember(window);
            this.save_session(cx);
        })
        .detach();

        // With focus on nothing, or on a handle whose element is gone (a panel
        // closed under it, a context menu that dismissed), gpui dispatches keys
        // on the window root alone, one level above every listener on
        // `tty7-root`, and ⌘T, ⌘W and the rest go dead.
        cx.on_focus_lost(window, |this, window, cx| this.focus_active(window, cx))
            .detach();

        // The home page's cursor, on the terminal's own schedule. It ticks
        // whether or not the page is up — a timer that wakes twice a second to
        // compare a `Vec`'s length against zero costs nothing — but only asks
        // for a frame when the page is the thing on screen.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(HOME_CURSOR_BLINK_MS))
                    .await;
                if this
                    .update(cx, |this, cx| {
                        if this.tabs.is_empty() {
                            this.home_cursor_on = !this.home_cursor_on;
                            cx.notify();
                        }
                        let working = this.tabs.iter().any(|tab| {
                            tab.agent_status(cx)
                                == Some(crate::ui::agent_display::AgentStatus::Working)
                        });
                        // Keep blinking while an agent works; once none does,
                        // settle on "on" with one last frame and go quiet.
                        if working || !this.working_dot_on {
                            this.working_dot_on = !this.working_dot_on || !working;
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();

        let weak_app = cx.weak_entity();
        window.on_window_should_close(cx, move |_window, cx| {
            let Some(app) = weak_app.upgrade() else {
                return true;
            };
            app.update(cx, |app, cx| {
                app.prepare_window_close(cx);
            });
            true
        });

        app.focus_active(window, cx);
        app
    }

    pub(crate) fn save_session(&self, cx: &mut App) {
        WorkspaceStore::record_geometry(
            cx,
            self.workspace,
            WindowState::from_bounds(self.window_bounds),
        );
    }

    pub(crate) fn detach_workspace(&self, cx: &mut App) {
        self.save_session(cx);
        let answered = WorkspaceStore::machine_is_connected(cx, self.workspace);
        if self.tabs.is_empty()
            && answered
            && crate::ui::tree_sync::workspace_is_disposable(cx, self.workspace)
        {
            crate::ui::tree_sync::remove_workspace(cx, self.workspace);
            WorkspaceStore::remove(cx, self.workspace);
        } else {
            WorkspaceStore::close_window(cx, self.workspace);
        }
        crate::ui::windows::WindowRegistry::unregister(cx, self.workspace);
        crate::ui::windows::refresh_menu(cx);
    }

    /// Opens a second window, on a workspace of its own.
    ///
    /// A window on *this* workspace is not the other reading of "new window";
    /// it is a thing the app cannot hold. `WindowRegistry` is keyed by
    /// workspace — `window_for`, `app_for`, `unregister` and `rebind` all
    /// address a window by the workspace it shows — and `windows::open`
    /// answers a workspace that already has a window by activating it. Asking
    /// for the current one here would raise the window you are already in.
    ///
    /// So this is the same call the switcher makes for "Open in New Window",
    /// with no workspace named: a fresh one, which is also what a new window
    /// holds everywhere else it is offered.
    pub(crate) fn new_window(&self, cx: &mut App) {
        crate::ui::windows::open(cx, None);
    }

    fn prepare_window_close(&self, cx: &mut App) {
        let last_window = crate::ui::windows::WindowRegistry::count(cx) <= 1;
        self.detach_workspace(cx);
        if last_window {
            // With a tray icon, closing the last window retires to the
            // tray: the daemon stays reachable (show / quit-and-stop)
            // instead of being orphaned behind a dead icon. Without one
            // the app quits — the only way it stays visible at all.
            //
            // The icon has to actually be up, not merely asked for: the
            // backend can fail for the whole run (a Linux session with no
            // StatusNotifier host), and retiring into an icon that never
            // appeared leaves a process with no window and no tray — no
            // way back in, and the daemon still held.
            let retire_to_tray =
                cx.global::<Config>().show_tray_icon && crate::ui::tray::icon_is_up();
            if !retire_to_tray {
                cx.spawn(async move |cx| {
                    let _ = cx.update(|cx| cx.quit());
                })
                .detach();
            }
        }
    }

    fn close_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.prepare_window_close(cx);
        window.remove_window();
    }

    pub(crate) fn stop_workspace(
        &mut self,
        id: WorkspaceId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        crate::ui::windows::confirm_and_stop(cx, window, id);
        cx.notify();
    }

    pub(crate) fn delete_workspace(
        &mut self,
        id: WorkspaceId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        crate::ui::windows::confirm_and_delete(cx, window, id);
        cx.notify();
    }

    pub(crate) fn select_workspace_slot(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((id, _open)) = crate::ui::windows::menu_order(cx).get(index).copied() else {
            return;
        };
        self.reveal_workspace(id, window, cx);
    }

    pub(crate) fn reveal_workspace(
        &mut self,
        id: WorkspaceId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(handle) = crate::ui::windows::WindowRegistry::window_for(cx, id) {
            let _ = handle.update(cx, |_, other, _| other.activate_window());
            return;
        }
        // Switching workspaces happens in place. A second window is something
        // you ask for — with the platform modifier, or "Open in New Window".
        self.switch_workspace(Some(id), window, cx);
    }

    /// Trades this window's workspace for another one. `None` starts a fresh
    /// workspace here rather than opening one in a new window.
    pub(crate) fn switch_workspace(
        &mut self,
        id: Option<WorkspaceId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = id else {
            self.create_workspace(None, None, window, cx);
            return;
        };
        let previous = self.workspace;
        if id == previous {
            return;
        }
        // Anything parked for the workspace we are leaving is now meaningless.
        self.pending_tab = None;
        if self.tabs.is_empty() && crate::ui::tree_sync::workspace_is_disposable(cx, previous) {
            crate::ui::tree_sync::remove_workspace(cx, previous);
            WorkspaceStore::remove(cx, previous);
        } else if self.tabs.is_empty() {
            WorkspaceStore::close_window(cx, previous);
        } else {
            self.save_session(cx);
            WorkspaceStore::close_window(cx, previous);
        }

        let claimed = WorkspaceStore::claim(cx, Some(id));
        crate::ui::windows::WindowRegistry::rebind(cx, previous, claimed);
        crate::ui::remote_workspace::RemoteLinks::supervise(cx, claimed);
        self.adopt_workspace(claimed, window, cx);
        if let Some(state) =
            crate::ui::machine_mirror::MachineMirrors::machine(cx, self.spawn_host(cx)).cloned()
        {
            let target = WorkspaceStore::remote_ref(cx, claimed)
                .map_or(claimed, |remote| remote.workspace)
                .to_string();
            self.apply_server_state(&state, &target, window, cx);
        }
    }

    pub(crate) fn create_workspace(
        &mut self,
        target: Option<crate::core::session::RemoteTarget>,
        name: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let host = target
            .as_ref()
            .map_or(HostId::LOCAL, |target| target.host_id());
        let Some(client) = crate::ui::tree_sync::control_for(cx, host) else {
            return;
        };
        let previous = self.workspace;
        cx.spawn_in(window, async move |this, cx| {
            let result = crate::core::server::runtime()
                .spawn(async move {
                    client
                        .rpc
                        .clone()
                        .create_workspace(tty7_client::v1::CreateWorkspaceRequest { name })
                        .await
                        .map(|response| response.into_inner())
                })
                .await
                .unwrap_or_else(|error| Err(tonic::Status::internal(error.to_string())));
            let _ = this.update_in(cx, |app, window, cx| match result {
                Ok(workspace) if app.workspace == previous => {
                    let id = workspace.id.unwrap().parse().unwrap();
                    let id = match target {
                        Some(target) => WorkspaceStore::claim_remote(
                            cx,
                            crate::core::session::RemoteRef::new(target, id),
                        ),
                        None => id,
                    };
                    app.switch_workspace(Some(id), window, cx);
                }
                Ok(_) => {}
                Err(error) => window.push_notification(error.to_string(), cx),
            });
        })
        .detach();
    }

    pub(crate) fn adopt_workspace(
        &mut self,
        id: WorkspaceId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.workspace = id;
        self.refresh_shells(cx);
        self.tabs.clear();
        self.creation_revision = None;
        self.active = 0;
        self.maximized = None;
        self.save_session(cx);
        crate::ui::windows::refresh_menu(cx);
        self.focus_active(window, cx);
        cx.notify();
    }

    pub(crate) fn owns_leaf(&self, leaf_id: u64) -> bool {
        self.tabs.iter().any(|t| {
            t.pane
                .leaves()
                .iter()
                .any(|l| l.entity_id().as_u64() == leaf_id)
        })
    }

    pub(crate) fn agent_rows(&self, cx: &App) -> Vec<crate::ui::tray::AgentRow> {
        use crate::ui::agent_display::AgentStatus;
        let now_ms = crate::core::config::unix_now().saturating_mul(1000);
        let mut agents = Vec::new();
        for tab in &self.tabs {
            for leaf in tab.pane.terminals() {
                let view = leaf.read(cx);
                let Some(agent) = view.agent() else { continue };
                let session = view.agent_session();
                let status = session.as_ref().map_or(AgentStatus::Idle, |s| s.status());
                let since_ms = session.as_ref().and_then(|s| {
                    s.status_since
                        .as_ref()
                        .map(|time| time.seconds as u64 * 1000 + time.nanos as u64 / 1_000_000)
                });
                let waited = session
                    .as_ref()
                    .filter(|s| s.status() == AgentStatus::Waiting)
                    .and_then(|s| s.status_age_secs(now_ms))
                    .map(crate::ui::home::waiting_for);
                let dir = view
                    .cwd()
                    .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()));
                let detail = dir.unwrap_or_default();
                agents.push(crate::ui::tray::AgentRow {
                    leaf_id: leaf.entity_id().as_u64(),
                    agent,
                    status,
                    detail,
                    since_ms,
                    unread: view.agent_result_unread(),
                    waited,
                });
            }
        }
        agents
    }

    /// Reveal the agent pane that has been waiting on the user longest, or
    /// the next one after the focused pane on a repeated press
    /// ([`crate::ui::tray::next_needing_attention`]). Every open window's
    /// agents count, the same set the tray menu lists, and one in another
    /// window is revealed there the way a tray pick would.
    pub(crate) fn focus_next_agent_needing_attention(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // In window order, so ties break the same way whichever window the
        // press lands in. This window's own rows are read from `self`: its
        // entity is mid-update and cannot be read through the registry.
        let me = cx.entity_id();
        let mut rows = Vec::new();
        let mut seen_self = false;
        for (_, weak) in crate::ui::windows::WindowRegistry::open_windows(cx) {
            let Some(app) = weak.upgrade() else { continue };
            if app.entity_id() == me {
                seen_self = true;
                rows.extend(self.agent_rows(cx));
            } else {
                rows.extend(app.read(cx).agent_rows(cx));
            }
        }
        if !seen_self {
            rows.extend(self.agent_rows(cx));
        }
        let current = self
            .focused_leaf(window, cx)
            .map(|leaf| leaf.entity_id().as_u64());
        let Some(leaf_id) = crate::ui::tray::next_needing_attention(&rows, current) else {
            window.push_notification(t(L10nKey::AppNoAgentNeedsAttention), cx);
            return;
        };
        if self.owns_leaf(leaf_id) {
            self.handle_tray_action(
                crate::ui::tray::TrayAction::RevealPane { leaf_id },
                window,
                cx,
            );
        } else {
            cx.defer(move |cx| crate::ui::tray::reveal_pane(leaf_id, cx));
        }
    }

    pub(crate) fn handle_tray_action(
        &mut self,
        action: crate::ui::tray::TrayAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::ui::tray::TrayAction;
        fn surface_window(window: &mut Window, cx: &mut App) {
            cx.activate(true);
            window.activate_window();
        }
        match action {
            TrayAction::ShowWindow => surface_window(window, cx),
            TrayAction::RevealPane { leaf_id } => {
                let tab_ix = self.tabs.iter().position(|t| {
                    t.pane
                        .leaves()
                        .iter()
                        .any(|l| l.entity_id().as_u64() == leaf_id)
                });
                if let Some(ix) = tab_ix {
                    self.activate(ix, window, cx);
                    if self
                        .maximized
                        .as_ref()
                        .is_some_and(|m| m.entity_id().as_u64() != leaf_id)
                    {
                        self.maximized = None;
                    }
                    if let Some(leaf) = self.tabs[ix]
                        .pane
                        .leaves()
                        .into_iter()
                        .find(|l| l.entity_id().as_u64() == leaf_id)
                    {
                        self.tabs[ix].last_focused = Some(leaf.entity_id());
                        self.focus_leaf(&leaf, window, cx);
                    }
                    cx.notify();
                }
                surface_window(window, cx);
            }
            TrayAction::SetNotifyMode(mode) => self.set_notify_mode(mode, cx),
            TrayAction::OpenSettings => {
                surface_window(window, cx);
                // Opens it, or brings its window forward — never shuts it.
                if self.settings.is_none() || self.settings_window.is_some() {
                    self.toggle_settings(window, cx);
                }
            }
            TrayAction::CheckForUpdates => {
                surface_window(window, cx);
                self.check_for_updates_now(window, cx);
            }
            // One exit path with one meaning: quit the app and stop the server
            // (after the confirmation that protects running shells). Closing
            // the window is the keep-everything exit — it retires to the tray.
            TrayAction::Quit => self.quit_stop_sessions(window, cx),
        }
    }

    fn quit_stop_sessions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.activate(true);
        window.activate_window();
        let answer = window.prompt(
            PromptLevel::Warning,
            t(L10nKey::QuitStopServerTitle),
            Some(t(L10nKey::QuitStopServerBody)),
            &[
                gpui::PromptButton::ok(t(L10nKey::QuitAndStop)),
                gpui::PromptButton::new(t(L10nKey::QuitAndStopRemote)),
                gpui::PromptButton::cancel(t(L10nKey::Cancel)),
            ],
            cx,
        );
        cx.spawn(async move |this, cx| {
            let selection = match answer.await {
                Ok(0) => false,
                Ok(1) => true,
                _ => return,
            };
            crate::core::QUITTING.store(true, std::sync::atomic::Ordering::Release);
            if selection {
                let result = cx
                    .background_spawn(async {
                        crate::core::server::runtime()
                            .spawn(crate::core::remote::route::shutdown_remote_servers())
                            .await
                            .unwrap_or_else(|error| Err(std::io::Error::other(error)))
                    })
                    .await;
                if let Err(error) = result {
                    crate::core::QUITTING.store(false, std::sync::atomic::Ordering::Release);
                    let _ = this.update_in(cx, |_, window, cx| {
                        window.push_notification(
                            crate::ui::host_ops::failure(
                                t(L10nKey::QuitRemoteFailed).to_string(),
                                &error,
                            ),
                            cx,
                        );
                    });
                    return;
                }
            }
            cx.background_spawn(async {
                crate::core::remote::route::close_all();
            })
            .await;
            let stopped = crate::core::server::runtime()
                .spawn(crate::core::launch::stop())
                .await
                .unwrap_or_else(|error| Err(error.into()));
            if let Err(error) = stopped {
                let _ = this.update_in(cx, |_, window, cx| {
                    window.push_notification(error.to_string(), cx)
                });
                return;
            }
            let _ = cx.update(|cx| cx.quit());
        })
        .detach();
    }

    pub(crate) fn restart_window_daemon(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(remote) = WorkspaceStore::remote_ref(cx, self.workspace) else {
            self.restart_daemon(window, cx);
            return;
        };
        let target = remote.target.clone();
        let label = crate::ui::remote_connect::route_label(cx, &remote);
        // A server the other side of a dialect bump has nothing to restart
        // *into*: the binary this build launches was never installed over
        // there, and the installer now refuses rather than killing the one
        // that is running. Updating is the move that works, so offer that,
        // under its own name and with its own warning about ending sessions.
        if let Some(crate::ui::remote_workspace::RemoteStatus::ServerMismatch(refusal)) =
            self.remote_status(cx)
        {
            let action = crate::ui::remote_workspace::mismatch_action_key(&refusal);
            self.confirm_replace_remote_server(target, label, action, window, cx);
            return;
        }
        self.confirm_restart_remote_server(target, label, window, cx);
    }

    pub(crate) fn restart_daemon(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Two different actions wearing one name. Where the service can rewrite
        // itself in place, nothing in a pane is interrupted and promising the
        // user a bloodbath would be a lie that costs them the feature; where it
        // cannot, every running command really does end, and that is the one
        // thing they need to be told before they agree.
        let in_place = crate::core::launch::local_daemon_supports("handoff");
        let answer = window.prompt(
            PromptLevel::Warning,
            t(L10nKey::AppRestartServerTitle),
            Some(t(if in_place {
                L10nKey::AppRestartServerBodyInPlace
            } else {
                L10nKey::AppRestartServerBody
            })),
            &crate::ui::confirm_answers(
                t(L10nKey::AppRestart),
                t(crate::ui::i18n::L10nKey::Cancel),
            ),
            cx,
        );
        cx.spawn(async move |this, cx| {
            if !matches!(answer.await, Ok(0)) {
                return;
            }
            let _ = this.update_in(cx, |this, _window, cx| this.restart_daemon_confirmed(cx));
        })
        .detach();
    }

    fn restart_daemon_confirmed(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            if this
                .update_in(cx, |this, _window, cx| {
                    this.save_session(cx);
                    this.maximized = None;
                    this.tabs.clear();
                    this.active = 0;
                    cx.notify();
                })
                .is_err()
            {
                return;
            }
            let restarted = crate::core::server::runtime()
                .spawn(async {
                    if crate::core::launch::local_daemon_supports("handoff") {
                        crate::core::launch::hand_off().await
                    } else {
                        crate::core::launch::restart().await
                    }
                })
                .await
                .unwrap_or_else(|error| Err(error.into()));
            Self::settle_after_restart(this, restarted, cx).await;
        })
        .detach();
    }

    /// Put the window back together once the restart has been attempted, either
    /// way it went.
    ///
    /// Split into three steps because the middle one must not run with this
    /// window's entity leased. `resync_after_local_daemon_change` takes the
    /// whole `App` and rebuilds *every* local window from the tree, and the
    /// first thing it asks each one is which tabs it is showing — which it gets
    /// by reading that window's `Tty7App` back out of the registry. Called from
    /// inside `update_in`, the window it reaches for first is the one already
    /// leased to the closure, and gpui's answer to a double lease is a panic
    /// that takes the process with it: clicking Restart Server made the whole
    /// app vanish.
    async fn settle_after_restart(
        this: gpui::WeakEntity<Self>,
        restarted: anyhow::Result<()>,
        cx: &mut gpui::AsyncApp,
    ) {
        // A refused handoff leaves the daemon exactly as it was, still serving
        // the panes this window just dropped. Leaving it at the error here
        // strands them: every restore path is tree-driven, and the next sync of
        // this emptied window would diff into "close every tab" against the
        // mirror — deleting the pane records under the still-running shells, or
        // the whole workspace if the user simply closes the window first (#554).
        // So the resync below runs either way; this step only says so on screen.
        if this
            .update_in(cx, |this, window, cx| {
                if let Err(e) = &restarted {
                    log::error!("restart background service failed, resyncing from the tree: {e}");
                    let text = t_fmt(
                        L10nKey::AppRestartServerFailed,
                        &[("error", &e.to_string())],
                    );
                    this.startup_error = Some(gpui::SharedString::from(text.clone()));
                    window.push_notification(text, cx);
                }
            })
            .is_err()
        {
            return;
        }

        // The link we held pointed at the server we just killed; the reconnect
        // finds a new process whose registry knows nothing about these panes.
        // The helper drops the dead link first — a pull sent down it dies on a
        // dead socket before the reader notices — and rebuilds every local
        // window from the tree. Where the restart failed and the daemon is
        // really gone, the pull misses and the rehydration debt keeps the empty
        // window from being pushed back up.
        //
        // The invalidating helper, not the one the reconnect uses: nothing here
        // handshaked a link. Half of `hand_off`'s failures happen *after* the
        // exec — a daemon that never started listening again is gone, and the
        // client we still hold points at its socket, which `is_connected` keeps
        // calling good until its reader sees the EOF.
        let _ = cx.update(crate::ui::tree_sync::resync_after_local_daemon_change);

        let _ = this.update_in(cx, |this, window, cx| {
            this.focus_active(window, cx);
            cx.notify();
        });
    }

    fn set_font_size(&mut self, size: f32, cx: &mut Context<Self>) {
        let size = size.clamp(FONT_SIZE_MIN, FONT_SIZE_MAX);
        self.font_size = size;
        let px_size = px(size);
        for tab in &self.tabs {
            for leaf in tab.pane.terminals() {
                leaf.update(cx, |v, cx| {
                    v.font_size = px_size;
                    cx.notify();
                });
            }
        }
        let cfg = cx.global_mut::<Config>();
        cfg.font_size = size;
        self.persist_settings_config(cx);
        cx.notify();
    }

    pub(crate) fn change_font_size(&mut self, delta: f32, cx: &mut Context<Self>) {
        self.set_font_size(self.font_size + delta, cx);
    }

    pub(crate) fn reset_font_size(&mut self, cx: &mut Context<Self>) {
        self.set_font_size(Config::default().font_size, cx);
    }

    fn set_ui_font_size(&mut self, size: f32, cx: &mut Context<Self>) {
        use crate::core::config::{UI_FONT_SIZE_MAX, UI_FONT_SIZE_MIN};
        let size = size.clamp(UI_FONT_SIZE_MIN, UI_FONT_SIZE_MAX);
        let cfg = cx.global_mut::<Config>();
        if cfg.ui_font_size == size {
            return;
        }
        cfg.ui_font_size = size;
        self.persist_settings_config(cx);
        // Unlike the settings that only redraw the window they were changed
        // in, this one re-lays-out every open window, and each reads the new
        // rem from the global on its own next frame.
        cx.refresh_windows();
        cx.notify();
    }

    pub(crate) fn ui_font_size(&self, cx: &gpui::App) -> f32 {
        cx.global::<Config>().ui_font_size
    }

    pub(crate) fn change_ui_font_size(&mut self, delta: f32, cx: &mut Context<Self>) {
        self.set_ui_font_size(self.ui_font_size(cx) + delta, cx);
    }

    pub(crate) fn reset_ui_font_size(&mut self, cx: &mut Context<Self>) {
        self.set_ui_font_size(Config::default().ui_font_size, cx);
    }

    fn set_line_height(&mut self, mul: f32, cx: &mut Context<Self>) {
        let mul = mul.clamp(LINE_HEIGHT_MIN, LINE_HEIGHT_MAX);
        self.line_height = mul;
        for tab in &self.tabs {
            for leaf in tab.pane.terminals() {
                leaf.update(cx, |v, cx| {
                    v.line_height_mul = mul;
                    cx.notify();
                });
            }
        }
        let cfg = cx.global_mut::<Config>();
        cfg.line_height = mul;
        self.persist_settings_config(cx);
        cx.notify();
    }

    pub(crate) fn change_line_height(&mut self, delta: f32, cx: &mut Context<Self>) {
        self.set_line_height(self.line_height + delta, cx);
    }

    pub(crate) fn reset_line_height(&mut self, cx: &mut Context<Self>) {
        self.set_line_height(Config::default().line_height, cx);
    }

    pub(crate) fn set_preset(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.theme_draft_dirty() {
            let id = id.to_string();
            self.with_settings_edits_resolved(window, cx, move |this, window, cx| {
                this.set_preset(&id, window, cx)
            });
            return;
        }
        self.write_preset(id, cx);
        self.after_theme_change(window, cx);
    }

    /// Points whichever preset slot is live at `id`, in memory only.
    fn write_preset(&mut self, id: &str, cx: &mut Context<Self>) {
        let dark_now = crate::ui::theme::system_dark(cx);
        let cfg = cx.global_mut::<Config>();
        if !cfg.theme_follow_system {
            cfg.theme_preset = id.to_string();
        } else if dark_now {
            cfg.theme_preset_dark = id.to_string();
        } else {
            cfg.theme_preset_light = id.to_string();
        }
    }

    pub(crate) fn set_slot_preset(
        &mut self,
        dark_slot: bool,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.theme_draft_dirty() {
            let id = id.to_string();
            self.with_settings_edits_resolved(window, cx, move |this, window, cx| {
                this.set_slot_preset(dark_slot, &id, window, cx)
            });
            return;
        }
        let cfg = cx.global_mut::<Config>();
        if dark_slot {
            cfg.theme_preset_dark = id.to_string();
        } else {
            cfg.theme_preset_light = id.to_string();
        }
        self.after_theme_change(window, cx);
    }

    pub(crate) fn set_theme_follow_system(
        &mut self,
        on: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.theme_draft_dirty() {
            self.with_settings_edits_resolved(window, cx, move |this, window, cx| {
                this.set_theme_follow_system(on, window, cx)
            });
            return;
        }
        if on {
            let manual = cx.global::<Config>().theme_preset.clone();
            let manual_dark = crate::ui::presets::by_id(cx, &manual).dark;
            let cfg = cx.global_mut::<Config>();
            cfg.theme_follow_system = true;
            if manual_dark {
                cfg.theme_preset_dark = manual;
            } else {
                cfg.theme_preset_light = manual;
            }
        } else {
            let effective = crate::ui::theme::effective_preset_id(cx);
            let cfg = cx.global_mut::<Config>();
            cfg.theme_follow_system = false;
            cfg.theme_preset = effective;
        }
        self.after_theme_change(window, cx);
    }

    /// The Appearance page's three modes. System follows the OS between the
    /// light and the dark slot; Light and Dark pin the matching slot's theme.
    pub(crate) fn set_theme_mode(
        &mut self,
        mode: crate::ui::settings::ThemeMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::ui::settings::ThemeMode;
        if self.theme_draft_dirty() {
            self.with_settings_edits_resolved(window, cx, move |this, window, cx| {
                this.set_theme_mode(mode, window, cx)
            });
            return;
        }
        match mode {
            ThemeMode::System => {
                if !cx.global::<Config>().theme_follow_system {
                    self.set_theme_follow_system(true, window, cx);
                }
            }
            ThemeMode::Light | ThemeMode::Dark => {
                let cfg = cx.global_mut::<Config>();
                cfg.theme_follow_system = false;
                cfg.theme_preset = if mode == ThemeMode::Dark {
                    cfg.theme_preset_dark.clone()
                } else {
                    cfg.theme_preset_light.clone()
                };
                self.after_theme_change(window, cx);
            }
        }
    }

    /// A pick from a theme slot's menu. Pinned to one mode, the pick is also
    /// what that mode's slot remembers, so System picks it back up.
    pub(crate) fn pick_slot_theme(
        &mut self,
        dark_slot: bool,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if cx.global::<Config>().theme_follow_system {
            self.set_slot_preset(dark_slot, id, window, cx);
            return;
        }
        if !self.theme_draft_dirty() {
            let cfg = cx.global_mut::<Config>();
            if dark_slot {
                cfg.theme_preset_dark = id.to_string();
            } else {
                cfg.theme_preset_light = id.to_string();
            }
        }
        self.set_preset(id, window, cx);
    }

    pub(crate) fn set_theme_legible_palette(
        &mut self,
        on: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.global_mut::<Config>().theme_legible_palette = on;
        self.after_theme_change(window, cx);
    }

    fn after_theme_change(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        apply_theme(Some(window), cx);
        set_menus(cx);
        self.persist_settings_config(cx);
        self.rebuild_theme_editor(window, cx);
        cx.notify();
    }

    pub(crate) fn open_themes_folder(&self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dir) = crate::ui::presets::themes_dir() else {
            log::warn!("no config directory, so no themes folder to open");
            return;
        };
        // The folder is created on demand, so the first click on a fresh
        // install is also the one that can fail. Handing an absent path to the
        // file manager just opens nothing.
        if let Err(e) = std::fs::create_dir_all(&dir) {
            log::warn!("could not create {}: {e}", dir.display());
            crate::ui::host_ops::notify_err(
                window,
                cx,
                &t_fmt(
                    L10nKey::OpenInFileManagerFailed,
                    &[("path", &dir.display().to_string())],
                ),
                &e,
            );
            return;
        }
        cx.open_with_system(&dir);
    }

    pub(crate) fn theme_draft_dirty(&self) -> bool {
        self.active_settings()
            .is_some_and(|s| s.theme_draft.is_some())
    }

    pub(crate) fn save_theme_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some((_, draft)) = self.active_settings().and_then(|s| s.theme_draft.clone()) else {
            return true;
        };
        if let Err(error) = crate::ui::presets::write_theme_file(&draft) {
            if let Some(s) = self.active_settings_mut() {
                s.theme_draft_error = Some(error.to_string());
            }
            crate::ui::host_ops::notify_err(window, cx, t(L10nKey::ThemeSaveFailed), &error);
            return false;
        }
        if let Some(s) = self.active_settings_mut() {
            s.theme_draft = None;
            s.theme_draft_error = None;
        }
        cx.notify();
        true
    }

    pub(crate) fn cancel_theme_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(s) = self.active_settings_mut() {
            s.theme_draft_error = None;
        }
        if let Some((original, _)) = self
            .active_settings_mut()
            .and_then(|s| s.theme_draft.take())
        {
            let mut themes = crate::ui::presets::all(cx);
            if let Some(slot) = themes.iter_mut().find(|t| t.id == original.id) {
                *slot = original;
            }
            cx.set_global(crate::ui::presets::Themes(themes));
            apply_theme(Some(window), cx);
            self.rebuild_theme_editor(window, cx);
            cx.notify();
        }
    }

    fn mutate_active_theme(
        &mut self,
        mutate: impl FnOnce(&mut crate::ui::presets::Theme),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = crate::ui::theme::effective_preset_id(cx);
        let mut theme = crate::ui::presets::by_id(cx, &id);
        if !theme.editable() {
            return;
        }
        mutate(&mut theme);
        if let Some(state) = self.active_settings_mut() {
            let original = state
                .theme_draft
                .as_ref()
                .filter(|(original, _)| original.id == id)
                .map(|(original, _)| original.clone())
                .unwrap_or_else(|| crate::ui::presets::by_id(cx, &id));
            if crate::ui::presets::to_yaml(&original) == crate::ui::presets::to_yaml(&theme) {
                state.theme_draft = None;
            } else {
                state.theme_draft = Some((original, theme.clone()));
            }
            let mut themes = crate::ui::presets::all(cx);
            if let Some(slot) = themes.iter_mut().find(|t| t.id == id) {
                *slot = theme;
            }
            cx.set_global(crate::ui::presets::Themes(themes));
        } else {
            if let Err(error) = crate::ui::presets::write_theme_file(&theme) {
                crate::ui::host_ops::notify_err(window, cx, t(L10nKey::ThemeSaveFailed), &error);
                return;
            }
            if let Some(slot) = cx
                .global_mut::<crate::ui::presets::Themes>()
                .0
                .iter_mut()
                .find(|t| t.id == id)
            {
                *slot = theme;
            }
        }
        apply_theme(Some(window), cx);
        cx.notify();
    }

    pub(crate) fn edit_active_theme(
        &mut self,
        edit: ThemeEdit,
        value: gpui::Hsla,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let c = hsla_to_u32(value);
        self.mutate_active_theme(
            |theme| match edit {
                ThemeEdit::Background => theme.background = Fill::Solid(c),
                ThemeEdit::Foreground => theme.foreground = c,
                ThemeEdit::Accent => theme.accent = c,
                ThemeEdit::Cursor => theme.caret = Some(c),
                ThemeEdit::Selection => theme.selection = Some(c),
                ThemeEdit::Ansi(i) => theme.ansi16[i] = ((c >> 16) as u8, (c >> 8) as u8, c as u8),
            },
            window,
            cx,
        );
    }

    pub(crate) fn effective_window_opacity(cx: &App) -> f32 {
        let config = cx.global::<Config>();
        let theme = crate::ui::presets::by_id(cx, &crate::ui::theme::effective_preset_id(cx));
        let blur = config.window_blur.unwrap_or(theme.blur);
        config.window_opacity.or(theme.opacity).unwrap_or_else(|| {
            crate::ui::theme::default_window_opacity(config.window_backdrop, blur)
        })
    }

    pub(crate) fn set_window_blur(
        &mut self,
        on: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.global_mut::<Config>().window_blur = Some(on);
        apply_theme(Some(window), cx);
        self.persist_settings_config(cx);
        cx.notify();
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn set_window_backdrop(
        &mut self,
        backdrop: WindowBackdrop,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.global_mut::<Config>().window_backdrop = backdrop;
        apply_theme(Some(window), cx);
        self.persist_settings_config(cx);
        cx.notify();
    }

    pub(crate) fn reset_window_overrides(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        {
            let config = cx.global_mut::<Config>();
            clear_window_override_values(config, cfg!(target_os = "windows"));
        }
        apply_theme(Some(window), cx);
        self.persist_settings_config(cx);
        cx.notify();
    }

    pub(crate) fn pick_theme_image(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                if let Some(path) = paths.into_iter().next() {
                    let _ = this.update_in(cx, |this, window, cx| {
                        this.mutate_active_theme(
                            |theme| {
                                let opacity =
                                    theme.image.as_ref().map(|i| i.opacity).unwrap_or(0.3);
                                theme.image = Some(crate::ui::presets::Image { path, opacity });
                            },
                            window,
                            cx,
                        );
                        this.rebuild_theme_editor(window, cx);
                    });
                }
            }
        })
        .detach();
    }

    pub(crate) fn remove_theme_image(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.mutate_active_theme(|theme| theme.image = None, window, cx);
        self.rebuild_theme_editor(window, cx);
    }

    pub(crate) fn set_theme_image_opacity(
        &mut self,
        v: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.mutate_active_theme(
            |theme| {
                if let Some(img) = theme.image.as_mut() {
                    img.opacity = v.clamp(0.0, 1.0);
                }
            },
            window,
            cx,
        );
    }

    pub(crate) fn rebuild_theme_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings.is_none() {
            return;
        }
        let id = crate::ui::theme::effective_preset_id(cx);
        let theme = crate::ui::presets::by_id(cx, &id);
        if !theme.editable() {
            if let Some(s) = self.settings.as_mut() {
                s.theme_editor = None;
            }
            return;
        }

        let neutrals = theme.neutrals();
        let seed_specs: [(ThemeEdit, u32); 5] = [
            (ThemeEdit::Background, theme.background_color()),
            (ThemeEdit::Foreground, theme.foreground),
            (ThemeEdit::Accent, theme.accent),
            (ThemeEdit::Cursor, theme.caret.unwrap_or(theme.accent)),
            (ThemeEdit::Selection, neutrals.selection),
        ];

        let mut subs = Vec::new();
        let mut make =
            |edit: ThemeEdit, value: u32, subs: &mut Vec<Subscription>, cx: &mut Context<Self>| {
                let eff: gpui::Hsla = gpui::rgb(value).into();
                let state = cx.new(|cx| ColorPickerState::new(window, cx).default_value(eff));
                subs.push(cx.subscribe_in(
                    &state,
                    window,
                    move |this, _picker, ev: &ColorPickerEvent, window, cx| {
                        let ColorPickerEvent::Change(value) = ev;
                        if let Some(v) = value {
                            this.edit_active_theme(edit, *v, window, cx);
                        }
                    },
                ));
                state
            };

        let seed = seed_specs
            .iter()
            .map(|&(edit, value)| (edit, make(edit, value, &mut subs, cx)))
            .collect();
        let ansi = (0..16)
            .map(|i| {
                let (r, g, b) = theme.ansi16[i];
                let value = (r as u32) << 16 | (g as u32) << 8 | b as u32;
                (
                    ThemeEdit::Ansi(i),
                    make(ThemeEdit::Ansi(i), value, &mut subs, cx),
                )
            })
            .collect();

        if let Some(s) = self.settings.as_mut() {
            s.theme_editor = Some(ThemeEditor {
                seed,
                ansi,
                _subs: subs,
            });
        }
    }

    pub(crate) fn set_font_ligatures(&mut self, on: bool, cx: &mut Context<Self>) {
        let features = on.then(|| {
            crate::core::config::FontFeatures(Arc::new(vec![
                ("calt".to_string(), 1),
                ("liga".to_string(), 1),
            ]))
        });
        let gpui_features = features
            .as_ref()
            .map(crate::core::config::gpui_font_features);
        self.font_features = gpui_features.clone();
        for tab in &self.tabs {
            for leaf in tab.pane.terminals() {
                let features = gpui_features.clone();
                leaf.update(cx, |v, cx| v.set_font_features(features, cx));
            }
        }
        let cfg = cx.global_mut::<Config>();
        cfg.font_features = features;
        self.persist_settings_config(cx);
        cx.notify();
    }

    fn apply_terminal_config_to_panes(&self, config: &Config, cx: &mut Context<Self>) {
        for tab in &self.tabs {
            for leaf in tab.pane.terminals() {
                leaf.update(cx, |v, cx| {
                    v.terminal.apply_user_config(config);
                    cx.notify();
                });
            }
        }
    }

    pub(crate) fn set_cursor_style(&mut self, style: ConfigCursorStyle, cx: &mut Context<Self>) {
        self.update_config(cx, |cfg| cfg.cursor_style = style);
        let cfg = cx.global::<Config>().clone();
        self.terminal_cursor_style = cfg.cursor_style;
        self.terminal_scrollback_limit = cfg.scrollback_limit;
        self.apply_terminal_config_to_panes(&cfg, cx);
    }

    pub(crate) fn set_prompt_cursor_style(
        &mut self,
        style: crate::core::config::PromptCursorStyle,
        cx: &mut Context<Self>,
    ) {
        self.update_config(cx, |cfg| cfg.prompt_cursor_style = style);
        for tab in &self.tabs {
            for leaf in tab.pane.terminals() {
                leaf.update(cx, |_, cx| cx.notify());
            }
        }
    }

    pub(crate) fn persist_settings_config(&mut self, cx: &mut Context<Self>) {
        let config = cx.global::<Config>().clone();
        let error = config
            .quarantined
            .then(|| "the existing configuration could not be read".to_owned());
        if let Some(message) = &error {
            log::warn!("failed to save settings: {message}");
        }
        if let Some(s) = self.active_settings_mut() {
            if error.is_none() {
                s.saved_config = config;
            }
            s.save_error = error;
        }
        cx.notify();
    }

    pub(crate) fn discard_unsaved_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let snapshot = self
            .active_settings()
            .filter(|s| s.save_error.is_some())
            .map(|s| s.saved_config.clone());
        if let Some(snapshot) = snapshot {
            cx.set_global(snapshot);
            if let Some(s) = self.active_settings_mut() {
                s.save_error = None;
            }
            self.reload_from_config(window, cx);
        }
    }

    pub(crate) fn update_config(
        &mut self,
        cx: &mut Context<Self>,
        mutate: impl FnOnce(&mut Config),
    ) {
        mutate(cx.global_mut::<Config>());
        self.persist_settings_config(cx);
    }

    pub(crate) fn update_server_config(
        &mut self,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut tty7_client::v1::ServerConfig) + 'static,
    ) {
        let host = self.spawn_host(cx);
        let Some(client) = crate::ui::tree_sync::control_for(cx, host) else {
            if let Some(settings) = self.active_settings_mut() {
                settings.save_error = Some(Self::agent_hooks_offline_msg());
            }
            cx.notify();
            return;
        };
        let previous = self.server_config_save.take();
        self.server_config_save = Some(cx.spawn(async move |this, cx| {
            if let Some(previous) = previous {
                previous.await;
            }
            let Ok(Some((config, inventory_changed))) = this.update(cx, |app, cx| {
                if app.spawn_host(cx) != host {
                    return None;
                }
                let previous = app.server_config.as_ref()?;
                let mut config = previous.clone();
                change(&mut config);
                let inventory_changed = previous.shell != config.shell
                    || previous.custom_shells != config.custom_shells
                    || previous.agent_launch != config.agent_launch;
                (previous != &config).then_some((config, inventory_changed))
            }) else {
                return;
            };
            let requested_client = client.clone();
            let connection =
                cx.update(|cx| crate::ui::host_registry::HostRegistry::lookup(cx, host));
            let result = crate::core::server::runtime()
                .spawn(async move {
                    let config = client
                        .rpc
                        .clone()
                        .set_config(tty7_client::v1::SetConfigRequest {
                            config: Some(config),
                        })
                        .await?
                        .into_inner();
                    if inventory_changed && let Some(connection) = connection {
                        connection.invalidate_inventory().await;
                    }
                    Ok::<_, tonic::Status>(config)
                })
                .await
                .unwrap_or_else(|error| Err(tonic::Status::internal(error.to_string())));
            let _ = this.update_in(cx, |app, window, cx| {
                if app.spawn_host(cx) != host {
                    return;
                }
                if !crate::ui::tree_sync::control_for(cx, host)
                    .is_some_and(|client| std::sync::Arc::ptr_eq(&client, &requested_client))
                {
                    return;
                }
                match result {
                    Ok(config) => {
                        if let Some(settings) = app.active_settings_mut() {
                            settings.save_error = None;
                        }
                        if inventory_changed {
                            app.refresh_shells(cx);
                        }
                        app.server_config = Some(config);
                        app.refresh_settings_controls(L10nKey::SettingsProgram, window, cx);
                        app.refresh_settings_controls(L10nKey::SettingsCustomPath, window, cx);
                    }
                    Err(error) => {
                        if let Some(settings) = app.active_settings_mut() {
                            settings.save_error = Some(error.to_string());
                        }
                    }
                }
                cx.notify();
            });
        }));
    }

    pub(crate) fn set_link_url(&mut self, on: bool, cx: &mut Context<Self>) {
        self.update_config(cx, |cfg| cfg.link_url = on);
    }

    pub(crate) fn set_ssh_loopback_forward(&mut self, on: bool, cx: &mut Context<Self>) {
        self.update_config(cx, |cfg| cfg.ssh_loopback_forward = on);
    }

    pub(crate) fn set_verify_host_keys(&mut self, on: bool, cx: &mut Context<Self>) {
        self.update_config(cx, |cfg| cfg.verify_host_keys = on);
    }

    pub(crate) fn set_ssh_warn_on_close(&mut self, on: bool, cx: &mut Context<Self>) {
        self.update_config(cx, |cfg| cfg.ssh_warn_on_close = on);
    }

    pub(crate) fn forward_route(&self, pane_id: uuid::Uuid, cx: &gpui::App) -> ForwardRoute {
        let workspace = self
            .tabs
            .iter()
            .flat_map(|tab| tab.pane.terminals())
            .find_map(|leaf| {
                let view = leaf.read(cx);
                (view.pane_id == pane_id).then(|| view.workspace().cloned())?
            });
        ForwardRoute { workspace }
    }

    pub(crate) fn refresh_managed_forwards(&mut self, pane_id: uuid::Uuid, cx: &mut Context<Self>) {
        self.loopback_panel.managed = self.forward_route(pane_id, cx).list();
        cx.notify();
    }

    pub(crate) fn set_managed_forward_kind(
        &mut self,
        kind: crate::core::ssh::SshForwardKind,
        cx: &mut Context<Self>,
    ) {
        self.loopback_panel.mf_kind = kind;
        cx.notify();
    }

    /// The managed-forward form's fields as plain text, for the two callers
    /// that have to agree on what they add up to.
    pub(crate) fn managed_forward_fields(&self, cx: &gpui::App) -> ForwardFields {
        let val = |input: &Entity<InputState>| input.read(cx).value().to_string();
        ForwardFields {
            advanced: self.loopback_panel.mf_advanced,
            kind: self.loopback_panel.mf_kind,
            bind_host: val(&self.loopback_panel.mf_bind_host),
            bind_port: val(&self.loopback_panel.mf_bind_port),
            target_host: val(&self.loopback_panel.mf_target_host),
            target_port: val(&self.loopback_panel.mf_target_port),
            description: val(&self.loopback_panel.mf_description),
        }
    }

    pub(crate) fn add_managed_forward(
        &mut self,
        pane_id: uuid::Uuid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let fields = self.managed_forward_fields(cx);
        let Some(mut rule) = fields.collect() else {
            // Add is disabled while the fields do not make a rule and the form
            // already says what is missing, so there is nothing to do here and
            // nothing left to explain.
            return;
        };
        let route = self.forward_route(pane_id, cx);
        let previous = self.loopback_panel.mf_editing.clone();
        // Editing a switched-off rule edits it; it does not switch it on.
        if let Some(old) = &previous {
            rule.enabled = old.enabled;
        }
        // A saved edit is a replace, and the rule being replaced has to come
        // out first: the ordinary edit keeps the bind port, and the far side
        // really does bind it, so adding first would collide with the very
        // rule it is replacing and fail every edit that only renames a rule or
        // moves its target.
        if let Some(old) = &previous {
            let Some(list) = route.remove(old.id) else {
                // Nothing came back, so what the far side still has is
                // unknown — most likely the old rule, still listening. Adding
                // on top of that would collide with it, and putting it back
                // afterwards would leave two of it. Stop while nothing has
                // changed.
                self.loopback_panel.mf_error = Some(t(L10nKey::ForwardRequestFailed).to_string());
                cx.notify();
                return;
            };
            self.loopback_panel.managed = list;
        }

        // The short form aims at the same number on both ends because that is
        // the address people can predict. When it is already taken here, the
        // useful answer is another port rather than a complaint: somebody who
        // typed one number to forward one port has not been asked to care
        // which local port it lands on, and the row says where it came out.
        let retry_free_port = !fields.advanced && rule.bind_port != 0;
        let failure = match self.place_forward(&route, rule.clone()) {
            PlaceOutcome::Placed => None,
            // Nobody answered, so nothing was bound and nothing would be bound
            // by asking again — a second round trip would only spend another
            // timeout on the way to the same sentence.
            PlaceOutcome::Unreachable(msg) => Some(msg),
            PlaceOutcome::Rejected(msg) if !retry_free_port => Some(msg),
            PlaceOutcome::Rejected(_) => {
                match self.place_forward(
                    &route,
                    crate::core::ssh::SshForwardRule {
                        bind_port: 0,
                        ..rule.clone()
                    },
                ) {
                    PlaceOutcome::Placed => None,
                    PlaceOutcome::Rejected(msg) | PlaceOutcome::Unreachable(msg) => Some(msg),
                }
            }
        };

        if let Some(msg) = failure {
            // Put back what the edit took out, so the worst a failed Save can
            // do is leave everything exactly as it was — with the form still
            // open on the rule and the reason underneath it.
            if let Some(old) = &previous {
                let before: Vec<u64> = self.loopback_panel.managed.iter().map(|m| m.id).collect();
                if let Some(list) = route.add(rule_of(old)) {
                    // The rule comes back under a new id and the form is still
                    // editing it, so the form has to be pointed at the entry
                    // that now exists — otherwise the next Save would remove
                    // an id nobody has and add a second copy of the rule.
                    if let Some(restored) = added_forward(&before, &list) {
                        self.loopback_panel.mf_editing = Some(restored.clone());
                    }
                    self.loopback_panel.managed = list;
                }
            }
            self.loopback_panel.mf_error = Some(msg);
            cx.notify();
            return;
        }

        self.save_forward_rules(pane_id, cx);
        self.loopback_panel.mf_editing = None;
        self.loopback_panel.mf_error = None;
        self.loopback_panel.form_pane_id = None;
        for input in [
            &self.loopback_panel.mf_bind_port,
            &self.loopback_panel.mf_target_host,
            &self.loopback_panel.mf_target_port,
            &self.loopback_panel.mf_description,
        ] {
            input.update(cx, |input, cx| input.set_value("", window, cx));
        }
        cx.notify();
    }

    /// Ask the far side for one rule, and say what became of it.
    ///
    /// A rule that could not be started is registered all the same, with the
    /// reason in its status, so whether the add worked is a question about the
    /// entry it appended rather than about whether the call returned. The dead
    /// entry is taken back out — a forward listed as listening on nothing is
    /// worse than no forward.
    fn place_forward(
        &mut self,
        route: &ForwardRoute,
        rule: crate::core::ssh::SshForwardRule,
    ) -> PlaceOutcome {
        use crate::core::ssh::ForwardStatus;

        let before: Vec<u64> = self.loopback_panel.managed.iter().map(|m| m.id).collect();
        // The request never got an answer. An empty list here is not "this
        // pane has no forwards", it is "nobody said" — assigning it is what
        // used to blank the panel on a dropped connection.
        let Some(list) = route.add(rule) else {
            return PlaceOutcome::Unreachable(t(L10nKey::ForwardRequestFailed).to_string());
        };
        // A switched-off rule reports an error status because it binds
        // nothing, and that is what it was asked to do.
        let broken = added_forward(&before, &list)
            .filter(|added| added.enabled)
            .and_then(|added| match &added.status {
                ForwardStatus::Error(msg) => Some((added.id, msg.clone())),
                ForwardStatus::Listening => None,
            });
        self.loopback_panel.managed = list;
        let Some((id, msg)) = broken else {
            return PlaceOutcome::Placed;
        };
        if let Some(list) = route.remove(id) {
            self.loopback_panel.managed = list;
        }
        PlaceOutcome::Rejected(msg)
    }

    pub(crate) fn edit_managed_forward(
        &mut self,
        pane_id: uuid::Uuid,
        forward: crate::core::ssh::ManagedForward,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.loopback_panel.mf_kind = forward.kind;
        self.loopback_panel.form_pane_id = Some(pane_id);
        self.loopback_panel.mf_error = None;
        // A rule that already exists is shown whole: the short form cannot
        // spell a bind host or a remote forward, so editing one through it
        // would silently rewrite the parts it cannot see.
        self.loopback_panel.mf_advanced = true;
        let target_port = if forward.target_port == 0 {
            String::new()
        } else {
            forward.target_port.to_string()
        };
        let fields: [(&Entity<InputState>, String); 5] = [
            (&self.loopback_panel.mf_bind_host, forward.bind_host.clone()),
            (
                &self.loopback_panel.mf_bind_port,
                forward.bind_port.to_string(),
            ),
            (
                &self.loopback_panel.mf_target_host,
                forward.target_host.clone(),
            ),
            (&self.loopback_panel.mf_target_port, target_port),
            (
                &self.loopback_panel.mf_description,
                forward.description.clone().unwrap_or_default(),
            ),
        ];
        for (input, value) in fields {
            input.update(cx, |input, cx| input.set_value(&value, window, cx));
        }
        self.loopback_panel.mf_editing = Some(forward);
        cx.notify();
    }

    pub(crate) fn cancel_managed_forward_edit(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.loopback_panel.mf_editing = None;
        self.loopback_panel.mf_error = None;
        for input in [
            &self.loopback_panel.mf_bind_port,
            &self.loopback_panel.mf_target_host,
            &self.loopback_panel.mf_target_port,
            &self.loopback_panel.mf_description,
        ] {
            input.update(cx, |input, cx| input.set_value("", window, cx));
        }
        self.loopback_panel
            .mf_bind_host
            .update(cx, |input, cx| input.set_value("127.0.0.1", window, cx));
        cx.notify();
    }

    pub(crate) fn remove_managed_forward(
        &mut self,
        pane_id: uuid::Uuid,
        forward_id: u64,
        cx: &mut Context<Self>,
    ) {
        // Only what the far side actually answered with. A request that never
        // got a reply knows nothing about the remaining forwards, and writing
        // its empty list into the panel would blank a list that is still there.
        if let Some(list) = self.forward_route(pane_id, cx).remove(forward_id) {
            self.loopback_panel.managed = list;
            self.save_forward_rules(pane_id, cx);
        }
        cx.notify();
    }

    /// Switch one forward on or off, and carry the choice into the saved host
    /// the rule came from, if it came from one — so the next connection opens
    /// the same set of rules instead of the ones that were saved before.
    pub(crate) fn set_managed_forward_enabled(
        &mut self,
        pane_id: uuid::Uuid,
        forward_id: u64,
        enabled: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let route = self.forward_route(pane_id, cx);
        match route.set_enabled(forward_id, enabled) {
            Ok(list) => {
                self.loopback_panel.managed = list;
                self.save_forward_rules(pane_id, cx);
            }
            Err(e) => {
                window.push_notification(
                    crate::ui::host_ops::failure(
                        t_fmt(L10nKey::ForwardSwitchFailed, &[("error", &e.to_string())]),
                        &e,
                    ),
                    cx,
                );
                // The refusal changed nothing, but the panel may be behind
                // whatever did change — ask rather than guess.
                self.loopback_panel.managed = route.list();
            }
        }
        cx.notify();
    }

    fn save_forward_rules(&mut self, pane_id: uuid::Uuid, cx: &mut Context<Self>) {
        let route = self.forward_route(pane_id, cx);
        let Some(spec) = route
            .workspace
            .as_ref()
            .and_then(|workspace| workspace.spec.as_ref())
        else {
            return;
        };
        let Some(profile_id) = spec
            .profile_id
            .as_ref()
            .and_then(|id| uuid::Uuid::parse_str(id).ok())
        else {
            return;
        };
        let key = crate::core::ssh::ConnectionKey::from_spec(spec);
        let rules = crate::core::ssh::forwards::registry().saved_rules(key.as_str());
        self.update_config(cx, |config| {
            if let Some(profile) = config
                .ssh_profiles
                .iter_mut()
                .find(|profile| profile.id == profile_id)
            {
                profile.forwards = rules;
            }
        });
    }

    pub(crate) fn show_ssh_forwards(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ctx) = self.pane_forward_ctx(window, cx) else {
            return;
        };
        if ctx.route.is_none() {
            return;
        }
        if !self.right_panel_visible {
            self.toggle_right_panel(cx);
        }
        if self.loopback_panel.form_pane_id != Some(ctx.pane_id) {
            self.toggle_managed_forward_form(ctx.pane_id, window, cx);
        }
    }

    pub(crate) fn toggle_managed_forward_form(
        &mut self,
        pane_id: uuid::Uuid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.loopback_panel.form_pane_id == Some(pane_id) {
            self.close_managed_forward_form(window, cx);
            return;
        }
        self.loopback_panel.form_pane_id = Some(pane_id);
        self.loopback_panel.mf_advanced = false;
        self.loopback_panel.mf_kind = crate::core::ssh::SshForwardKind::Local;
        self.cancel_managed_forward_edit(window, cx);
        self.refresh_managed_forwards(pane_id, cx);
        self.arm_managed_forward_form(pane_id, window, cx);
    }

    /// Opens the form focused and listening for Return.
    ///
    /// It had neither. Every other form in the app opens with the caret in the
    /// first field and answers Return — this one opened cold, so adding a rule
    /// meant clicking into Bind first, and once you were there the only way to
    /// commit was the mouse again. Escape did nothing either, which is handled
    /// on the form itself in `forwards.rs`; a key event only reaches it while
    /// something inside it holds focus, so the focus below is what makes that
    /// work too.
    fn arm_managed_forward_form(
        &mut self,
        pane_id: uuid::Uuid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let inputs = [
            self.loopback_panel.mf_bind_host.clone(),
            self.loopback_panel.mf_bind_port.clone(),
            self.loopback_panel.mf_target_host.clone(),
            self.loopback_panel.mf_target_port.clone(),
            self.loopback_panel.mf_description.clone(),
        ];
        self.loopback_panel.mf_subs = inputs
            .iter()
            .map(|input| {
                cx.subscribe_in(
                    input,
                    window,
                    move |this, _input, ev: &InputEvent, window, cx| {
                        if let InputEvent::PressEnter { .. } = ev {
                            // A no-op when the fields do not make a rule yet:
                            // `add_managed_forward` already guards on that and
                            // the form already says what is missing.
                            this.add_managed_forward(pane_id, window, cx);
                        }
                    },
                )
            })
            .collect();
        inputs[0].update(cx, |s, cx| s.focus(window, cx));
    }

    pub(crate) fn toggle_managed_forward_advanced(&mut self, cx: &mut Context<Self>) {
        self.loopback_panel.mf_advanced = !self.loopback_panel.mf_advanced;
        self.loopback_panel.mf_error = None;
        cx.notify();
    }

    pub(crate) fn close_managed_forward_form(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let was_open = self.loopback_panel.form_pane_id.take().is_some();
        self.loopback_panel.mf_subs.clear();
        self.cancel_managed_forward_edit(window, cx);
        if was_open {
            // The form held the focus, so taking it down has to hand it back —
            // otherwise the next keystroke goes nowhere until the user clicks.
            self.focus_active(window, cx);
        }
    }

    pub(crate) fn set_check_for_updates(&mut self, on: bool, cx: &mut Context<Self>) {
        self.update_config(cx, |cfg| cfg.check_for_updates = on);
    }

    pub(crate) fn set_auto_download_updates(&mut self, on: bool, cx: &mut Context<Self>) {
        self.update_config(cx, |cfg| cfg.auto_download_updates = on);
    }

    /// Moves this installation to another release feed. See
    /// `update::switch_channel` for what a switch invalidates, and why moving
    /// back to Stable does not roll the running build back.
    pub(crate) fn set_update_channel(
        &mut self,
        channel: crate::core::config::UpdateChannel,
        cx: &mut Context<Self>,
    ) {
        if cx.global::<Config>().update_channel == channel {
            return;
        }
        self.update_config(cx, |cfg| cfg.update_channel = channel);
        crate::core::update::switch_channel(cx);
    }

    /// Takes effect at next launch: `core::cli_install` runs once from `main`,
    /// before there is a window to flip this in. Turning it off does not remove
    /// a symlink already placed — the install is idempotent, not reversible.
    pub(crate) fn set_install_cli_on_path(&mut self, on: bool, cx: &mut Context<Self>) {
        self.update_config(cx, |cfg| cfg.install_cli_on_path = on);
    }

    pub(crate) fn set_dim_inactive_panes(&mut self, on: bool, cx: &mut Context<Self>) {
        self.update_config(cx, |cfg| cfg.dim_inactive_panes = on);
    }

    pub(crate) fn set_auto_hide_titlebar_buttons(&mut self, on: bool, cx: &mut Context<Self>) {
        self.update_config(cx, |cfg| cfg.auto_hide_titlebar_buttons = on);
    }

    pub(crate) fn set_show_content_title(&mut self, on: bool, cx: &mut Context<Self>) {
        self.update_config(cx, |cfg| cfg.show_content_title = on);
    }

    pub(crate) fn set_cursor_blink(&mut self, on: bool, cx: &mut Context<Self>) {
        self.update_config(cx, |cfg| cfg.cursor_blink = on);
        if !on {
            for tab in &self.tabs {
                for leaf in tab.pane.terminals() {
                    leaf.update(cx, |v, cx| {
                        v.cursor_visible = true;
                        cx.notify();
                    });
                }
            }
        }
    }

    pub(crate) fn set_scrollback_limit(&mut self, lines: usize, cx: &mut Context<Self>) {
        self.update_config(cx, |cfg| {
            cfg.scrollback_limit = lines.clamp(100, crate::core::config::MAX_SCROLLBACK)
        });
        let cfg = cx.global::<Config>().clone();
        self.terminal_cursor_style = cfg.cursor_style;
        self.terminal_scrollback_limit = cfg.scrollback_limit;
        self.apply_terminal_config_to_panes(&cfg, cx);
    }

    pub(crate) fn set_new_tab_position(&mut self, pos: NewTabPosition, cx: &mut Context<Self>) {
        self.update_config(cx, |cfg| cfg.new_tab_position = pos);
    }

    pub(crate) fn set_confirm_close(
        &mut self,
        mode: crate::core::config::ConfirmClose,
        cx: &mut Context<Self>,
    ) {
        self.update_config(cx, |cfg| cfg.confirm_close = mode);
    }

    pub(crate) fn set_sidebar_auto_grouping(&mut self, on: bool, cx: &mut Context<Self>) {
        self.update_config(cx, |cfg| cfg.sidebar_auto_grouping = on);
    }

    pub(crate) fn toggle_left_panel(&mut self, cx: &mut Context<Self>) {
        self.sidebar_collapsed = !self.sidebar_collapsed;
        let collapsed = self.sidebar_collapsed;
        self.update_config(cx, |cfg| cfg.sidebar_collapsed = collapsed);
        cx.notify();
    }

    pub(crate) fn set_notify_mode(
        &mut self,
        mode: crate::core::config::NotifyMode,
        cx: &mut Context<Self>,
    ) {
        self.update_config(cx, |cfg| cfg.notify_on_command_finish = mode);
    }

    pub(crate) fn set_notify_threshold(&mut self, secs: u64, cx: &mut Context<Self>) {
        self.update_config(cx, |cfg| cfg.notify_threshold_secs = secs.clamp(1, 3600));
    }

    pub(crate) fn set_bell_mode(
        &mut self,
        mode: crate::core::config::BellMode,
        cx: &mut Context<Self>,
    ) {
        self.update_config(cx, |cfg| cfg.bell = mode);
    }

    pub(crate) fn set_restore_session(&mut self, on: bool, cx: &mut Context<Self>) {
        self.update_server_config(cx, move |config| config.restore_session = Some(on));
    }

    pub(crate) fn set_show_tray_icon(&mut self, on: bool, cx: &mut Context<Self>) {
        self.update_config(cx, |cfg| cfg.show_tray_icon = on);
    }

    pub(crate) fn set_font_thicken(&mut self, on: bool, cx: &mut Context<Self>) {
        self.update_config(cx, |cfg| cfg.font_thicken = on);
    }

    pub(crate) fn set_macos_option_as_alt(&mut self, on: bool, cx: &mut Context<Self>) {
        self.update_config(cx, |cfg| cfg.macos_option_as_alt = on);
    }

    pub(crate) fn set_mouse_hide_while_typing(&mut self, on: bool, cx: &mut Context<Self>) {
        self.update_config(cx, |cfg| cfg.mouse_hide_while_typing = on);
        crate::ui::theme::apply_cursor_hide_mode(cx);
    }

    pub(crate) fn set_focus_follows_mouse(&mut self, on: bool, cx: &mut Context<Self>) {
        self.update_config(cx, |cfg| cfg.focus_follows_mouse = on);
    }

    pub(crate) fn set_mouse_reporting(&mut self, on: bool, cx: &mut Context<Self>) {
        self.update_config(cx, |cfg| cfg.mouse_reporting = on);
        for tab in &self.tabs {
            for leaf in tab.pane.terminals() {
                leaf.update(cx, |v, cx| {
                    v.report_mouse = on;
                    cx.notify();
                });
            }
        }
    }

    pub(crate) fn set_mouse_scroll_multiplier(&mut self, mult: f32, cx: &mut Context<Self>) {
        self.update_config(cx, |cfg| {
            cfg.mouse_scroll_multiplier = mult.clamp(0.1, 10.0)
        });
    }

    pub(crate) fn set_smooth_scroll(&mut self, on: bool, cx: &mut Context<Self>) {
        self.update_config(cx, |cfg| cfg.smooth_scroll = on);
    }

    /// Panes read the modifier off the global config as each wheel event
    /// arrives, so there is nothing to push at them here.
    pub(crate) fn set_mouse_zoom_modifier(
        &mut self,
        modifier: MouseZoomModifier,
        cx: &mut Context<Self>,
    ) {
        self.update_config(cx, |cfg| cfg.mouse_zoom_modifier = modifier);
    }

    pub(crate) fn set_clipboard_trim(&mut self, on: bool, cx: &mut Context<Self>) {
        self.update_config(cx, |cfg| cfg.clipboard_trim_trailing_spaces = on);
    }

    pub(crate) fn set_copy_on_select(&mut self, on: bool, cx: &mut Context<Self>) {
        self.update_config(cx, |cfg| cfg.copy_on_select = on);
    }

    pub(crate) fn set_smart_select(&mut self, on: bool, cx: &mut Context<Self>) {
        self.update_config(cx, |cfg| cfg.smart_select = on);
    }

    pub(crate) fn set_startup_mode(
        &mut self,
        mode: crate::core::config::StartupMode,
        cx: &mut Context<Self>,
    ) {
        self.update_config(cx, |cfg| cfg.startup_mode = mode);
    }

    pub(crate) fn set_remember_window_size(&mut self, on: bool, cx: &mut Context<Self>) {
        self.update_config(cx, |cfg| cfg.remember_window_size = on);
    }

    pub(crate) fn sync_window_title(&self, window: &mut Window, cx: &App) {
        let title = WorkspaceStore::all(cx)
            .get(self.workspace)
            .filter(|w| crate::ui::machine_mirror::pane_count(cx, w).unwrap_or(0) > 0)
            .and_then(|w| crate::ui::machine_mirror::display_name(cx, w))
            .unwrap_or_else(|| "tty7".to_string());
        if *self.window_title.borrow() == title {
            return;
        }
        window.set_window_title(&title);
        *self.window_title.borrow_mut() = title;
    }

    pub(crate) fn focus_active(&self, window: &mut Window, cx: &mut App) {
        self.sync_window_title(window, cx);
        // Only where the page is drawn: with settings in a window of its own,
        // its handle focused in the workspace window is focus on nothing
        // there, and every shortcut in the workspace goes dead.
        let settings_here = self
            .settings_window
            .is_none_or(|(settings, _)| settings == window.window_handle());
        if let Some(settings) = self.settings.as_ref().filter(|_| settings_here) {
            window.focus(&settings.focus_handle, cx);
            return;
        }
        let Some(tab) = self.tabs.get(self.active) else {
            window.focus(&self.home_focus, cx);
            return;
        };
        if let Some(leaf) = tab.focus_target() {
            let handle = leaf.focus_handle(cx);
            window.focus(&handle, cx);
        }
    }

    /// Sample which pane holds focus right now and record it against the
    /// active tab.
    ///
    /// A sample only ever writes the truth, but it can only write it when
    /// there is one to read: with focus one handle off the panes it finds no
    /// leaf and leaves the field alone. That is why it is no longer the only
    /// writer (see [`Tty7App::remember_focused_leaf`]) — it stays because the
    /// callers below want the answer settled at a named moment, before a pane
    /// is detached or a tab is torn down and the layout stops being able to
    /// answer at all.
    pub(crate) fn remember_active_pane(&mut self, window: &Window, cx: &App) {
        let active = self.active;
        if let Some(tab) = self.tabs.get_mut(active) {
            if let Some(leaf) = tab.pane.focused_leaf(window, cx) {
                tab.last_focused = Some(leaf.entity_id());
            }
        }
    }

    /// Record `leaf` as the pane its tab comes back to, as focus arrives in it.
    ///
    /// Sampling at switch time asks which leaf holds focus *at that instant*,
    /// and by then focus is routinely somewhere else: the switcher's own
    /// search input, the sidebar, a pane
    /// restored and never clicked. The sample then wrote nothing and the tab
    /// kept a stale pane — or the `None` it was born with — and came back to
    /// its first leaf instead of the one the reader was working in (#843).
    ///
    /// Focus-in is the one moment that knows the answer without having to
    /// guess when to look, so it is the primary writer now. The tab is found
    /// by the leaf rather than assumed to be the active one: a pane dragged
    /// into another tab is focused after the move, and it is the tab holding
    /// it now that has to remember it.
    pub(crate) fn remember_focused_leaf(&mut self, leaf: gpui::EntityId) {
        remember_leaf_in(&mut self.tabs, leaf);
    }

    /// Toggle fullscreen, and say how to leave it on the way in.
    ///
    /// Only on the way in, and only from the action: entering is an instant in
    /// which the window buttons disappear, and a window that starts fullscreen
    /// because the setting says so is not a surprise anybody needs explaining.
    /// The chord comes from the keymap rather than from a string, because it is
    /// `F11` on Windows and Linux, `Cmd+Enter` on macOS, and either of them may
    /// have been rebound.
    ///
    /// The hint carries an id of its own, which is what keeps a held-down
    /// `F11` to one notice rather than a column of identical ones: pushing
    /// under an id already on screen replaces that one. Leaving through the
    /// action takes it back too, so a quick in-and-out does not leave the way
    /// out on screen after it has been taken. Leaving some other way — a
    /// window manager with a chord of its own — just lets it time out, which
    /// is a second or two of a stale notice and not worth watching every
    /// frame for.
    fn toggle_fullscreen(&self, window: &mut Window, cx: &mut App) {
        let entering = !window.is_fullscreen();
        let had_controls = window_controls_w(window) > 0.;
        window.toggle_fullscreen();
        window.remove_notification::<FullscreenHint>(cx);
        // Nothing disappeared where there were no buttons to begin with, so
        // there is nothing to explain.
        if !entering || !had_controls {
            return;
        }
        let hint = match crate::ui::home::key_hint("ToggleFullscreen", cx) {
            Some(chord) => t_fmt(L10nKey::AppFullscreenEntered, &[("key", &chord)]),
            // Rebound to nothing at all: still worth saying the buttons are gone,
            // just without naming a key that would not work.
            None => t(L10nKey::AppFullscreenEnteredNoKey).to_string(),
        };
        window.push_notification(
            gpui::component::notification::Notification::new()
                .id::<FullscreenHint>()
                .message(hint),
            cx,
        );
    }

    fn focused_leaf(&self, window: &Window, cx: &App) -> Option<Entity<TerminalView>> {
        self.tabs
            .get(self.active)
            .and_then(|tab| tab.pane.focused_or_first(window, cx))
    }

    fn focus_leaf(&self, leaf: &PaneSlot, window: &mut Window, cx: &mut App) {
        let handle = leaf.focus_handle(cx);
        window.focus(&handle, cx);
    }

    fn land_pane(
        &mut self,
        slot_id: gpui::EntityId,
        pending: &Entity<crate::ui::pending_pane::PendingPane>,
        parts: Result<crate::terminal::view::ShellParts, String>,
        font_size: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let parts = match parts {
            Ok(parts) => parts,
            Err(reason) => {
                let retry = pending.update(cx, |p, cx| {
                    p.fail(reason, cx);
                    p.next_auto_retry()
                });
                if let Some(delay) = retry {
                    let pending = pending.clone();
                    cx.spawn_in(window, async move |this, cx| {
                        cx.background_executor().timer(delay).await;
                        let _ = this.update_in(cx, |app, window, cx| {
                            let still_there = app.tabs.iter().any(|tab| {
                                tab.pane.leaves().iter().any(|l| l.entity_id() == slot_id)
                            });
                            // Try Again got there first, or the tab is gone.
                            if !still_there || !pending.read(cx).is_failed() {
                                return;
                            }
                            pending.update(cx, |p, cx| p.retrying(cx));
                            start_pane_attach(pending.clone(), window, cx);
                        });
                    })
                    .detach();
                }
                return;
            }
        };
        let still_there = self
            .tabs
            .iter()
            .any(|tab| tab.pane.leaves().iter().any(|l| l.entity_id() == slot_id));
        if !still_there {
            return;
        }
        let was_focused = pending.read(cx).focus_handle.contains_focused(window, cx);
        let view = build_terminal_view(parts, font_size, window, cx);
        let slot = PaneSlot::Ready(view.clone());
        if let Some(command) = pending.update(cx, |pending, _| pending.run_on_land.take()) {
            crate::ui::agent_launch::run_when_ready(&slot, command, cx);
        }
        replace_leaf_in(&mut self.tabs, slot_id, slot.clone());
        if was_focused {
            self.focus_leaf(&slot, window, cx);
        }
        self.save_session(cx);
        cx.notify();
    }

    fn new_tab_insert_at(&self, cx: &App) -> usize {
        match cx.global::<Config>().new_tab_position {
            NewTabPosition::AfterCurrent => (self.active + 1).min(self.tabs.len()),
            NewTabPosition::End => self.tabs.len(),
        }
    }

    pub(crate) fn new_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let source = self
            .tabs
            .get(self.active)
            .and_then(|tab| tab.pane.focused_or_first(window, cx))
            .and_then(|view| {
                let view = view.read(cx);
                let remote = view
                    .remote_context()
                    .filter(|remote| remote.kind() == RemoteKind::Ssh)?;
                Some((remote, view.cwd()))
            });
        if let Some((remote, cwd)) = source {
            let line = remote
                .argv
                .iter()
                .map(|arg| tty7_common::shell_quote::quote_for_shell(arg, None))
                .collect::<Vec<_>>()
                .join(" ");
            let group = self
                .sidebar_group_keys(cx)
                .get(self.active)
                .cloned()
                .flatten();
            self.create_tab(cwd, None, Some(line), group, window, cx);
        } else {
            self.new_tab_with_shell(None, window, cx);
        }
    }

    pub(crate) fn new_tab_at(
        &mut self,
        cwd: std::path::PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let group = self
            .sidebar_group_keys(cx)
            .get(self.active)
            .cloned()
            .flatten();
        self.create_tab(Some(cwd), None, None, group, window, cx);
    }

    pub(crate) fn new_tab_running(
        &mut self,
        cwd: std::path::PathBuf,
        command: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let group = self
            .sidebar_group_keys(cx)
            .get(self.active)
            .cloned()
            .flatten();
        self.create_tab(Some(cwd), None, Some(command), group, window, cx);
    }

    pub(crate) fn new_tab_with_shell(
        &mut self,
        shell: Option<ShellLaunch>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cwd = self.tabs.get(self.active).and_then(|t| {
            t.pane
                .focused_or_first(window, cx)
                .and_then(|leaf| leaf.read(cx).spawnable_cwd())
        });
        let group = self
            .sidebar_group_keys(cx)
            .get(self.active)
            .cloned()
            .flatten();
        self.create_tab(cwd, shell, None, group, window, cx);
    }

    /// A shell taken out of the new-tab menu, wherever the ⌥ key said to put
    /// it.
    pub(crate) fn open_shell(
        &mut self,
        shell: Option<ShellLaunch>,
        at: SpawnWhere,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match at {
            SpawnWhere::NewTab => self.new_tab_with_shell(shell, window, cx),
            SpawnWhere::Split => self.split_into(Axis::Horizontal, Some(shell), window, cx),
        }
    }

    pub(crate) fn create_tab(
        &mut self,
        cwd: Option<std::path::PathBuf>,
        shell: Option<ShellLaunch>,
        command: Option<String>,
        group: Option<crate::ui::groups::GroupKey>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use tty7_client::v1::*;
        let target = WorkspaceStore::remote_ref(cx, self.workspace)
            .map_or(self.workspace, |remote| remote.workspace);
        let request = CreateTabRequest {
            workspace_id: Some(target.to_string()),
            at: Some(self.new_tab_insert_at(cx) as u32),
            group_id: group
                .as_ref()
                .and_then(|group| group.pinned())
                .map(|id| id.to_string()),
            auto_group: group
                .as_ref()
                .and_then(|group| group.auto())
                .cloned()
                .map(|source| AutoGroupKey {
                    source: Some(source),
                }),
            source: Some(TabSource {
                source: Some(tab_source::Source::Start(PaneStart {
                    cwd: cwd.map(|path| path.to_string_lossy().into_owned()),
                    shell,
                    size: Some(TerminalSize {
                        cols: Some(80),
                        rows: Some(24),
                        cell_w: 8,
                        cell_h: 17,
                    }),
                })),
            }),
        };
        self.create_terminal(
            terminal_open::Target::CreateTab(request),
            command,
            window,
            cx,
        );
    }

    fn create_terminal(
        &mut self,
        target: tty7_client::v1::terminal_open::Target,
        command: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use tty7_client::v1::{TerminalMode, TerminalOpen, terminal_open};
        if !self.guard_local_spawn(window, cx) {
            return;
        }
        let Some(host) = crate::ui::host_registry::HostRegistry::lookup(cx, self.spawn_host(cx))
        else {
            return;
        };
        let at = match &target {
            terminal_open::Target::CreateTab(request) => request.at.unwrap() as usize,
            _ => self.active,
        };
        let failure = if matches!(target, terminal_open::Target::SplitPane(_)) {
            L10nKey::AppSplitPaneFailed
        } else {
            L10nKey::AppOpenTerminalFailed
        };
        let workspace = self.workspace;
        let pane_workspace = self.window_workspace(cx);
        let route = crate::terminal::PaneRoute::for_workspace(pane_workspace.as_ref());
        let config = crate::terminal::remote::terminal_config_from_user(cx.global::<Config>());
        let queue = self.terminal_creation.clone();
        cx.spawn_in(window, async move |this, cx| {
            let _creating = queue.lock_owned().await;
            if this
                .update_in(cx, |app, _, _| app.creating_terminal = true)
                .is_err()
            {
                return;
            }
            let mut client = (*host.client).clone();
            let result = crate::core::server::runtime()
                .spawn(async move {
                    let session = tty7_client::terminal::Session::open(
                        &mut client,
                        TerminalOpen {
                            target: Some(target),
                            mode: Some(TerminalMode::Control as i32),
                            allow_remote_clipboard_write: route
                                .spec()
                                .is_none_or(|spec| spec.remote_clipboard_write),
                        },
                    )
                    .await?;
                    let created = session.created.clone().unwrap();
                    let pane = created.pane.clone().unwrap();
                    let pane_id = pane.id.as_ref().unwrap().parse().unwrap();
                    let terminal = crate::terminal::RemoteTerminal::from_session(
                        session,
                        &route,
                        crate::terminal::TermSize::new(80, 24),
                        pane,
                        config,
                    );
                    Ok::<_, tonic::Status>((
                        created,
                        crate::terminal::view::ShellParts {
                            terminal,
                            pane_id,
                            workspace: pane_workspace,
                            owner: Some(workspace),
                        },
                    ))
                })
                .await
                .unwrap_or_else(|error| Err(tonic::Status::internal(error.to_string())));
            let refresh = this.update_in(cx, |app, window, cx| {
                app.creating_terminal = false;
                let current_host = app.spawn_host(cx);
                if app.workspace != workspace
                    || !crate::ui::host_registry::HostRegistry::lookup(cx, host.id)
                        .is_some_and(|current| Arc::ptr_eq(&current, &host))
                {
                    return current_host;
                }
                match result {
                    Ok((created, parts)) => {
                        app.startup_error = None;
                        app.creation_revision =
                            Some((host.info.instance.clone().unwrap(), created.revision));
                        let id = parts.pane_id;
                        let slot =
                            PaneSlot::Ready(build_terminal_view(parts, app.font_size, window, cx));
                        let mut existing = std::collections::HashMap::new();
                        for tab in &app.tabs {
                            for leaf in tab.pane.leaves() {
                                if let Some(id) = leaf.pane_id(cx) {
                                    existing.insert(id, leaf);
                                }
                            }
                        }
                        existing.insert(id, slot.clone());
                        let data = created.tab.unwrap();
                        let tab_id = data.id.as_ref().unwrap().parse().unwrap();
                        let index = app.tabs.iter().position(|tab| tab.tree_id.get() == tab_id);
                        let mut tab = index
                            .map(|index| app.tabs.remove(index))
                            .unwrap_or_else(|| Tab::new(Pane::Empty));
                        let mut state = host.state.read().unwrap().clone();
                        let state = Arc::make_mut(&mut state);
                        state
                            .panes
                            .retain(|pane| pane.id != created.pane.as_ref().unwrap().id);
                        state.panes.push(created.pane.unwrap());
                        tab.pane = app.server_layout(
                            data.layout.as_ref().unwrap(),
                            tab.pane,
                            &mut existing,
                            state,
                            window,
                            cx,
                        );
                        tab.tree_id.set(tab_id);
                        tab.name = data.name;
                        tab.group.set(data.group_id.map(|id| id.parse().unwrap()));
                        *tab.auto_group.borrow_mut() = data.auto_group;
                        let index = index.unwrap_or(at).min(app.tabs.len());
                        app.tabs.insert(index, tab);
                        app.active = index;
                        app.maximized = None;
                        app.focus_leaf(&slot, window, cx);
                        if let Some(command) = command {
                            crate::ui::agent_launch::run_when_ready(&slot, command, cx);
                        }
                        app.save_session(cx);
                        cx.notify();
                    }
                    Err(error) => {
                        let text = t_fmt(failure, &[("error", &error.to_string())]);
                        app.startup_error = Some(text.clone().into());
                        window.push_notification(crate::ui::host_ops::failure(text, &error), cx);
                    }
                }
                current_host
            });
            if let Ok(host) = refresh {
                gpui::AsyncApp::update(cx, |cx| crate::ui::tree_sync::on_state(cx, host, true));
            }
        })
        .detach();
    }

    pub(crate) fn split(&mut self, axis: Axis, window: &mut Window, cx: &mut Context<Self>) {
        self.split_into(axis, None, window, cx);
    }

    /// `spawn` of `None` is what ⌘D has always done: copy the pane being split
    /// — same shell, or the same host dialled again. A `Some` names the new
    /// pane outright, which is how a row taken out of the new-tab menu with ⌥
    /// held lands beside the current pane instead of in a tab of its own.
    pub(crate) fn split_into(
        &mut self,
        axis: Axis,
        spawn: Option<Option<ShellLaunch>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.split_slot(axis, spawn, None, window, cx);
    }

    pub(crate) fn split_slot(
        &mut self,
        axis: Axis,
        spawn: Option<Option<ShellLaunch>>,
        command: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use tty7_client::v1::*;
        let Some(target) = self
            .tabs
            .get(self.active)
            .and_then(|tab| tab.pane.focused_or_first(window, cx))
        else {
            return;
        };
        let target = target.read(cx);
        let shell = spawn.unwrap_or_else(|| target.shell_spec());
        let start = PaneStart {
            cwd: target
                .spawnable_cwd()
                .map(|path| path.to_string_lossy().into_owned()),
            shell,
            size: Some(TerminalSize {
                cols: Some(80),
                rows: Some(24),
                cell_w: 8,
                cell_h: 17,
            }),
        };
        let request = SplitPaneRequest {
            pane_id: Some(target.pane_id.to_string()),
            axis: Some(match axis {
                Axis::Horizontal => SplitAxis::Horizontal,
                Axis::Vertical => SplitAxis::Vertical,
            } as i32),
            ratio: Some(0.5),
            first: Some(false),
            start: Some(start),
        };
        self.create_terminal(
            terminal_open::Target::SplitPane(request),
            command,
            window,
            cx,
        );
    }

    fn close_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(view) = self.focused_leaf(window, cx) else {
            return;
        };
        let id = view.read(cx).pane_id;
        if let Some(reason) = self.leaf_close_reason(&view, cx) {
            self.ask_before_closing(CloseTarget::Pane(id), reason, window, cx);
        } else {
            self.close_pane_by_id(id, window, cx);
        }
    }

    fn close_pane_by_id(&self, id: uuid::Uuid, window: &mut Window, cx: &mut Context<Self>) {
        let Some(client) = crate::ui::tree_sync::control_for(cx, self.spawn_host(cx)) else {
            return;
        };
        cx.spawn_in(window, async move |this, cx| {
            let result = crate::core::server::runtime()
                .spawn(async move {
                    client
                        .rpc
                        .clone()
                        .close_pane(tty7_client::v1::ClosePaneRequest {
                            pane_id: Some(id.to_string()),
                        })
                        .await
                })
                .await
                .unwrap_or_else(|error| Err(tonic::Status::internal(error.to_string())));
            if let Err(error) = result {
                let _ = this.update_in(cx, |_, window, cx| {
                    window.push_notification(error.to_string(), cx)
                });
            }
        })
        .detach();
    }

    fn cycle_pane(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let leaves = match self.tabs.get(self.active) {
            Some(tab) => tab.pane.leaves(),
            None => return,
        };
        if leaves.len() < 2 {
            return;
        }
        self.maximized = None;
        let current = leaves
            .iter()
            .position(|l| l.contains_focused(window, cx))
            .unwrap_or(0);
        let next = if forward {
            (current + 1) % leaves.len()
        } else {
            (current + leaves.len() - 1) % leaves.len()
        };
        let leaf = leaves[next].clone();
        self.focus_leaf(&leaf, window, cx);
        cx.notify();
    }

    fn focus_pane_dir(&mut self, dir: Dir, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(self.active) else {
            return;
        };
        let Some(from) = tab.pane.focused_leaf(window, cx) else {
            return;
        };
        let back = tab.focus_origin(from.entity_id(), dir);
        let Some(target) = tab.pane.neighbor_in_dir(dir, back, window, cx) else {
            return;
        };
        let live: Vec<gpui::EntityId> = tab.pane.leaves().iter().map(|l| l.entity_id()).collect();
        let (from, to) = (from.entity_id(), target.entity_id());
        let active = self.active;
        if let Some(tab) = self.tabs.get_mut(active) {
            tab.remember_focus_origin(from, to, dir, &live);
        }
        self.maximized = None;
        self.focus_leaf(&target, window, cx);
        cx.notify();
    }

    fn resize_pane(&mut self, dir: Dir, window: &mut Window, cx: &mut Context<Self>) {
        let changed = self
            .tabs
            .get(self.active)
            .is_some_and(|tab| tab.pane.resize_focused_pane(dir, RESIZE_STEP, window, cx));
        if changed {
            self.save_split_ratios(cx);
            cx.notify();
        }
    }

    fn swap_pane(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let (from, len) = match self.tabs.get(self.active) {
            Some(tab) => (tab.pane.focused_index(window, cx), tab.pane.leaves().len()),
            None => return,
        };
        if len < 2 {
            return;
        }
        let from = from.unwrap_or(0);
        let to = if forward {
            (from + 1) % len
        } else {
            (from + len - 1) % len
        };
        let leaves = self.tabs[self.active].pane.leaves();
        self.drop_pane(
            leaves[from].entity_id(),
            crate::ui::pane_drag::DropZone::Swap(leaves[to].entity_id()),
            window,
            cx,
        );
    }

    /// The patch of the layout a pane being dragged would land on, lit up.
    ///
    /// Also records that landing as the one a drop would take, so the drop and
    /// the highlight can never disagree: a zone the tree refuses to carry out
    /// is neither drawn nor remembered, and releasing over it does nothing.
    fn pane_landing(&self, window: &Window, cx: &App) -> Option<gpui::AnyElement> {
        use crate::ui::pane_drag;

        let from = pane_drag::lifted(&self.pane_drag)?;
        let area = self.pane_area.get()?;
        let tab = self.tabs.get(self.active)?;
        let leaves = tab.pane.leaves();
        let slot = leaves.iter().find(|l| l.entity_id() == from)?;
        let bounds = pane_drag::leaf_bounds(&tab.pane, area);
        let zone = pane_drag::zone_at(area, &bounds, window.mouse_position())?;
        // The zone comes back naming its target by position, which only means
        // anything against this frame's leaves. Drawn against the panes here,
        // and remembered as the panes so the drop that reads it back a frame
        // later is looking for the same ones.
        let here = zone.map(|i| leaves.get(i).cloned())?;
        let pinned = zone.map(|i| leaves.get(i).map(|l| l.entity_id()))?;
        let rect = pane_drag::landing(&tab.pane, slot, here, area)?;
        pane_drag::set_landing(&self.pane_drag, pinned);

        let accent = cx.theme().drag_border;
        Some(
            div()
                .absolute()
                .left(rect.origin.x - area.origin.x)
                .top(rect.origin.y - area.origin.y)
                .w(rect.size.width)
                .h(rect.size.height)
                .rounded(px(6.))
                .border_2()
                .border_color(accent)
                .bg(accent.opacity(0.15))
                .into_any_element(),
        )
    }

    /// The patch of the layout a tab held over it would be grafted into, lit
    /// up — and, while that is on offer, the sidebar held still underneath it.
    ///
    /// A tab is dragged with the same grip that reorders it, so the two
    /// readings share one gesture: over the sidebar it is a
    /// reorder, out over the panes it is a merge. Suspending the reorder is
    /// what keeps the drop from being both.
    fn tab_landing(&self, window: &Window, cx: &App) -> Option<gpui::AnyElement> {
        self.tab_merge.set(None);
        let dragged = crate::ui::reorder::dragged_tab(&self.reorder);
        let offer = dragged.and_then(|id| self.tab_landing_rect(id, window));
        crate::ui::reorder::suspend(&self.reorder, offer.is_some());
        let (zone, rect) = offer?;
        let area = self.pane_area.get()?;
        self.tab_merge.set(Some((dragged?, zone)));

        let accent = cx.theme().drag_border;
        Some(
            div()
                .absolute()
                .left(rect.origin.x - area.origin.x)
                .top(rect.origin.y - area.origin.y)
                .w(rect.size.width)
                .h(rect.size.height)
                .rounded(px(6.))
                .border_2()
                .border_color(accent)
                .bg(accent.opacity(0.15))
                .into_any_element(),
        )
    }

    /// Where the tab `id` would land in the tab on screen, if it can land there
    /// at all — it cannot land in itself, and there is nothing to land in while
    /// a pane is zoomed over the layout.
    fn tab_landing_rect(
        &self,
        id: uuid::Uuid,
        window: &Window,
    ) -> Option<(
        crate::ui::pane_drag::DropZone<gpui::EntityId>,
        Bounds<Pixels>,
    )> {
        use crate::ui::pane_drag;

        if self.maximized.is_some() {
            return None;
        }
        let area = self.pane_area.get()?;
        let host = self.tabs.get(self.active)?;
        if host.tree_id.get() == id {
            return None;
        }
        let sub = &self.tabs.iter().find(|t| t.tree_id.get() == id)?.pane;
        let leaves = host.pane.leaves();
        let bounds = pane_drag::leaf_bounds(&host.pane, area);
        let zone = pane_drag::tab_zone_at(area, &bounds, window.mouse_position())?;
        // Named by pane rather than by position for the drop a frame later,
        // the same way a pane drag's landing is.
        let here = zone.map(|i| leaves.get(i).cloned())?;
        let pinned = zone.map(|i| leaves.get(i).map(|l| l.entity_id()))?;
        let rect = pane_drag::graft_landing(&host.pane, sub, here, area)?;
        Some((pinned, rect))
    }

    /// Merges a dragged tab into the tab on screen, where the last painted
    /// frame said it would go.
    ///
    /// The panes come across as they were arranged, and the tab they came from
    /// goes away with them — nothing is killed and nothing is respawned, so a
    /// shell mid-command carries on through the move. What the source tab held
    /// besides panes is the tab's own: its name goes, and its overlays come
    /// along only where the tab receiving them has none of its own to lose.
    fn merge_tab(
        &mut self,
        source: uuid::Uuid,
        zone: crate::ui::pane_drag::DropZone<gpui::EntityId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::ui::pane_drag::DropZone;
        use tty7_client::v1::*;
        self.pane_hover.set(None);
        let Some(host) = self.tabs.get(self.active) else {
            return;
        };
        let (target, dir) = match zone {
            DropZone::Edge(dir) => (
                merge_tabs_request::Target::ToTabId(host.tree_id.get().to_string()),
                dir,
            ),
            DropZone::Side(id, dir) => {
                let Some(id) = host
                    .pane
                    .leaves()
                    .iter()
                    .find(|slot| slot.entity_id() == id)
                    .and_then(|slot| slot.pane_id(cx))
                else {
                    return;
                };
                (merge_tabs_request::Target::ToPaneId(id.to_string()), dir)
            }
            DropZone::Swap(_) => return,
        };
        let Some(client) = crate::ui::tree_sync::control_for(cx, self.spawn_host(cx)) else {
            return;
        };
        let request = MergeTabsRequest {
            tab_id: Some(source.to_string()),
            target: Some(target),
            axis: Some(match dir.axis() {
                Axis::Horizontal => SplitAxis::Horizontal,
                Axis::Vertical => SplitAxis::Vertical,
            } as i32),
            first: Some(dir.leads()),
        };
        cx.spawn_in(window, async move |this, cx| {
            let result = crate::core::server::runtime()
                .spawn(async move { client.rpc.clone().merge_tabs(request).await })
                .await
                .unwrap_or_else(|error| Err(tonic::Status::internal(error.to_string())));
            if let Err(error) = result {
                let _ = this.update_in(cx, |_, window, cx| {
                    window.push_notification(error.to_string(), cx)
                });
            }
        })
        .detach();
    }

    /// The caret where a pane dropped in the sidebar becomes a tab of its own.
    ///
    /// The reverse of grafting a tab in, and read the same way: offered only
    /// when the drop would change something, which for a detach means the pane
    /// has somewhere to leave. The last pane in a tab is already a tab, so
    /// nothing lights up for it.
    fn detach_caret(&self, window: &Window, cx: &App) -> Option<gpui::AnyElement> {
        self.pane_detach.set(None);
        let pane = crate::ui::pane_drag::lifted(&self.pane_drag)?;
        let tab = self.tabs.get(self.active)?;
        if tab.pane.leaves().len() < 2 {
            return None;
        }
        if !tab.pane.leaves().iter().any(|l| l.entity_id() == pane) {
            return None;
        }
        // The pane's own landing is read later in the frame and answers nothing
        // while the pointer is up here, so the two are never both on offer;
        // the drop takes this one first regardless.
        let (at, caret) = self.detach_slot(window)?;
        self.pane_detach.set(Some((pane, at)));

        let accent = cx.theme().drag_border;
        Some(
            div()
                .absolute()
                .left(caret.origin.x)
                .top(caret.origin.y)
                .w(caret.size.width)
                .h(caret.size.height)
                .rounded_full()
                .bg(accent)
                .into_any_element(),
        )
    }

    /// The sidebar insertion gap and caret under the pointer.
    fn detach_slot(&self, window: &Window) -> Option<(usize, Bounds<Pixels>)> {
        if !self.sidebar_open() {
            return None;
        }
        let pointer = window.mouse_position();
        let mut drawn: Vec<_> = self
            .sidebar_slots
            .borrow()
            .iter()
            .enumerate()
            .filter(|(_, bounds)| bounds.size.width > px(0.) && bounds.size.height > px(0.))
            .map(|(index, bounds)| (index, *bounds))
            .collect();
        drawn.sort_by(|(_, a), (_, b)| a.origin.y.as_f32().total_cmp(&b.origin.y.as_f32()));
        let top = drawn.first()?.1.origin.y - px(6.);
        let left = drawn.iter().map(|(_, b)| b.origin.x).reduce(Pixels::min)?;
        let right = drawn
            .iter()
            .map(|(_, b)| b.origin.x + b.size.width)
            .reduce(Pixels::max)?;
        let band = Bounds {
            origin: point(left, top),
            size: size(
                right - left,
                (window.viewport_size().height - top).max(px(0.)),
            ),
        };
        if !band.contains(&pointer) {
            return None;
        }
        let rows: Vec<_> = drawn.iter().map(|(_, bounds)| *bounds).collect();
        let (gap, caret) = crate::ui::pane_drag::insertion(&rows, pointer)?;
        let at = drawn
            .get(gap)
            .map(|(index, _)| *index)
            .unwrap_or(self.tabs.len());
        Some((at, caret))
    }

    /// Takes a dragged pane out of its tab and gives it one of its own, where
    /// the last painted frame's caret said.
    ///
    /// Nothing is spawned and nothing is killed: the pane that leaves is the
    /// same pane, still running whatever it was running.
    fn detach_pane(
        &mut self,
        pane: gpui::EntityId,
        at: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use tty7_client::v1::*;
        self.pane_hover.set(None);
        let Some(tab) = self.tabs.get(self.active) else {
            return;
        };
        if tab.pane.leaves().len() < 2 {
            return;
        }
        let Some(id) = tab
            .pane
            .leaves()
            .iter()
            .find(|slot| slot.entity_id() == pane)
            .and_then(|slot| slot.pane_id(cx))
        else {
            return;
        };
        let Some(client) = crate::ui::tree_sync::control_for(cx, self.spawn_host(cx)) else {
            return;
        };
        let workspace = self.workspace;
        let target =
            WorkspaceStore::remote_ref(cx, workspace).map_or(workspace, |remote| remote.workspace);
        let request = CreateTabRequest {
            workspace_id: Some(target.to_string()),
            at: Some(at as u32),
            group_id: None,
            auto_group: None,
            source: Some(TabSource {
                source: Some(tab_source::Source::Existing(ExistingPane {
                    pane_id: Some(id.to_string()),
                    cwd: None,
                })),
            }),
        };
        cx.spawn_in(window, async move |this, cx| {
            let result = crate::core::server::runtime()
                .spawn(async move { client.rpc.clone().create_tab(request).await })
                .await
                .unwrap_or_else(|error| Err(tonic::Status::internal(error.to_string())));
            let _ = this.update_in(cx, |app, window, cx| {
                if app.workspace != workspace {
                    return;
                }
                match result {
                    Ok(response) => {
                        let id = response.into_inner().id.unwrap().parse().unwrap();
                        app.activate_tree_tab(id, window, cx);
                    }
                    Err(error) => window.push_notification(error.to_string(), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Puts a dragged pane down where the last painted frame said it would go.
    ///
    /// Both ends of the drop are named by pane rather than by position, so a
    /// pane that closed between the frame that offered the landing and this one
    /// leaves the drop with nothing to land against, and it is refused.
    fn drop_pane(
        &mut self,
        from: gpui::EntityId,
        zone: crate::ui::pane_drag::DropZone<gpui::EntityId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::ui::pane_drag::DropZone;
        use tty7_client::v1::*;
        self.pane_hover.set(None);
        let Some(tab) = self.tabs.get(self.active) else {
            return;
        };
        let leaves = tab.pane.leaves();
        let pane_id = |id| {
            leaves
                .iter()
                .find(|slot| slot.entity_id() == id)
                .and_then(|slot| slot.pane_id(cx))
        };
        let Some(id) = pane_id(from) else {
            return;
        };
        let Some(client) = crate::ui::tree_sync::control_for(cx, self.spawn_host(cx)) else {
            return;
        };
        let (swap, target) = match zone {
            DropZone::Swap(other) => {
                let Some(other) = pane_id(other) else {
                    return;
                };
                (
                    Some(SwapPanesRequest {
                        pane_id: Some(id.to_string()),
                        other_pane_id: Some(other.to_string()),
                    }),
                    None,
                )
            }
            DropZone::Side(other, dir) => {
                let Some(other) = pane_id(other) else {
                    return;
                };
                (
                    None,
                    Some((move_pane_request::Target::ToPaneId(other.to_string()), dir)),
                )
            }
            DropZone::Edge(dir) => (
                None,
                Some((
                    move_pane_request::Target::ToTabId(tab.tree_id.get().to_string()),
                    dir,
                )),
            ),
        };
        cx.spawn_in(window, async move |this, cx| {
            let result = crate::core::server::runtime()
                .spawn(async move {
                    let mut rpc = client.rpc.clone();
                    if let Some(swap) = swap {
                        rpc.swap_panes(swap).await
                    } else {
                        let (target, dir) = target.unwrap();
                        rpc.move_pane(MovePaneRequest {
                            pane_id: Some(id.to_string()),
                            target: Some(target),
                            axis: Some(match dir.axis() {
                                Axis::Horizontal => SplitAxis::Horizontal,
                                Axis::Vertical => SplitAxis::Vertical,
                            } as i32),
                            first: Some(dir.leads()),
                        })
                        .await
                    }
                })
                .await
                .unwrap_or_else(|error| Err(tonic::Status::internal(error.to_string())));
            if let Err(error) = result {
                let _ = this.update_in(cx, |_, window, cx| {
                    window.push_notification(error.to_string(), cx)
                });
            }
        })
        .detach();
    }

    /// Activates the tab carrying `id`. A workspace this window just switched
    /// to hydrates its tabs asynchronously, so when the tab is not here yet the
    /// request is parked and claimed on the frame it arrives.
    pub(crate) fn activate_tree_tab(
        &mut self,
        id: uuid::Uuid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.tabs.iter().position(|t| t.tree_id.get() == id) {
            Some(index) => self.activate(index, window, cx),
            None => self.pending_tab = Some(id),
        }
    }

    fn claim_pending_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(want) = self.pending_tab else {
            return;
        };
        let Some(index) = self.tabs.iter().position(|t| t.tree_id.get() == want) else {
            return;
        };
        self.pending_tab = None;
        self.activate(index, window, cx);
    }

    /// Declare to the pane registry which terminals are on screen this
    /// frame: the active tab's, nobody else's. Stated per frame rather than
    /// maintained at every tab operation.
    /// Entity ids only — reading the entities here would put them into the
    /// window's tracked set, which is exactly what the registry routes
    /// around.
    fn declare_displayed_panes(&self, cx: &App) {
        let active = self.active;
        crate::terminal::view::declare_displayed(
            cx,
            self.tabs.iter().enumerate().flat_map(|(i, tab)| {
                tab.pane
                    .leaves()
                    .into_iter()
                    .filter_map(move |slot| Some((slot.terminal()?.entity_id(), i == active)))
            }),
        );
    }

    /// The neighbouring tab in sidebar order, wrapping at
    /// the ends — no switcher, no MRU (#867). "Shows" matters with the
    /// sidebar grouping tabs: the next row is not always the next index.
    fn cycle_tab(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let order = self.visual_tab_order();
        if let Some(next) = step_in_order(&order, self.active, forward) {
            self.activate(next, window, cx);
        }
    }

    /// Move the active tab up or down within its sidebar group, wrapping at
    /// either end. Group membership is independent of the tab's position.
    fn move_tab(&mut self, down: bool, cx: &mut Context<Self>) {
        let run = self.tab_run(self.active, cx);
        if let Some(permutation) = one_slot_move(&run, self.tabs.len(), self.active, down) {
            self.apply_tab_order(&permutation, cx);
        }
    }

    pub(crate) fn activate(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index < self.tabs.len() && index != self.active {
            self.remember_active_pane(window, cx);
            // Zoom rides with its tab (#599): stash the outgoing tab's zoom
            // and bring the incoming tab's back. The clears elsewhere (drag,
            // split, close) still stand — those genuinely reshape what was
            // zoomed; merely looking at another tab does not.
            if let Some(outgoing) = self.tabs.get_mut(self.active) {
                outgoing.zoomed = self.maximized.take();
            }
            self.active = index;
            self.maximized = self.tabs[index].zoomed.take().filter(|leaf| {
                // The zoomed pane may have exited while its tab was away —
                // a stale entity must not come back as the zoom.
                self.tabs[index]
                    .pane
                    .leaves()
                    .iter()
                    .any(|l| l.entity_id() == leaf.entity_id())
            });
            self.sidebar_reveal
                .set(Some(self.tabs[index].tree_id.get()));
            self.focus_active(window, cx);
            self.save_session(cx);
            cx.notify();
        }
    }

    /// Whether tab `index` has a pane zoomed over hidden siblings — what the
    /// chrome marks so the state is readable without toggling it (#752).
    ///
    /// Zoom rides with its tab (#599): the active tab's lives in
    /// `self.maximized`, every other tab's is parked in `Tab::zoomed`. Either
    /// can name a pane that exited while nobody was looking, which is why the
    /// answer is asked of the layout rather than of the handle alone.
    pub(crate) fn tab_is_zoomed(&self, index: usize) -> bool {
        let Some(tab) = self.tabs.get(index) else {
            return false;
        };
        let zoom = match index == self.active {
            true => self.maximized.as_ref(),
            false => tab.zoomed.as_ref(),
        };
        zoom.is_some_and(|zoom| {
            tab.pane
                .zoom_hides_siblings(|slot| slot.entity_id() == zoom.entity_id())
        })
    }

    /// Zoom the pane being worked in over its siblings, or put the layout back.
    ///
    /// Both directions name the pane outright rather than leaving it to
    /// whatever holds focus at the instant the toggle lands (#869). Un-zooming
    /// hands the tab the pane that was zoomed as its answer before focusing it:
    /// that pane was the only one on screen to work in, and the tab's memory is
    /// written by focus-in alone, which nothing promises has caught up. Zooming
    /// with focus off the panes — the switcher just closed, the sidebar — takes
    /// the pane the tab remembers, the one switching back to it would focus,
    /// and not whichever leaf the layout happens to list first.
    fn toggle_maximize(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(leaf) = self.maximized.take() {
            remember_leaf_in(&mut self.tabs, leaf.entity_id());
            self.focus_active(window, cx);
            cx.notify();
            return;
        }
        let Some(tab) = self.tabs.get(self.active) else {
            return;
        };
        if tab.pane.leaves().len() < 2 {
            return;
        }
        let leaf = tab
            .pane
            .focused_leaf(window, cx)
            .or_else(|| tab.focus_target())
            .and_then(|slot| slot.terminal().cloned());
        if let Some(leaf) = leaf {
            let handle = leaf.read(cx).focus_handle.clone();
            self.maximized = Some(leaf);
            window.focus(&handle, cx);
            cx.notify();
        }
    }

    pub(crate) fn close_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.close_tab_inner(index, false, window, cx);
    }

    fn close_tab_inner(
        &mut self,
        index: usize,
        confirmed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if index >= self.tabs.len() {
            return;
        }
        if !confirmed && let Some(reason) = self.tab_close_reason(index, cx) {
            let id = self.tabs[index].tree_id.get();
            self.ask_before_closing(CloseTarget::Tab(id), reason, window, cx);
            return;
        }
        let id = self.tabs[index].tree_id.get().to_string();
        let Some(client) = crate::ui::tree_sync::control_for(cx, self.spawn_host(cx)) else {
            return;
        };
        cx.spawn_in(window, async move |this, cx| {
            let result = crate::core::server::runtime()
                .spawn(async move {
                    client
                        .rpc
                        .clone()
                        .close_tab(tty7_client::v1::CloseTabRequest { tab_id: Some(id) })
                        .await
                })
                .await
                .unwrap_or_else(|error| Err(tonic::Status::internal(error.to_string())));
            if let Err(error) = result {
                let _ = this.update_in(cx, |_, window, cx| {
                    window.push_notification(error.to_string(), cx)
                });
            }
        })
        .detach();
    }

    pub(crate) fn close_other_tabs(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_other_tabs_inner(index, false, window, cx);
    }

    /// Which of the tabs at `indices` a bulk close takes: all but the ones
    /// whose connection asked to be warned about.
    fn bulk_closable(&self, indices: impl Iterator<Item = usize>, cx: &App) -> Vec<usize> {
        indices.filter(|&i| !self.tab_has_warn_ssh(i, cx)).collect()
    }

    /// Under [`ConfirmClose::Always`](crate::core::config::ConfirmClose::Always)
    /// a bulk close is asked about once, for all the tabs it takes; one dialog
    /// per tab would be a question nobody can answer. Answers whether the
    /// question went up, in which case the close waits for it.
    fn ask_before_bulk_close(
        &mut self,
        target: CloseTarget,
        count: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let always =
            cx.global::<Config>().confirm_close == crate::core::config::ConfirmClose::Always;
        if !always || count == 0 {
            return false;
        }
        self.ask_before_closing(target, CloseReason::Tabs(count), window, cx);
        true
    }

    fn close_other_tabs_inner(
        &mut self,
        index: usize,
        confirmed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if index >= self.tabs.len() {
            return;
        }
        if !confirmed {
            let count = self
                .bulk_closable((0..self.tabs.len()).filter(|&i| i != index), cx)
                .len();
            let keep = CloseTarget::OtherTabs(self.tabs[index].tree_id.get());
            if self.ask_before_bulk_close(keep, count, window, cx) {
                return;
            }
        }
        // A bulk close skips the tabs whose profile asked to be warned about,
        // and closes the rest outright — one dialog per tab is not a question
        // anyone can answer, and only the first would ever get asked. It
        // deliberately does *not* skip merely busy tabs: on a working window
        // that is most of them, and a menu item that quietly closes nothing is
        // worse than one that closes what it says.
        for i in (0..self.tabs.len()).rev() {
            if i == index || self.tab_has_warn_ssh(i, cx) {
                continue;
            }
            self.close_tab_inner(i, true, window, cx);
        }
    }

    pub(crate) fn close_tabs_below(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_tabs_below_inner(index, false, window, cx);
    }

    fn close_tabs_below_inner(
        &mut self,
        index: usize,
        confirmed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut below: Vec<_> = self
            .visual_tab_order()
            .into_iter()
            .skip_while(|&i| i != index)
            .skip(1)
            .collect();
        if !confirmed && let Some(tab) = self.tabs.get(index) {
            let count = self.bulk_closable(below.iter().copied(), cx).len();
            let from = CloseTarget::TabsBelow(tab.tree_id.get());
            if self.ask_before_bulk_close(from, count, window, cx) {
                return;
            }
        }
        // Same bargain as `close_other_tabs`.
        below.sort_unstable();
        for i in below.into_iter().rev() {
            if self.tab_has_warn_ssh(i, cx) {
                continue;
            }
            self.close_tab_inner(i, true, window, cx);
        }
    }

    pub(crate) fn mark_tab_unread(&mut self, index: usize, cx: &mut Context<Self>) {
        use crate::ui::agent_display::AgentStatus;
        let Some(tab) = self.tabs.get(index) else {
            return;
        };
        let refocus = (index == self.active).then(|| tab.focus_target()).flatten();
        for leaf in tab.pane.terminals() {
            let refocus_incoming =
                refocus.as_ref().map(|s| s.entity_id()) == Some(leaf.entity_id());
            leaf.update(cx, |view, cx| {
                if view.agent_session().map(|s| s.status()) == Some(AgentStatus::Done) {
                    view.mark_agent_result_unread(refocus_incoming, cx);
                    cx.notify();
                }
            });
        }
        cx.notify();
    }

    /// A tab's working directory, spelled for the clipboard.
    ///
    /// A cwd on this machine is re-spelled with this OS's separators, because
    /// what goes on the clipboard is meant to be pasted into a shell and a
    /// mixed-separator path is not one Windows will take. A remote pane's cwd
    /// keeps the spelling its own machine uses — it is already native over
    /// there. Both "Copy working directory" entry points (the app-menu action
    /// and the tab context menu) come through here so the two cannot drift.
    pub(crate) fn tab_cwd_text(&self, index: usize, window: &Window, cx: &App) -> Option<String> {
        let leaf = self.tabs.get(index)?.pane.focused_or_first(window, cx)?;
        let view = leaf.read(cx);
        let cwd = view.cwd()?;
        Some(match view.local_cwd().is_some() {
            true => crate::ui::path_display::native_separators(&cwd)
                .display()
                .to_string(),
            false => cwd.display().to_string(),
        })
    }

    pub(crate) fn copy_active_cwd(&mut self, window: &Window, cx: &mut Context<Self>) {
        if let Some(text) = self.tab_cwd_text(self.active, window, cx) {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
        }
    }

    pub(crate) fn tab_agent_session(
        &self,
        index: usize,
        window: &Window,
        cx: &App,
    ) -> Option<(Entity<TerminalView>, TabAgentSession)> {
        let leaf = self.tabs.get(index)?.pane.focused_or_first(window, cx)?;
        let view = leaf.read(cx);
        view.agent()?;
        let session = TabAgentSession {
            session_id: view.agent_session().and_then(|s| s.session_id),
        };
        Some((leaf, session))
    }

    pub(crate) fn copy_agent_session_id(
        &mut self,
        index: usize,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(id) = self
            .tab_agent_session(index, window, cx)
            .and_then(|(_, s)| s.session_id)
        {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(id));
        }
    }

    pub(crate) fn check_for_updates_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        crate::core::update::spawn_check_forced(cx);
        self.open_settings_section(SettingsSection::About, window, cx);
    }

    pub(crate) fn apply_tab_order(&mut self, order: &[usize], cx: &mut Context<Self>) {
        if order.len() != self.tabs.len() || order.iter().enumerate().all(|(i, &o)| i == o) {
            return;
        }
        let Some(client) = crate::ui::tree_sync::control_for(cx, self.spawn_host(cx)) else {
            return;
        };
        let workspace = WorkspaceStore::remote_ref(cx, self.workspace)
            .map_or(self.workspace, |remote| remote.workspace);
        let tab_ids = order
            .iter()
            .map(|&index| self.tabs[index].tree_id.get().to_string())
            .collect();
        crate::core::server::runtime().spawn(async move {
            if let Err(error) = client
                .rpc
                .clone()
                .set_tab_order(tty7_client::v1::SetTabOrderRequest {
                    workspace_id: Some(workspace.to_string()),
                    tab_ids,
                })
                .await
            {
                log::warn!("tab reorder failed: {error}");
            }
        });
    }

    /// Opens a rename box on the current name, selected and focused, so the
    /// first thing typed replaces it.
    pub(crate) fn rename_box(
        current: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        let input = crate::ui::prefill::filled_box(current, window, cx);
        input.update(cx, |state, cx| state.focus(window, cx));
        input
    }

    pub(crate) fn start_rename(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.tabs.get(index).is_none() {
            return;
        }
        let current = self.tabs[index].label(cx);
        let prefill = current.to_string();
        let input = Self::rename_box(current, window, cx);
        let subs = vec![cx.subscribe_in(
            &input,
            window,
            |this, _input, ev: &InputEvent, window, cx| match ev {
                InputEvent::PressEnter { .. } | InputEvent::Blur => this.commit_rename(window, cx),
                _ => {}
            },
        )];
        self.renaming = Some(Renaming {
            tab: self.tabs[index].tree_id.get(),
            input,
            prefill,
            _subs: subs,
        });
        cx.notify();
    }

    pub(crate) fn start_workspace_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current =
            crate::ui::machine_mirror::display_name_for(cx, self.workspace).unwrap_or_default();
        let input = Self::rename_box(current, window, cx);
        let subs = vec![cx.subscribe_in(
            &input,
            window,
            |this, _input, ev: &InputEvent, window, cx| match ev {
                InputEvent::PressEnter { .. } | InputEvent::Blur => {
                    this.commit_workspace_rename(window, cx)
                }
                _ => {}
            },
        )];
        self.workspace_rename = Some(WorkspaceRename { input, _subs: subs });
        cx.notify();
    }

    pub(crate) fn commit_workspace_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(rename) = self.workspace_rename.take() else {
            return;
        };
        let value = rename.input.read(cx).value().trim().to_string();
        let id = self.workspace;
        crate::ui::tree_sync::rename_workspace(cx, id, (!value.is_empty()).then_some(value));
        crate::ui::windows::refresh_menu(cx);
        self.sync_window_title(window, cx);
        self.focus_active(window, cx);
        cx.notify();
    }

    fn commit_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(renaming) = self.renaming.take() else {
            return;
        };
        let value = renaming.input.read(cx).value();
        match rename_outcome(&value, &renaming.prefill) {
            Rename::Unchanged => {
                self.focus_active(window, cx);
                cx.notify();
                return;
            }
            outcome => {
                let name = match outcome {
                    Rename::Named(name) => Some(name),
                    _ => None,
                };
                if let Some(client) = crate::ui::tree_sync::control_for(cx, self.spawn_host(cx)) {
                    crate::core::server::runtime().spawn(async move {
                        if let Err(error) = client
                            .rpc
                            .clone()
                            .rename_tab(tty7_client::v1::RenameTabRequest {
                                tab_id: Some(renaming.tab.to_string()),
                                name,
                            })
                            .await
                        {
                            log::warn!("tab rename failed: {error}");
                        }
                    });
                }
            }
        }
        self.save_session(cx);
        crate::ui::windows::refresh_menu(cx);
        self.focus_active(window, cx);
        cx.notify();
    }

    pub(crate) fn reset_settings_value(
        &mut self,
        title: L10nKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let defaults = Config::default();
        match title {
            L10nKey::SettingsDimInactivePanes => {
                self.set_dim_inactive_panes(defaults.dim_inactive_panes, cx)
            }
            L10nKey::SettingsAutoHideTitlebarButtons => {
                self.set_auto_hide_titlebar_buttons(defaults.auto_hide_titlebar_buttons, cx)
            }
            L10nKey::SettingsShowContentTitle => {
                self.set_show_content_title(defaults.show_content_title, cx)
            }
            L10nKey::SettingsCursorBlink => self.set_cursor_blink(defaults.cursor_blink, cx),
            L10nKey::SettingsCursorShape => self.set_cursor_style(defaults.cursor_style, cx),
            L10nKey::SettingsPromptCursorShape => {
                self.set_prompt_cursor_style(defaults.prompt_cursor_style, cx)
            }
            L10nKey::SettingsScrollback => self.set_scrollback_limit(defaults.scrollback_limit, cx),
            L10nKey::SettingsNewTabPosition => {
                self.set_new_tab_position(defaults.new_tab_position, cx)
            }
            L10nKey::SettingsConfirmClose => self.set_confirm_close(defaults.confirm_close, cx),
            L10nKey::SettingsSidebarGrouping => {
                self.set_sidebar_auto_grouping(defaults.sidebar_auto_grouping, cx)
            }
            L10nKey::SettingsNotifyOnCommandFinish => {
                self.set_notify_mode(defaults.notify_on_command_finish, cx)
            }
            L10nKey::SettingsNotifyThreshold => {
                self.set_notify_threshold(defaults.notify_threshold_secs, cx)
            }
            L10nKey::SettingsTerminalBell => self.set_bell_mode(defaults.bell, cx),
            L10nKey::SettingsRestoreLastLayout => self.set_restore_session(true, cx),
            L10nKey::SettingsShowTrayIcon => self.set_show_tray_icon(defaults.show_tray_icon, cx),
            L10nKey::SettingsMobileAccess => self.set_mobile_access(false, cx),
            L10nKey::SettingsOptionAsMeta => {
                self.set_macos_option_as_alt(defaults.macos_option_as_alt, cx)
            }
            L10nKey::SettingsHideMouseWhileTyping => {
                self.set_mouse_hide_while_typing(defaults.mouse_hide_while_typing, cx)
            }
            L10nKey::SettingsFocusFollowsMouse => {
                self.set_focus_follows_mouse(defaults.focus_follows_mouse, cx)
            }
            L10nKey::SettingsReportMouseToApps => {
                self.set_mouse_reporting(defaults.mouse_reporting, cx)
            }
            L10nKey::SettingsScrollSpeed => {
                self.set_mouse_scroll_multiplier(defaults.mouse_scroll_multiplier, cx)
            }
            L10nKey::SettingsSmoothScroll => self.set_smooth_scroll(defaults.smooth_scroll, cx),
            L10nKey::SettingsMouseZoom => {
                self.set_mouse_zoom_modifier(defaults.mouse_zoom_modifier, cx)
            }
            L10nKey::SettingsMouseRightClick => {
                self.update_config(cx, |cfg| cfg.mouse_right_click = defaults.mouse_right_click)
            }
            L10nKey::SettingsTrimTrailingSpaces => {
                self.set_clipboard_trim(defaults.clipboard_trim_trailing_spaces, cx)
            }
            L10nKey::SettingsCopyJoinWrapped => {
                self.update_config(cx, |c| c.copy_join_wrapped = defaults.copy_join_wrapped)
            }
            L10nKey::SettingsCopyOnSelect => self.set_copy_on_select(defaults.copy_on_select, cx),
            L10nKey::SettingsSmartSelection => self.set_smart_select(defaults.smart_select, cx),
            L10nKey::SettingsStartupWindow => self.set_startup_mode(defaults.startup_mode, cx),
            L10nKey::SettingsRememberWindowSize => {
                self.set_remember_window_size(defaults.remember_window_size, cx)
            }
            L10nKey::SettingsCheckUpdatesOnLaunch => {
                self.set_check_for_updates(defaults.check_for_updates, cx)
            }
            L10nKey::SettingsAutoDownload => {
                self.set_auto_download_updates(defaults.auto_download_updates, cx)
            }
            L10nKey::SettingsUpdateChannel => self.set_update_channel(defaults.update_channel, cx),
            L10nKey::DetectUrls => self.set_link_url(defaults.link_url, cx),
            L10nKey::ForwardSshLoopbackLinks => {
                self.set_ssh_loopback_forward(defaults.ssh_loopback_forward, cx)
            }
            L10nKey::SettingsVerifyHostKeys => {
                self.set_verify_host_keys(defaults.verify_host_keys, cx)
            }
            L10nKey::WarnBeforeClosing => {
                self.set_ssh_warn_on_close(defaults.ssh_warn_on_close, cx)
            }
            L10nKey::SettingsLanguage => self.set_gui_language(
                Self::normalize_gui_language(&defaults.gui_language),
                window,
                cx,
            ),
            L10nKey::SettingsFontSize => self.reset_font_size(cx),
            L10nKey::SettingsUiFontSize => self.reset_ui_font_size(cx),
            L10nKey::SettingsLineHeight => self.reset_line_height(cx),
            L10nKey::SettingsFontFamily => {
                self.commit_font_family(defaults.font_family.clone(), cx)
            }
            L10nKey::SettingsBoldFont => self.commit_font_family_emphasis(
                true,
                crate::ui::settings::font_default_label().to_string(),
                cx,
            ),
            L10nKey::SettingsItalicFont => self.commit_font_family_emphasis(
                false,
                crate::ui::settings::font_default_label().to_string(),
                cx,
            ),
            L10nKey::SettingsUiFontFamily => self.commit_ui_font_family(
                crate::ui::settings::ui_font_default_label().to_string(),
                window,
                cx,
            ),
            L10nKey::SettingsSyncWithSystem => {
                self.set_theme_follow_system(defaults.theme_follow_system, window, cx)
            }
            L10nKey::SettingsLegiblePalette => {
                self.set_theme_legible_palette(defaults.theme_legible_palette, window, cx)
            }
            L10nKey::SettingsOpacity => {
                self.update_config(cx, |cfg| cfg.window_opacity = None);
                apply_theme(Some(window), cx);
            }
            L10nKey::SettingsBlur => {
                self.update_config(cx, |cfg| cfg.window_blur = None);
                apply_theme(Some(window), cx);
            }
            #[cfg(target_os = "windows")]
            L10nKey::SettingsBackdrop => {
                self.set_window_backdrop(defaults.window_backdrop, window, cx)
            }
            L10nKey::SettingsFontLigatures => self.set_font_ligatures(
                defaults
                    .font_features
                    .as_ref()
                    .is_some_and(|f| f.is_calt_enabled() == Some(true)),
                cx,
            ),
            L10nKey::SettingsProgram => self.update_server_config(cx, |cfg| cfg.shell = None),
            L10nKey::SettingsArguments => self.update_server_config(cx, |cfg| {
                if let Some(shell) = &mut cfg.shell {
                    shell.args.clear();
                }
            }),
            L10nKey::SettingsStartIn => self.update_server_config(cx, |cfg| {
                cfg.working_directory.as_mut().unwrap().strategy = Default::default()
            }),
            L10nKey::SettingsCustomPath => self.update_server_config(cx, |cfg| {
                cfg.working_directory.as_mut().unwrap().path.clear()
            }),
            L10nKey::SettingsAppHttpProxy => {
                self.update_config(cx, |cfg| cfg.http_proxy = defaults.http_proxy.clone())
            }
            _ => return,
        }
        self.refresh_settings_controls(title, window, cx);
    }

    pub(crate) fn refresh_settings_controls(
        &mut self,
        title: L10nKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut subs = Vec::new();
        match title {
            L10nKey::SettingsProgram | L10nKey::SettingsArguments => {
                let (program, args, _) = self.build_shell_inputs(&mut subs, window, cx);
                if let Some(s) = self.active_settings_mut() {
                    s.shell_program_input = program;
                    s.shell_args_input = args;
                }
            }
            L10nKey::SettingsCustomPath => {
                let value = self
                    .server_config
                    .as_ref()
                    .map(|config| config.working_directory.as_ref().unwrap().path.clone())
                    .unwrap_or_default();
                if let Some(s) = self.active_settings() {
                    s.wd_path_input
                        .clone()
                        .update(cx, |s, cx| s.set_value(value, window, cx));
                }
            }
            L10nKey::SettingsAppHttpProxy => {
                let value = self.build_http_proxy_input(&mut subs, window, cx);
                if let Some(s) = self.active_settings_mut() {
                    s.http_proxy_input = value;
                }
            }
            _ => {}
        }
        if let Some(s) = self.active_settings_mut() {
            s._subs.extend(subs);
        }
        cx.notify();
    }

    /// Settings opens in a window of its own, beside the workspace rather
    /// than over it. Asked for again while that window is up, it comes to the
    /// front — a second ⌘, is someone looking for the window, not asking to
    /// close it.
    fn toggle_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((handle, _)) = self.settings_window {
            if handle
                .update(cx, |_, window, _| window.activate_window())
                .is_ok()
            {
                return;
            }
            // The window went away without telling us.
            self.settings_window = None;
            self.settings = None;
        }
        if self.settings.is_some() {
            self.close_settings_checked(window, cx);
            return;
        }
        self.remember_active_pane(window, cx);
        if cfg!(test) {
            self.build_settings_state(window, cx);
            return;
        }
        self.open_settings_window_then(window, cx, None);
    }

    fn open_settings_window_then(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: Option<SettingsFollowUp>,
    ) {
        let owner = window.window_handle();
        let app = cx.entity();
        // Deferred: the new window's state is built by updating this entity,
        // which cannot happen while this call still holds it.
        cx.defer(move |cx| {
            let options = crate::ui::settings_window::window_options(cx);
            let opened = gpui::open_window(options, cx, |window, cx| {
                app.update(cx, |this, cx| {
                    this.build_settings_state(window, cx);
                    if let Some(then) = then {
                        then(this, window, cx);
                    }
                });
                cx.new(|cx| crate::ui::settings_window::SettingsWindow::new(&app, window, cx))
            });
            match opened {
                Ok((handle, _)) => app.update(cx, |this, _| {
                    this.settings_window = Some((handle.into(), owner));
                }),
                Err(e) => {
                    log::error!("failed to open the settings window: {e}");
                    app.update(cx, |this, cx| {
                        this.settings = None;
                        cx.notify();
                    });
                }
            }
        });
    }

    /// Every family the settings font menus offer, with the configured ones
    /// kept even when the system no longer has them — a menu that cannot show
    /// the current value cannot say what it is.
    fn settings_font_names(cx: &App) -> Vec<String> {
        let cfg = cx.global::<Config>();
        let mut names = cx.text_system().all_font_names();
        for configured in [
            Some(&cfg.font_family),
            cfg.ui_font_family.as_ref(),
            cfg.font_family_bold.as_ref(),
            cfg.font_family_italic.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            if !names.contains(configured) {
                names.push(configured.clone());
            }
        }
        names.sort_unstable();
        names.dedup();
        names
    }

    /// Build the settings page's state against `window` — the window it will
    /// be drawn in, which owns its inputs' focus.
    fn build_settings_state(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let focus_handle = cx.focus_handle();
        let mut subs = Vec::new();
        let font_names = std::rc::Rc::new(Self::settings_font_names(cx));
        let (shell_program_input, shell_args_input, wd_path_input) =
            self.build_shell_inputs(&mut subs, window, cx);
        let http_proxy_input = self.build_http_proxy_input(&mut subs, window, cx);
        // One query box for whichever popover is open — a theme list or a
        // font list — since only one is ever open at a time.
        // Shared by every searchable dropdown on the page, so the hint is the
        // generic one; without it the field was a bare caret under the list.
        let menu_query =
            cx.new(|cx| InputState::new(window, cx).placeholder(t(L10nKey::SearchTheme)));
        subs.push(
            cx.subscribe_in(&menu_query, window, |this, input, ev, _w, cx| {
                if matches!(ev, InputEvent::Change) {
                    // A new query starts from the top; the clear that opens a
                    // popover keeps the row it opened on.
                    let typed = !input.read(cx).value().is_empty();
                    if let Some(s) = this.active_settings_mut().filter(|_| typed) {
                        s.menu_hi = 0;
                    }
                    cx.notify();
                }
            }),
        );
        let agent_query =
            cx.new(|cx| InputState::new(window, cx).placeholder(t(L10nKey::SettingsSearchAgents)));
        subs.push(
            cx.subscribe_in(&agent_query, window, |_this, _i, ev, _w, cx| {
                if matches!(ev, InputEvent::Change) {
                    cx.notify();
                }
            }),
        );
        let settings_search = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t(crate::ui::i18n::L10nKey::SearchSettings))
        });
        subs.push(
            cx.subscribe_in(&settings_search, window, |this, _i, ev, _w, cx| {
                if matches!(ev, InputEvent::Change) {
                    this.autoselect_settings_search(cx);
                    if let Some(s) = this.active_settings_mut() {
                        s.reveal_first_hit.set(true);
                    }
                    cx.notify();
                }
            }),
        );

        let shortcut_search = cx
            .new(|cx| InputState::new(window, cx).placeholder(t(L10nKey::SettingsSearchShortcuts)));
        subs.push(
            cx.subscribe_in(&shortcut_search, window, |_, _, ev, _, cx| {
                if matches!(ev, InputEvent::Change) {
                    cx.notify();
                }
            }),
        );

        let ssh_filter = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t(crate::ui::i18n::L10nKey::FilterHosts))
        });
        subs.push(
            cx.subscribe_in(&ssh_filter, window, |_this, _i, ev, _w, cx| {
                if matches!(ev, InputEvent::Change) {
                    cx.notify();
                }
            }),
        );

        let content_scroll = gpui::ScrollHandle::new();
        content_scroll.set_offset(self.last_settings_location.1);
        let search_anchor = gpui::ScrollAnchor::for_handle(content_scroll.clone());

        self.settings = Some(SettingsState {
            focus_handle: focus_handle.clone(),
            section: self.last_settings_location.0,
            search: settings_search,
            shortcut_search,
            modified_only: false,
            search_active: false,
            search_return_offset: self.last_settings_location.1,
            search_selection: 0,
            search_rows: std::cell::RefCell::new(None),
            focused_setting: None,
            content_scroll,
            search_anchor,
            reveal_first_hit: Cell::new(false),
            font_names,
            shell_program_input,
            shell_args_input,
            wd_path_input,
            http_proxy_input,
            theme_editor: None,
            theme_draft: None,
            theme_draft_error: None,
            save_error: None,
            saved_config: cx.global::<Config>().clone(),
            menu: None,
            menu_query,
            menu_hi: 0,
            menu_scroll: gpui::ScrollHandle::new(),
            focused: std::cell::RefCell::new(None),
            kb_conflict: None,
            recording: None,
            rebinding_note: None,
            ssh_form: None,
            ssh_open: None,
            ssh_show_all: false,
            ssh_confirm_remove: false,
            ssh_copied: None,
            mobile_pairing: None,
            mobile_paired: None,
            mobile_copied: false,
            mobile_starting: false,
            mobile_host: crate::ui::host_ops::HostId::LOCAL,
            mobile_status: None,
            mobile_devices: Vec::new(),
            mobile_error: None,
            mobile_pair_pending: false,
            ssh_filter,
            ssh_collapsed_groups: std::collections::HashSet::new(),
            ssh_list_scroll: gpui::ScrollHandle::new(),
            agent_hooks_host: crate::ui::host_ops::HostId::LOCAL,
            agent_hooks_states: crate::ui::settings::AgentHooksView::Loading,
            agent_hooks_seq: 0,
            agent_hooks_note: None,
            agent_query,
            agent_list_scroll: gpui::ScrollHandle::new(),
            agent_show_all: false,
            agent_touched: std::collections::HashSet::new(),
            agent_busy: std::collections::HashSet::new(),
            _subs: subs,
        });
        let search_focus = self
            .settings
            .as_ref()
            .map(|s| s.search.read(cx).focus_handle(cx));
        match search_focus {
            Some(handle) => window.focus(&handle, cx),
            None => window.focus(&focus_handle, cx),
        }
        self.rebuild_theme_editor(window, cx);
        self.ensure_agent_hooks_loaded(cx);
        self.ensure_mobile_loaded(cx);
        cx.notify();
    }

    pub(crate) fn normalize_gui_language(code: &str) -> &'static str {
        crate::ui::i18n::find_language(code)
            .map(|lang| lang.code)
            .unwrap_or_else(crate::ui::i18n::default_language_code)
    }

    pub(crate) fn set_gui_language(
        &mut self,
        code: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let code = Self::normalize_gui_language(code);
        {
            let cfg = cx.global_mut::<Config>();
            cfg.gui_language = code.to_string();
        }
        set_locale(code);
        self.persist_settings_config(cx);
        set_menus(cx);
        // Explorer reads its menu wording from the registry, so it is the one
        // surface a language change does not reach on its own. No-op unless
        // the user installed the context menu, and off Windows entirely.
        crate::core::explorer_context_menu::refresh_labels();
        self.refresh_locale_state(window, cx);
        crate::ui::windows::WindowRegistry::refresh_locale(cx, Some(self.workspace));
    }

    pub(crate) fn refresh_locale_state(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sidebar_search.update(cx, |state, cx| {
            state.set_placeholder(t(L10nKey::SearchTabs), window, cx)
        });
        if let Some(s) = self.active_settings() {
            s.search.update(cx, |state, cx| {
                state.set_placeholder(t(L10nKey::SearchSettings), window, cx)
            });
            s.ssh_filter.update(cx, |state, cx| {
                state.set_placeholder(t(L10nKey::FilterHosts), window, cx)
            });
            s.shortcut_search.update(cx, |state, cx| {
                state.set_placeholder(t(L10nKey::SettingsSearchShortcuts), window, cx)
            });
            s.agent_query.update(cx, |state, cx| {
                state.set_placeholder(t(L10nKey::SettingsSearchAgents), window, cx)
            });
            s.shell_args_input.update(cx, |state, cx| {
                state.set_placeholder(t(L10nKey::AppPlaceholderNone), window, cx)
            });
            if !cfg!(windows) {
                s.shell_program_input.update(cx, |state, cx| {
                    state.set_placeholder(t(L10nKey::AppPlaceholderLoginShell), window, cx)
                });
            }
        }
        cx.notify();
    }

    fn build_shell_inputs(
        &mut self,
        subs: &mut Vec<Subscription>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Entity<InputState>, Entity<InputState>, Entity<InputState>) {
        let (shell_program, shell_args) = match self
            .server_config
            .as_ref()
            .and_then(|config| config.shell.as_ref())
        {
            // Quote each argument back into field text rather than joining on
            // spaces: `join(" ")` cannot spell an argument that contains one,
            // so a perfectly legal `"args": ["-c", "echo hi"]` in config.json
            // refilled as three words and re-committed as three argv the moment
            // the field lost focus — the user never typed a thing (#551).
            // `join_shell_args` quotes only what needs it, and `commit_shell`'s
            // matching `split_shell_args` parses it back losslessly.
            Some(s) => (s.program.clone().unwrap(), join_shell_args(&s.args)),
            None => (String::new(), String::new()),
        };
        let wd_path = self
            .server_config
            .as_ref()
            .map(|config| config.working_directory.as_ref().unwrap().path.clone())
            .unwrap_or_default();
        let platform_default = if cfg!(windows) {
            "PowerShell"
        } else {
            t(L10nKey::AppPlaceholderLoginShell)
        };
        let shell_program_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(platform_default)
                .default_value(shell_program)
        });
        let shell_args_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t(L10nKey::AppPlaceholderNone))
                .default_value(shell_args)
        });
        let wd_path_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("/path/to/directory")
                .default_value(wd_path)
        });
        let commit_shell = |this: &mut Self, ev: &InputEvent, cx: &mut Context<Self>| {
            if matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                this.commit_shell(cx);
            }
        };
        let commit_wd = |this: &mut Self, ev: &InputEvent, cx: &mut Context<Self>| {
            if matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                this.commit_working_directory_path(cx);
            }
        };
        subs.push(
            cx.subscribe_in(&shell_program_input, window, move |this, _i, ev, _w, cx| {
                commit_shell(this, ev, cx)
            }),
        );
        subs.push(
            cx.subscribe_in(&shell_args_input, window, move |this, _i, ev, _w, cx| {
                commit_shell(this, ev, cx)
            }),
        );
        subs.push(
            cx.subscribe_in(&wd_path_input, window, move |this, _i, ev, _w, cx| {
                commit_wd(this, ev, cx)
            }),
        );
        (shell_program_input, shell_args_input, wd_path_input)
    }

    fn build_http_proxy_input(
        &mut self,
        subs: &mut Vec<Subscription>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        let value = cx.global::<Config>().http_proxy.clone().unwrap_or_default();
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("http://127.0.0.1:7890")
                .default_value(value)
        });
        subs.push(
            cx.subscribe_in(&input, window, move |this, _i, ev, _w, cx| {
                if matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    this.commit_http_proxy(cx);
                }
            }),
        );
        input
    }

    fn commit_http_proxy(&mut self, cx: &mut Context<Self>) {
        let Some(value) = self
            .active_settings()
            .map(|s| s.http_proxy_input.read(cx).value().trim().to_string())
        else {
            return;
        };
        // Keep an unusable value out of `config.json`. The row renders a hint
        // under the input, so the typo does not silently vanish either.
        if !value.is_empty() && !tty7_common::proxy::is_valid_manual(&value) {
            cx.notify();
            return;
        }
        let value = (!value.is_empty()).then_some(value);
        let cfg = cx.global_mut::<Config>();
        if cfg.http_proxy == value {
            return;
        }
        cfg.http_proxy = value;
        self.persist_settings_config(cx);
        cx.notify();
    }

    pub(crate) fn close_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(s) = self.settings.take() {
            self.last_settings_location = (
                s.section,
                if s.search_active {
                    s.search_return_offset
                } else {
                    s.content_scroll.offset()
                },
            );
            match self.settings_window.take() {
                // `window` is the settings window here, so the workspace is
                // reached through its handle — after this update lets go of
                // both it and this entity.
                Some((settings, owner)) => {
                    let app = cx.entity().downgrade();
                    cx.defer(move |cx| {
                        let _ = settings.update(cx, |_, window, _| window.remove_window());
                        let _ = owner.update(cx, |_, window, cx| {
                            window.activate_window();
                            let _ = app.update(cx, |this, cx| this.focus_active(window, cx));
                        });
                    });
                }
                None => self.focus_active(window, cx),
            }
            cx.notify();
        }
    }

    pub(crate) fn has_settings(&self) -> bool {
        self.settings.is_some()
    }

    /// The settings window was closed out from under its state — its owner
    /// is going away, or the window was removed without passing through
    /// `close_settings`. Drop the state without trying to hand focus back.
    pub(crate) fn forget_settings_window(&mut self, cx: &mut Context<Self>) {
        if self.settings_window.take().is_some() {
            self.settings = None;
            cx.notify();
        }
    }

    pub(crate) fn open_settings_section(
        &mut self,
        section: SettingsSection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_settings_then(window, cx, move |this, window, cx| {
            this.navigate_settings(section, None, window, cx)
        });
    }

    /// Open settings (or bring its window forward) and then run `then` against
    /// the window the page is drawn in, once its state exists. Anything that
    /// builds inputs for the page — loading a form — has to run there: an
    /// input belongs to the window it was made in.
    pub(crate) fn open_settings_then(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) {
        if let Some((handle, _)) = self.settings_window {
            let app = cx.entity().downgrade();
            cx.defer(move |cx| {
                let _ = handle.update(cx, |_, window, cx| {
                    window.activate_window();
                    let _ = app.update(cx, |this, cx| then(this, window, cx));
                });
            });
            return;
        }
        if self.settings.is_none() {
            self.remember_active_pane(window, cx);
            if !cfg!(test) {
                self.open_settings_window_then(window, cx, Some(Box::new(then)));
                return;
            }
            self.build_settings_state(window, cx);
        }
        then(self, window, cx);
    }

    /// Close settings, then run `then` in the workspace window — where a tab it
    /// opens belongs, whichever window the request came from.
    pub(crate) fn close_settings_then(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let owner = self.settings_window.map(|(_, owner)| owner);
        self.close_settings(window, cx);
        match owner {
            None => then(self, window, cx),
            Some(owner) => {
                let app = cx.entity().downgrade();
                cx.defer(move |cx| {
                    let _ = owner.update(cx, |_, window, cx| {
                        let _ = app.update(cx, |this, cx| then(this, window, cx));
                    });
                });
            }
        }
    }

    /// Resolve a pending form before performing both parts of an external
    /// navigation. Opening the page and loading its form must be one action.
    pub(crate) fn open_ssh_profile_form(
        &mut self,
        profile: crate::core::ssh::profile::SshProfile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.with_settings_edits_resolved(window, cx, move |this, window, cx| {
            this.open_settings_then(window, cx, move |this, window, cx| {
                this.navigate_settings(SettingsSection::Ssh, None, window, cx);
                this.ssh_form_load(&profile, window, cx);
            });
        });
    }

    pub(crate) fn open_ssh_profile_in_settings(
        &mut self,
        id: uuid::Uuid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.with_settings_edits_resolved(window, cx, move |this, window, cx| {
            // Read after resolving edits, so saving and reopening the same
            // profile cannot load a snapshot from before that save.
            if let Some(profile) = cx
                .global::<Config>()
                .ssh_profiles
                .iter()
                .find(|p| p.id == id)
                .cloned()
            {
                this.open_ssh_profile_form(profile, window, cx);
            } else {
                this.open_settings_section(SettingsSection::Ssh, window, cx);
            }
        });
    }

    pub(crate) fn open_ssh_profile_new_from_target(
        &mut self,
        target: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut profile = crate::core::ssh::profile::SshProfile::new(String::new());
        if let Some(qc) = crate::core::ssh::profile::parse_quick_connect(&target) {
            profile.port = qc.port_or_default();
            profile.host = qc.host;
            if let Some(user) = qc.user {
                profile.user = user;
            }
            if profile.name.is_empty() {
                profile.name = profile.host.clone();
            }
        }
        self.open_ssh_profile_form(profile, window, cx);
    }

    pub(crate) fn commit_font_family(&mut self, family: String, cx: &mut Context<Self>) {
        self.font_family = family.clone();
        for tab in &self.tabs {
            for leaf in tab.pane.terminals() {
                let family = family.clone();
                leaf.update(cx, |v, cx| v.set_font_family(family, cx));
            }
        }
        let cfg = cx.global_mut::<Config>();
        cfg.font_family = family;
        self.persist_settings_config(cx);
        cx.notify();
    }

    pub(crate) fn commit_font_family_emphasis(
        &mut self,
        bold: bool,
        name: String,
        cx: &mut Context<Self>,
    ) {
        let family = (name != crate::ui::settings::font_default_label()).then_some(name);
        for tab in &self.tabs {
            for leaf in tab.pane.terminals() {
                let family = family.clone();
                leaf.update(cx, |v, cx| {
                    if bold {
                        v.set_font_family_bold(family, cx);
                    } else {
                        v.set_font_family_italic(family, cx);
                    }
                });
            }
        }
        if bold {
            self.font_family_bold = family.clone();
        } else {
            self.font_family_italic = family.clone();
        }
        let cfg = cx.global_mut::<Config>();
        if bold {
            cfg.font_family_bold = family;
        } else {
            cfg.font_family_italic = family;
        }
        self.persist_settings_config(cx);
        cx.notify();
    }

    pub(crate) fn commit_ui_font_family(
        &mut self,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let family = (name != crate::ui::settings::ui_font_default_label()).then_some(name);
        let cfg = cx.global_mut::<Config>();
        if cfg.ui_font_family == family {
            return;
        }
        cfg.ui_font_family = family;
        self.persist_settings_config(cx);
        apply_theme(Some(window), cx);
        cx.refresh_windows();
        cx.notify();
    }

    fn reload_from_config(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        apply_theme(Some(window), cx);
        let config = cx.global::<Config>().clone();
        if config.cursor_style != self.terminal_cursor_style
            || config.scrollback_limit != self.terminal_scrollback_limit
        {
            self.terminal_cursor_style = config.cursor_style;
            self.terminal_scrollback_limit = config.scrollback_limit;
            self.apply_terminal_config_to_panes(&config, cx);
        }
        let (font_size, line_height, font_family, font_fallbacks, font_features) = {
            let cfg = cx.global::<Config>();
            (
                cfg.font_size,
                cfg.line_height,
                cfg.font_family.clone(),
                cfg.font_fallbacks.clone(),
                cfg.font_features
                    .as_ref()
                    .map(crate::core::config::gpui_font_features),
            )
        };
        self.sidebar_width.set(cx.global::<Config>().sidebar_width);
        self.right_panel_width
            .set(cx.global::<Config>().right_panel_width);
        if font_size != self.font_size {
            self.font_size = font_size;
            let px_size = px(font_size);
            for tab in &self.tabs {
                for leaf in tab.pane.terminals() {
                    leaf.update(cx, |v, cx| {
                        v.font_size = px_size;
                        cx.notify();
                    });
                }
            }
        }
        if line_height != self.line_height {
            self.line_height = line_height;
            for tab in &self.tabs {
                for leaf in tab.pane.terminals() {
                    leaf.update(cx, |v, cx| {
                        v.line_height_mul = line_height;
                        cx.notify();
                    });
                }
            }
        }
        if font_family != self.font_family {
            self.font_family = font_family.clone();
            for tab in &self.tabs {
                for leaf in tab.pane.terminals() {
                    let family = font_family.clone();
                    leaf.update(cx, |v, cx| v.set_font_family(family, cx));
                }
            }
        }
        // A `font_fallbacks` edit on its own reached no live pane at all: the
        // chain is built once per view and from then on only cloned around.
        // `set_font_family` rereads it too, so an edit that moves both ends up
        // building the same chain twice rather than disagreeing about it.
        if font_fallbacks != self.font_fallbacks {
            self.font_fallbacks = font_fallbacks;
            for tab in &self.tabs {
                for leaf in tab.pane.terminals() {
                    leaf.update(cx, |v, cx| {
                        v.reread_fallback_chain(cx);
                        cx.notify();
                    });
                }
            }
        }
        if font_features != self.font_features {
            self.font_features = font_features.clone();
            for tab in &self.tabs {
                for leaf in tab.pane.terminals() {
                    let features = font_features.clone();
                    leaf.update(cx, |v, cx| v.set_font_features(features, cx));
                }
            }
        }
        let (bold, italic) = {
            let cfg = cx.global::<Config>();
            (cfg.font_family_bold.clone(), cfg.font_family_italic.clone())
        };
        if bold != self.font_family_bold {
            self.font_family_bold = bold.clone();
            for tab in &self.tabs {
                for leaf in tab.pane.terminals() {
                    let bold = bold.clone();
                    leaf.update(cx, |v, cx| v.set_font_family_bold(bold, cx));
                }
            }
        }
        if italic != self.font_family_italic {
            self.font_family_italic = italic.clone();
            for tab in &self.tabs {
                for leaf in tab.pane.terminals() {
                    let italic = italic.clone();
                    leaf.update(cx, |v, cx| v.set_font_family_italic(italic, cx));
                }
            }
        }
        let report_mouse = cx.global::<Config>().mouse_reporting;
        for tab in &self.tabs {
            for leaf in tab.pane.terminals() {
                leaf.update(cx, |v, cx| {
                    if v.report_mouse != report_mouse {
                        v.report_mouse = report_mouse;
                        cx.notify();
                    }
                    // A hand edit of `config.json` — or another window's
                    // settings page — has to move a live pane between the
                    // local editor and ZLE too, not just the window that
                    // flipped the switch.
                });
            }
        }
        cx.notify();
    }

    /// Saves the shell after the detected-shell menu wrote into the field.
    ///
    /// The field itself only commits on Enter or blur, and picking from a menu
    /// is neither — without this the choice would sit in the box unsaved until
    /// the user happened to click into it and out again.
    pub(crate) fn commit_shell_from_picker(&mut self, cx: &mut Context<Self>) {
        self.commit_shell(cx);
        cx.notify();
    }

    fn commit_shell(&mut self, cx: &mut Context<Self>) {
        let Some(settings) = self.active_settings() else {
            return;
        };
        let program = settings
            .shell_program_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        // Split the way a command line splits, not on raw whitespace: the text
        // goes on to become argv verbatim, and `split_whitespace` kept the
        // quote characters while tearing the quoted string apart — `-c "echo
        // hi"` reached the shell as `["-c", "\"echo", "hi\""]` (#551).
        let raw_args = settings.shell_args_input.read(cx).value();
        let args: Vec<String> = match split_shell_args(&raw_args) {
            Ok(args) => args,
            // A quote that never closes names no argv at all, so this text
            // cannot go into `config.json` — the proxy row's pattern: leave the
            // stored arguments alone and let the row explain why under the
            // input after this notify. The rest of the row still commits: the
            // Program the user just typed, or picked from the menu, is not
            // theirs to lose over the field below it.
            Err(_) => {
                cx.notify();
                self.server_config
                    .as_ref()
                    .and_then(|config| config.shell.as_ref())
                    .map(|s| s.args.clone())
                    .unwrap_or_default()
            }
        };
        let shell = if program.is_empty() {
            None
        } else {
            Some(ShellConfig {
                program: Some(program),
                args,
            })
        };
        self.update_server_config(cx, move |config| config.shell = shell);
    }

    pub(crate) fn set_working_directory_strategy(
        &mut self,
        strategy: crate::core::config::WdStrategy,
        cx: &mut Context<Self>,
    ) {
        self.update_server_config(cx, move |config| {
            config.working_directory.as_mut().unwrap().strategy = Some(strategy as i32)
        });
    }

    fn commit_working_directory_path(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self
            .active_settings()
            .map(|s| s.wd_path_input.read(cx).value().trim().to_string())
        else {
            return;
        };
        self.update_server_config(cx, move |config| {
            config.working_directory.as_mut().unwrap().path = path
        });
    }

    pub(crate) fn active_settings(&self) -> Option<&SettingsState> {
        self.settings.as_ref()
    }

    pub(crate) fn active_settings_mut(&mut self) -> Option<&mut SettingsState> {
        self.settings.as_mut()
    }

    pub(crate) fn tab_ssh_dot(&self, tab: &Tab, cx: &App) -> Option<u32> {
        let leaf = tab.pane.first_leaf()?;
        leaf.terminal()?
            .read(cx)
            .remote_context()
            .filter(|remote| remote.kind() != RemoteKind::Wsl)
            .map(|_| 0x9CA3AF)
    }

    fn leaf_is_warn_ssh(&self, leaf: &Entity<TerminalView>, cx: &App) -> bool {
        let v = leaf.read(cx);
        let connected = v.workspace().is_some() && !v.terminal.exited;
        if !connected {
            return false;
        }
        let cfg = cx.global::<Config>();
        let per_profile = v
            .ssh_spec()
            .and_then(|s| s.profile_id.clone())
            .and_then(|id| uuid::Uuid::parse_str(&id).ok())
            .and_then(|id| cfg.ssh_profiles.iter().find(|p| p.id == id))
            .and_then(|p| p.warn_on_close);
        per_profile.unwrap_or(cfg.ssh_warn_on_close)
    }

    /// The app asks every other question of this class through the platform's
    /// own dialog. This one used to be a bespoke in-app card with no scrim, no
    /// Escape and no click-outside — the two buttons were the only way out.
    fn ask_before_closing(
        &mut self,
        target: CloseTarget,
        reason: CloseReason,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.close_prompt_open {
            return;
        }
        self.close_prompt_open = true;
        // ⌘W closes a pane, but when it is the only one in its tab the tab goes
        // with it — the question has to name what actually disappears.
        let ends_the_tab = matches!(target, CloseTarget::Tab(_))
            || self
                .tabs
                .get(self.active)
                .is_some_and(|tab| tab.pane.leaves().len() <= 1);
        let workspace = self.workspace;
        let processes = if let CloseReason::Busy(crate::terminal::view::PaneBusy::Command(id)) =
            &reason
            && let Some(client) = crate::ui::tree_sync::control_for(cx, self.spawn_host(cx))
        {
            let request = tty7_client::v1::GetPaneProcessesRequest {
                pane_id: Some(id.to_string()),
            };
            Some(crate::core::server::runtime().spawn(async move {
                client
                    .rpc
                    .clone()
                    .get_pane_processes(request)
                    .await
                    .ok()?
                    .into_inner()
                    .processes
                    .into_iter()
                    .find(|p| p.foreground && p.depth > 0)?
                    .name
            }))
        } else {
            None
        };
        cx.spawn_in(window, async move |this, cx| {
            let process = match processes {
                Some(task) => task.await.ok().flatten(),
                None => None,
            };
            let Ok(Some(answer)) = this.update_in(cx, |this, window, cx| {
                if this.workspace != workspace {
                    this.close_prompt_open = false;
                    return None;
                }
                let (title, body) = close_prompt(ends_the_tab, &reason, process.as_deref());
                Some(window.prompt(
                    PromptLevel::Warning,
                    &title,
                    Some(&body),
                    &crate::ui::confirm_answers(t(L10nKey::Close), t(L10nKey::Keep)),
                    cx,
                ))
            }) else {
                return;
            };
            let close = matches!(answer.await, Ok(0));
            let _ = this.update_in(cx, |this, window, cx| {
                this.close_prompt_open = false;
                // Cancelled, or the window went away with the question open:
                // either way the work carries on.
                if !close || this.workspace != workspace {
                    cx.notify();
                    return;
                }
                match target {
                    // The tab may have moved, or gone, while the question was
                    // up; find it by id and let it be if it is already closed.
                    CloseTarget::Tab(id) => {
                        if let Some(i) = this.tabs.iter().position(|t| t.tree_id.get() == id) {
                            this.close_tab_inner(i, true, window, cx);
                        }
                    }
                    CloseTarget::Pane(id) => this.close_pane_by_id(id, window, cx),
                    CloseTarget::OtherTabs(id) => {
                        if let Some(i) = this.tabs.iter().position(|t| t.tree_id.get() == id) {
                            this.close_other_tabs_inner(i, true, window, cx);
                        }
                    }
                    CloseTarget::TabsBelow(id) => {
                        if let Some(i) = this.tabs.iter().position(|t| t.tree_id.get() == id) {
                            this.close_tabs_below_inner(i, true, window, cx);
                        }
                    }
                }
            });
        })
        .detach();
    }

    /// The first reason this pane should not simply vanish.
    fn leaf_close_reason(&self, leaf: &Entity<TerminalView>, cx: &App) -> Option<CloseReason> {
        self.leaf_close_reason_as(cx.global::<Config>().confirm_close, leaf, cx)
    }

    fn leaf_close_reason_as(
        &self,
        mode: crate::core::config::ConfirmClose,
        leaf: &Entity<TerminalView>,
        cx: &App,
    ) -> Option<CloseReason> {
        close_reason(mode, self.leaf_is_warn_ssh(leaf, cx), leaf.read(cx).busy())
    }

    /// Whether closing this tab would drop a connection the user asked to be
    /// warned about. Narrower than [`Self::tab_close_reason`] on purpose — see
    /// the bulk closes, which skip these and only these.
    fn tab_has_warn_ssh(&self, index: usize, cx: &App) -> bool {
        self.tabs.get(index).is_some_and(|tab| {
            tab.pane
                .terminals()
                .iter()
                .any(|l| self.leaf_is_warn_ssh(l, cx))
        })
    }

    /// The first reason any pane of the tab gives. Under `Always` a busy pane
    /// or a warned connection still names itself — the idle question is only
    /// what is left when no pane has anything more specific to say.
    fn tab_close_reason(&self, index: usize, cx: &App) -> Option<CloseReason> {
        use crate::core::config::ConfirmClose;
        let mode = cx.global::<Config>().confirm_close;
        let asked_as = match mode {
            ConfirmClose::Always => ConfirmClose::WhenBusy,
            other => other,
        };
        let specific = self
            .tabs
            .get(index)?
            .pane
            .terminals()
            .iter()
            .find_map(|l| self.leaf_close_reason_as(asked_as, l, cx));
        specific.or((mode == ConfirmClose::Always).then_some(CloseReason::Idle))
    }

    pub(crate) fn select_settings_section(
        &mut self,
        target: SettingsSection,
        cx: &mut Context<Self>,
    ) {
        if let Some(s) = self.settings.as_mut() {
            let moved = s.section != target;
            s.section = target;
            s.recording = None;
            // Arriving on a page with a query live means arriving to look for
            // what the nav badge counted, so take the page to it.
            if moved {
                s.reveal_first_hit.set(true);
            }
        }
        self.ensure_agent_hooks_loaded(cx);
        self.ensure_mobile_loaded(cx);
        cx.notify();
    }

    fn ensure_agent_hooks_loaded(&mut self, cx: &mut Context<Self>) {
        if self
            .active_settings()
            .is_some_and(|s| s.section == SettingsSection::Agents)
        {
            self.load_agent_hooks_states(cx);
        }
    }

    pub(crate) fn settings_machines(cx: &mut App) -> Vec<crate::ui::settings::AgentHooksMachine> {
        use crate::ui::settings::AgentHooksMachine;
        let mut out = vec![AgentHooksMachine {
            host: crate::ui::host_ops::HostId::LOCAL,
            label: t(L10nKey::AppAgentHooksThisComputer).to_string(),
        }];
        let configured = crate::ui::remote_connect::available_hosts(cx);
        for id in crate::ui::host_registry::HostRegistry::ids(cx) {
            if id.is_local() {
                continue;
            }
            let label = configured
                .iter()
                .find(|h| h.target.host_id() == id)
                .map(|h| h.label.clone())
                .unwrap_or_else(|| t(L10nKey::AppAgentHooksRemoteMachine).to_string());
            out.push(AgentHooksMachine { host: id, label });
        }
        out
    }

    pub(crate) fn agent_hooks_offline_count(&self, cx: &mut App) -> usize {
        let connected = crate::ui::host_registry::HostRegistry::ids(cx);
        cx.global::<Config>()
            .ssh_profiles
            .iter()
            .filter(|p| {
                !connected
                    .contains(&crate::core::session::RemoteTarget::Profile { id: p.id }.host_id())
            })
            .count()
    }

    pub(crate) fn select_agent_hooks_host(
        &mut self,
        host: crate::ui::host_ops::HostId,
        cx: &mut Context<Self>,
    ) {
        if let Some(s) = self.settings.as_mut() {
            if s.agent_hooks_host == host {
                return;
            }
            s.agent_hooks_host = host;
            s.agent_hooks_note = None;
            s.agent_busy.clear();
        }
        self.load_agent_hooks_states(cx);
        cx.notify();
    }

    fn load_agent_hooks_states(&mut self, cx: &mut Context<Self>) {
        use crate::ui::settings::AgentHooksView;
        let Some(settings) = self.settings.as_mut() else {
            return;
        };
        if !settings.agent_busy.is_empty() {
            return;
        }
        settings.agent_hooks_states = AgentHooksView::Loading;
        settings.agent_hooks_seq += 1;
        let (host, seq) = (settings.agent_hooks_host, settings.agent_hooks_seq);
        let Some(client) = crate::ui::tree_sync::control_for(cx, host) else {
            self.settings.as_mut().unwrap().agent_hooks_states =
                AgentHooksView::Unavailable(Self::agent_hooks_offline_msg());
            cx.notify();
            return;
        };
        cx.spawn(async move |this, cx| {
            let rows = crate::core::server::runtime()
                .spawn(async move {
                    client
                        .rpc
                        .clone()
                        .list_hooks(tty7_client::v1::ListHooksRequest {})
                        .await
                        .map(|response| response.into_inner().hooks)
                })
                .await
                .unwrap_or_else(|error| Err(tonic::Status::internal(error.to_string())));
            let _ = this.update(cx, |this, cx| {
                if let Some(settings) = this.settings.as_mut()
                    && settings.agent_hooks_host == host
                    && settings.agent_hooks_seq == seq
                {
                    settings.agent_hooks_states = match rows {
                        Ok(rows) => AgentHooksView::Ready(rows),
                        Err(error) => AgentHooksView::Unavailable(error.to_string()),
                    };
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn agent_hooks_offline_msg() -> String {
        t(L10nKey::AppAgentHooksOffline).to_string()
    }

    pub(crate) fn settings_install_agent_hooks(
        &mut self,
        agent: tty7_client::v1::AgentKind,
        cx: &mut Context<Self>,
    ) {
        self.run_agent_hooks_action(agent, true, cx);
    }

    pub(crate) fn settings_uninstall_agent_hooks(
        &mut self,
        agent: tty7_client::v1::AgentKind,
        cx: &mut Context<Self>,
    ) {
        self.run_agent_hooks_action(agent, false, cx);
    }

    fn run_agent_hooks_action(
        &mut self,
        agent: tty7_client::v1::AgentKind,
        install: bool,
        cx: &mut Context<Self>,
    ) {
        use tty7_client::v1::set_hook_response::Result as HookOutcome;
        let Some((host_id, seq)) = self
            .settings
            .as_ref()
            .map(|s| (s.agent_hooks_host, s.agent_hooks_seq))
        else {
            return;
        };
        let Some(client) = crate::ui::tree_sync::control_for(cx, host_id) else {
            if let Some(s) = self.settings.as_mut() {
                s.agent_hooks_states = crate::ui::settings::AgentHooksView::Unavailable(
                    Self::agent_hooks_offline_msg(),
                );
            }
            cx.notify();
            return;
        };

        if let Some(s) = self.settings.as_mut() {
            s.agent_busy.insert(agent);
            s.agent_touched.insert(agent);
        }
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = crate::core::server::runtime()
                .spawn(async move {
                    client
                        .rpc
                        .clone()
                        .set_hook(tty7_client::v1::SetHookRequest {
                            agent: Some(agent as i32),
                            installed: Some(install),
                        })
                        .await
                        .map(|response| response.into_inner())
                })
                .await
                .unwrap_or_else(|error| Err(tonic::Status::internal(error.to_string())));
            let _ = this.update(cx, |this, cx| {
                if let Some(s) = this.settings.as_mut().filter(|settings| {
                    settings.agent_hooks_host == host_id && settings.agent_hooks_seq == seq
                }) {
                    let result = result.map(|response| {
                        if let crate::ui::settings::AgentHooksView::Ready(rows) =
                            &mut s.agent_hooks_states
                        {
                            let hook = response.hook.unwrap();
                            if let Some(current) =
                                rows.iter_mut().find(|row| row.agent == hook.agent)
                            {
                                *current = hook;
                            } else {
                                rows.push(hook);
                            }
                        }
                        response.result.unwrap()
                    });
                    s.agent_busy.remove(&agent);
                    s.agent_hooks_note = match result {
                        Ok(HookOutcome::Installed(_) | HookOutcome::Removed(_)) => None,
                        Ok(HookOutcome::EnableFailed(error)) => Some(t_fmt(
                            L10nKey::AppAgentHooksInstalledCodexEnableFailed,
                            &[("error", &error)],
                        )),
                        Ok(HookOutcome::NoConfig(_)) => {
                            Some(t(L10nKey::AppAgentHooksNothingInstalled).to_string())
                        }
                        Ok(HookOutcome::NoHooks(_)) => {
                            Some(t(L10nKey::AppAgentHooksNoTty7Hooks).to_string())
                        }
                        Err(error) => Some(t_fmt(
                            if install {
                                L10nKey::AppAgentHooksInstallFailed
                            } else {
                                L10nKey::AppAgentHooksRemoveFailed
                            },
                            &[("error", &error.to_string())],
                        )),
                    }
                    .map(|message| (agent, message));
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn autoselect_settings_search(&mut self, cx: &mut Context<Self>) {
        if let Some(s) = self.settings.as_mut() {
            let active = !s.search.read(cx).value().trim().is_empty() || s.modified_only;
            if active && !s.search_active {
                s.search_return_offset = s.content_scroll.offset();
            }
            if active {
                s.content_scroll.set_offset(gpui::point(px(0.), px(0.)));
            } else if s.search_active {
                s.content_scroll.set_offset(s.search_return_offset);
            }
            s.search_active = active;
            s.search_selection = 0;
            if active {
                s.focused_setting = None;
            }
        }
        cx.notify();
    }

    pub(crate) fn start_recording_key(&mut self, action: String, cx: &mut Context<Self>) {
        let this = cx.weak_entity();
        let intercept = cx.intercept_keystrokes(move |ev, _window, cx| {
            let keystroke = ev.keystroke.clone();
            let _ = this.update(cx, |this, cx| this.on_record_key(&keystroke, cx));
            cx.stop_propagation();
        });
        self.record_gen = self.record_gen.wrapping_add(1);
        if let Some(s) = self.active_settings_mut() {
            s.rebinding_note = None;
            s.kb_conflict = None;
            s.recording = Some(Recording {
                action,
                chords: Vec::new(),
                _intercept: intercept,
            });
        }
        cx.notify();
    }

    fn on_record_key(&mut self, keystroke: &gpui::Keystroke, cx: &mut Context<Self>) {
        let Some((action, has_chords)) = self
            .active_settings()
            .and_then(|s| s.recording.as_ref())
            .map(|r| (r.action.clone(), !r.chords.is_empty()))
        else {
            return;
        };
        match keystroke.key.as_str() {
            "escape" => {
                self.stop_recording(cx);
                return;
            }
            "backspace" | "delete" => {
                if has_chords {
                    if let Some(r) = self
                        .active_settings_mut()
                        .and_then(|s| s.recording.as_mut())
                    {
                        r.chords.pop();
                    }
                    let still_has = self
                        .active_settings()
                        .and_then(|s| s.recording.as_ref())
                        .is_some_and(|r| !r.chords.is_empty());
                    if still_has {
                        self.schedule_recording_commit(cx);
                    } else {
                        self.record_gen = self.record_gen.wrapping_add(1);
                    }
                    cx.notify();
                } else {
                    self.stop_recording(cx);
                    self.unbind_keybinding(action, cx);
                }
                return;
            }
            _ => {}
        }
        let Some(spec) = crate::ui::keymap::spec_from_keystroke(keystroke) else {
            return;
        };
        if let Some(r) = self
            .active_settings_mut()
            .and_then(|s| s.recording.as_mut())
        {
            r.chords.push(spec);
        }
        self.schedule_recording_commit(cx);
        cx.notify();
    }

    fn schedule_recording_commit(&mut self, cx: &mut Context<Self>) {
        self.record_gen = self.record_gen.wrapping_add(1);
        let generation = self.record_gen;
        cx.spawn(async move |this, cx| {
            smol::Timer::after(std::time::Duration::from_millis(RECORD_COMMIT_DELAY_MS)).await;
            let _ = this.update(cx, |this, cx| {
                if this.record_gen == generation {
                    this.commit_recording(cx);
                }
            });
        })
        .detach();
    }

    fn commit_recording(&mut self, cx: &mut Context<Self>) {
        let Some((action, chords)) = self
            .active_settings()
            .and_then(|s| s.recording.as_ref())
            .filter(|r| !r.chords.is_empty())
            .map(|r| (r.action.clone(), r.chords.clone()))
        else {
            return;
        };
        self.stop_recording(cx);
        let spec = chords.join(" ");
        // A chord another action answers to is not taken silently: the row
        // asks whether to take it over, and only Replace moves it.
        if let Some(other) = Self::keybinding_owner(&action, &spec, cx) {
            if let Some(s) = self.active_settings_mut() {
                s.kb_conflict = Some(crate::ui::settings::KeyConflict {
                    action,
                    spec,
                    other,
                });
            }
            cx.notify();
            return;
        }
        self.assign_keybinding(action, spec, cx);
    }

    /// The other action that already answers to `spec`, if any.
    fn keybinding_owner(action: &str, spec: &str, cx: &App) -> Option<String> {
        use crate::ui::keymap::same_chord;
        crate::ui::keymap::effective_chords(cx)
            .into_iter()
            .find(|(a, chords)| a != action && chords.iter().any(|k| same_chord(k, spec)))
            .map(|(a, _)| a)
            .or_else(|| {
                crate::ui::keymap::extra_bindings(cx)
                    .into_iter()
                    .find(|(a, k)| a != action && same_chord(k, spec))
                    .map(|(a, _)| a)
            })
    }

    /// Takes the conflicting chord over, as the row's Replace button says.
    pub(crate) fn resolve_keybinding_conflict(&mut self, replace: bool, cx: &mut Context<Self>) {
        let Some(conflict) = self
            .active_settings_mut()
            .and_then(|s| s.kb_conflict.take())
        else {
            return;
        };
        if replace {
            self.assign_keybinding(conflict.action, conflict.spec, cx);
            if let Some(s) = self.active_settings_mut() {
                // The row already said what Replace would do.
                s.rebinding_note = None;
            }
        }
        cx.notify();
    }

    fn stop_recording(&mut self, cx: &mut Context<Self>) {
        self.record_gen = self.record_gen.wrapping_add(1);
        if let Some(s) = self.active_settings_mut() {
            s.recording = None;
        }
        cx.notify();
    }

    fn assign_keybinding(&mut self, action: String, spec: String, cx: &mut Context<Self>) {
        // Compared as chords, not as spellings: a recorded `secondary-}` and a
        // config's `secondary-shift-]` are one keystroke written two ways, and
        // only `same_chord` sees it. Compared as text, the displacement never
        // fires and both bindings survive onto that keystroke, where which one
        // wins is arbitrary (#750).
        //
        // Only that chord moves: the action that had it keeps any others it
        // has, since an action can carry several (#868) and emptying it would
        // take away keys that were never on this keystroke. An extra default —
        // Alt+Enter beside Shift+Enter — follows its action's first chord rather
        // than being one of its own, so its owner is unbound outright, as it
        // always was.
        use crate::ui::keymap::same_chord;
        let displaced: Option<(String, Vec<String>)> = crate::ui::keymap::effective_chords(cx)
            .into_iter()
            .find(|(a, chords)| *a != action && chords.iter().any(|k| same_chord(k, &spec)))
            .map(|(a, chords)| {
                let rest = chords.into_iter().filter(|k| !same_chord(k, &spec));
                (a, rest.collect())
            })
            .or_else(|| {
                crate::ui::keymap::extra_bindings(cx)
                    .into_iter()
                    .find(|(a, k)| *a != action && same_chord(k, &spec))
                    .map(|(a, _)| (a, Vec::new()))
            });
        // A trailing "…" on an action name marks a command that opens
        // something; it is not punctuation, and inside a sentence it reads as
        // the sentence trailing off — "Rename Tab… took the shortcut from".
        let in_prose = |name: &str| name.trim_end_matches('…').to_string();
        let note = displaced.as_ref().map(|(other, _)| {
            t_fmt(
                L10nKey::AppKeybindingDisplacedNote,
                &[
                    (
                        "action",
                        &in_prose(&crate::ui::keymap::action_entry(&action).1),
                    ),
                    (
                        "previous",
                        &in_prose(&crate::ui::keymap::action_entry(other).1),
                    ),
                ],
            )
        });
        // Both written as lists. Recording a shortcut sets it — the row showed
        // one chord and now shows another — and a bare string in config adds a
        // chord beside the default instead (#868).
        self.update_config(cx, |cfg| {
            use crate::core::config::KeybindingOverride;
            if let Some((other, rest)) = &displaced {
                cfg.keybindings
                    .insert(other.clone(), KeybindingOverride::Exact(rest.clone()));
            }
            cfg.keybindings
                .insert(action, KeybindingOverride::Exact(vec![spec]));
        });
        crate::ui::keymap::rebind(cx);
        if let Some(s) = self.active_settings_mut() {
            s.rebinding_note = note;
        }
        cx.notify();
    }

    /// Takes every chord off an action, and keeps it off.
    ///
    /// ⌫ on a row that has recorded nothing used to *reset* it — drop the
    /// override so the action gets its shipped chord back. On a row nobody has
    /// overridden, which is every row the first time it is looked at, that is a
    /// no-op: someone pressing Backspace over Alt+1 to be rid of it watched
    /// Alt+1 sit exactly where it was and read it as the default restoring
    /// itself (#901). Nothing anywhere in the app said "this action should have
    /// no key", though `config.json` has spelled it `[]` since #868.
    ///
    /// So ⌫ writes that empty list, and the **Reset** button beside the row —
    /// which appears the moment an action is overridden, this way included — is
    /// the way back to the default.
    pub(crate) fn unbind_keybinding(&mut self, action: String, cx: &mut Context<Self>) {
        self.update_config(cx, |cfg| {
            cfg.keybindings.insert(
                action,
                crate::core::config::KeybindingOverride::Exact(Vec::new()),
            );
        });
        crate::ui::keymap::rebind(cx);
        if let Some(s) = self.active_settings_mut() {
            s.recording = None;
            s.rebinding_note = None;
        }
        cx.notify();
    }

    pub(crate) fn reset_keybinding(&mut self, action: String, cx: &mut Context<Self>) {
        self.update_config(cx, |cfg| {
            cfg.keybindings.remove(&action);
        });
        crate::ui::keymap::rebind(cx);
        if let Some(s) = self.active_settings_mut() {
            s.recording = None;
            s.rebinding_note = None;
        }
        cx.notify();
    }

    pub(crate) fn restore_default_keybindings_confirmed(&mut self, cx: &mut Context<Self>) {
        self.update_config(cx, |cfg| cfg.keybindings.clear());
        crate::ui::keymap::rebind(cx);
        if let Some(s) = self.active_settings_mut() {
            s.recording = None;
            s.rebinding_note = None;
        }
        cx.notify();
    }

    pub(crate) fn set_keybinding_preset(&mut self, preset: &str, cx: &mut Context<Self>) {
        let preset = preset.to_string();
        self.update_config(cx, |cfg| cfg.keybinding_preset = preset);
        crate::ui::keymap::rebind(cx);
        if let Some(s) = self.active_settings_mut() {
            s.recording = None;
            s.rebinding_note = None;
        }
        cx.notify();
    }

    pub(crate) fn set_keybinding_prefix(&mut self, prefix: &str, cx: &mut Context<Self>) {
        let prefix = prefix.to_string();
        self.update_config(cx, |cfg| cfg.prefix = prefix);
        crate::ui::keymap::rebind(cx);
        cx.notify();
    }
}

impl Tty7App {
    fn render_remote_workspace_strip(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if self.tabs.is_empty() {
            return None;
        }
        let status = self.remote_status(cx)?;
        let machine = self.remote_machine_label(cx);
        let message = status.strip_message(&machine)?;
        // While an install runs, the strip is that install's progress: the
        // refusal it is answering is no longer the news, and the button that
        // started it would only start a second one.
        let installing = self.remote_strip_progress(cx);
        let action = installing
            .is_none()
            .then(|| self.remote_strip_action(&status, cx))
            .flatten();
        let theme = cx.theme();
        let message = match installing {
            Some(phase) => format!(
                "{machine} — {}",
                crate::ui::remote_workspace::install_phase_caption(phase)
            ),
            None => message,
        };
        let bar = crate::ui::remote_workspace::status_card(cx)
            .occlude()
            .shadow_md()
            .child(
                crate::ui::remote_workspace::status_row()
                    .child(gpui::component::Icon::new(gpui::component::IconName::Globe))
                    .child(
                        crate::ui::remote_workspace::status_message(message)
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.foreground),
                    )
                    .when_some(action, |this, (label, action)| {
                        use gpui::component::Sizable as _;
                        use gpui::component::button::ButtonVariants as _;
                        this.child(
                            gpui::component::button::Button::new("remote-status-action")
                                .flex_shrink_0()
                                .label(label)
                                .primary()
                                .small()
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.run_strip_action(action.clone(), window, cx);
                                })),
                        )
                    }),
            )
            .when_some(installing, |this, phase| {
                this.child(crate::ui::remote_workspace::install_progress_bar(phase, cx))
            });
        Some(
            div()
                .absolute()
                .top_2()
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(bar)
                .into_any_element(),
        )
    }

    /// One pill per pane in the active tab that a phone is running at its own
    /// size. The window keeps its grid meanwhile and shows the pane's output
    /// laid out for the phone, so it says why, and offers the pane back.
    fn render_lease_notices(&self, cx: &mut Context<Self>) -> Vec<gpui::AnyElement> {
        use gpui::component::Sizable as _;
        use gpui::component::button::ButtonVariants as _;
        let Some(tab) = self.tabs.get(self.active) else {
            return Vec::new();
        };
        let theme = cx.theme();
        let (info, foreground, popover) = (theme.info, theme.foreground, theme.popover);
        tab.pane
            .terminals()
            .into_iter()
            .filter_map(|leaf| {
                let by = leaf.read(cx).terminal.leased_by()?;
                let id = leaf.entity_id().as_u64();
                Some(
                    crate::ui::notice::pill(info, cx)
                        .child(
                            div()
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(foreground)
                                .child(crate::ui::i18n::t_fmt(
                                    crate::ui::i18n::L10nKey::PaneLeasedBy,
                                    &[("by", &by)],
                                )),
                        )
                        .child(
                            gpui::component::button::Button::new(gpui::SharedString::from(
                                format!("lease-take-back-{id}"),
                            ))
                            .label(crate::ui::i18n::t(
                                crate::ui::i18n::L10nKey::RemoteActionTakeBack,
                            ))
                            .custom(crate::ui::theme::inverted_button(popover, cx))
                            .small()
                            .on_click(move |_, _, cx| leaf.read(cx).terminal.take_back()),
                        )
                        .into_any_element(),
                )
            })
            .collect()
    }

    fn render_remote_input_notice(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if self.tabs.is_empty() {
            return None;
        }
        let notice = self.remote_status(cx)?.input_notice()?;
        // The pill only. `body_area` anchors it, together with whatever else
        // is floating down there — see `ui::notice`.
        Some(
            crate::ui::notice::pill(cx.theme().warning, cx)
                .child(notice)
                .into_any_element(),
        )
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ForwardRoute {
    workspace: Option<crate::terminal::PaneWorkspace>,
}

/// What came of asking the far side to put one forward up.
enum PlaceOutcome {
    Placed,
    /// The far side answered and the rule could not be started — a bind that
    /// collided, a port this process may not have. Another bind port might.
    Rejected(String),
    /// Nobody answered. Nothing was bound, and nothing about the rule is what
    /// went wrong.
    Unreachable(String),
}

impl ForwardRoute {
    pub(crate) fn new(workspace: Option<crate::terminal::PaneWorkspace>) -> Self {
        Self { workspace }
    }

    pub(crate) fn owner_key(&self) -> Option<String> {
        self.workspace
            .as_ref()
            .and_then(|ws| ws.spec.as_ref())
            .map(|spec| {
                crate::core::ssh::ConnectionKey::from_spec(spec)
                    .as_str()
                    .to_string()
            })
    }

    pub(crate) fn list(&self) -> Vec<crate::core::ssh::ManagedForward> {
        self.owner_key()
            .map(|owner| crate::core::ssh::forwards::registry().list_host(&owner))
            .unwrap_or_default()
    }

    fn connection(&self) -> anyhow::Result<std::sync::Arc<crate::core::ssh::SshConnection>> {
        let spec = self
            .workspace
            .as_ref()
            .and_then(|ws| ws.spec.as_deref())
            .ok_or_else(|| anyhow::anyhow!("this pane has no SSH workspace"))?;
        crate::core::remote::route::ssh(spec).map_err(Into::into)
    }

    pub(crate) fn add(
        &self,
        rule: crate::core::ssh::SshForwardRule,
    ) -> Option<Vec<crate::core::ssh::ManagedForward>> {
        let connection = self
            .connection()
            .inspect_err(|error| log::warn!("could not add forward: {error}"))
            .ok()?;
        Some(crate::core::ssh::forwards::registry().add(
            connection.key().as_str(),
            connection.clone(),
            &rule,
        ))
    }

    pub(crate) fn ensure_loopback(
        &self,
        remote_host: &str,
        remote_port: u16,
    ) -> anyhow::Result<u16> {
        let connection = self.connection()?;
        Ok(crate::core::ssh::forwards::registry().ensure_loopback(
            connection.key().as_str(),
            connection.clone(),
            remote_host,
            remote_port,
        )?)
    }

    pub(crate) fn set_enabled(
        &self,
        forward_id: u64,
        enabled: bool,
    ) -> anyhow::Result<Vec<crate::core::ssh::ManagedForward>> {
        let connection = self.connection()?;
        crate::core::ssh::forwards::registry()
            .set_enabled(
                connection.key().as_str(),
                connection.clone(),
                forward_id,
                enabled,
            )
            .map_err(anyhow::Error::msg)
    }

    pub(crate) fn remove(&self, forward_id: u64) -> Option<Vec<crate::core::ssh::ManagedForward>> {
        Some(crate::core::ssh::forwards::registry().remove(&self.owner_key()?, forward_id))
    }
}

impl Render for Tty7App {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let prof = crate::ui::perf::enabled().then(std::time::Instant::now);
        // Every window's root is this view, so setting the rem here is what
        // makes `ui_font_size` reach the whole interface — the rem ladder
        // (`text_sm`, `text_xs`, `rems(..)`) resolves against it, and the
        // terminal grid, sized in absolute px from `font_size`, does not move.
        window.set_rem_size(px(cx.global::<Config>().ui_font_size));
        self.claim_pending_tab(window, cx);
        // Before anything asks where a tab is drawn: a tab that walked into a
        // pinned folder since the last frame is filed there on this one.
        self.declare_displayed_panes(cx);
        // Keeps looking for new listening ports on the pane in front, panel
        // open or not — a port that appears while the panel is shut is exactly
        // the one worth forwarding unasked.
        self.sync_port_watch(window, cx);
        if cx.has_active_drag() {
            crate::ui::reorder::clear_pending(&self.reorder);
            crate::ui::pane_drag::clear_landing(&self.pane_drag);
        } else {
            // Taken first either way: this is what ends the drag, and the merge
            // below must not find the tab it just moved still in the air.
            let landed = crate::ui::reorder::take_landed(&self.reorder);
            if let Some((tab, zone)) = self.tab_merge.take() {
                self.merge_tab(tab, zone, window, cx);
            } else if let Some((tab, target)) = landed.regroup {
                // A drop into another group outranks the reordering the drag
                // did on its way out of the one it came from. The pointer
                // left that group; the shuffle it caused before leaving is
                // not what was being asked for.
                self.regroup_tab(tab, target, cx);
            } else if let Some(key) = landed.pin {
                // The same for a header let go above the divider: it was
                // carried there to be pinned, not to be reordered on the way.
                self.pin_auto_group(key, cx);
            } else if let Some(order) = landed.order {
                match landed.surface {
                    Some(crate::ui::reorder::Surface::PinnedGroups) => {
                        self.apply_pinned_order(&order, cx)
                    }
                    _ => self.apply_tab_order(&order, cx),
                }
            }
            // Also what ends the pane drag, so it is taken whichever of the two
            // readings the last frame left behind.
            let landing = crate::ui::pane_drag::take_landing(&self.pane_drag);
            if let Some((pane, at)) = self.pane_detach.take() {
                self.detach_pane(pane, at, window, cx);
            } else if let Some((from, zone)) = landing {
                self.drop_pane(from, zone, window, cx);
            }
        }
        // Windows has no closed-hand cursor and gpui answers `ClosedHand` with
        // the plain arrow there, which would drop the grip's pointing hand the
        // instant the drag it advertised began.
        let held = if cfg!(target_os = "windows") {
            gpui::CursorStyle::PointingHand
        } else {
            gpui::CursorStyle::ClosedHand
        };
        if (self.reorder.borrow().is_some() || self.pane_drag.borrow().is_some())
            && cx.active_drag_cursor_style() != Some(held)
        {
            cx.set_active_drag_cursor_style(held, window);
        }
        // Asked through the predicate the right panel sizes itself against —
        // two spellings of "is the rail up" is one more than the layout can
        // afford to have disagree.
        let rail = self.sidebar_open();
        // A hover flag is only written by its sheet, and only on a change of
        // state it saw. A sheet that is not in the tree sees none: the rail
        // hidden by its own tile with the pointer on it, or the switch turned
        // off mid-hover, would leave its flag set, and the tiles would come
        // back painted, with nobody pointing at them, the next time the sheet
        // does. Clear the flag of every sheet not built this frame.
        let auto_hide_chrome = cx.global::<Config>().auto_hide_titlebar_buttons;
        if !auto_hide_chrome || !rail {
            self.sidebar_chrome_hover.set(false);
        }
        if !auto_hide_chrome {
            self.titlebar_chrome_hover.set(false);
        }
        // Read before rebuilding the sidebar: drops use the previous frame's
        // row bounds, and dragging over the content suspends reordering.
        let tab_landing = self.tab_landing(window, cx);
        let detach_caret = self.detach_caret(window, cx);
        let title_bar = self.render_title_bar(window, cx).into_any_element();
        let sidebar = rail.then(|| self.tab_sidebar(window, cx));

        let body = match self.tabs.get(self.active) {
            None => self.render_home(cx).into_any_element(),
            Some(active_tab) => {
                let maximized = self.maximized.as_ref().filter(|leaf| {
                    active_tab
                        .pane
                        .leaves()
                        .iter()
                        .any(|l| l.entity_id() == leaf.entity_id())
                });
                match maximized {
                    Some(leaf) => div()
                        .size_full()
                        .overflow_hidden()
                        .child(leaf.clone())
                        .into_any_element(),
                    None => {
                        let several = active_tab.pane.leaves().len() > 1;
                        let chrome = crate::ui::pane::PaneChrome {
                            dim_inactive: several && cx.global::<Config>().dim_inactive_panes,
                            rearrangeable: several,
                            hovered: self.pane_hover.clone(),
                            lifted: crate::ui::pane_drag::lifted(&self.pane_drag),
                            drag: self.pane_drag.clone(),
                        };
                        active_tab.pane.render(&chrome, window, cx)
                    }
                }
            }
        };

        let body_area = div()
            .flex_1()
            .relative()
            .overflow_hidden()
            .child(
                gpui::canvas(
                    {
                        let area = self.pane_area.clone();
                        move |bounds, _window, _cx| area.set(Some(bounds))
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .inset_0(),
            )
            .child(body)
            .when_some(self.pane_landing(window, cx), |this, el| this.child(el))
            .when_some(tab_landing, |this, el| this.child(el))
            .when_some(self.render_remote_workspace_strip(cx), |this, el| {
                this.child(el)
            })
            // Both of these used to anchor themselves at `bottom_4` and centre
            // themselves, as siblings here — so a remote workspace whose ssh
            // link had also dropped drew them one on top of the other. One
            // anchor now, and it stacks. The ssh strip goes last because it is
            // the one carrying buttons.
            .when_some(
                crate::ui::notice::anchor(
                    [self.render_remote_input_notice(cx)]
                        .into_iter()
                        .flatten()
                        .chain(self.render_lease_notices(cx))
                        .collect(),
                ),
                |this, el| this.child(el),
            );

        let right_panel = self.render_right_panel(window, cx);
        let panel_below_title_bar = right_panel.is_some() && !cfg!(target_os = "macos");
        let (column_title_bar, spanning_title_bar) = if panel_below_title_bar {
            (None, Some(title_bar))
        } else {
            (Some(title_bar), None)
        };
        let panel_px = if right_panel.is_some() {
            self.right_panel_px(window)
        } else {
            0.
        };
        let terminal_column = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .relative()
            .when_some(column_title_bar, |this, bar| this.child(bar))
            .child(body_area);
        let panel_row = div()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .flex()
            .flex_row()
            .child(terminal_column)
            .when_some(right_panel, |this, panel| this.child(panel));
        let main_layout = div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_row()
            .when_some(sidebar, |this, sidebar| this.child(sidebar))
            .child(match spanning_title_bar {
                Some(bar) => div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .relative()
                            .flex_none()
                            .when(panel_px > 0., |this| {
                                this.child(
                                    div()
                                        .absolute()
                                        .top_0()
                                        .bottom_0()
                                        .right_0()
                                        .w(px(panel_px))
                                        .bg(crate::ui::theme::workspace_surface_color(cx))
                                        .border_l(crate::ui::theme::hairline(window))
                                        .border_color(cx.theme().sidebar_border),
                                )
                            })
                            .child(bar),
                    )
                    .child(panel_row)
                    .into_any_element(),
                None => panel_row.into_any_element(),
            })
            .into_any_element();

        let window_bg = crate::ui::theme::workspace_background(cx);
        let bg_image = window_background_image_layer(cx);
        let settings_bg = crate::ui::theme::overlay_background(cx);

        let settings_overlay =
            (self.settings.is_some() && self.settings_window.is_none()).then(|| {
                div()
                    .absolute()
                    .inset_0()
                    .occlude()
                    // Opaque on purpose: the settings panel must never let the
                    // workspace translucency (window opacity / backdrop material)
                    // show through, even at window edges during a resize. The
                    // preset's gradient fill is preserved, just with alpha 1;
                    // `render_settings` repaints the theme image over it.
                    .bg(settings_bg)
                    .child(self.render_settings(window, cx))
            });

        let root =
            div()
                .id("tty7-root")
                .size_full()
                .flex()
                .flex_col()
                .bg(window_bg)
                .text_color(cx.theme().foreground)
                .on_modifiers_changed(cx.listener(Self::on_modifiers_changed))
                .on_action(cx.listener(|this, _: &NewTab, window, cx| this.new_tab(window, cx)))
                .on_action(cx.listener(|this, _: &SelectWorkspace1, window, cx| {
                    this.select_workspace_slot(0, window, cx)
                }))
                .on_action(cx.listener(|this, _: &SelectWorkspace2, window, cx| {
                    this.select_workspace_slot(1, window, cx)
                }))
                .on_action(cx.listener(|this, _: &SelectWorkspace3, window, cx| {
                    this.select_workspace_slot(2, window, cx)
                }))
                .on_action(cx.listener(|this, _: &SelectWorkspace4, window, cx| {
                    this.select_workspace_slot(3, window, cx)
                }))
                .on_action(cx.listener(|this, _: &SelectWorkspace5, window, cx| {
                    this.select_workspace_slot(4, window, cx)
                }))
                .on_action(cx.listener(|this, _: &SelectWorkspace6, window, cx| {
                    this.select_workspace_slot(5, window, cx)
                }))
                .on_action(cx.listener(|this, _: &SelectWorkspace7, window, cx| {
                    this.select_workspace_slot(6, window, cx)
                }))
                .on_action(cx.listener(|this, _: &SelectWorkspace8, window, cx| {
                    this.select_workspace_slot(7, window, cx)
                }))
                .on_action(cx.listener(|this, _: &SelectWorkspace9, window, cx| {
                    this.select_workspace_slot(8, window, cx)
                }))
                .on_action(cx.listener(|this, _: &RenameWorkspace, window, cx| {
                    this.start_workspace_rename(window, cx)
                }))
                .on_action(cx.listener(|this, _: &ToggleSwitcher, window, cx| {
                    this.toggle_switcher(window, cx)
                }))
                .on_action(cx.listener(|this, _: &StopWorkspace, window, cx| {
                    let id = this.workspace;
                    this.stop_workspace(id, window, cx);
                }))
                .on_action(cx.listener(|this, _: &DeleteWorkspace, window, cx| {
                    let id = this.workspace;
                    this.delete_workspace(id, window, cx);
                }))
                .on_action(cx.listener(|this, _: &NewWorkspace, window, cx| {
                    this.open_workspace_form(window, cx);
                }))
                .on_action(cx.listener(|this, _: &NewWindow, _window, cx| {
                    this.new_window(cx);
                }))
                .on_action(
                    cx.listener(|this, _: &CloseWindow, window, cx| this.close_window(window, cx)),
                )
                .on_action(
                    cx.listener(|this, _: &CloseActiveTab, window, cx| this.close_pane(window, cx)),
                )
                .on_action(cx.listener(|this, _: &SplitRight, window, cx| {
                    this.split(Axis::Horizontal, window, cx)
                }))
                .on_action(cx.listener(|this, _: &SplitDown, window, cx| {
                    this.split(Axis::Vertical, window, cx)
                }))
                .on_action(cx.listener(|this, _: &FocusNextPane, window, cx| {
                    this.cycle_pane(true, window, cx)
                }))
                .on_action(cx.listener(|this, _: &FocusPrevPane, window, cx| {
                    this.cycle_pane(false, window, cx)
                }))
                .on_action(cx.listener(|this, _: &FocusPaneLeft, window, cx| {
                    this.focus_pane_dir(Dir::Left, window, cx)
                }))
                .on_action(cx.listener(|this, _: &FocusPaneRight, window, cx| {
                    this.focus_pane_dir(Dir::Right, window, cx)
                }))
                .on_action(cx.listener(|this, _: &FocusPaneUp, window, cx| {
                    this.focus_pane_dir(Dir::Up, window, cx)
                }))
                .on_action(cx.listener(|this, _: &FocusPaneDown, window, cx| {
                    this.focus_pane_dir(Dir::Down, window, cx)
                }))
                .on_action(cx.listener(|this, _: &ResizePaneLeft, window, cx| {
                    this.resize_pane(Dir::Left, window, cx)
                }))
                .on_action(cx.listener(|this, _: &ResizePaneRight, window, cx| {
                    this.resize_pane(Dir::Right, window, cx)
                }))
                .on_action(cx.listener(|this, _: &ResizePaneUp, window, cx| {
                    this.resize_pane(Dir::Up, window, cx)
                }))
                .on_action(cx.listener(|this, _: &ResizePaneDown, window, cx| {
                    this.resize_pane(Dir::Down, window, cx)
                }))
                .on_action(cx.listener(|this, _: &SwapPaneNext, window, cx| {
                    this.swap_pane(true, window, cx)
                }))
                .on_action(cx.listener(|this, _: &SwapPanePrev, window, cx| {
                    this.swap_pane(false, window, cx)
                }))
                .on_action(
                    cx.listener(|this, _: &NextTab, window, cx| this.tab_switch(true, window, cx)),
                )
                .on_action(
                    cx.listener(|this, _: &PrevTab, window, cx| this.tab_switch(false, window, cx)),
                )
                .on_action(cx.listener(|this, _: &SelectNextTab, window, cx| {
                    this.cycle_tab(true, window, cx)
                }))
                .on_action(cx.listener(|this, _: &SelectPrevTab, window, cx| {
                    this.cycle_tab(false, window, cx)
                }))
                .on_action(cx.listener(|this, _: &MoveTabUp, _window, cx| this.move_tab(false, cx)))
                .on_action(
                    cx.listener(|this, _: &MoveTabDown, _window, cx| this.move_tab(true, cx)),
                )
                .on_action(cx.listener(|this, _: &ActivateTab1, window, cx| {
                    this.activate_visual(0, window, cx)
                }))
                .on_action(cx.listener(|this, _: &ActivateTab2, window, cx| {
                    this.activate_visual(1, window, cx)
                }))
                .on_action(cx.listener(|this, _: &ActivateTab3, window, cx| {
                    this.activate_visual(2, window, cx)
                }))
                .on_action(cx.listener(|this, _: &ActivateTab4, window, cx| {
                    this.activate_visual(3, window, cx)
                }))
                .on_action(cx.listener(|this, _: &ActivateTab5, window, cx| {
                    this.activate_visual(4, window, cx)
                }))
                .on_action(cx.listener(|this, _: &ActivateTab6, window, cx| {
                    this.activate_visual(5, window, cx)
                }))
                .on_action(cx.listener(|this, _: &ActivateTab7, window, cx| {
                    this.activate_visual(6, window, cx)
                }))
                .on_action(cx.listener(|this, _: &ActivateTab8, window, cx| {
                    this.activate_visual(7, window, cx)
                }))
                .on_action(cx.listener(|this, _: &ActivateTab9, window, cx| {
                    this.activate_visual(8, window, cx)
                }))
                .on_action(cx.listener(|this, _: &IncreaseFontSize, _window, cx| {
                    this.change_font_size(FONT_SIZE_STEP, cx)
                }))
                .on_action(cx.listener(|this, _: &DecreaseFontSize, _window, cx| {
                    this.change_font_size(-FONT_SIZE_STEP, cx)
                }))
                .on_action(
                    cx.listener(|this, _: &ResetFontSize, _window, cx| this.reset_font_size(cx)),
                )
                .on_action(cx.listener(|this, _: &ToggleMaximizePane, window, cx| {
                    this.toggle_maximize(window, cx)
                }))
                .on_action(cx.listener(|this, _: &ToggleFullscreen, window, cx| {
                    this.toggle_fullscreen(window, cx)
                }))
                .on_action(
                    cx.listener(|this, _: &ToggleLeftPanel, _window, cx| {
                        this.toggle_left_panel(cx)
                    }),
                )
                .on_action(cx.listener(|this, _: &ToggleRightPanel, _window, cx| {
                    this.toggle_right_panel(cx)
                }))
                .on_action(cx.listener(|this, _: &OpenSettings, window, cx| {
                    this.toggle_settings(window, cx)
                }))
                .on_action(cx.listener(|this, _: &RestartDaemon, window, cx| {
                    this.restart_window_daemon(window, cx)
                }))
                .on_action(cx.listener(|this, _: &ShowSshForwards, window, cx| {
                    this.show_ssh_forwards(window, cx)
                }))
                .on_action(
                    cx.listener(|this, _: &Quit, window, cx| this.quit_stop_sessions(window, cx)),
                )
                .on_action(cx.listener(|this, _: &OpenSshProfiles, window, cx| {
                    this.open_settings_section(SettingsSection::Ssh, window, cx)
                }))
                .on_action(cx.listener(|this, _: &RenameTab, window, cx| {
                    this.start_rename(this.active, window, cx)
                }))
                .on_action(cx.listener(|this, _: &CloseOtherTabs, window, cx| {
                    this.close_other_tabs(this.active, window, cx)
                }))
                .on_action(cx.listener(|this, _: &CloseTabsBelow, window, cx| {
                    this.close_tabs_below(this.active, window, cx)
                }))
                .on_action(cx.listener(|this, _: &CopyWorkingDirectory, window, cx| {
                    this.copy_active_cwd(window, cx)
                }))
                .on_action(cx.listener(|this, _: &MarkTabUnread, _window, cx| {
                    this.mark_tab_unread(this.active, cx)
                }))
                .on_action(cx.listener(|this, _: &CopyAgentSessionId, window, cx| {
                    this.copy_agent_session_id(this.active, window, cx)
                }))
                .on_action(
                    cx.listener(|this, _: &NewAgentTab, window, cx| this.new_agent_tab(window, cx)),
                )
                .on_action(
                    cx.listener(|this, _: &FocusNextAgentNeedingAttention, window, cx| {
                        this.focus_next_agent_needing_attention(window, cx)
                    }),
                )
                .on_action(cx.listener(|this, action: &LaunchAgent, window, cx| {
                    this.launch_agent(action.agent, SpawnWhere::NewTab, window, cx)
                }))
                .on_action(cx.listener(|this, _: &ShowKeyboardShortcuts, window, cx| {
                    this.open_settings_section(SettingsSection::Keybindings, window, cx)
                }))
                .on_action(cx.listener(|this, _: &About, window, cx| {
                    this.open_settings_section(SettingsSection::About, window, cx)
                }))
                .on_action(cx.listener(|this, _: &CheckForUpdates, window, cx| {
                    this.check_for_updates_now(window, cx)
                }))
                .on_action(cx.listener(|_, _: &HideApp, _window, cx| cx.hide()))
                .on_action(cx.listener(|_, _: &HideOthers, _window, cx| cx.hide_other_apps()))
                .on_action(cx.listener(|_, _: &ShowAll, _window, cx| cx.unhide_other_apps()))
                .on_action(
                    cx.listener(|_, _: &MinimizeWindow, window, _cx| window.minimize_window()),
                )
                .on_action(cx.listener(|_, _: &ZoomWindow, window, _cx| window.zoom_window()))
                .on_action(
                    cx.listener(|_, _: &OpenDocumentation, _window, cx| cx.open_url(DOCS_URL)),
                )
                .on_action(cx.listener(|_, _: &OpenDiscord, _window, cx| cx.open_url(DISCORD_URL)))
                .on_action(cx.listener(|_, _: &ReportIssue, _window, cx| cx.open_url(ISSUES_URL)))
                .children(bg_image)
                .child(main_layout)
                .when_some(detach_caret, |this, caret| this.child(caret))
                .when_some(settings_overlay, |this, overlay| this.child(overlay))
                .children(self.render_switcher(window, cx))
                .when_some(self.render_ssh_prompt_overlay(cx), |this, el| {
                    this.child(el)
                });

        if let Some(start) = prof {
            crate::ui::perf::record("window", start.elapsed());
        }
        root
    }
}

/// The tab after (or before) `active` in `order`, wrapping round. `None`
/// when there is nowhere else to go; a tab missing from `order` starts from
/// its end, so the step still lands on a tab the user can see.
fn step_in_order(order: &[usize], active: usize, forward: bool) -> Option<usize> {
    let n = order.len();
    if n < 2 {
        return None;
    }
    let pos = order.iter().position(|&i| i == active);
    let next = match (pos, forward) {
        (Some(p), true) => (p + 1) % n,
        (Some(p), false) => (p + n - 1) % n,
        (None, true) => 0,
        (None, false) => n - 1,
    };
    Some(order[next]).filter(|&i| i != active)
}

/// The `apply_tab_order` permutation that moves the active tab one slot
/// within `run` — a move, not a trade: the tab is lifted out and put back at
/// the neighbour's place, so through a wrap the run it crossed shifts one slot
/// (`[a, b, c]` with `c` moved right becomes `[c, a, b]`, not `[c, b, a]`).
/// `run` is the tabs drawn together (a sidebar section, or every tab on a top
/// bar) as ascending `self.tabs` indices out of `n`; only their slots are
/// reassigned, so no tab in another run moves, not even out of sight. `None`
/// when there is nothing to move: a run of fewer than two tabs, or one that
/// does not hold the active tab.
fn one_slot_move(run: &[usize], n: usize, active: usize, right: bool) -> Option<Vec<usize>> {
    let len = run.len();
    if len < 2 {
        return None;
    }
    let pos = run.iter().position(|&i| i == active)?;
    let mut moved = run.to_vec();
    match (right, pos) {
        (true, p) if p + 1 == len => moved.rotate_right(1),
        (false, 0) => moved.rotate_left(1),
        (true, p) => moved.swap(p, p + 1),
        (false, p) => moved.swap(p, p - 1),
    }
    let mut permutation: Vec<usize> = (0..n).collect();
    for (&slot, &tab) in run.iter().zip(&moved) {
        permutation[slot] = tab;
    }
    Some(permutation)
}

pub(crate) fn attach_terminal(
    workspace: Option<crate::terminal::PaneWorkspace>,
    owner: WorkspaceId,
    font_size: f32,
    pane: tty7_client::v1::Pane,
    window: &mut Window,
    cx: &mut Context<Tty7App>,
) -> PaneSlot {
    let machine = workspace
        .as_ref()
        .map(|workspace| crate::ui::remote_connect::target_label(cx, &workspace.target))
        .unwrap_or_else(|| t(L10nKey::AppLocalServerName).to_string());
    let pending = cx.new(|cx| {
        crate::ui::pending_pane::PendingPane::new(
            machine,
            crate::ui::pending_pane::PendingAttach {
                workspace,
                pane,
                owner,
                font_size,
            },
            cx,
        )
    });
    cx.subscribe_in(
        &pending,
        window,
        |_app, pending, _: &crate::ui::pending_pane::RetryRequested, window, cx| {
            start_pane_attach(pending.clone(), window, cx);
        },
    )
    .detach();
    let handle = pending.read(cx).focus_handle.clone();
    watch_pane_focus(&handle, pending.entity_id(), window, cx);
    start_pane_attach(pending.clone(), window, cx);
    PaneSlot::Connecting(pending)
}

fn start_pane_attach(
    pending: Entity<crate::ui::pending_pane::PendingPane>,
    window: &mut Window,
    cx: &mut Context<Tty7App>,
) {
    let attach = pending.read(cx).attach.clone();
    let slot_id = pending.entity_id();
    let font_size = attach.font_size;
    let client = crate::ui::tree_sync::control_for(cx, WorkspaceStore::host_of(cx, attach.owner));
    let config = crate::terminal::remote::terminal_config_from_user(cx.global::<Config>());
    cx.spawn_in(window, async move |this, cx| {
        let parts = crate::core::server::runtime()
            .spawn(async move {
                let client = client.ok_or_else(|| anyhow::anyhow!("server is not connected"))?;
                let route = crate::terminal::PaneRoute::for_workspace(attach.workspace.as_ref());
                let pane_id = attach.pane.id.as_ref().unwrap().parse().unwrap();
                let terminal = crate::terminal::RemoteTerminal::attach_on(
                    (*client).clone(),
                    &route,
                    crate::terminal::TermSize::new(80, 24),
                    attach.pane,
                    config,
                )
                .await?;
                Ok::<_, anyhow::Error>(crate::terminal::view::ShellParts {
                    terminal,
                    pane_id,
                    workspace: attach.workspace,
                    owner: Some(attach.owner),
                })
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|parts| parts.map_err(|error| error.to_string()));
        let _ = this.update_in(cx, |app, window, cx| {
            app.land_pane(slot_id, &pending, parts, font_size, window, cx);
        });
    })
    .detach();
}

fn build_terminal_view(
    parts: crate::terminal::view::ShellParts,
    font_size: f32,
    window: &mut Window,
    cx: &mut Context<Tty7App>,
) -> Entity<TerminalView> {
    let view = cx.new(|cx| {
        let mut view = TerminalView::from_shell_parts(parts, window, cx);
        view.font_size = px(font_size);
        view
    });
    cx.subscribe_in(&view, window, |_, _, _: &ChildExited, _, cx| cx.notify())
        .detach();
    cx.subscribe_in(
        &view,
        window,
        |app, _view, _: &crate::terminal::view::AgentSessionChanged, _window, cx| {
            app.save_session(cx);
        },
    )
    .detach();
    cx.subscribe_in(
        &view,
        window,
        |app, _view, ev: &crate::terminal::view::AgentDetected, _window, cx| {
            app.note_agent_detected(ev.0, cx);
        },
    )
    .detach();
    let handle = view.read(cx).focus_handle.clone();
    watch_pane_focus(&handle, view.entity_id(), window, cx);
    view
}

/// Record `leaf` as the pane the tab holding it comes back to.
///
/// Which tab that is gets asked of the layout rather than assumed to be the
/// active one: a pane dragged into another tab takes focus with it, and it is
/// the tab holding it now whose memory the arrival should change. A leaf no
/// tab holds — one that has just closed, or arrived after its slot went away —
/// is recorded nowhere.
fn remember_leaf_in(tabs: &mut [Tab], leaf: gpui::EntityId) {
    let held = tabs
        .iter_mut()
        .find(|tab| tab.pane.leaves().iter().any(|l| l.entity_id() == leaf));
    if let Some(tab) = held {
        tab.last_focused = Some(leaf);
    }
}

/// Put `new` where the slot `old` named stood, carrying that tab's focus
/// memory across with it.
///
/// The memory has to move because the id it holds does not survive the swap.
/// Focus arriving in a pane that is still coming up is recorded against the
/// *pending* slot — that is why connecting slots are watched at all — and that
/// slot's id dies the moment the pane lands. Left behind, the memory names an
/// entity no tab holds, `focus_target` falls through `leaf_matching_or_first`,
/// and the tab comes back to its first leaf: #843 again, one landing later.
///
/// Nothing else writes the answer down in that case. `land_pane` re-focuses
/// the pane it built only when the pending slot still held focus, and with
/// focus off the panes the switch-away sample has nothing to read either.
fn replace_leaf_in(tabs: &mut [Tab], old: gpui::EntityId, new: PaneSlot) {
    for tab in tabs.iter_mut() {
        if tab.pane.replace_leaf(old, new.clone()) {
            if tab.last_focused == Some(old) {
                tab.last_focused = Some(new.entity_id());
            }
            break;
        }
    }
}

/// Repaint the chrome that marks the focused pane, and record the leaf as the
/// one its tab returns to (#843).
///
/// Every leaf is watched, connecting slots included: a pane can be focused
/// while it is still coming up, and if the tab is left in that moment the
/// answer has to already be written down.
fn watch_pane_focus(
    handle: &gpui::FocusHandle,
    leaf: gpui::EntityId,
    window: &mut Window,
    cx: &mut Context<Tty7App>,
) {
    let app = cx.weak_entity();
    window
        .on_focus_in(handle, cx, move |_window, cx| {
            if let Some(app) = app.upgrade() {
                app.update(cx, |app, cx| {
                    app.remember_focused_leaf(leaf);
                    cx.notify();
                });
            }
        })
        .detach();
}

/// Reads the Settings "Shell Arguments" field as a command line (#551).
///
/// The field is one line of text standing in for the `shell.args` array, so
/// this and [`join_shell_args`] have to be exact inverses of each other — the
/// field is refilled from the array every time Settings opens, and committed
/// back on every blur. Quoting rules are the smallest set that can spell any
/// argv: single quotes take everything literally, double quotes take everything
/// literally except `\"` and `\\`, and whitespace outside quotes separates
/// words.
///
/// A lone backslash outside quotes is *not* an escape, unlike a POSIX shell:
/// these arguments are handed to the process as argv without a shell in
/// between, and `--dir C:\Users\me` has to keep its backslashes on the platform
/// where that is how a path is spelled. `#` starts no comment here either, for
/// the same reason: nothing in an argv list is a comment, and swallowing the
/// rest of the line would be the silent rewrite this whole change exists to
/// stop.
///
/// Returns `Err` when a quote never closes: that text names no argv at all.
pub(crate) fn split_shell_args(input: &str) -> Result<Vec<String>, ()> {
    let mut words = Vec::new();
    let mut current = String::new();
    // A word can be empty and still be a word — `''` is a real argument that
    // whitespace splitting cannot spell, so emptiness alone cannot end one.
    let mut started = false;
    let mut quote: Option<char> = None;
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        match (quote, ch) {
            (Some(q), c) if c == q => quote = None,
            // Only inside double quotes, and only for the two characters that
            // would otherwise be unspellable there.
            (Some('"'), '\\') => match chars.clone().next() {
                Some(next @ ('"' | '\\')) => {
                    chars.next();
                    current.push(next);
                }
                _ => current.push('\\'),
            },
            (Some(_), c) => current.push(c),
            (None, '\'' | '"') => {
                quote = Some(ch);
                started = true;
            }
            (None, c) if c.is_whitespace() => {
                if started {
                    words.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            (None, c) => {
                current.push(c);
                started = true;
            }
        }
    }
    if quote.is_some() {
        return Err(());
    }
    if started {
        words.push(current);
    }
    Ok(words)
}

/// Writes an argv array back into the Settings "Shell Arguments" field (#551).
///
/// The exact inverse of [`split_shell_args`], and quotes only what it must:
/// `join(" ")` cannot spell an argument that contains a space, so a legal
/// `"args": ["-c", "echo hi"]` used to refill as three words and re-commit as
/// three argv on the next blur. Arguments that need no quoting are written
/// bare, so the common `--login --color=auto` still reads as the user typed it.
pub(crate) fn join_shell_args(args: &[String]) -> String {
    args.iter()
        .map(|arg| quote_shell_arg(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

fn quote_shell_arg(arg: &str) -> String {
    if !arg.is_empty()
        && !arg
            .chars()
            .any(|c| c.is_whitespace() || c == '\'' || c == '"')
    {
        return arg.to_string();
    }
    // Single quotes need no escapes at all, so they are the first choice; an
    // argument containing one falls back to double quotes, which can escape.
    if !arg.contains('\'') {
        return format!("'{arg}'");
    }
    let mut quoted = String::with_capacity(arg.len() + 2);
    quoted.push('"');
    for c in arg.chars() {
        if c == '"' || c == '\\' {
            quoted.push('\\');
        }
        quoted.push(c);
    }
    quoted.push('"');
    quoted
}

#[cfg(test)]
mod window_drag_tests {
    use gpui::{
        Context, InteractiveElement as _, IntoElement, Modifiers, MouseButton, MouseDownEvent,
        MouseMoveEvent, MouseUpEvent, ParentElement as _, Pixels, PlatformInput, Point, Render,
        Styled as _, TestAppContext, VisualTestContext, Window, div, point, px,
    };
    use std::cell::Cell;
    use std::rc::Rc;

    struct Host;
    impl Render for Host {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child(super::title_bar_drag(
                div().id("stand-in-title-bar").w_full().h(px(40.)),
                "stand-in-title-bar",
                window,
                cx,
            ))
        }
    }

    struct HandleOverRow {
        occluded: bool,
    }
    impl Render for HandleOverRow {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let handle = div()
                .absolute()
                .top_0()
                .left(px(296.))
                .w(px(8.))
                .h_full()
                .cursor_col_resize()
                .on_mouse_down(MouseButton::Left, |_, window, _| window.refresh());
            let handle = if self.occluded {
                handle.occlude()
            } else {
                handle
            };
            div()
                .relative()
                .size_full()
                .child(super::title_bar_drag(
                    div().id("stand-in-title-bar").w_full().h(px(40.)),
                    "stand-in-title-bar",
                    window,
                    cx,
                ))
                .child(handle)
        }
    }

    struct PerFrameCellHost;
    impl Render for PerFrameCellHost {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let should_move = Rc::new(Cell::new(false));
            div().size_full().child(
                div()
                    .id("per-frame-cell")
                    .w_full()
                    .h(px(40.))
                    .on_mouse_down(MouseButton::Left, {
                        let should_move = should_move.clone();
                        move |_, _, _| should_move.set(true)
                    })
                    .on_mouse_move(move |_, window, _| {
                        if should_move.replace(false) {
                            window.start_window_move();
                        }
                    }),
            )
        }
    }

    fn down(at: Point<Pixels>) -> PlatformInput {
        PlatformInput::MouseDown(MouseDownEvent {
            button: MouseButton::Left,
            position: at,
            modifiers: Modifiers::none(),
            click_count: 1,
            first_mouse: false,
        })
    }

    fn up(at: Point<Pixels>) -> PlatformInput {
        PlatformInput::MouseUp(MouseUpEvent {
            button: MouseButton::Left,
            position: at,
            modifiers: Modifiers::none(),
            click_count: 1,
        })
    }

    fn moved(at: Point<Pixels>, held: bool) -> PlatformInput {
        PlatformInput::MouseMove(MouseMoveEvent {
            position: at,
            pressed_button: held.then_some(MouseButton::Left),
            modifiers: Modifiers::none(),
        })
    }

    const ON_ROW: Point<Pixels> = Point {
        x: px(300.),
        y: px(20.),
    };

    fn drifted(at: Point<Pixels>) -> Point<Pixels> {
        point(at.x + px(12.), at.y + px(3.))
    }

    fn press_repaint_move(vcx: &mut VisualTestContext, at: Point<Pixels>) {
        vcx.update(|window, cx| {
            window.dispatch_event(moved(at, false), cx);
            window.dispatch_event(down(at), cx);
        });
        vcx.update(|window, _| window.refresh());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            window.dispatch_event(moved(drifted(at), true), cx);
        });
        vcx.run_until_parked();
    }

    #[gpui::test]
    #[should_panic(expected = "not implemented")]
    fn the_arm_survives_a_repaint_between_press_and_move(cx: &mut TestAppContext) {
        cx.update(gpui::component::init);
        let window = cx.add_window(|_, _| Host);
        let mut vcx = VisualTestContext::from_window(window.into(), cx);
        press_repaint_move(&mut vcx, ON_ROW);
    }

    #[gpui::test]
    fn a_per_frame_cell_loses_the_arm_to_the_same_repaint(cx: &mut TestAppContext) {
        let window = cx.add_window(|_, _| PerFrameCellHost);
        let mut vcx = VisualTestContext::from_window(window.into(), cx);
        press_repaint_move(&mut vcx, ON_ROW);
    }

    #[gpui::test]
    fn a_press_alone_does_not_move_the_window(cx: &mut TestAppContext) {
        cx.update(gpui::component::init);
        let window = cx.add_window(|_, _| Host);
        let mut vcx = VisualTestContext::from_window(window.into(), cx);
        vcx.update(|window, cx| {
            window.dispatch_event(moved(ON_ROW, false), cx);
            window.dispatch_event(down(ON_ROW), cx);
            window.dispatch_event(up(ON_ROW), cx);
        });
        vcx.run_until_parked();
    }

    #[gpui::test]
    fn a_release_disarms_so_a_later_hover_does_not_drag(cx: &mut TestAppContext) {
        cx.update(gpui::component::init);
        let window = cx.add_window(|_, _| Host);
        let mut vcx = VisualTestContext::from_window(window.into(), cx);
        vcx.update(|window, cx| {
            window.dispatch_event(moved(ON_ROW, false), cx);
            window.dispatch_event(down(ON_ROW), cx);
            window.dispatch_event(up(ON_ROW), cx);
        });
        vcx.update(|window, _| window.refresh());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            window.dispatch_event(moved(drifted(ON_ROW), false), cx);
        });
        vcx.run_until_parked();
    }

    #[gpui::test]
    fn a_press_on_a_resize_handle_does_not_move_the_window(cx: &mut TestAppContext) {
        let window = cx.add_window(|_, _| HandleOverRow { occluded: true });
        let mut vcx = VisualTestContext::from_window(window.into(), cx);
        press_repaint_move(&mut vcx, ON_ROW);
    }

    #[gpui::test]
    #[should_panic(expected = "not implemented")]
    fn a_handle_without_a_blocking_hitbox_hands_the_press_to_the_row(cx: &mut TestAppContext) {
        cx.update(gpui::component::init);
        let window = cx.add_window(|_, _| HandleOverRow { occluded: false });
        let mut vcx = VisualTestContext::from_window(window.into(), cx);
        press_repaint_move(&mut vcx, ON_ROW);
    }

    #[gpui::test]
    fn two_rows_on_screen_keep_separate_arms(cx: &mut TestAppContext) {
        struct TwoRows;
        impl Render for TwoRows {
            fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                div()
                    .size_full()
                    .child(super::title_bar_drag(
                        div().id("row-a").w_full().h(px(40.)),
                        "row-a",
                        window,
                        cx,
                    ))
                    .child(super::title_bar_drag(
                        div().id("row-b").w_full().h(px(40.)),
                        "row-b",
                        window,
                        cx,
                    ))
            }
        }

        cx.update(gpui::component::init);
        let window = cx.add_window(|_, _| TwoRows);
        let mut vcx = VisualTestContext::from_window(window.into(), cx);
        vcx.update(|window, cx| {
            window.dispatch_event(moved(point(px(300.), px(20.)), false), cx);
            window.dispatch_event(down(point(px(300.), px(20.))), cx);
        });
        vcx.update(|window, _| window.refresh());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            window.dispatch_event(moved(point(px(312.), px(60.)), false), cx);
        });
        vcx.run_until_parked();
    }
}

#[cfg(test)]
mod tests {
    use super::close_reason;
    use super::{
        CloseReason, Dir, Pane, Rename, TERMINAL_MIN_W, Tab, clear_window_override_values,
        close_prompt, join_shell_args, one_slot_move, rename_outcome, side_panel_max,
        split_shell_args, step_in_order,
    };

    #[test]
    fn title_bar_buttons_rest_out_of_sight_only_when_asked_to_and_nobody_points() {
        // Off: painted whether or not the pointer is anywhere near.
        assert!(super::titlebar_chrome_shown(false, false));
        assert!(super::titlebar_chrome_shown(false, true));
        // On: painted exactly while the pointer is over the bar.
        assert!(!super::titlebar_chrome_shown(true, false));
        assert!(super::titlebar_chrome_shown(true, true));
    }

    #[test]
    fn a_rename_box_left_alone_is_not_a_rename() {
        // The box opens holding the label already on screen, and `Blur`
        // commits — so this is what happens when the user opens it, thinks
        // better of it, and clicks away.
        assert_eq!(
            rename_outcome("api", "api"),
            Rename::Unchanged,
            "an untouched box asked for nothing"
        );
        assert_eq!(
            rename_outcome("  api  ", "api"),
            Rename::Unchanged,
            "whitespace either side is not an edit"
        );
    }

    #[test]
    fn an_emptied_rename_box_gives_the_tab_back_to_its_pane() {
        // The only way to remove a name once set, so it has to survive the
        // comparison above.
        assert_eq!(rename_outcome("", "api"), Rename::Cleared);
        assert_eq!(rename_outcome("   ", "api"), Rename::Cleared);
    }

    #[test]
    fn a_typed_rename_box_names_the_tab() {
        assert_eq!(
            rename_outcome("billing", "api"),
            Rename::Named("billing".into())
        );
        assert_eq!(
            rename_outcome("  billing  ", "api"),
            Rename::Named("billing".into()),
            "the name is stored trimmed"
        );
    }

    const SIDEBAR_MIN: f32 = crate::ui::tab_sidebar::MIN_SIDEBAR_WIDTH;
    const PANEL_MIN: f32 = crate::ui::right_panel::MIN_WIDTH;

    /// #738: which pane a directional move came from is remembered against the
    /// pane it landed on, not against the direction alone.
    ///
    /// One slot per direction is enough for a single move and back, but the
    /// second step of a walk overwrites the first: left off `3` onto `2` and
    /// left again onto `1` would leave only `1 -> 2`, and the second move back
    /// right — the one out of `2` — would be handed no origin and fall to the
    /// geometry that sent the user to the wrong pane in the first place.
    #[test]
    fn each_pane_remembers_the_move_that_landed_on_it() {
        fn id(n: u64) -> gpui::EntityId {
            gpui::EntityId::from(n)
        }
        let mut tab = Tab::new(Pane::Empty);
        let live = [id(1), id(2), id(3)];

        tab.remember_focus_origin(id(3), id(2), Dir::Left, &live);
        tab.remember_focus_origin(id(2), id(1), Dir::Left, &live);

        // Walking back retraces both steps rather than only the last one.
        assert_eq!(tab.focus_origin(id(1), Dir::Right), Some(id(2)));
        assert_eq!(tab.focus_origin(id(2), Dir::Right), Some(id(3)));
        // Nothing is claimed about a direction no move went in, or about a pane
        // no move has landed on.
        assert_eq!(tab.focus_origin(id(2), Dir::Left), None);
        assert_eq!(tab.focus_origin(id(3), Dir::Right), None);

        // A pane the tab no longer holds takes its entries with it, on either
        // side: with `3` closed, `2` no longer remembers having come from it,
        // and the move back out of `2` is left to geometry.
        tab.remember_focus_origin(id(1), id(2), Dir::Right, &[id(1), id(2)]);
        assert_eq!(tab.focus_origin(id(2), Dir::Right), None);
        assert_eq!(tab.focus_origin(id(2), Dir::Left), Some(id(1)));
    }

    /// Two panels that each cap themselves at half the window leave the
    /// terminal nothing when both are open, so the cap is what is left after
    /// the terminal's floor and the *other* panel's floor — or half the window,
    /// whichever binds harder.
    #[test]
    fn the_terminal_is_spoken_for_before_either_panel_is() {
        // Mid width: the reservation binds, and a panel dragged to it with the
        // other at its floor leaves the terminal exactly its floor. Two halves
        // left it nothing.
        let mid = 900.;
        let sidebar = side_panel_max(mid, SIDEBAR_MIN, PANEL_MIN);
        assert_eq!(sidebar, mid - TERMINAL_MIN_W - PANEL_MIN);
        assert_eq!(mid - sidebar - PANEL_MIN, TERMINAL_MIN_W);

        // With nothing on the other side, half the window already leaves the
        // terminal the other half, so the older cap is the one that binds and
        // a lone panel behaves exactly as it always did.
        assert_eq!(side_panel_max(mid, SIDEBAR_MIN, 0.), mid / 2.);
    }

    /// The reservation must only ever take width away from a panel. On a wide
    /// window it works out *larger* than the half-window cap that was already
    /// there, and letting it win would widen the ceiling instead.
    #[test]
    fn a_wide_window_still_stops_a_panel_at_half_of_it() {
        let wide = 1440.;
        assert!(
            wide - TERMINAL_MIN_W - PANEL_MIN > wide / 2.,
            "otherwise this test is not testing the case it names"
        );
        assert_eq!(side_panel_max(wide, SIDEBAR_MIN, PANEL_MIN), wide / 2.);
        assert_eq!(side_panel_max(wide, PANEL_MIN, SIDEBAR_MIN), wide / 2.);
    }

    /// Below the width where everything fits, the floor wins over the
    /// reservation: a cap under a panel's own minimum would be a panel drawn
    /// narrower than it can be read at, and the terminal — which can reflow —
    /// takes the shortfall instead.
    #[test]
    fn a_window_too_narrow_for_all_three_falls_back_to_the_floors() {
        let narrow = 720.;
        assert_eq!(side_panel_max(narrow, SIDEBAR_MIN, PANEL_MIN), SIDEBAR_MIN);
        assert_eq!(side_panel_max(narrow, PANEL_MIN, SIDEBAR_MIN), PANEL_MIN);
        // Both panels pinned to their floors leaves the terminal the rest —
        // less than its floor, but more than the 260-odd points two saved
        // widths used to leave it.
        assert!(narrow - SIDEBAR_MIN - PANEL_MIN >= 300.);
    }

    #[test]
    fn the_close_question_names_what_it_is_about_to_end() {
        use crate::terminal::view::PaneBusy;
        crate::ui::i18n::set_locale("en");

        let build = CloseReason::Busy(PaneBusy::Command(uuid::Uuid::nil()));
        // The command is in the body, not a generic "are you sure".
        let (title, body) = close_prompt(true, &build, Some("cargo"));
        assert!(body.contains("cargo"), "{body}");
        assert!(!body.contains("{what}"), "the placeholder leaked: {body}");
        assert!(title.contains("tab"), "{title}");
        // Same reason, but the pane has siblings: the tab survives, so the
        // question must not claim otherwise.
        let (pane_title, _) = close_prompt(false, &build, None);
        assert!(pane_title.contains("pane"), "{pane_title}");
        assert_ne!(title, pane_title);

        let agent = CloseReason::Busy(PaneBusy::Agent("Claude Code"));
        let (_, body) = close_prompt(true, &agent, None);
        assert!(body.contains("Claude Code"), "{body}");
        assert!(!body.contains("{agent}"), "the placeholder leaked: {body}");

        // A live SSH connection keeps its own wording rather than being folded
        // into the busy copy.
        let (ssh_title, ssh_body) = close_prompt(true, &CloseReason::LiveSsh, None);
        assert_ne!(ssh_title, title);
        assert!(!ssh_body.is_empty());
    }

    /// `WhenBusy` is the question tty7 always asked; `Always` adds one for an
    /// idle shell without hiding what a busy one is doing; `Never` drops the
    /// busy question — and none of them touches the SSH warning, which the
    /// user turned on separately.
    #[test]
    fn each_confirm_mode_asks_what_it_says_and_the_ssh_warning_always_stands() {
        use crate::core::config::ConfirmClose::{Always, Never, WhenBusy};
        use crate::terminal::view::PaneBusy;
        let build = || Some(PaneBusy::Command(uuid::Uuid::nil()));

        assert_eq!(close_reason(WhenBusy, false, None), None);
        assert_eq!(
            close_reason(WhenBusy, false, build()),
            Some(CloseReason::Busy(PaneBusy::Command(uuid::Uuid::nil())))
        );
        assert_eq!(close_reason(Always, false, None), Some(CloseReason::Idle));
        assert_eq!(
            close_reason(Always, false, build()),
            Some(CloseReason::Busy(PaneBusy::Command(uuid::Uuid::nil())))
        );
        assert_eq!(close_reason(Never, false, build()), None);
        for mode in [Never, WhenBusy, Always] {
            assert_eq!(
                close_reason(mode, true, build()),
                Some(CloseReason::LiveSsh),
                "{mode:?}"
            );
        }
    }

    #[test]
    fn the_idle_and_bulk_questions_say_what_goes() {
        crate::ui::i18n::set_locale("en");
        let (tab_title, body) = close_prompt(true, &CloseReason::Idle, None);
        assert!(tab_title.contains("tab"), "{tab_title}");
        assert!(!body.is_empty());
        let (pane_title, _) = close_prompt(false, &CloseReason::Idle, None);
        assert!(pane_title.contains("pane"), "{pane_title}");

        let (three, _) = close_prompt(true, &CloseReason::Tabs(3), None);
        assert_eq!(three, "Close 3 tabs?");
        let (one, _) = close_prompt(true, &CloseReason::Tabs(1), None);
        assert_eq!(one, "Close 1 tab?");
    }

    #[test]
    fn a_layout_that_came_back_short_says_how_short() {
        crate::ui::i18n::set_locale("en");
        for n in [1usize, 2, 9] {
            let text =
                crate::ui::i18n::t_plural(crate::ui::i18n::L10nKey::AppTabsNotRestored, n, &[]);
            assert!(text.contains(&n.to_string()), "{n}: {text}");
            assert!(!text.contains("{count}"), "the placeholder leaked: {text}");
        }
        // Singular is not "1 tabs".
        let one = crate::ui::i18n::t_plural(crate::ui::i18n::L10nKey::AppTabsNotRestored, 1, &[]);
        assert!(one.contains("1 tab "), "{one}");
    }

    #[test]
    fn non_windows_reset_preserves_the_synced_windows_backdrop() {
        let mut config = crate::core::config::Config::default();
        config.window_opacity = Some(0.8);
        config.window_blur = Some(true);
        config.window_backdrop = crate::core::config::WindowBackdrop::Mica;

        clear_window_override_values(&mut config, false);

        assert_eq!(config.window_opacity, None);
        assert_eq!(config.window_blur, None);
        assert_eq!(
            config.window_backdrop,
            crate::core::config::WindowBackdrop::Mica,
            "an inert synchronized backdrop is not a local override to reset"
        );
    }

    #[test]
    fn windows_reset_clears_the_local_backdrop_override() {
        let mut config = crate::core::config::Config::default();
        config.window_backdrop = crate::core::config::WindowBackdrop::Acrylic;

        clear_window_override_values(&mut config, true);

        assert_eq!(
            config.window_backdrop,
            crate::core::config::WindowBackdrop::Auto
        );
    }

    #[test]
    fn stepping_through_tabs_follows_display_order_and_wraps() {
        let order = [0, 1, 2];
        assert_eq!(step_in_order(&order, 0, true), Some(1));
        assert_eq!(step_in_order(&order, 2, true), Some(0));
        assert_eq!(step_in_order(&order, 0, false), Some(2));
        assert_eq!(step_in_order(&order, 1, false), Some(0));
        // Pressing it again keeps going — this is not the MRU switcher, which
        // bounces between the last two tabs (#867).
        let mut at = 0;
        let seen: Vec<usize> = (0..4)
            .map(|_| {
                at = step_in_order(&order, at, true).unwrap();
                at
            })
            .collect();
        assert_eq!(seen, vec![1, 2, 0, 1]);
    }

    #[test]
    fn stepping_follows_the_grouped_sidebar_order_not_the_index() {
        // Sidebar groups reorder the rows: index 2 is shown second.
        let order = [0, 2, 1, 3];
        assert_eq!(step_in_order(&order, 0, true), Some(2));
        assert_eq!(step_in_order(&order, 2, true), Some(1));
        assert_eq!(step_in_order(&order, 3, true), Some(0));
        assert_eq!(step_in_order(&order, 0, false), Some(3));
    }

    #[test]
    fn stepping_has_nowhere_to_go_with_one_tab() {
        assert_eq!(step_in_order(&[], 0, true), None);
        assert_eq!(step_in_order(&[0], 0, true), None);
        assert_eq!(step_in_order(&[0], 0, false), None);
    }

    #[test]
    fn moving_a_tab_one_slot_puts_it_where_the_neighbour_was() {
        // A move, not a trade: the neighbour it crossed shifts one slot.
        assert_eq!(one_slot_move(&[0, 1, 2], 3, 1, true), Some(vec![0, 2, 1]));
        assert_eq!(one_slot_move(&[0, 1, 2], 3, 1, false), Some(vec![1, 0, 2]));
    }

    #[test]
    fn a_tab_moved_past_an_end_carries_the_whole_run_with_it() {
        // Through the wrap the tab lands at the far end and the run it
        // crossed shifts one slot — `[c, a, b]`, not `[c, b, a]`.
        assert_eq!(one_slot_move(&[0, 1, 2], 3, 2, true), Some(vec![2, 0, 1]));
        assert_eq!(one_slot_move(&[0, 1, 2], 3, 0, false), Some(vec![1, 2, 0]));
    }

    #[test]
    fn a_move_inside_a_sidebar_group_leaves_the_other_groups_alone() {
        // Tabs 0, 2 and 4 are one group, 1 and 3 another: only the group's
        // own slots are reassigned, and the wrap stays inside it.
        assert_eq!(
            one_slot_move(&[0, 2, 4], 5, 2, true),
            Some(vec![0, 1, 4, 3, 2])
        );
        assert_eq!(
            one_slot_move(&[0, 2, 4], 5, 0, false),
            Some(vec![2, 1, 4, 3, 0])
        );
        assert_eq!(
            one_slot_move(&[1, 3], 5, 3, true),
            Some(vec![0, 3, 2, 1, 4])
        );
    }

    #[test]
    fn a_move_with_nothing_to_move_is_refused() {
        assert_eq!(one_slot_move(&[], 0, 0, true), None);
        assert_eq!(one_slot_move(&[0], 3, 0, true), None);
        assert_eq!(one_slot_move(&[0, 1, 2], 3, 7, true), None);
    }

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|part| part.to_string()).collect()
    }

    #[test]
    fn shell_arguments_round_trip_between_field_text_and_argv() {
        for case in [
            &["-l"][..],
            &["-c", "echo hi"],
            // A space-join cannot even spell these three.
            &[""],
            &["don't"],
            &["--say", "it's \"quoted\""],
            // Backslashes are how a path is spelled on Windows, and the field
            // has to be able to carry one either bare or inside quotes.
            &[r"--dir", r"C:\Users\me"],
            &[r"--dir", r"C:\Program Files\tty7"],
            &["--tag", "#1"],
        ] {
            let argv = argv(case);
            let field_text = join_shell_args(&argv);
            assert_eq!(
                split_shell_args(&field_text).expect("tty7's own refill must parse"),
                argv,
                "round trip through {field_text:?}"
            );
        }
        // Nothing that does not need quoting acquires any: the everyday field
        // still reads exactly like the user typed it.
        assert_eq!(
            join_shell_args(&argv(&["-l", "--color=auto", r"C:\Users\me", "#1"])),
            r"-l --color=auto C:\Users\me #1"
        );
        assert_eq!(join_shell_args(&[]), "");
    }

    /// What the user types has to reach argv meaning what it says: quoted text
    /// is one argument, and nothing outside quotes is an escape or a comment.
    #[test]
    fn shell_arguments_split_the_way_the_field_promises() {
        assert_eq!(
            split_shell_args("--login -c \"echo hi\"").expect("balanced quotes parse"),
            argv(&["--login", "-c", "echo hi"])
        );
        assert_eq!(
            split_shell_args("-c 'echo  hi'").expect("single quotes parse"),
            argv(&["-c", "echo  hi"])
        );
        // A backslash outside quotes is a character, not an escape: there is no
        // shell between this field and argv, and POSIX rules would quietly turn
        // a Windows path into `C:Usersme`.
        assert_eq!(
            split_shell_args(r"--dir C:\Users\me").expect("a bare path parses"),
            argv(&["--dir", r"C:\Users\me"])
        );
        // `#` starts no comment either — swallowing the rest of the line is the
        // silent rewrite this change exists to stop.
        assert_eq!(
            split_shell_args("--tag #1 --verbose").expect("a hash parses"),
            argv(&["--tag", "#1", "--verbose"])
        );
        // Inside double quotes, and only there, `\"` and `\\` stand for
        // themselves — that is how `join_shell_args` spells an argument that
        // carries both kinds of quote.
        assert_eq!(
            split_shell_args("\"it's \\\"quoted\\\"\"").expect("escapes parse"),
            argv(&["it's \"quoted\""])
        );
        assert_eq!(
            split_shell_args("'' -l").expect("an empty argument parses"),
            argv(&["", "-l"])
        );
    }

    /// The other half of the #551 contract: a value that cannot become argv is
    /// refused, not shredded into fragments that happen to contain quotes.
    #[test]
    fn unbalanced_quotes_are_refused_not_shredded() {
        assert!(split_shell_args("-c \"echo hi").is_err());
        assert!(split_shell_args("--name 'tty7").is_err());
        assert!(split_shell_args("\"a\\\"").is_err());
    }
}

#[cfg(test)]
pub(crate) mod test_window {
    use crate::core::config::Config;
    use crate::ui::app::Tty7App;
    use gpui::{AppContext, Entity, TestAppContext, VisualTestContext};

    pub(crate) fn harness(cx: &mut TestAppContext) -> (Entity<Tty7App>, VisualTestContext) {
        crate::core::config::pin_test_config_dir();

        cx.executor().allow_parking();
        cx.update(|cx| {
            gpui::component::init(cx);
            cx.set_global(Config::default());
            crate::ui::keymap::init(cx);
        });
        let window = cx.add_window(|window, cx| {
            let app = cx.new(|cx| Tty7App::new_view(uuid::Uuid::new_v4(), window, cx));
            gpui::component::Root::new(app, window, cx)
        });
        window
            .update(cx, |_, window, _| window.activate_window())
            .unwrap();
        cx.background_executor.run_until_parked();
        let app = window
            .update(cx, |root, _, _| {
                root.view()
                    .clone()
                    .downcast::<Tty7App>()
                    .ok()
                    .expect("window root wraps a Tty7App")
            })
            .unwrap();
        let vcx = VisualTestContext::from_window(window.into(), cx);
        (app, vcx)
    }

    /// A window carrying `n` quiet tabs, active on the first.
    pub(crate) fn harness_with_tabs(
        cx: &mut TestAppContext,
        n: usize,
    ) -> (
        Entity<Tty7App>,
        VisualTestContext,
        Vec<tokio::sync::mpsc::UnboundedReceiver<tty7_client::v1::TerminalInput>>,
    ) {
        use crate::terminal::view::quiet_test_pane;
        use crate::ui::pane::{Pane, PaneSlot};

        let (app, mut vcx) = harness(cx);
        vcx.update(|_, cx| {
            let mut cfg = cx.global::<Config>().clone();
            cfg.cursor_blink = false;
            cx.set_global(cfg);
        });
        let streams = app.update_in(&mut vcx, |app, window, cx| {
            let mut streams = Vec::new();
            for i in 0..n {
                let (view, stream) = quiet_test_pane(i as u64 + 1, window, cx);
                app.tabs
                    .push(super::Tab::new(Pane::Leaf(PaneSlot::Ready(view))));
                streams.push(stream);
            }
            app.active = 0;
            cx.notify();
            streams
        });
        vcx.background_executor.run_until_parked();
        (app, vcx, streams)
    }
}

#[cfg(test)]
mod cursor_blink_gpui_tests {
    use super::test_window::harness;
    use crate::core::config::Config;
    use crate::terminal::view::quiet_test_pane;
    use crate::ui::pane::{Pane, PaneSlot};
    use gpui::TestAppContext;

    #[gpui::test]
    fn only_the_focused_pane_advances_its_blink_phase(cx: &mut TestAppContext) {
        let (app, mut vcx) = harness(cx);
        vcx.update(|_, cx| {
            let mut cfg = cx.global::<Config>().clone();
            cfg.cursor_blink = true;
            cx.set_global(cfg);
        });

        let (left, right, _streams) = app.update_in(&mut vcx, |app, window, cx| {
            let (left, left_stream) = quiet_test_pane(1, window, cx);
            let (right, right_stream) = quiet_test_pane(2, window, cx);
            app.tabs.push(super::Tab::new(Pane::split_node(
                gpui::Axis::Horizontal,
                0.5,
                Pane::Leaf(PaneSlot::Ready(left.clone())),
                Pane::Leaf(PaneSlot::Ready(right.clone())),
            )));
            app.active = 0;
            let left_focus = left.read(cx).focus_handle.clone();
            left_focus.focus(window, cx);
            cx.notify();
            (left, right, (left_stream, right_stream))
        });
        vcx.background_executor.run_until_parked();

        app.update_in(&mut vcx, |_, window, cx| {
            assert!(left.read(cx).focus_handle.is_focused(window));
            assert!(!right.read(cx).focus_handle.is_focused(window));
            assert!(left.read(cx).cursor_visible);
            assert!(right.read(cx).cursor_visible);
        });

        vcx.executor()
            .advance_clock(std::time::Duration::from_millis(530));
        vcx.background_executor.run_until_parked();

        app.update(&mut vcx, |_, cx| {
            assert!(!left.read(cx).cursor_visible, "the focused cursor blinks");
            assert!(
                right.read(cx).cursor_visible,
                "the unfocused cursor must keep a steady phase"
            );
        });
    }
}

#[cfg(test)]
mod keybinding_gpui_tests {
    use super::test_window::harness;
    use crate::core::config::Config;
    use crate::ui::app::Tty7App;
    use crate::ui::settings::SettingsSection;
    use gpui::{Entity, TestAppContext, VisualTestContext};

    fn begin_capture(app: &Entity<Tty7App>, vcx: &mut VisualTestContext, action: &str) {
        let action = action.to_string();
        app.update_in(vcx, |app, window, cx| {
            app.toggle_settings(window, cx);
            app.select_settings_section(SettingsSection::Keybindings, cx);
            app.start_recording_key(action, cx);
        });
    }

    /// Waits for `action`'s entry in config to read `expected` — compared as the
    /// JSON the file gets, since that is what the reader of `config.json` sees.
    fn wait_for_binding(vcx: &mut VisualTestContext, action: &str, expected: serde_json::Value) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            vcx.background_executor.run_until_parked();
            let got = vcx.update(|_, cx| {
                serde_json::to_value(cx.global::<Config>().keybindings.get(action))
                    .expect("a binding serializes")
            });
            if got == expected {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "binding for {action} never became {expected:?} (last {got:?})"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// Waits for the row to ask about a chord another action has, checks who
    /// it names, and answers Replace.
    fn replace_conflict(app: &Entity<Tty7App>, vcx: &mut VisualTestContext, owner: &str) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            vcx.background_executor.run_until_parked();
            let other = app.update_in(vcx, |app, _, _| {
                app.active_settings()
                    .and_then(|s| s.kb_conflict.as_ref().map(|c| c.other.clone()))
            });
            if let Some(other) = other {
                assert_eq!(
                    other, owner,
                    "the conflict names the action that has the chord"
                );
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "recording a taken chord never asked about it"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        app.update_in(vcx, |app, _, cx| app.resolve_keybinding_conflict(true, cx));
    }

    #[gpui::test]
    fn recording_a_shortcut_writes_the_override_and_ends_capture(cx: &mut TestAppContext) {
        let (app, mut vcx) = harness(cx);
        begin_capture(&app, &mut vcx, "NewTab");
        vcx.simulate_keystrokes("secondary-shift-f9");
        // A list, because recording a shortcut on the Settings page *sets* it:
        // the row showed one chord and now shows another. A bare string in
        // config adds a chord beside the default (#868), which is not what
        // the person at the row just did.
        wait_for_binding(
            &mut vcx,
            "NewTab",
            serde_json::json!(["secondary-shift-f9"]),
        );

        let recording = app.update_in(&mut vcx, |app, _, _| {
            app.active_settings().map(|s| s.recording.is_some())
        });
        assert_eq!(
            recording,
            Some(false),
            "capture should end after committing"
        );
    }

    #[gpui::test]
    fn recording_a_two_chord_sequence_writes_the_full_spec(cx: &mut TestAppContext) {
        let (app, mut vcx) = harness(cx);
        begin_capture(&app, &mut vcx, "CloseActiveTab");
        vcx.simulate_keystrokes("secondary-b");
        vcx.simulate_keystrokes("x");
        wait_for_binding(
            &mut vcx,
            "CloseActiveTab",
            serde_json::json!(["secondary-b x"]),
        );
    }

    #[gpui::test]
    fn recording_a_chord_another_action_also_has_takes_only_that_chord(cx: &mut TestAppContext) {
        let (app, mut vcx) = harness(cx);
        vcx.update(|_, cx| {
            cx.global_mut::<Config>().keybindings = serde_json::from_value(serde_json::json!({
                "NextTab": ["ctrl-tab", "secondary-alt-n"],
            }))
            .expect("the binding loads");
            crate::ui::keymap::rebind(cx);
        });
        begin_capture(&app, &mut vcx, "NewTab");
        vcx.simulate_keystrokes("secondary-alt-n");
        replace_conflict(&app, &mut vcx, "NextTab");
        wait_for_binding(&mut vcx, "NewTab", serde_json::json!(["secondary-alt-n"]));
        // Emptying the other action was right when an action had one chord.
        // With two, it would take Ctrl+Tab away as well, for a keystroke that
        // was never on it.
        wait_for_binding(&mut vcx, "NextTab", serde_json::json!(["ctrl-tab"]));
    }

    /// #901, the half that happens in the UI: Alt+1…9 belongs to vim, and the
    /// only gesture in the app that looks like "take this shortcut away" used
    /// to *reset* the row instead — a no-op on a row nobody had overridden,
    /// so the default appeared to restore itself however many times it was
    /// pressed.
    #[gpui::test]
    fn backspace_on_a_row_unbinds_the_action_rather_than_restoring_its_default(
        cx: &mut TestAppContext,
    ) {
        let (app, mut vcx) = harness(cx);
        let shipped = vcx
            .update(|_, cx| crate::ui::keymap::effective_key("ActivateTab1", cx))
            .expect("Go to Tab 1 ships with a chord");

        begin_capture(&app, &mut vcx, "ActivateTab1");
        vcx.simulate_keystrokes("backspace");
        wait_for_binding(&mut vcx, "ActivateTab1", serde_json::json!([]));

        vcx.update(|_, cx| {
            assert_eq!(
                crate::ui::keymap::effective_key("ActivateTab1", cx),
                None,
                "the row has no chord left to show"
            );
            let typed = [
                gpui::Keystroke::parse_with_os(&shipped, cx.platform_info().os)
                    .expect("the chord parses"),
            ];
            let context = [gpui::KeyContext::parse("Terminal").expect("the context parses")];
            assert!(
                cx.key_bindings()
                    .borrow()
                    .bindings_for_input(&typed, &context)
                    .0
                    .is_empty(),
                "{shipped} must reach the terminal now, not the tab switcher"
            );
        });

        // Reversible, and by the button that is already on the row: an
        // overridden action — unbound counts — shows **Reset**.
        app.update_in(&mut vcx, |app, _, cx| {
            app.reset_keybinding("ActivateTab1".to_string(), cx)
        });
        vcx.update(|_, cx| {
            assert_eq!(
                crate::ui::keymap::effective_key("ActivateTab1", cx).as_deref(),
                Some(shipped.as_str()),
                "Reset is the way back to the shipped chord"
            );
        });
    }

    #[gpui::test]
    fn escape_cancels_capture_without_writing(cx: &mut TestAppContext) {
        let (app, mut vcx) = harness(cx);
        app.update_in(&mut vcx, |app, window, cx| {
            app.toggle_settings(window, cx);
            app.select_settings_section(SettingsSection::Keybindings, cx);
            app.start_recording_key("NewTab".to_string(), cx);
        });
        vcx.simulate_keystrokes("escape");
        vcx.background_executor.run_until_parked();

        let stored = vcx.update(|_, cx| cx.global::<Config>().keybindings.contains_key("NewTab"));
        assert!(!stored, "Esc must not persist a binding");
        let recording = app.update_in(&mut vcx, |app, _, _| {
            app.active_settings().map(|s| s.recording.is_some())
        });
        assert_eq!(recording, Some(false));
    }
}

#[cfg(test)]
mod ui_font_gpui_tests {
    use super::test_window::harness;
    use crate::core::config::Config;
    use crate::ui::settings::ui_font_default_label;
    use gpui::TestAppContext;
    use gpui::component::Theme;

    /// Picking a face and picking Default back are the same rule read in both
    /// directions. Only one of them used to be spelled: the chrome took the
    /// pick, but clearing it wrote `None` to `config.json` and left the window
    /// in the old face until the next launch — a saved setting that looked
    /// like it had applied instantly and had not.
    #[gpui::test]
    fn clearing_the_interface_font_puts_the_stock_face_back(cx: &mut TestAppContext) {
        let (app, mut vcx) = harness(cx);
        let stock = vcx.update(|_, cx| Theme::global(cx).font_family.clone());

        app.update_in(&mut vcx, |app, window, cx| {
            app.commit_ui_font_family("Courier".to_string(), window, cx);
        });
        vcx.update(|_, cx| {
            assert_eq!(
                cx.global::<Config>().ui_font_family.as_deref(),
                Some("Courier")
            );
            assert_eq!(Theme::global(cx).font_family.as_ref(), "Courier");
        });

        app.update_in(&mut vcx, |app, window, cx| {
            app.commit_ui_font_family(ui_font_default_label().to_string(), window, cx);
        });
        vcx.update(|_, cx| {
            assert_eq!(cx.global::<Config>().ui_font_family, None);
            assert_eq!(
                Theme::global(cx).font_family,
                stock,
                "Default has to hand the interface back to the system face"
            );
        });
    }
}

#[cfg(test)]
mod restart_server_gpui_tests {
    use crate::core::config::Config;
    use crate::ui::app::Tty7App;
    use gpui::{AppContext, TestAppContext};

    /// Clicking Restart Server made the whole app disappear.
    ///
    /// The work that puts the window back together after the restart ends by
    /// rebuilding every local window from the machine tree, and the first thing
    /// that rebuild asks each window is which tabs it is showing — which it
    /// reads back out of the window registry. Run from inside `update_in` on
    /// this window's own entity, the first window it reaches for is the one the
    /// closure already holds leased, and gpui answers a double lease by
    /// panicking, which on the main thread is the process.
    ///
    /// Driven through `settle_after_restart` with a restart that "succeeded",
    /// because the crash is in the part that runs either way, not in the
    /// restart itself.
    #[gpui::test]
    async fn settling_after_a_restart_does_not_lease_the_window_twice(cx: &mut TestAppContext) {
        crate::core::config::pin_test_config_dir();
        cx.executor().allow_parking();
        cx.update(|cx| {
            gpui::component::init(cx);
            cx.set_global(Config::default());
            crate::ui::keymap::init(cx);
            crate::ui::windows::WindowRegistry::init(cx);
        });
        let window = cx.add_window(|window, cx| {
            let app = cx.new(|cx| Tty7App::new_view(uuid::Uuid::new_v4(), window, cx));
            gpui::component::Root::new(app, window, cx)
        });
        let app = window
            .update(cx, |root, _, _| {
                root.view()
                    .clone()
                    .downcast::<Tty7App>()
                    .ok()
                    .expect("window root wraps a Tty7App")
            })
            .unwrap();

        // Registered the way an opened window registers itself: without this
        // the rebuild finds no window to ask and never reaches for the entity,
        // which is the whole thing under test.
        let handle = window.into();
        let weak = app.downgrade();
        app.update(cx, |app, cx| {
            crate::ui::windows::WindowRegistry::register(cx, app.workspace, handle, weak);
        });

        Tty7App::settle_after_restart(app.downgrade(), Ok(()), &mut cx.to_async()).await;

        assert!(
            app.update(cx, |app, _| app.startup_error.is_none()),
            "a restart reported as successful must not leave an error banner"
        );
    }
}

#[cfg(test)]
mod rename_gpui_tests {
    use gpui::TestAppContext;

    use crate::ui::app::test_window::harness_with_tabs;

    #[gpui::test]
    fn a_rename_box_opens_with_the_caret_after_the_name(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);

        app.update_in(&mut vcx, |app, window, cx| {
            app.tabs[0].name = Some("work".into());
            app.start_rename(0, window, cx);
        });
        vcx.background_executor.run_until_parked();

        app.update(&mut vcx, |app, cx| {
            let input = app
                .renaming
                .as_ref()
                .expect("the rename box is up")
                .input
                .clone();
            let state = input.read(cx);
            let value = state.value().to_string();
            assert!(!value.is_empty(), "the box starts on the current name");
            let end = value.len();
            assert_eq!(
                state.selected_range(),
                end..end,
                "typing has to continue {value:?}, not land in front of it"
            );
        });
    }
}

// The output gate: a pane repaints on PTY output only while it is on screen.
// `Tty7App::render` declares the active tab's panes displayed each frame and
// everything else hidden; a pane nobody has declared — or whose id nobody
// registered — must err toward displayed, because the failure direction that
// matters is a visible pane that stops repainting.
#[cfg(test)]
mod displayed_gpui_tests {
    use gpui::TestAppContext;

    use crate::terminal::view::{declare_displayed, displayed_for_test, quiet_test_pane};
    use crate::ui::app::test_window::harness_with_tabs;

    fn pane_id(app: &super::Tty7App, tab: usize) -> gpui::EntityId {
        app.tabs[tab]
            .pane
            .first_leaf()
            .expect("tab has a pane")
            .entity_id()
    }

    #[gpui::test]
    fn the_output_gate_follows_the_active_tab(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 2);

        app.update_in(&mut vcx, |app, window, cx| {
            let (front, back) = (pane_id(app, 0), pane_id(app, 1));

            app.declare_displayed_panes(cx);
            assert_eq!(
                displayed_for_test(cx, front),
                Some(true),
                "the active tab's pane repaints on output"
            );
            assert_eq!(
                displayed_for_test(cx, back),
                Some(false),
                "a background tab's pane stays out of the frame loop"
            );

            app.activate(1, window, cx);
            app.declare_displayed_panes(cx);
            assert_eq!(displayed_for_test(cx, front), Some(false));
            assert_eq!(
                displayed_for_test(cx, back),
                Some(true),
                "switching tabs hands the frame loop to the new tab"
            );
        });
    }

    #[gpui::test]
    fn a_pane_nobody_declared_counts_as_displayed(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);

        let _orphan = app.update_in(&mut vcx, |app, window, cx| {
            // A pane that exists but sits in no tab — the shape of every
            // "path that never declares": it registers as displayed and a
            // declaration pass over the app's own tabs leaves it alone.
            let (view, stream) = quiet_test_pane(99, window, cx);
            let orphan = view.entity_id();
            assert_eq!(
                displayed_for_test(cx, orphan),
                Some(true),
                "a fresh pane defaults to displayed"
            );

            app.declare_displayed_panes(cx);
            assert_eq!(
                displayed_for_test(cx, orphan),
                Some(true),
                "declaring only speaks about panes the app holds"
            );

            // An id nobody registered is declared into the void, not
            // inserted: the registry only ever holds live panes' flags.
            let ghost = gpui::EntityId::from(u64::MAX);
            declare_displayed(cx, [(ghost, false)]);
            assert_eq!(displayed_for_test(cx, ghost), None);

            (view, stream)
        });
    }

    #[gpui::test]
    fn a_released_pane_leaves_the_registry(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 2);

        let back = app.update_in(&mut vcx, |app, _window, _cx| {
            let back = pane_id(app, 1);
            app.tabs.remove(1);
            back
        });
        vcx.background_executor.run_until_parked();

        app.update_in(&mut vcx, |_, _, cx| {
            assert_eq!(
                displayed_for_test(cx, back),
                None,
                "a closed pane's flag does not outlive it"
            );
        });
    }
}

// Zoom is a tab's view state: it rides with the tab across a switch, while a
// layout change (drag, split, close) still clears it.
#[cfg(test)]
mod zoom_gpui_tests {
    use gpui::TestAppContext;

    use crate::ui::app::test_window::harness_with_tabs;

    #[gpui::test]
    fn a_tabs_zoom_survives_a_round_trip_to_another_tab(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 2);

        app.update_in(&mut vcx, |app, window, cx| {
            let leaf = app.tabs[0]
                .pane
                .first_leaf()
                .and_then(|slot| slot.terminal().cloned())
                .expect("tab 0 has a pane");
            app.maximized = Some(leaf.clone());

            app.activate(1, window, cx);
            assert!(app.maximized.is_none(), "tab 1 never zoomed anything");

            app.activate(0, window, cx);
            assert_eq!(
                app.maximized.as_ref().map(|l| l.entity_id()),
                Some(leaf.entity_id()),
                "tab 0's zoom is still where it was left (#599)"
            );

            // A zoom stashed for a pane that is no longer in the tab does not
            // come back — it exited (or was closed) while the tab was away.
            app.maximized = Some(leaf.clone());
            app.activate(1, window, cx);
            app.tabs[0].zoomed = Some(leaf);
            app.tabs[0].pane =
                crate::ui::pane::Pane::Leaf(app.tabs[1].pane.first_leaf().expect("a donor leaf"));
            app.activate(0, window, cx);
            assert!(
                app.maximized.is_none(),
                "a stashed zoom whose pane is gone stays gone"
            );
        });
    }

    /// The mark the chrome wears (#752) has to go out again by every road the
    /// zoom itself leaves by, and it has to name the right tab while several
    /// tabs are each holding one.
    #[gpui::test]
    fn the_zoom_mark_is_on_whichever_tabs_are_hiding_panes(cx: &mut TestAppContext) {
        use crate::terminal::view::quiet_test_pane;
        use crate::ui::pane::{Pane, PaneSlot};

        let (app, mut vcx, _streams) = harness_with_tabs(cx, 3);

        app.update_in(&mut vcx, |app, window, cx| {
            // A zoom only hides something where there is a sibling to hide, so
            // tabs 0 and 1 get a second pane and tab 2 stays single.
            let mut held = Vec::new();
            for tab in 0..2 {
                let (view, stream) = quiet_test_pane(90 + tab as u64, window, cx);
                held.push(stream);
                let first = app.tabs[tab].pane.first_leaf().expect("tab has a pane");
                app.tabs[tab].pane = Pane::split_node(
                    gpui::Axis::Horizontal,
                    0.5,
                    Pane::Leaf(first),
                    Pane::Leaf(PaneSlot::Ready(view)),
                );
            }

            for i in 0..app.tabs.len() {
                assert!(!app.tab_is_zoomed(i), "nothing is zoomed yet");
            }

            // Zooming marks the tab it happened in, and only that one.
            app.toggle_maximize(window, cx);
            assert!(app.tab_is_zoomed(0), "the zoomed tab wears the mark");
            assert!(!app.tab_is_zoomed(1));
            assert!(!app.tab_is_zoomed(2));

            // And un-zooming takes it away again.
            app.toggle_maximize(window, cx);
            assert!(!app.tab_is_zoomed(0), "un-zooming clears the mark");

            // The mark rides with its tab across a switch (#599) — an inactive
            // tab holding a zoom still wears it — and two tabs can wear one at
            // the same time, each reading its own handle.
            app.toggle_maximize(window, cx);
            app.activate(1, window, cx);
            assert!(app.tab_is_zoomed(0), "the parked zoom is still a zoom");
            assert!(!app.tab_is_zoomed(1));
            app.toggle_maximize(window, cx);
            assert!(app.tab_is_zoomed(0) && app.tab_is_zoomed(1));
            assert!(!app.tab_is_zoomed(2), "a single-pane tab hides nothing");

            // A parked zoom naming a pane that has since left the tab is no
            // zoom: it would not come back on a switch, so it is not marked.
            let parked = app.tabs[0].zoomed.clone().expect("tab 0 parked a zoom");
            let elsewhere = app.tabs[2]
                .pane
                .first_leaf()
                .and_then(|slot| slot.terminal().cloned());
            app.tabs[0].zoomed = elsewhere;
            assert!(
                !app.tab_is_zoomed(0),
                "a zoom over a pane this tab does not hold is not marked"
            );
            app.tabs[0].zoomed = Some(parked.clone());
            assert!(app.tab_is_zoomed(0));

            // Nor is a zoom over the last pane standing: its siblings closed
            // while the tab was away, and the tab now looks like — and draws
            // as — an ordinary single pane.
            app.tabs[0].pane = Pane::Leaf(PaneSlot::Ready(parked));
            assert!(
                !app.tab_is_zoomed(0),
                "a zoom that covers nothing stops being marked"
            );

            assert!(!app.tab_is_zoomed(9), "there is no tab 9 to mark");
            drop(held);
        });
    }
}

// A test window has no daemon behind it — its socket path is under the pinned
// test config dir and nothing is listening on it — so every forward request
// fails. That is exactly the case these are about: what the panel and the form
// are left holding when the far side does not answer.
#[cfg(test)]
mod managed_forward_gpui_tests {
    use gpui::component::input::InputState;
    use gpui::{Focusable as _, TestAppContext};

    use crate::core::ssh::{ForwardStatus, ManagedForward, SshForwardKind};
    use crate::ui::app::test_window::harness_with_tabs;

    fn listening(id: u64) -> ManagedForward {
        ManagedForward {
            id,
            kind: SshForwardKind::Local,
            bind_host: "127.0.0.1".to_string(),
            bind_port: 8080,
            target_host: "10.0.0.5".to_string(),
            target_port: 80,
            description: None,
            status: ForwardStatus::Listening,
            enabled: true,
        }
    }

    /// The form had no keyboard contract at all: no Return, no Escape, and it
    /// opened cold, with the caret still in the terminal behind it. Every
    /// sibling form in the app has all three.
    ///
    /// Escape is a `on_key_down` on the form itself and only fires while
    /// something inside it holds focus, so the focus below is what makes both
    /// halves work; the subscriptions are what answer Return. Asserting on
    /// both together is the point — arming one without the other is the state
    /// this test exists to catch.
    #[gpui::test]
    fn opening_the_forward_form_arms_the_keyboard_and_closing_disarms_it(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);

        app.update_in(&mut vcx, |app, window, cx| {
            assert!(
                app.loopback_panel.mf_subs.is_empty(),
                "nothing is listening before the form is up"
            );

            app.toggle_managed_forward_form(uuid::Uuid::from_u128(1), window, cx);

            assert_eq!(
                app.loopback_panel.form_pane_id,
                Some(uuid::Uuid::from_u128(1)),
                "the form is up for the pane that asked"
            );
            assert_eq!(
                app.loopback_panel.mf_subs.len(),
                5,
                "Return has to be answered on every box, not just the first"
            );
            assert!(
                app.loopback_panel
                    .mf_bind_host
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window),
                "the form opens with the caret in Bind, so Escape reaches it too"
            );

            app.close_managed_forward_form(window, cx);

            assert_eq!(app.loopback_panel.form_pane_id, None);
            assert!(
                app.loopback_panel.mf_subs.is_empty(),
                "a live subscription on a box nothing is showing would answer \
                 Return for a form that is gone"
            );
        });
    }

    #[gpui::test]
    fn an_add_that_never_reaches_the_session_leaves_the_panel_as_it_was(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);

        app.update_in(&mut vcx, |app, window, cx| {
            app.loopback_panel.managed = vec![listening(1)];
            app.loopback_panel.form_pane_id = Some(uuid::Uuid::from_u128(1));
            // These three fields are the long form's; without this the short
            // form would read them as the one number it asks for.
            app.loopback_panel.mf_advanced = true;
            let typed: [(&gpui::Entity<InputState>, &str); 3] = [
                (&app.loopback_panel.mf_bind_port, "9000"),
                (&app.loopback_panel.mf_target_host, "127.0.0.1"),
                (&app.loopback_panel.mf_target_port, "22"),
            ];
            for (input, value) in typed {
                input.update(cx, |input, cx| input.set_value(value, window, cx));
            }

            app.add_managed_forward(uuid::Uuid::from_u128(1), window, cx);

            assert_eq!(
                app.loopback_panel.managed.len(),
                1,
                "a request that failed says nothing about the forwards that are up"
            );
            assert!(
                app.loopback_panel.mf_error.is_some(),
                "and the form has to say why the Add did nothing"
            );
            assert_eq!(
                app.loopback_panel.form_pane_id,
                Some(uuid::Uuid::from_u128(1)),
                "the form stays open on what was typed"
            );
        });
    }

    #[gpui::test]
    fn a_save_that_cannot_be_made_leaves_the_rule_it_would_replace_alone(cx: &mut TestAppContext) {
        let (app, mut vcx, _streams) = harness_with_tabs(cx, 1);

        app.update_in(&mut vcx, |app, window, cx| {
            app.loopback_panel.managed = vec![listening(1)];
            app.loopback_panel.form_pane_id = Some(uuid::Uuid::from_u128(1));
            app.loopback_panel.mf_editing = Some(listening(1));
            app.loopback_panel.mf_advanced = true;
            let typed: [(&gpui::Entity<InputState>, &str); 3] = [
                (&app.loopback_panel.mf_bind_port, "8080"),
                (&app.loopback_panel.mf_target_host, "10.0.0.6"),
                (&app.loopback_panel.mf_target_port, "80"),
            ];
            for (input, value) in typed {
                input.update(cx, |input, cx| input.set_value(value, window, cx));
            }

            app.add_managed_forward(uuid::Uuid::from_u128(1), window, cx);

            assert_eq!(
                app.loopback_panel.managed,
                vec![listening(1)],
                "the rule being edited must survive an edit that could not be made"
            );
            assert!(
                app.loopback_panel.mf_editing.is_some(),
                "the form is still editing it"
            );
            assert!(app.loopback_panel.mf_error.is_some());
        });
    }
}

#[cfg(test)]
mod unfocused_shortcut_tests {
    use crate::core::config::Config;
    use crate::ui::app::Tty7App;
    use crate::ui::windows::WindowRegistry;
    use gpui::{AppContext as _, Entity, TestAppContext, VisualTestContext};

    fn open(cx: &mut TestAppContext) -> (Entity<Tty7App>, VisualTestContext) {
        crate::core::config::pin_test_config_dir();
        cx.executor().allow_parking();
        cx.update(|cx| {
            gpui::component::init(cx);
            cx.set_global(Config::default());
            crate::ui::keymap::init(cx);
            WindowRegistry::init(cx);
        });
        let window = cx.add_window(|window, cx| {
            let app = cx.new(|cx| Tty7App::new_view(uuid::Uuid::new_v4(), window, cx));
            gpui::component::Root::new(app, window, cx)
        });
        let app = window
            .update(cx, |root, _, _| {
                root.view().clone().downcast::<Tty7App>().ok().unwrap()
            })
            .unwrap();
        let vcx = VisualTestContext::from_window(window.into(), cx);
        vcx.run_until_parked();
        (app, vcx)
    }

    /// Focus on a handle no element tracks — a panel that closed under it, a
    /// field that went away — leaves gpui dispatching keys on the window root
    /// alone, and `Tty7App`'s listeners sit one level below that. The
    /// shortcuts have to answer anyway.
    fn answers_with_focus_off_the_tree(
        action: &str,
        opened: fn(&Tty7App) -> bool,
        blur: bool,
        cx: &mut TestAppContext,
    ) {
        let (app, mut vcx) = open(cx);
        let key = vcx
            .update(|_, cx| crate::ui::keymap::effective_key(action, cx))
            .unwrap();
        vcx.update(|window, cx| {
            if blur {
                window.blur(cx);
            } else {
                let orphan = cx.focus_handle();
                window.focus(&orphan, cx);
                std::mem::forget(orphan);
            }
            window.refresh();
        });
        vcx.run_until_parked();
        assert!(!app.read_with(&vcx, |app, _| opened(app)));
        vcx.simulate_keystrokes(&key);
        vcx.run_until_parked();
        assert!(
            app.read_with(&vcx, |app, _| opened(app)),
            "{action} ({key}) did nothing with focus off Tty7App's tree (blur: {blur})"
        );
    }

    #[gpui::test]
    fn switcher_with_orphan_focus(cx: &mut TestAppContext) {
        answers_with_focus_off_the_tree("ToggleSwitcher", |a| a.switcher.is_some(), false, cx);
    }

    #[gpui::test]
    fn settings_with_orphan_focus(cx: &mut TestAppContext) {
        answers_with_focus_off_the_tree("OpenSettings", |a| a.settings.is_some(), false, cx);
    }

    /// With settings up in a window of its own, the workspace window's focus
    /// comes back to its own panes — the page's handle is drawn elsewhere.
    #[gpui::test]
    fn settings_in_its_own_window_leaves_the_workspace_its_focus(cx: &mut TestAppContext) {
        let (app, mut vcx) = open(cx);
        let elsewhere = cx.add_window(|_, _| gpui::EmptyView);
        app.update_in(&mut vcx, |app, window, cx| {
            // Tests build the page in place; point it at the other window, as
            // a real ⌘, does.
            app.toggle_settings(window, cx);
            app.settings_window = Some((elsewhere.into(), window.window_handle()));
            let orphan = cx.focus_handle();
            window.focus(&orphan, cx);
            std::mem::forget(orphan);
            window.refresh();
        });
        vcx.run_until_parked();
        app.update_in(&mut vcx, |app, window, cx| {
            let expected = match app.tabs.get(app.active) {
                Some(tab) => tab.focus_target().unwrap().focus_handle(cx),
                None => app.home_focus.clone(),
            };
            assert!(
                !app.settings
                    .as_ref()
                    .unwrap()
                    .focus_handle
                    .is_focused(window),
                "the workspace window must not park focus on a page it does not draw"
            );
            assert!(expected.is_focused(window));
        });
    }
}

#[cfg(test)]
mod close_window_action_tests {
    use crate::core::actions::CloseWindow;
    use crate::core::config::Config;
    use crate::ui::app::Tty7App;
    use crate::ui::windows::WindowRegistry;
    use gpui::{AppContext as _, TestAppContext, VisualTestContext};

    /// `CloseWindow` has to close the window, and close it the way the red
    /// button does.
    ///
    /// The action is otherwise all table entries — the `actions!` row, the
    /// keymap slot, the Keybindings label — and every one
    /// of those can be in place while the action reaches nothing at all. So
    /// this drives the real dispatch path and then asks two separate
    /// questions: the window is gone from gpui, *and* it left the
    /// `WindowRegistry` on the way out. The second is what makes it the same
    /// close as the native one — `detach_workspace` is where the session is
    /// saved and the workspace is retired, and a `remove_window` that skipped
    /// it would still pass the first assertion while quietly dropping a
    /// window's tabs on the floor.
    #[gpui::test]
    fn dispatching_close_window_takes_the_window_down_with_its_registration(
        cx: &mut TestAppContext,
    ) {
        crate::core::config::pin_test_config_dir();
        cx.executor().allow_parking();
        cx.update(|cx| {
            gpui::component::init(cx);
            cx.set_global(Config::default());
            crate::ui::keymap::init(cx);
            WindowRegistry::init(cx);
        });
        let window = cx.add_window(|window, cx| {
            let app = cx.new(|cx| Tty7App::new_view(uuid::Uuid::new_v4(), window, cx));
            gpui::component::Root::new(app, window, cx)
        });
        let app = window
            .update(cx, |root, _, _| {
                root.view()
                    .clone()
                    .downcast::<Tty7App>()
                    .ok()
                    .expect("window root wraps a Tty7App")
            })
            .unwrap();
        // Registered the way an opened window registers itself; the registry
        // is where the close has to show up, so an unregistered window would
        // make the assertion below pass for the wrong reason.
        let handle = window.into();
        let weak = app.downgrade();
        app.update(cx, |app, cx| {
            WindowRegistry::register(cx, app.workspace, handle, weak);
        });

        let mut vcx = VisualTestContext::from_window(handle, cx);
        vcx.background_executor.run_until_parked();
        assert_eq!(
            vcx.update(|_, cx| WindowRegistry::count(cx)),
            1,
            "the harness starts with exactly the one window"
        );

        vcx.dispatch_action(CloseWindow);
        drop(vcx);

        assert!(
            cx.update(|cx| cx.windows().is_empty()),
            "CloseWindow has to reach `remove_window`; the window is still open"
        );
        assert!(
            cx.update(|cx| WindowRegistry::open_windows(cx).is_empty()),
            "the close has to run the same cleanup the red button runs, \
             which is what takes the window out of the registry"
        );
    }
}

/// #843: which pane a tab comes back to.
#[cfg(test)]
mod tab_focus_memory_tests {
    use super::{Pane, PaneSlot, Tab, remember_leaf_in, replace_leaf_in};
    use crate::ui::pending_pane::{PendingAttach, PendingPane};
    use gpui::{
        AppContext as _, Axis, Context, Entity, IntoElement, Render, Styled as _, TestAppContext,
        Window, div,
    };

    /// A window has to exist for focus to live in, but nothing this file asks
    /// is about what a pane paints.
    struct Blank;
    impl Render for Blank {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full()
        }
    }

    /// A leaf that owns a real focus handle without owning a shell. Focus
    /// tracking asks the slot, not the terminal behind it, so a connecting
    /// pane answers every question here exactly as a running one would — and
    /// connecting panes are watched for focus now too, so this is not a
    /// stand-in for the case under test but one of its cases.
    fn leaf(cx: &mut Context<Blank>) -> Entity<PendingPane> {
        cx.new(|cx| {
            PendingPane::new(
                "test",
                PendingAttach {
                    workspace: None,
                    pane: tty7_client::v1::Pane {
                        id: Some(uuid::Uuid::new_v4().to_string()),
                        ..Default::default()
                    },
                    owner: uuid::Uuid::new_v4(),
                    font_size: 14.,
                },
                cx,
            )
        })
    }

    fn two_pane_tab(a: &Entity<PendingPane>, b: &Entity<PendingPane>) -> Tab {
        Tab::new(Pane::split_node(
            Axis::Horizontal,
            0.5,
            Pane::Leaf(PaneSlot::Connecting(a.clone())),
            Pane::Leaf(PaneSlot::Connecting(b.clone())),
        ))
    }

    fn one_pane_tab(a: &Entity<PendingPane>) -> Tab {
        Tab::new(Pane::Leaf(PaneSlot::Connecting(a.clone())))
    }

    /// The mechanism behind the report: `remember_active_pane`'s sample asks
    /// which leaf holds focus *at that instant*, and a switch begun with focus
    /// one handle away — the switcher's own search input, the switcher closing,
    /// the sidebar — finds no leaf and has nothing to write. This is why the
    /// sample cannot be the only writer, and it is pinned here so that a change
    /// making `focused_leaf` tolerant would have to argue with a test rather
    /// than silently make this fix look unnecessary.
    #[gpui::test]
    fn a_switch_begun_off_the_panes_samples_nothing(cx: &mut TestAppContext) {
        let window = cx.add_window(|_, _| Blank);
        let (a, b, elsewhere) = window
            .update(cx, |_, _, cx| (leaf(cx), leaf(cx), cx.focus_handle()))
            .unwrap();
        let tab = two_pane_tab(&a, &b);

        window
            .update(cx, |_, window, cx| {
                let on_b = b.read(cx).focus_handle.clone();
                window.focus(&on_b, cx);
                assert_eq!(
                    tab.pane.focused_leaf(window, cx).map(|l| l.entity_id()),
                    Some(b.entity_id()),
                    "with focus in the pane the sample would have found it"
                );

                window.focus(&elsewhere, cx);
                assert!(
                    tab.pane.focused_leaf(window, cx).is_none(),
                    "one handle off the pane and the switch-away sample has \
                     nothing to write"
                );
            })
            .unwrap();
    }

    /// So focus-in writes instead, and the tab comes back to the pane focus
    /// was last in even though it had wandered off the panes before the switch
    /// ever started.
    #[gpui::test]
    fn a_tab_comes_back_to_the_pane_focus_was_last_in(cx: &mut TestAppContext) {
        let window = cx.add_window(|_, _| Blank);
        let (a, b) = window.update(cx, |_, _, cx| (leaf(cx), leaf(cx))).unwrap();
        let mut tabs = vec![two_pane_tab(&a, &b)];
        assert_eq!(
            tabs[0].focus_target().map(|l| l.entity_id()),
            Some(a.entity_id()),
            "a tab nobody has worked in yet still opens on its first leaf"
        );

        // The reader clicks into the right-hand pane: focus arrives, and that
        // is the moment the tab is told.
        remember_leaf_in(&mut tabs, b.entity_id());

        // Focus then leaves the panes — the switcher opens or closes —
        // and the tab is switched away from. `remember_active_pane` finds no
        // focused leaf and writes nothing, which is now harmless.
        assert_eq!(
            tabs[0].focus_target().map(|l| l.entity_id()),
            Some(b.entity_id()),
            "#843: the tab has to come back to the pane the reader was in"
        );
    }

    /// A pane dragged into another tab is focused where it lands, so the
    /// arrival has to change that tab's memory and not the one it left — the
    /// reason the tab is found by the leaf rather than taken to be the active
    /// one.
    #[gpui::test]
    fn a_moved_pane_is_remembered_by_the_tab_that_holds_it_now(cx: &mut TestAppContext) {
        let window = cx.add_window(|_, _| Blank);
        let (a, b, c) = window
            .update(cx, |_, _, cx| (leaf(cx), leaf(cx), leaf(cx)))
            .unwrap();
        // Tab 0 is the active one and holds `a`; `b` and `c` live in tab 1.
        let mut tabs = vec![one_pane_tab(&a), two_pane_tab(&b, &c)];

        remember_leaf_in(&mut tabs, c.entity_id());

        assert_eq!(
            tabs[1].focus_target().map(|l| l.entity_id()),
            Some(c.entity_id()),
            "the tab holding the focused pane is the one that remembers it"
        );
        assert_eq!(
            tabs[0].focus_target().map(|l| l.entity_id()),
            Some(a.entity_id()),
            "and no other tab's memory is touched"
        );
    }

    /// A pane that arrives after its slot has gone — a spawn landing on a
    /// closed tab, a leaf killed mid-flight — belongs to no tab, and must not
    /// leave a memory behind for the first tab that happens to be looked at.
    #[gpui::test]
    fn a_leaf_no_tab_holds_is_recorded_nowhere(cx: &mut TestAppContext) {
        let window = cx.add_window(|_, _| Blank);
        let (a, b, gone) = window
            .update(cx, |_, _, cx| (leaf(cx), leaf(cx), leaf(cx)))
            .unwrap();
        let mut tabs = vec![two_pane_tab(&a, &b)];

        remember_leaf_in(&mut tabs, b.entity_id());
        remember_leaf_in(&mut tabs, gone.entity_id());

        assert_eq!(
            tabs[0].focus_target().map(|l| l.entity_id()),
            Some(b.entity_id()),
            "a stranger's arrival leaves the tab's own answer alone"
        );
    }

    /// A pane focused while it was still coming up is remembered under its
    /// *pending* slot, and that id dies the moment the pane lands in its
    /// place. The memory has to come along with the swap, or the landing is
    /// itself what puts the tab back on its first leaf.
    ///
    /// What lands here is another slot rather than a running pane: the swap has
    /// to move an id from one slot to another, and which kind of slot arrived
    /// is no part of the question.
    #[gpui::test]
    fn a_landing_pane_inherits_what_its_pending_slot_was_told(cx: &mut TestAppContext) {
        let window = cx.add_window(|_, _| Blank);
        let (a, connecting, landed, other) = window
            .update(cx, |_, _, cx| (leaf(cx), leaf(cx), leaf(cx), leaf(cx)))
            .unwrap();
        let mut tabs = vec![two_pane_tab(&a, &connecting)];

        // Focus arrives while the pane is still connecting, then the pane it
        // was waiting for lands in that slot.
        remember_leaf_in(&mut tabs, connecting.entity_id());
        replace_leaf_in(
            &mut tabs,
            connecting.entity_id(),
            PaneSlot::Connecting(landed.clone()),
        );

        assert_eq!(
            tabs[0].focus_target().map(|l| l.entity_id()),
            Some(landed.entity_id()),
            "#843: the memory follows the pane, not the slot it arrived in"
        );

        // A landing somewhere else in the tab is not an answer to this
        // question and does not touch it.
        replace_leaf_in(&mut tabs, a.entity_id(), PaneSlot::Connecting(other));
        assert_eq!(
            tabs[0].focus_target().map(|l| l.entity_id()),
            Some(landed.entity_id()),
            "another pane landing leaves the tab's answer alone"
        );
    }

    /// The wiring, end to end. `watch_pane_focus` is the subscription that
    /// writes the record, and a real round trip through `activate` has to come
    /// back to the pane focus last arrived in — with focus off the panes well
    /// before the switch was made, which is the moment the switch-away sample
    /// cannot see (#843).
    #[gpui::test]
    fn a_tab_switch_returns_to_the_pane_focus_arrived_in(cx: &mut TestAppContext) {
        use super::{test_window::harness, watch_pane_focus};
        use crate::terminal::view::quiet_test_pane;

        let (app, mut vcx) = harness(cx);
        let (left, right, elsewhere, _held) = app.update_in(&mut vcx, |app, window, cx| {
            let (left, left_stream) = quiet_test_pane(1, window, cx);
            let (right, right_stream) = quiet_test_pane(2, window, cx);
            let (only, only_stream) = quiet_test_pane(3, window, cx);
            app.tabs.push(Tab::new(Pane::split_node(
                Axis::Horizontal,
                0.5,
                Pane::Leaf(PaneSlot::Ready(left.clone())),
                Pane::Leaf(PaneSlot::Ready(right.clone())),
            )));
            app.tabs.push(Tab::new(Pane::Leaf(PaneSlot::Ready(only))));
            app.active = 0;
            // The subscription every spawn path registers for the pane it
            // built.
            for view in [&left, &right] {
                let handle = view.read(cx).focus_handle.clone();
                watch_pane_focus(&handle, view.entity_id(), window, cx);
            }
            cx.notify();
            (
                left,
                right,
                cx.focus_handle(),
                (left_stream, right_stream, only_stream),
            )
        });
        vcx.background_executor.run_until_parked();

        // The reader clicks into the right-hand pane.
        app.update_in(&mut vcx, |_, window, cx| {
            let handle = right.read(cx).focus_handle.clone();
            handle.focus(window, cx);
        });
        vcx.background_executor.run_until_parked();

        // Focus then leaves the panes altogether — the switcher closing, the tab
        // sidebar, the switcher's own search input — before the tab is left.
        app.update_in(&mut vcx, |_, window, cx| elsewhere.focus(window, cx));
        vcx.background_executor.run_until_parked();

        app.update_in(&mut vcx, |app, window, cx| app.activate(1, window, cx));
        vcx.background_executor.run_until_parked();
        app.update_in(&mut vcx, |app, window, cx| app.activate(0, window, cx));
        vcx.background_executor.run_until_parked();

        app.update_in(&mut vcx, |_, window, cx| {
            assert!(
                right.read(cx).focus_handle.is_focused(window),
                "#843: the tab has to come back to the pane the reader was in"
            );
            assert!(
                !left.read(cx).focus_handle.is_focused(window),
                "and not to the first leaf"
            );
        });
    }

    /// A split tab on screen with both panes watched the way every spawn path
    /// watches them, plus a handle off the panes for focus to wander to.
    #[allow(clippy::type_complexity)]
    fn watched_split(
        cx: &mut TestAppContext,
    ) -> (
        Entity<super::Tty7App>,
        gpui::VisualTestContext,
        Entity<crate::terminal::view::TerminalView>,
        Entity<crate::terminal::view::TerminalView>,
        gpui::FocusHandle,
        impl Sized,
    ) {
        use super::{test_window::harness, watch_pane_focus};
        use crate::terminal::view::quiet_test_pane;

        let (app, mut vcx) = harness(cx);
        let (left, right, elsewhere, held) = app.update_in(&mut vcx, |app, window, cx| {
            let (left, left_stream) = quiet_test_pane(1, window, cx);
            let (right, right_stream) = quiet_test_pane(2, window, cx);
            app.tabs.push(Tab::new(Pane::split_node(
                Axis::Horizontal,
                0.5,
                Pane::Leaf(PaneSlot::Ready(left.clone())),
                Pane::Leaf(PaneSlot::Ready(right.clone())),
            )));
            app.active = 0;
            for view in [&left, &right] {
                let handle = view.read(cx).focus_handle.clone();
                watch_pane_focus(&handle, view.entity_id(), window, cx);
            }
            cx.notify();
            (left, right, cx.focus_handle(), (left_stream, right_stream))
        });
        vcx.background_executor.run_until_parked();
        (app, vcx, left, right, elsewhere, held)
    }

    /// Zoom in on a pane, zoom back out, and the cursor is still in that pane
    /// (#869). The pane being un-zoomed is the answer outright — it is the one
    /// that was on screen to work in — so it is not a question for the tab's
    /// memory, which only focus-in writes and which nothing guarantees is
    /// current at the instant the toggle lands.
    #[gpui::test]
    fn unzooming_leaves_focus_in_the_pane_that_was_zoomed(cx: &mut TestAppContext) {
        let (app, mut vcx, left, right, _elsewhere, _held) = watched_split(cx);

        // Into the right-hand pane by keyboard, the road the report took.
        app.update_in(&mut vcx, |app, window, cx| {
            left.read(cx).focus_handle.clone().focus(window, cx);
            app.cycle_pane(true, window, cx);
        });
        vcx.background_executor.run_until_parked();

        app.update_in(&mut vcx, |app, window, cx| {
            app.toggle_maximize(window, cx);
            assert_eq!(
                app.maximized.as_ref().map(|l| l.entity_id()),
                Some(right.entity_id()),
                "the pane focus is in is the one zoomed"
            );
            // Whatever the tab's memory says while zoomed — here the stale
            // answer the report found — must not decide where un-zooming goes.
            app.tabs[0].last_focused = Some(left.entity_id());
            app.toggle_maximize(window, cx);
        });
        vcx.background_executor.run_until_parked();

        app.update_in(&mut vcx, |app, window, cx| {
            assert!(app.maximized.is_none());
            assert!(
                right.read(cx).focus_handle.is_focused(window),
                "#869: un-zooming keeps focus in the pane that was zoomed"
            );
            assert_eq!(
                app.tabs[0].last_focused,
                Some(right.entity_id()),
                "and the tab remembers it, so a switch away and back agrees"
            );
        });
    }

    /// Zooming with focus off the panes — the switcher just closed, the sidebar
    /// clicked — zooms the pane the tab remembers, not whichever leaf happens
    /// to be first: the same pane switching back to the tab would focus.
    #[gpui::test]
    fn zooming_from_off_the_panes_zooms_the_remembered_pane(cx: &mut TestAppContext) {
        let (app, mut vcx, _left, right, elsewhere, _held) = watched_split(cx);

        app.update_in(&mut vcx, |_, window, cx| {
            right.read(cx).focus_handle.clone().focus(window, cx);
        });
        vcx.background_executor.run_until_parked();
        app.update_in(&mut vcx, |_, window, cx| elsewhere.focus(window, cx));
        vcx.background_executor.run_until_parked();

        app.update_in(&mut vcx, |app, window, cx| {
            app.toggle_maximize(window, cx);
            assert_eq!(
                app.maximized.as_ref().map(|l| l.entity_id()),
                Some(right.entity_id()),
                "the zoom lands on the pane the reader was last in"
            );
            assert!(right.read(cx).focus_handle.is_focused(window));
        });
    }
}
