use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tty7_common::config::{JsonReadError, read_json, write_json};

pub const SUPPORTED_GUI_LANGUAGES: &[&str] = &["en", "zh-CN", "ja-JP", "ru-RU"];

#[derive(Default, Clone, Eq, PartialEq, Hash)]
pub struct FontFeatures(pub Arc<Vec<(String, u32)>>);

impl FontFeatures {
    pub fn tag_value_list(&self) -> &[(String, u32)] {
        self.0.as_slice()
    }

    pub fn is_calt_enabled(&self) -> Option<bool> {
        self.0
            .iter()
            .find(|(feature, _)| feature == "calt")
            .map(|(_, value)| *value == 1)
    }
}

impl std::fmt::Debug for FontFeatures {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut debug = f.debug_struct("FontFeatures");
        for (tag, value) in self.tag_value_list() {
            debug.field(tag, value);
        }
        debug.finish()
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
enum FeatureValue {
    Bool(bool),
    Number(serde_json::Number),
}

fn is_valid_feature_tag(tag: &str) -> bool {
    tag.len() == 4 && tag.chars().all(|c| c.is_ascii_alphanumeric())
}

impl<'de> serde::Deserialize<'de> for FontFeatures {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::{MapAccess, Visitor};

        struct FontFeaturesVisitor;

        impl<'de> Visitor<'de> for FontFeaturesVisitor {
            type Value = FontFeatures;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a map of font features")
            }

            fn visit_map<M>(self, mut access: M) -> Result<Self::Value, M::Error>
            where
                M: MapAccess<'de>,
            {
                let mut feature_list = Vec::new();
                while let Some((key, value)) =
                    access.next_entry::<String, Option<FeatureValue>>()?
                {
                    if !is_valid_feature_tag(&key) {
                        log::error!("Incorrect font feature tag: {key}");
                        continue;
                    }
                    let Some(value) = value else { continue };
                    match value {
                        FeatureValue::Bool(enable) => {
                            feature_list.push((key, u32::from(enable)));
                        }
                        FeatureValue::Number(value) => match value.as_u64() {
                            Some(value) => feature_list.push((key, value as u32)),
                            None => {
                                log::error!(
                                    "Incorrect font feature value {value} for feature tag {key}"
                                );
                                continue;
                            }
                        },
                    }
                }
                Ok(FontFeatures(Arc::new(feature_list)))
            }
        }

        deserializer.deserialize_map(FontFeaturesVisitor)
    }
}

impl serde::Serialize for FontFeatures {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeMap;

        let mut map = serializer.serialize_map(None)?;
        for (tag, value) in self.tag_value_list() {
            map.serialize_entry(tag, value)?;
        }
        map.end()
    }
}

/// One action's line in `keybindings`.
///
/// The two shapes mean different things, so a save writes back whichever one
/// was read.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(untagged)]
pub enum KeybindingOverride {
    /// `"NextTab": "cmd-shift-]"` — a chord *beside* the ones the action
    /// already has, the way VS Code, Zed and kitty read a line like it (#868).
    /// Empty unbinds the action, which is what `""` has always meant here.
    Add(String),
    /// `"NextTab": ["cmd-shift-]"]` — exactly these chords, replacing the
    /// default and the preset's. `[]` unbinds. This is what the Settings page
    /// writes, because recording a shortcut there sets it.
    Exact(Vec<String>),
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct Config {
    pub font_family: String,
    pub font_fallbacks: Vec<String>,
    pub font_family_bold: Option<String>,
    pub font_family_italic: Option<String>,
    pub font_features: Option<FontFeatures>,
    /// macOS only: let CoreGraphics font smoothing thicken glyph strokes — by
    /// more the lighter the text, which is why light-on-dark looks bolder.
    /// On by default, because it is what every macOS app draws with.
    ///
    /// Off tells gpui's rasterizer not to dilate, so tty7's glyphs are drawn
    /// at the face's own weight. `AppleFontSmoothing` is left alone, so menus
    /// and other natively drawn text keep the system's look (#1119). Applied
    /// at launch, so a change takes hold at the next one. Ignored elsewhere,
    /// where there is no such dilation to turn off.
    #[serde(default = "default_true")]
    pub font_thicken: bool,
    pub font_size: f32,
    pub line_height: f32,
    /// The interface's root font size, in pixels — everything outside the
    /// terminal grid is sized against it.
    ///
    /// It is the CSS-style `rem` the whole chrome is laid out in, not one
    /// label's size: raising it scales panel text, section headings and the
    /// spacing derived from them together. Its own default matches the size
    /// the chrome was drawn at, so an existing config renders unchanged.
    #[serde(default = "default_ui_font_size")]
    pub ui_font_size: f32,
    /// The face the chrome is drawn in; `None` is the system UI font.
    ///
    /// Only the chrome — the terminal grid keeps `font_family`. The
    /// struct-level `serde(default)` fills it in for a config written before
    /// the setting existed, and like every other optional key it is written
    /// out as `null` rather than dropped, so the file still lists what can be
    /// set by hand.
    pub ui_font_family: Option<String>,
    pub theme: String,
    pub theme_preset: String,
    pub theme_follow_system: bool,
    pub theme_preset_light: String,
    pub theme_preset_dark: String,
    #[serde(default = "default_true")]
    pub theme_legible_palette: bool,
    pub window_opacity: Option<f32>,
    pub window_blur: Option<bool>,
    #[serde(default, deserialize_with = "de_lenient")]
    pub window_backdrop: WindowBackdrop,
    #[serde(default = "default_true")]
    pub dim_inactive_panes: bool,
    /// Paint the title bar's buttons — new tab and the two panel toggles —
    /// only while the pointer is over the bar they sit in. Off by default: a
    /// button that is not on screen is a button nobody finds, and the switch
    /// is for those who already know where it is and would rather rest their
    /// eyes on a bare bar. The struct-level `serde(default)` reads a file
    /// written before the key existed as off, which is how every window drew
    /// then.
    pub auto_hide_titlebar_buttons: bool,
    pub show_content_title: bool,
    /// Lenient one entry at a time, for the same reason the nested keys below
    /// are: this is hand-edited, and it used to be all-or-nothing. A single
    /// value serde could not read — `"ActivateTab1": null`, a number, an object
    /// — failed the whole `Config`, which quarantines `app.json` and starts
    /// the app on built-in defaults; every rebinding in the file then read as
    /// its shipped default, and the next settings write persisted those
    /// defaults over what the user wrote (#901). A line that cannot be read is
    /// skipped with a warning, and the rest of the map still binds.
    #[serde(default, deserialize_with = "de_keybindings")]
    pub keybindings: HashMap<String, KeybindingOverride>,
    #[serde(default = "default_preset")]
    pub keybinding_preset: String,
    #[serde(default = "default_prefix")]
    pub prefix: String,

    pub link_url: bool,
    pub ssh_loopback_forward: bool,
    pub cursor_blink: bool,
    pub scrollback_limit: usize,
    #[serde(default, deserialize_with = "de_lenient")]
    pub new_tab_position: NewTabPosition,
    #[serde(default = "default_sidebar_width")]
    pub sidebar_width: f32,
    #[serde(default)]
    pub sidebar_collapsed: bool,
    #[serde(default)]
    pub right_panel_visible: bool,
    #[serde(default = "default_right_panel_width")]
    pub right_panel_width: f32,
    /// Whether the sidebar files tabs nobody pinned into groups of its own —
    /// by repository, and by host for an SSH pane. Off, those tabs sit in one
    /// flat list below the pinned groups, which are the user's and show
    /// either way.
    #[serde(default = "default_true")]
    pub sidebar_auto_grouping: bool,
    #[serde(default, deserialize_with = "de_lenient")]
    pub notify_on_command_finish: NotifyMode,
    pub check_for_updates: bool,
    /// Which release feed update checks follow. Stable by default, so an
    /// installation only ever ends up on Nightly by asking for it.
    #[serde(default, deserialize_with = "de_lenient")]
    pub update_channel: UpdateChannel,
    /// Whether a found update is fetched and verified before the user asks for
    /// it. On by default: it turns "spend five minutes downloading" into "press
    /// restart", which is the whole difference between an update people apply
    /// and one they postpone forever. Nothing is ever *installed* without an
    /// explicit choice — the staged package waits in Settings.
    ///
    /// Worth turning off on a metered connection: the packages run 25–30 MB and
    /// a check happens every six hours.
    #[serde(default = "default_true")]
    pub auto_download_updates: bool,
    /// Whether the GUI puts the bundled `tty7` CLI on PATH at launch (see
    /// `core::cli_install`). On by default: the CLI is the agent-facing half of
    /// this product and is worth nothing sitting unreachable inside the bundle.
    /// Off is for people who keep their own `tty7` — a `cargo install` build, a
    /// package manager's copy — and do not want it shadowed.
    #[serde(default = "default_true")]
    pub install_cli_on_path: bool,
    /// GUI-only locale selection. See `SUPPORTED_GUI_LANGUAGES`.
    /// CLI output stays English so agent/script integrations are stable.
    #[serde(default = "default_gui_language")]
    pub gui_language: String,
    #[serde(default = "default_notify_threshold_secs")]
    pub notify_threshold_secs: u64,
    /// When closing a tab or a pane asks first — see [`ConfirmClose`].
    #[serde(default, deserialize_with = "de_lenient")]
    pub confirm_close: ConfirmClose,
    #[serde(default = "default_true")]
    pub show_tray_icon: bool,
    #[serde(default, deserialize_with = "de_lenient")]
    pub bell: BellMode,
    #[serde(default, deserialize_with = "de_lenient")]
    pub cursor_style: CursorStyle,
    /// The caret's shape while the shell waits at a prompt. `follow` keeps
    /// `cursor_style` everywhere; any other value leaves `cursor_style` to the
    /// programs the shell runs, which is how kitty and ghostty put a bar at
    /// the prompt and a block inside a TUI that never sets a shape itself.
    #[serde(default, deserialize_with = "de_lenient")]
    pub prompt_cursor_style: PromptCursorStyle,

    pub macos_option_as_alt: bool,
    pub mouse_hide_while_typing: bool,
    pub focus_follows_mouse: bool,
    pub mouse_scroll_multiplier: f32,
    /// Spread a wheel detent over several frames instead of jumping the whole
    /// distance at once. Trackpad gestures are left alone — they are already a
    /// continuous stream, and animating one would just add lag.
    #[serde(default = "default_true")]
    pub smooth_scroll: bool,
    #[serde(default = "default_true")]
    pub mouse_reporting: bool,
    /// Which modifier turns the wheel into a font zoom over a terminal.
    ///
    /// Off by default. It used to be the platform modifier, but on macOS that
    /// is ⌘, a key people are holding half the time for something else
    /// entirely, so the font jumped size while they scrolled (#668). ⌘+ / ⌘−
    /// still zoom; this only opts the wheel in.
    #[serde(default, deserialize_with = "de_lenient")]
    pub mouse_zoom_modifier: MouseZoomModifier,
    #[serde(default, deserialize_with = "de_lenient")]
    pub mouse_right_click: MouseRightClick,
    pub clipboard_trim_trailing_spaces: bool,
    /// In a Claude Code pane, copy joins the rows Claude wrapped itself, so a
    /// paragraph pastes as one line. ⌘⌥C and Copy Raw copy the rows as is.
    #[serde(default)]
    pub copy_join_wrapped: bool,
    pub copy_on_select: bool,
    /// Optional HTTP/SOCKS proxy for tty7's *own* update checks and release
    /// downloads, and (HTTP only) the mobile gateway's relay; when set it is
    /// tried before the system proxy and the environment.
    /// Programs running in a pane are unaffected — they inherit their proxy
    /// from their own environment, as in any other terminal.
    ///
    /// Normalised by [`Config::sanitize`], so `Some` always means a non-blank
    /// value. Examples: `http://127.0.0.1:7890`, `socks5://127.0.0.1:1080`.
    #[serde(default)]
    pub http_proxy: Option<String>,
    #[serde(default = "default_true")]
    pub smart_select: bool,
    #[serde(default = "default_word_separators")]
    pub word_separators: String,
    #[serde(default, deserialize_with = "de_lenient")]
    pub startup_mode: StartupMode,
    #[serde(default = "default_true")]
    pub remember_window_size: bool,

    #[serde(default)]
    pub ssh_profiles: Vec<crate::core::ssh::profile::SshProfile>,
    #[serde(default = "default_true")]
    pub verify_host_keys: bool,
    #[serde(default)]
    pub ssh_warn_on_close: bool,
    #[serde(default)]
    pub ssh_profile_frecency: HashMap<uuid::Uuid, ProfileUsage>,
    #[serde(default)]
    pub shell_frecency: HashMap<String, ProfileUsage>,

    /// How often and how recently each agent (by slug) was launched or seen
    /// running — what orders the quick-launch commands and picks the agent
    /// "New Agent Tab" opens.
    #[serde(default)]
    pub agent_frecency: HashMap<String, ProfileUsage>,

    /// This instance is the stand-in for a file that could not be read or
    /// parsed: `load` kept a copy aside and handed back defaults. Never
    /// serialized — it describes how the file *load* went, not a setting —
    /// and it makes [`Config::save`] refuse to run, because writing these
    /// defaults back over the user's hand-edited file is how one typo becomes
    /// permanent data loss (#537). Cleared only by a load that parses.
    #[serde(skip)]
    pub quarantined: bool,
    #[serde(default)]
    pub windows: Vec<super::session::SavedWindow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_window: Option<super::window_state::WindowState>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct ProfileUsage {
    pub count: u32,
    pub last_used: u64,
}

impl ProfileUsage {
    pub fn score(&self, now: u64) -> f64 {
        if self.count == 0 {
            return 0.0;
        }
        let age_days = now.saturating_sub(self.last_used) as f64 / 86_400.0;
        self.count as f64 / (1.0 + age_days / 7.0)
    }
}

pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub use tty7_client::v1::{ShellConfig, WorkingDirectoryStrategy as WdStrategy};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum StartupMode {
    #[default]
    Normal,
    Maximized,
    Fullscreen,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum CursorStyle {
    #[default]
    Block,
    Bar,
    Underline,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum PromptCursorStyle {
    #[default]
    Follow,
    Block,
    Bar,
    Underline,
}

impl PromptCursorStyle {
    /// The shape this names, or `None` when the prompt follows `cursor_style`.
    pub fn shape(self) -> Option<CursorStyle> {
        match self {
            Self::Follow => None,
            Self::Block => Some(CursorStyle::Block),
            Self::Bar => Some(CursorStyle::Bar),
            Self::Underline => Some(CursorStyle::Underline),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum NewTabPosition {
    #[default]
    AfterCurrent,
    End,
}

/// Native window backdrop material for the Windows GUI. Other platforms retain
/// the value for config synchronization but do not use it for rendering.
/// `Auto` keeps the legacy behavior where theme blur decides between blurred
/// and plain translucent, `Blur` explicitly requests classic WCA acrylic, the
/// material variants fall back to acrylic or plain translucency on older builds
/// inside `src/ui/theme.rs`, and `Off` never requests a material.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum WindowBackdrop {
    #[default]
    Auto,
    Blur,
    Mica,
    MicaAlt,
    Acrylic,
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum NotifyMode {
    Never,
    #[default]
    Unfocused,
    Always,
}

impl NotifyMode {
    /// Whether a notification goes out, given whether the reader is already
    /// watching what it is about.
    pub fn allows(self, watched: bool) -> bool {
        match self {
            NotifyMode::Never => false,
            NotifyMode::Unfocused => !watched,
            NotifyMode::Always => true,
        }
    }
}

/// Which release feed this installation follows.
///
/// The channel is a property of the installation, not something derived from
/// the version number. Without it the only thing separating a Nightly from a
/// Stable is how their versions happen to sort, which is how a Nightly ends up
/// being walked back onto Stable by an update it never asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum UpdateChannel {
    #[default]
    Stable,
    /// Follows the rolling `nightly` prerelease, which is rebuilt from `main`
    /// every night.
    Nightly,
}

/// The modifier that makes the mouse wheel resize the font.
///
/// `Platform` is ⌘ on macOS and Ctrl elsewhere, stored rather than the
/// resolved key so one config file can be shared between machines that
/// disagree about which key that is. `None`, the default, leaves the wheel to
/// scrolling.
///
/// Shift is deliberately not offered: shift+wheel is the escape hatch that
/// scrolls the scrollback out from under a mouse-reporting program.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum MouseZoomModifier {
    Platform,
    Ctrl,
    Alt,
    /// The wheel never zooms; every scroll goes to the buffer.
    #[default]
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum MouseRightClick {
    #[default]
    Menu,
    CopyPaste,
}

/// When closing a tab or a pane asks first (#1021).
///
/// `WhenBusy` is the question tty7 has always asked, and the default: only
/// when something would be cut off — a program still running in the
/// foreground, an agent mid-turn. `Always` also asks about an idle shell, for
/// people who would rather confirm every close than ever lose one; `Never`
/// stops asking about busy panes.
///
/// The warning before dropping a live SSH connection is not governed by this.
/// It is an opt-in of its own, per host or for all of them, so it is still
/// honoured under `Never`: turning this down is not turning that off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ConfirmClose {
    Never,
    #[default]
    WhenBusy,
    Always,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum BellMode {
    None,
    #[default]
    Visual,
    Audible,
    Both,
}

pub fn default_font_fallbacks() -> Vec<String> {
    let names: &[&str] = if cfg!(target_os = "macos") {
        &[
            "Menlo",
            "Hasklug Nerd Font Mono",
            "Maple Mono NF CN",
            "PingFang SC",
            "Apple Color Emoji",
        ]
    } else if cfg!(target_os = "windows") {
        &[
            "Maple Mono NF CN",
            "Cascadia Mono",
            "Microsoft YaHei",
            "Segoe UI Emoji",
        ]
    } else {
        &[
            "Maple Mono NF CN",
            "DejaVu Sans Mono",
            "Noto Sans CJK SC",
            "Noto Color Emoji",
        ]
    };
    names.iter().map(|n| n.to_string()).collect()
}

pub fn platform_last_resort_fallbacks() -> &'static [&'static str] {
    if cfg!(target_os = "macos") {
        &["PingFang SC", "Apple Color Emoji"]
    } else if cfg!(target_os = "windows") {
        &["Microsoft YaHei", "Segoe UI Emoji"]
    } else {
        &["Noto Sans CJK SC", "Noto Color Emoji"]
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            font_family: "Hack".to_string(),
            font_fallbacks: default_font_fallbacks(),
            font_family_bold: None,
            font_family_italic: None,
            font_features: None,
            font_thicken: true,
            font_size: 15.0,
            line_height: 1.4,
            ui_font_size: default_ui_font_size(),
            ui_font_family: None,
            theme: "light".to_string(),
            theme_preset: "light".to_string(),
            theme_follow_system: false,
            theme_preset_light: "light".to_string(),
            theme_preset_dark: "dark".to_string(),
            theme_legible_palette: true,
            window_opacity: None,
            window_blur: None,
            window_backdrop: WindowBackdrop::default(),
            dim_inactive_panes: true,
            auto_hide_titlebar_buttons: false,
            show_content_title: false,
            keybindings: HashMap::new(),
            keybinding_preset: default_preset(),
            prefix: default_prefix(),
            link_url: true,
            ssh_loopback_forward: true,
            cursor_blink: true,
            scrollback_limit: 10_000,
            new_tab_position: NewTabPosition::AfterCurrent,
            sidebar_width: default_sidebar_width(),
            sidebar_collapsed: false,
            right_panel_visible: false,
            right_panel_width: default_right_panel_width(),
            sidebar_auto_grouping: true,
            notify_on_command_finish: NotifyMode::Unfocused,
            check_for_updates: true,
            update_channel: UpdateChannel::default(),
            auto_download_updates: true,
            install_cli_on_path: true,
            gui_language: default_gui_language(),
            notify_threshold_secs: default_notify_threshold_secs(),
            confirm_close: ConfirmClose::WhenBusy,
            show_tray_icon: true,
            bell: BellMode::Visual,
            cursor_style: CursorStyle::Block,
            prompt_cursor_style: PromptCursorStyle::Follow,
            macos_option_as_alt: false,
            mouse_hide_while_typing: true,
            focus_follows_mouse: false,
            mouse_scroll_multiplier: 1.0,
            smooth_scroll: true,
            mouse_reporting: true,
            mouse_zoom_modifier: MouseZoomModifier::default(),
            mouse_right_click: MouseRightClick::Menu,
            clipboard_trim_trailing_spaces: false,
            copy_join_wrapped: false,
            copy_on_select: false,
            http_proxy: None,
            smart_select: true,
            word_separators: default_word_separators(),
            startup_mode: StartupMode::Normal,
            remember_window_size: true,
            ssh_profiles: Vec::new(),
            verify_host_keys: true,
            ssh_warn_on_close: false,
            ssh_profile_frecency: HashMap::new(),
            shell_frecency: HashMap::new(),
            agent_frecency: HashMap::new(),
            quarantined: false,
            windows: Vec::new(),
            default_window: None,
        }
    }
}

/// The startup load result, used to explain defaults and suppress writes
/// when the existing configuration could not be loaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadOutcome {
    /// The file parsed (after the usual field-level leniency).
    Parsed,
    /// There is no file (or no config dir yet): the defaults simply are the
    /// config, and saving them is fine.
    Absent,
    /// The file existed but did not parse. A copy was kept beside it, and the
    /// returned config is the defaults with writes suppressed — saving over
    /// the broken file would make one typo permanent.
    Quarantined,
    /// The file is there but could not be read at all. Writes are suppressed
    /// the same way, but nothing was parked beside it: there was nothing
    /// readable to copy. Distinct from [`LoadOutcome::Quarantined`] because
    /// telling the user to look in `app.json.corrupt` for contents that
    /// were never written there sends them after a file that is not there.
    Unreadable,
}

impl LoadOutcome {
    /// Whether the file is standing between the user and their settings: the
    /// values handed back are defaults with writes suppressed, not anything
    /// the user wrote.
    pub fn failed(self) -> bool {
        matches!(self, Self::Quarantined | Self::Unreadable)
    }
}

impl gpui::Global for Config {}

impl Config {
    pub fn load() -> Self {
        Self::load_with_outcome().0
    }

    /// Loads the configuration once at startup, with the result for the startup notice.
    pub fn load_with_outcome() -> (Self, LoadOutcome) {
        #[cfg(test)]
        assert_scratch_config_dir("Config::load_with_outcome");
        match Self::path() {
            Some(path) => Self::load_from(&path),
            None => (Config::default(), LoadOutcome::Absent),
        }
    }

    pub(crate) fn load_from(path: &Path) -> (Self, LoadOutcome) {
        match read_json::<Config>(path) {
            Ok(Some(mut cfg)) => {
                cfg.sanitize();
                (cfg, LoadOutcome::Parsed)
            }
            Ok(None) => (Config::default(), LoadOutcome::Absent),
            Err(JsonReadError::Io(e)) => {
                // Unreadable is not unparseable, but the rule is the same:
                // what cannot be read must not be overwritten. There may be
                // nothing readable to keep a copy of, so nothing is parked —
                // the file itself is still where the user left it.
                log::warn!(
                    "failed to read config at {}: {e}; using defaults, writes suppressed",
                    path.display()
                );
                let mut cfg = Config::default();
                cfg.quarantined = true;
                (cfg, LoadOutcome::Unreadable)
            }
            Err(JsonReadError::Parse(e)) => {
                // The next `save` overwrites this file wholesale, so handing
                // back defaults with no trace quietly discards whatever the
                // file held the moment anything — a dragged sidebar divider —
                // writes. Park a copy first, the way `WindowViews::load`
                // does, and mark the stand-in so `save` refuses to run for it.
                log::warn!(
                    "failed to parse config at {}: {e}; keeping it aside and using defaults",
                    path.display()
                );
                quarantine(path);
                let mut cfg = Config::default();
                cfg.quarantined = true;
                (cfg, LoadOutcome::Quarantined)
            }
        }
    }

    fn sanitize(&mut self) {
        if !self.font_size.is_finite() || self.font_size <= 0.0 {
            self.font_size = Config::default().font_size;
        }
        self.font_size = self.font_size.clamp(FONT_SIZE_MIN, FONT_SIZE_MAX);
        if !self.line_height.is_finite() || self.line_height <= 0.0 {
            self.line_height = Config::default().line_height;
        }
        self.line_height = self.line_height.clamp(LINE_HEIGHT_MIN, LINE_HEIGHT_MAX);
        if !self.ui_font_size.is_finite() || self.ui_font_size <= 0.0 {
            self.ui_font_size = default_ui_font_size();
        }
        // The whole chrome is a multiple of this, so a wild value does not
        // shrink one label — it makes the window unusable. Keep the range to
        // sizes the layout still holds together at.
        self.ui_font_size = self.ui_font_size.clamp(UI_FONT_SIZE_MIN, UI_FONT_SIZE_MAX);
        if let Some(family) = &self.ui_font_family
            && family.trim().is_empty()
        {
            self.ui_font_family = None;
        }
        self.scrollback_limit = self.scrollback_limit.clamp(100, MAX_SCROLLBACK);
        if !self.mouse_scroll_multiplier.is_finite() || self.mouse_scroll_multiplier <= 0.0 {
            self.mouse_scroll_multiplier = Config::default().mouse_scroll_multiplier;
        }
        self.mouse_scroll_multiplier = self.mouse_scroll_multiplier.clamp(0.1, 10.0);
        self.notify_threshold_secs = self.notify_threshold_secs.clamp(1, 3600);
        self.window_opacity = self
            .window_opacity
            .filter(|o| o.is_finite())
            .map(|o| o.clamp(0.2, 1.0));
        if !self.sidebar_width.is_finite() || self.sidebar_width <= 0.0 {
            self.sidebar_width = default_sidebar_width();
        }
        self.sidebar_width = self.sidebar_width.clamp(100.0, 2000.0);
        if !self.right_panel_width.is_finite() || self.right_panel_width <= 0.0 {
            self.right_panel_width = default_right_panel_width();
        }
        self.right_panel_width = self.right_panel_width.clamp(100.0, 2000.0);
        // Normalise here so every reader can take the field as-is instead of
        // repeating a trim-and-drop-if-blank dance.
        self.http_proxy = self
            .http_proxy
            .take()
            .map(|proxy| proxy.trim().to_string())
            .filter(|proxy| !proxy.is_empty());
        if !SUPPORTED_GUI_LANGUAGES.contains(&self.gui_language.as_str()) {
            self.gui_language = default_gui_language();
        }
    }

    pub fn save(&self) {
        if let Err(error) = self.try_save() {
            log::warn!("failed to save config: {error}");
        }
    }

    /// Persist without hiding a failure from an interactive settings editor.
    pub fn try_save(&self) -> std::io::Result<()> {
        #[cfg(test)]
        assert_scratch_config_dir("Config::try_save");
        #[cfg(test)]
        static WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        #[cfg(test)]
        let _guard = WRITE_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let path = Self::path()
            .ok_or_else(|| std::io::Error::other("configuration directory is unavailable"))?;
        self.try_save_to(&path)
    }

    pub(crate) fn try_save_to(&self, path: &Path) -> std::io::Result<()> {
        if self.quarantined {
            return Err(std::io::Error::other(
                "the existing configuration could not be read; repair it and restart before saving",
            ));
        }
        write_json(path, self, true)
    }

    fn path() -> Option<PathBuf> {
        config_path("app.json")
    }
}

#[cfg(test)]
pub use tty7_common::paths::config_dir_path;
pub use tty7_common::paths::config_path;
#[cfg(test)]
pub use tty7_common::paths::default_config_dir;
#[cfg(test)]
pub use tty7_common::paths::set_config_dir;

#[cfg(test)]
use tty7_common::config::quarantine_candidates;
pub use tty7_common::config::{quarantine, strip_bom, write_atomic};

fn default_preset() -> String {
    "default".to_string()
}

fn default_true() -> bool {
    true
}

fn default_gui_language() -> String {
    "en".to_string()
}

fn default_word_separators() -> String {
    ",│`|:\"' ()[]{}<>\t".to_string()
}

fn default_notify_threshold_secs() -> u64 {
    10
}

fn default_prefix() -> String {
    "ctrl-b".to_string()
}

fn default_right_panel_width() -> f32 {
    280.
}

/// The rem the chrome has always been laid out against — gpui's own default,
/// which is what `text_sm()` and `text_xs()` resolve 14px and 12px from. Left
/// alone, the interface looks exactly as it did before the size was settable.
pub const UI_FONT_SIZE_DEFAULT: f32 = 16.0;
pub const UI_FONT_SIZE_MIN: f32 = 12.0;
pub const UI_FONT_SIZE_MAX: f32 = 24.0;

/// The terminal's font-size and line-height bounds, shared by `sanitize` and
/// the GUI's steppers. The GUI used to keep its own, narrower pair (6–48,
/// 1.0–2.0), so a value inside the config range but outside the GUI's got
/// pushed the *wrong way* by a single step — `font_size: 50` shrank to 48 on
/// "+" — and written back to the file, permanently (#550). One range, defined
/// where the value is validated, is the `ui_font_size` precedent.
pub const FONT_SIZE_MIN: f32 = 4.0;
pub const FONT_SIZE_MAX: f32 = 256.0;
pub const LINE_HEIGHT_MIN: f32 = 0.5;
pub const LINE_HEIGHT_MAX: f32 = 4.0;

fn default_ui_font_size() -> f32 {
    UI_FONT_SIZE_DEFAULT
}

fn default_sidebar_width() -> f32 {
    260.0
}

pub const MAX_SCROLLBACK: usize = 100_000;

/// `keybindings`, read one line at a time.
///
/// [`de_lenient`] is all-or-nothing per field, which for a map means one bad
/// line throwing away every good one. Here each entry stands on its own: the
/// ones that name a shortcut or a list of shortcuts bind, the ones that do not
/// are logged and dropped. A `keybindings` that is not an object at all falls
/// back to an empty map rather than failing the file.
fn de_keybindings<'de, D>(deserializer: D) -> Result<HashMap<String, KeybindingOverride>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    let serde_json::Value::Object(entries) = value else {
        log::warn!("ignoring `keybindings` {value}: expected an object of action name to shortcut");
        return Ok(HashMap::new());
    };
    let mut bindings = HashMap::with_capacity(entries.len());
    for (action, raw) in entries {
        match KeybindingOverride::deserialize(&raw) {
            Ok(binding) => {
                bindings.insert(action, binding);
            }
            Err(e) => log::warn!(
                "ignoring keybinding for {action:?}: {raw} is not a shortcut, \
                 a list of shortcuts, or \"\" to unbind ({e})"
            ),
        }
    }
    Ok(bindings)
}

pub use tty7_common::config::de_lenient;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notify_mode_holds_back_only_what_is_watched_under_unfocused() {
        for watched in [false, true] {
            assert!(!NotifyMode::Never.allows(watched));
            assert!(NotifyMode::Always.allows(watched));
            assert_eq!(NotifyMode::Unfocused.allows(watched), !watched);
        }
    }

    #[test]
    fn profile_usage_score_ranks_frequency_and_recency() {
        let now = 100_000_000u64;
        let day = 86_400u64;
        assert_eq!(ProfileUsage::default().score(now), 0.0);
        let a = ProfileUsage {
            count: 10,
            last_used: now,
        };
        let b = ProfileUsage {
            count: 2,
            last_used: now,
        };
        assert!(a.score(now) > b.score(now));
        let recent = ProfileUsage {
            count: 3,
            last_used: now,
        };
        let stale = ProfileUsage {
            count: 3,
            last_used: now - 30 * day,
        };
        assert!(recent.score(now) > stale.score(now));
    }

    /// A config from before the setting keeps asking exactly what it asked
    /// before, and a value this build does not know falls back to that too
    /// rather than failing the file.
    #[test]
    fn confirm_close_defaults_to_asking_when_busy() {
        assert_eq!(Config::default().confirm_close, ConfirmClose::WhenBusy);
        let cfg: Config = serde_json::from_str(r#"{"font_size": 15.0}"#).unwrap();
        assert_eq!(cfg.confirm_close, ConfirmClose::WhenBusy);
        let cfg: Config = serde_json::from_str(r#"{"confirm_close": "sometimes"}"#).unwrap();
        assert_eq!(cfg.confirm_close, ConfirmClose::WhenBusy);
    }

    #[test]
    fn confirm_close_round_trips_under_its_written_names() {
        for (mode, name) in [
            (ConfirmClose::Never, "never"),
            (ConfirmClose::WhenBusy, "when-busy"),
            (ConfirmClose::Always, "always"),
        ] {
            let cfg = Config {
                confirm_close: mode,
                ..Config::default()
            };
            let json = serde_json::to_value(&cfg).unwrap();
            assert_eq!(json["confirm_close"], name);
            let back: Config = serde_json::from_value(json).unwrap();
            assert_eq!(back.confirm_close, mode);
        }
    }

    #[test]
    fn ssh_warn_on_close_and_frecency_round_trip() {
        let mut cfg = Config::default();
        assert!(!cfg.ssh_warn_on_close);
        cfg.ssh_warn_on_close = true;
        let id = uuid::Uuid::new_v4();
        cfg.ssh_profile_frecency.insert(
            id,
            ProfileUsage {
                count: 4,
                last_used: 42,
            },
        );
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("app.json");
        cfg.try_save_to(&config).unwrap();
        let (back, _) = Config::load_from(&config);
        assert!(back.ssh_warn_on_close);
        assert_eq!(back.ssh_profile_frecency.get(&id).unwrap().count, 4);
    }

    #[test]
    fn sidebar_auto_grouping_defaults_on_and_round_trips() {
        assert!(Config::default().sidebar_auto_grouping);
        let off: Config = serde_json::from_str(r#"{"sidebar_auto_grouping":false}"#).unwrap();
        assert!(!off.sidebar_auto_grouping);
        let json = serde_json::to_string(&off).unwrap();
        let back: Config = serde_json::from_str(&json).unwrap();
        assert!(!back.sidebar_auto_grouping, "persisted");
    }

    #[test]
    fn dim_inactive_panes_defaults_on_and_round_trips() {
        assert!(Config::default().dim_inactive_panes);

        let old: Config = serde_json::from_str(r#"{"font_size": 15.0}"#).unwrap();
        assert!(old.dim_inactive_panes);

        let off: Config = serde_json::from_str(r#"{"dim_inactive_panes": false}"#).unwrap();
        assert!(!off.dim_inactive_panes);
        let json = serde_json::to_string(&off).unwrap();
        let back: Config = serde_json::from_str(&json).unwrap();
        assert!(!back.dim_inactive_panes);
    }

    #[test]
    fn auto_hide_titlebar_buttons_defaults_off_and_round_trips() {
        assert!(!Config::default().auto_hide_titlebar_buttons);

        // A file from before the key existed keeps its buttons on screen.
        let old: Config = serde_json::from_str(r#"{"font_size": 15.0}"#).unwrap();
        assert!(!old.auto_hide_titlebar_buttons);

        let on: Config = serde_json::from_str(r#"{"auto_hide_titlebar_buttons": true}"#).unwrap();
        assert!(on.auto_hide_titlebar_buttons);
        let json = serde_json::to_string(&on).unwrap();
        let back: Config = serde_json::from_str(&json).unwrap();
        assert!(back.auto_hide_titlebar_buttons, "persisted");
    }

    #[test]
    fn theme_follow_system_defaults_and_round_trips() {
        let cfg: Config = serde_json::from_str(r#"{"theme_preset":"dracula"}"#).unwrap();
        assert!(!cfg.theme_follow_system);
        assert_eq!(cfg.theme_preset_light, "light");
        assert_eq!(cfg.theme_preset_dark, "dark");
        assert_eq!(cfg.theme_preset, "dracula");
        // The palette rescue defaults on, and survives a round trip either way.
        assert!(cfg.theme_legible_palette);

        let mut cfg = Config::default();
        cfg.theme_follow_system = true;
        cfg.theme_preset_light = "one_light".to_string();
        cfg.theme_preset_dark = "dracula".to_string();
        let json = serde_json::to_string(&cfg).unwrap();
        let back: Config = serde_json::from_str(&json).unwrap();
        assert!(back.theme_follow_system);
        assert_eq!(back.theme_preset_light, "one_light");
        assert_eq!(back.theme_preset_dark, "dracula");

        let off: Config = serde_json::from_str(r#"{"theme_legible_palette":false}"#).unwrap();
        assert!(!off.theme_legible_palette);
        let json = serde_json::to_string(&off).unwrap();
        let back: Config = serde_json::from_str(&json).unwrap();
        assert!(!back.theme_legible_palette);
    }

    #[test]
    fn font_features_are_optional_and_parse_as_gpui_features() {
        let cfg: Config =
            serde_json::from_str(r#"{"font_features":{"calt":true,"liga":1}}"#).unwrap();
        let features = cfg.font_features.expect("font features should parse");
        assert_eq!(features.is_calt_enabled(), Some(true));
        assert!(
            features
                .tag_value_list()
                .iter()
                .any(|(tag, value)| tag == "liga" && *value == 1)
        );

        let default_cfg = Config::default();
        assert!(default_cfg.font_features.is_none());
    }

    #[test]
    fn font_thicken_defaults_on_and_reads_an_explicit_off() {
        // On is what tty7 drew before the key existed, so a config that never
        // names it must keep rendering exactly as it did.
        let cfg: Config = serde_json::from_str("{}").unwrap();
        assert!(cfg.font_thicken);
        assert!(Config::default().font_thicken);

        let cfg: Config = serde_json::from_str(r#"{"font_thicken":false}"#).unwrap();
        assert!(!cfg.font_thicken);
    }

    #[test]
    fn font_features_round_trip_to_integer_valued_json() {
        let features: FontFeatures =
            serde_json::from_str(r#"{"calt":true,"liga":1,"ss01":0,"zero":false}"#).unwrap();
        assert_eq!(
            features.tag_value_list(),
            &[
                ("calt".to_string(), 1),
                ("liga".to_string(), 1),
                ("ss01".to_string(), 0),
                ("zero".to_string(), 0),
            ]
        );

        let json = serde_json::to_string(&features).unwrap();
        assert_eq!(json, r#"{"calt":1,"liga":1,"ss01":0,"zero":0}"#);
        let back: FontFeatures = serde_json::from_str(&json).unwrap();
        assert_eq!(back, features);
        assert_eq!(serde_json::to_string(&back).unwrap(), json);
    }

    #[test]
    fn font_features_skip_bad_tags_and_values_instead_of_failing() {
        let features: FontFeatures = serde_json::from_str(
            r#"{"toolong":1,"ss":1,"calt":true,"liga":null,"kern":-1,"dlig":1.5}"#,
        )
        .unwrap();
        assert_eq!(features.tag_value_list(), &[("calt".to_string(), 1)]);
    }

    #[test]
    fn font_features_survive_a_config_round_trip() {
        let cfg: Config =
            serde_json::from_str(r#"{"font_features":{"calt":true,"liga":1}}"#).unwrap();
        let json = serde_json::to_string(&cfg).unwrap();
        let back: Config = serde_json::from_str(&json).unwrap();
        assert_eq!(back.font_features, cfg.font_features);
        assert_eq!(
            back.font_features.as_ref().map(|f| f.tag_value_list()),
            Some(&[("calt".to_string(), 1), ("liga".to_string(), 1)][..])
        );
    }

    #[test]
    fn stale_override_keys_are_ignored() {
        let cfg: Config = serde_json::from_str(
            r##"{"font_size": 20.0, "colors": {"border": "#fff"}, "ansi_colors": {"color1": "#f00"}}"##,
        )
        .expect("stale override keys must be ignored");
        assert_eq!(cfg.font_size, 20.0);
        assert_eq!(cfg.theme_preset, "light");
    }

    #[test]
    fn sanitize_clamps_degenerate_font_metrics() {
        let sanitized = |font_size: f32, line_height: f32| {
            let mut cfg = Config {
                font_size,
                line_height,
                ..Config::default()
            };
            cfg.sanitize();
            (cfg.font_size, cfg.line_height)
        };

        let (fs, lh) = sanitized(0.0, 0.0);
        assert!(fs >= 4.0, "font_size clamped above zero");
        assert!(lh >= 0.5, "line_height clamped above zero");

        let (fs, lh) = sanitized(f32::NAN, f32::INFINITY);
        assert!(fs.is_finite() && fs > 0.0);
        assert!(lh.is_finite() && lh > 0.0);

        assert_eq!(sanitized(15.0, 1.4), (15.0, 1.4));
    }

    #[test]
    fn sanitize_clamps_to_the_same_bounds_the_gui_steps_within() {
        // The GUI used to clamp to its own, narrower pair, so a config-legal
        // value landed outside the stepper's range and one click pushed it the
        // wrong way. The bounds are one shared set now: `Tty7App::set_font_size`
        // and `set_line_height` clamp to these very constants, which is what
        // makes the steppers and the Ctrl+=/Ctrl+- keys agree with the file
        // (#550).
        //
        // The numbers themselves are the support surface
        // `docs/reference/configuration.mdx` publishes, so pin them: narrowing
        // either side is a documented behaviour change, not a refactor.
        assert_eq!((FONT_SIZE_MIN, FONT_SIZE_MAX), (4.0, 256.0));
        assert_eq!((LINE_HEIGHT_MIN, LINE_HEIGHT_MAX), (0.5, 4.0));

        // A value at either edge survives sanitize unchanged, so the stepper
        // has somewhere to stop rather than a value that keeps being rewritten.
        let mut cfg = Config {
            font_size: FONT_SIZE_MIN,
            line_height: LINE_HEIGHT_MAX,
            ..Config::default()
        };
        cfg.sanitize();
        assert_eq!(cfg.font_size, FONT_SIZE_MIN);
        assert_eq!(cfg.line_height, LINE_HEIGHT_MAX);

        // And a value past an edge lands *on* that edge — the direction the
        // step was going — rather than anywhere else.
        let mut cfg = Config {
            font_size: 1_000.0,
            line_height: 0.1,
            ..Config::default()
        };
        cfg.sanitize();
        assert_eq!(cfg.font_size, FONT_SIZE_MAX, "over the top clamps down");
        assert_eq!(
            cfg.line_height, LINE_HEIGHT_MIN,
            "under the floor clamps up"
        );

        // The values the issue was reported with: both are legal, so sanitize
        // leaves them alone, and the steppers now step from where they are.
        let mut cfg = Config {
            font_size: 50.0,
            line_height: 3.0,
            ..Config::default()
        };
        cfg.sanitize();
        assert_eq!((cfg.font_size, cfg.line_height), (50.0, 3.0));
        // Both are inside the range the steppers clamp to, which is the whole
        // point: `50 + 1` and `3.0 - 0.05` are legal, so neither click can be
        // turned around by a clamp.
        assert!(50.0 + 1.0 <= FONT_SIZE_MAX && 3.0 - 0.05 >= LINE_HEIGHT_MIN);
    }

    #[test]
    fn ui_font_family_defaults_to_none_and_sanitizes_blank_to_none() {
        let cfg: Config = serde_json::from_str(r#"{"font_size": 15.0}"#).unwrap();
        assert_eq!(cfg.ui_font_family, None);

        let mut cfg: Config = serde_json::from_str(r#"{"ui_font_family": "  "}"#).unwrap();
        cfg.sanitize();
        assert_eq!(cfg.ui_font_family, None);

        let mut cfg: Config = serde_json::from_str(r#"{"ui_font_family": "Inter"}"#).unwrap();
        cfg.sanitize();
        assert_eq!(cfg.ui_font_family, Some("Inter".to_string()));
    }

    #[test]
    fn a_config_written_before_ui_font_size_existed_keeps_the_chrome_it_had() {
        // The whole interface is laid out against this, so a missing field
        // must not resolve to serde's 0.0 — that collapses every window the
        // user already has, on upgrade, without them touching a setting.
        let cfg: Config = serde_json::from_str(r#"{"font_size": 15.0}"#).unwrap();
        assert_eq!(cfg.ui_font_size, UI_FONT_SIZE_DEFAULT);
    }

    #[test]
    fn sanitize_holds_ui_font_size_to_sizes_the_layout_survives() {
        let sanitized = |ui_font_size: f32| {
            let mut cfg = Config {
                ui_font_size,
                ..Config::default()
            };
            cfg.sanitize();
            cfg.ui_font_size
        };

        assert_eq!(sanitized(0.0), UI_FONT_SIZE_DEFAULT);
        assert_eq!(sanitized(f32::NAN), UI_FONT_SIZE_DEFAULT);
        assert_eq!(sanitized(-3.0), UI_FONT_SIZE_DEFAULT);
        assert_eq!(sanitized(1000.0), UI_FONT_SIZE_MAX);
        assert_eq!(sanitized(2.0), UI_FONT_SIZE_MIN);
        // A size the user actually picked comes back untouched.
        assert_eq!(sanitized(18.0), 18.0);
    }

    struct TestDir(std::path::PathBuf);

    impl TestDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("tty7-test-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_writes_through_a_symlink_instead_of_replacing_it() {
        let dir = TestDir::new("symlink");
        let real = dir.path().join("dotfiles-app.json");
        std::fs::write(&real, b"old").unwrap();
        let link = dir.path().join("app.json");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        write_atomic(&link, b"new").unwrap();
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "app.json must stay a symlink"
        );
        assert_eq!(std::fs::read(&real).unwrap(), b"new");
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_follows_relative_and_dangling_symlinks() {
        let dir = TestDir::new("symlink-relative");
        std::fs::create_dir(dir.path().join("dotfiles")).unwrap();
        let link = dir.path().join("app.json");
        // Relative to the link's own directory, and not created yet.
        std::os::unix::fs::symlink("dotfiles/app.json", &link).unwrap();
        write_atomic(&link, b"fresh").unwrap();
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::read(dir.path().join("dotfiles/app.json")).unwrap(),
            b"fresh"
        );
        let leftover: Vec<_> = std::fs::read_dir(dir.path().join("dotfiles"))
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(leftover.is_empty(), "temp file should be renamed away");
    }

    #[test]
    fn write_atomic_replaces_contents_and_leaves_no_temp() {
        let dir = TestDir::new("atomic");
        let target = dir.path().join("data.json");
        write_atomic(&target, b"first").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "first");
        write_atomic(&target, b"second-longer-and-then-short").unwrap();
        write_atomic(&target, b"3rd").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "3rd");
        let leftover: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(leftover.is_empty(), "temp file should be renamed away");
    }

    #[test]
    fn behavior_enums_fall_back_leniently_on_bad_values() {
        let cfg: Config = serde_json::from_str(
            r#"{"font_size": 20.0, "new_tab_position": "middle", "notify_on_command_finish": "sometimes"}"#,
        )
        .expect("a bad enum value must not fail the whole parse");
        assert_eq!(cfg.font_size, 20.0);
        assert_eq!(cfg.new_tab_position, NewTabPosition::AfterCurrent);
        assert_eq!(cfg.notify_on_command_finish, NotifyMode::Unfocused);

        let cfg: Config = serde_json::from_str(
            r#"{"new_tab_position": "end", "notify_on_command_finish": "always"}"#,
        )
        .unwrap();
        assert_eq!(cfg.new_tab_position, NewTabPosition::End);
        assert_eq!(cfg.notify_on_command_finish, NotifyMode::Always);
    }

    #[test]
    fn sanitize_clamps_scroll_multiplier_into_band() {
        let clamp = |m: f32| {
            let mut cfg = Config {
                mouse_scroll_multiplier: m,
                ..Config::default()
            };
            cfg.sanitize();
            cfg.mouse_scroll_multiplier
        };
        assert_eq!(clamp(1.0), 1.0);
        assert_eq!(clamp(0.0), 1.0);
        assert_eq!(clamp(-3.0), 1.0);
        assert_eq!(clamp(100.0), 10.0);
        assert_eq!(clamp(0.01), 0.1);
    }

    #[test]
    fn sanitize_clamps_window_opacity_override() {
        let clamp = |o: Option<f32>| {
            let mut cfg = Config {
                window_opacity: o,
                ..Config::default()
            };
            cfg.sanitize();
            cfg.window_opacity
        };
        assert_eq!(clamp(None), None);
        assert_eq!(clamp(Some(0.8)), Some(0.8));
        assert_eq!(clamp(Some(0.0)), Some(0.2));
        assert_eq!(clamp(Some(2.0)), Some(1.0));
        assert_eq!(clamp(Some(f32::NAN)), None);
    }

    #[test]
    fn window_backdrop_defaults_and_round_trips_leniently() {
        let cfg = Config::default();
        assert_eq!(cfg.window_backdrop, WindowBackdrop::Auto);

        let text = serde_json::to_string(&Config {
            window_backdrop: WindowBackdrop::MicaAlt,
            ..Config::default()
        })
        .unwrap();
        assert!(text.contains("\"window_backdrop\":\"mica-alt\""));

        let restored: Config = serde_json::from_str(&text).unwrap();
        assert_eq!(restored.window_backdrop, WindowBackdrop::MicaAlt);

        let blur: Config = serde_json::from_str(r#"{"window_backdrop":"blur"}"#).unwrap();
        assert_eq!(blur.window_backdrop, WindowBackdrop::Blur);

        // Unknown values fall back to Auto instead of rejecting the whole config.
        let lenient: Config = serde_json::from_str(r#"{"window_backdrop":"nope"}"#).unwrap();
        assert_eq!(lenient.window_backdrop, WindowBackdrop::Auto);
    }

    #[test]
    fn sanitize_clamps_scrollback_into_band() {
        let clamp = |n: usize| {
            let mut cfg = Config {
                scrollback_limit: n,
                ..Config::default()
            };
            cfg.sanitize();
            cfg.scrollback_limit
        };
        assert_eq!(clamp(0), 100);
        assert_eq!(clamp(10_000), 10_000);
        assert_eq!(clamp(usize::MAX), MAX_SCROLLBACK);
    }

    #[test]
    fn new_terminal_prefs_default_and_parse_leniently() {
        let cfg = Config::default();
        assert!(cfg.mouse_reporting);
        assert_eq!(cfg.notify_threshold_secs, 10);
        assert_eq!(cfg.bell, BellMode::Visual);

        let cfg: Config = serde_json::from_str(r#"{"font_size": 15.0}"#).unwrap();
        assert!(cfg.mouse_reporting);
        assert_eq!(cfg.notify_threshold_secs, 10);
        assert_eq!(cfg.bell, BellMode::Visual);

        let cfg: Config =
            serde_json::from_str(r#"{"mouse_reporting": false, "bell": "audible"}"#).unwrap();
        assert!(!cfg.mouse_reporting);
        assert_eq!(cfg.bell, BellMode::Audible);

        let cfg: Config = serde_json::from_str(r#"{"bell": "both"}"#).unwrap();
        assert_eq!(cfg.bell, BellMode::Both);

        let cfg: Config = serde_json::from_str(r#"{"bell": "loud"}"#).unwrap();
        assert_eq!(cfg.bell, BellMode::Visual);

        assert_eq!(serde_json::to_string(&BellMode::Both).unwrap(), "\"both\"");
    }

    /// #668: a config written on a Mac travels to a Linux box, where the
    /// platform modifier is a different key — so the *choice* is stored, not
    /// the key it resolves to. Unset, or unknown, the wheel does not zoom.
    #[test]
    fn the_zoom_modifier_round_trips_and_falls_back() {
        let cfg: Config = serde_json::from_str(r#"{"mouse_zoom_modifier": "none"}"#).unwrap();
        assert_eq!(cfg.mouse_zoom_modifier, MouseZoomModifier::None);

        let cfg: Config = serde_json::from_str(r#"{"mouse_zoom_modifier": "alt"}"#).unwrap();
        assert_eq!(cfg.mouse_zoom_modifier, MouseZoomModifier::Alt);

        let cfg: Config = serde_json::from_str(r#"{"mouse_zoom_modifier": "platform"}"#).unwrap();
        assert_eq!(cfg.mouse_zoom_modifier, MouseZoomModifier::Platform);

        let cfg: Config = serde_json::from_str(r#"{"font_size": 15.0}"#).unwrap();
        assert_eq!(cfg.mouse_zoom_modifier, MouseZoomModifier::None);

        let cfg: Config = serde_json::from_str(r#"{"mouse_zoom_modifier": "meta"}"#).unwrap();
        assert_eq!(cfg.mouse_zoom_modifier, MouseZoomModifier::None);

        assert_eq!(
            serde_json::to_string(&MouseZoomModifier::None).unwrap(),
            "\"none\""
        );
    }

    #[test]
    fn sanitize_clamps_notify_threshold_into_band() {
        let clamp = |n: u64| {
            let mut cfg = Config {
                notify_threshold_secs: n,
                ..Config::default()
            };
            cfg.sanitize();
            cfg.notify_threshold_secs
        };
        assert_eq!(clamp(0), 1);
        assert_eq!(clamp(10), 10);
        assert_eq!(clamp(100_000), 3600);
    }

    #[test]
    fn sanitize_normalizes_blank_http_proxy_to_none() {
        let normalize = |proxy: Option<&str>| {
            let mut cfg = Config {
                http_proxy: proxy.map(String::from),
                ..Config::default()
            };
            cfg.sanitize();
            cfg.http_proxy
        };
        assert_eq!(normalize(None), None);
        assert_eq!(normalize(Some("")), None);
        assert_eq!(normalize(Some("   ")), None);
        assert_eq!(
            normalize(Some("  http://127.0.0.1:7890 ")),
            Some("http://127.0.0.1:7890".to_string())
        );
    }

    #[test]
    fn gui_language_defaults_to_english_and_rejects_unsupported_values() {
        let cfg = Config::default();
        assert_eq!(cfg.gui_language, "en");

        let cfg: Config = serde_json::from_str(r#"{"gui_language": "zh-CN"}"#).unwrap();
        assert_eq!(cfg.gui_language, "zh-CN");

        let cfg: Config = serde_json::from_str(r#"{"gui_language": "ja-JP"}"#).unwrap();
        assert_eq!(cfg.gui_language, "ja-JP");

        let cfg: Config = serde_json::from_str(r#"{"gui_language": "ru-RU"}"#).unwrap();
        assert_eq!(cfg.gui_language, "ru-RU");

        let mut cfg: Config = serde_json::from_str(r#"{"gui_language": "ko"}"#).unwrap();
        cfg.sanitize();
        assert_eq!(cfg.gui_language, "en");
    }

    #[test]
    fn keybinding_preset_and_prefix_default_and_round_trip() {
        let cfg = Config::default();
        assert_eq!(cfg.keybinding_preset, "default");
        assert_eq!(cfg.prefix, "ctrl-b");

        let cfg: Config = serde_json::from_str(r#"{"font_size": 15.0}"#).unwrap();
        assert_eq!(cfg.keybinding_preset, "default");
        assert_eq!(cfg.prefix, "ctrl-b");

        let cfg: Config =
            serde_json::from_str(r#"{"keybinding_preset": "tmux", "prefix": "ctrl-a"}"#).unwrap();
        assert_eq!(cfg.keybinding_preset, "tmux");
        assert_eq!(cfg.prefix, "ctrl-a");
    }

    #[test]
    fn config_deserialize_fills_missing_fields_from_defaults() {
        let cfg: Config = serde_json::from_str(r#"{"font_size": 20.0}"#).unwrap();
        assert_eq!(cfg.font_size, 20.0);
        assert_eq!(cfg.line_height, 1.4);
        assert_eq!(cfg.font_family, "Hack");
        assert_eq!(cfg.theme_preset, "light");
        assert!(cfg.keybindings.is_empty());
    }

    #[test]
    fn keybindings_take_a_chord_or_a_list_and_write_back_what_they_read() {
        // A string is the shape every config written before #868 has, from the
        // Settings page and by hand; a list is the one that replaces an
        // action's chords outright. Both have to load, and a save must not turn
        // one into the other — the two mean different things.
        let written = serde_json::json!({
            "NextTab": "cmd-shift-]",
            "AlternatePaste": "",
            "PrevTab": ["cmd-shift-[", "ctrl-shift-tab"],
            "SplitRight": [],
        });
        let cfg: Config =
            serde_json::from_value(serde_json::json!({ "keybindings": written.clone() }))
                .expect("both shapes load");
        assert_eq!(cfg.keybindings.len(), 4);
        assert_eq!(serde_json::to_value(&cfg.keybindings).unwrap(), written);
    }

    #[test]
    fn a_keybinding_line_that_cannot_be_read_does_not_take_the_config_with_it() {
        // #901: one unreadable line used to fail the whole `Config`. The loader
        // then quarantines app.json and starts on built-in defaults, so
        // every rebinding in the file — the point of the file — came back as
        // the shipped default, and the next settings write made that permanent.
        let cfg: Config = serde_json::from_str(
            r#"{"font_size": 20.0,
                "keybindings": {"ActivateTab1": null, "ActivateTab2": 2,
                                "ActivateTab3": {"key": "alt-shift-3"},
                                "ActivateTab4": [], "NextTab": "ctrl-alt-]"}}"#,
        )
        .expect("a bad keybinding line must not fail the file");
        assert_eq!(cfg.font_size, 20.0, "the rest of the file still loads");
        assert_eq!(
            serde_json::to_value(&cfg.keybindings).unwrap(),
            serde_json::json!({"ActivateTab4": [], "NextTab": "ctrl-alt-]"}),
            "the readable lines survive and the unreadable ones are dropped"
        );

        // And a `keybindings` that is not a map at all is no reason to hand
        // the user back default fonts, themes and everything else.
        let odd: Config = serde_json::from_str(r#"{"font_size": 20.0, "keybindings": []}"#)
            .expect("a keybindings of the wrong shape must not fail the file");
        assert_eq!(odd.font_size, 20.0);
        assert!(odd.keybindings.is_empty());
    }

    fn pin_config_dir() {
        let dir = std::env::temp_dir().join(format!("tty7-covtest-{}", std::process::id()));
        std::fs::create_dir_all(&dir).ok();
        set_config_dir(dir);
    }

    static CONFIG_FILE: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn lock_config_file() -> std::sync::MutexGuard<'static, ()> {
        CONFIG_FILE.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn save_load_round_trip_through_disk() {
        let _guard = lock_config_file();
        pin_config_dir();
        let mut cfg = Config {
            font_size: 18.0,
            ..Config::default()
        };
        let mut profile = crate::core::ssh::profile::SshProfile::new("prod-web");
        profile.host = "10.0.0.5".to_string();
        profile.user = "deploy".to_string();
        profile.port = 2222;
        profile.auth = crate::core::ssh::SshAuthMode::PublicKey;
        profile.credential_ref = Some(crate::core::keychain::CredentialRef::password(
            "deploy", "10.0.0.5", 2222,
        ));
        cfg.ssh_profiles = vec![profile.clone()];
        cfg.save();

        let loaded = Config::load();
        assert_eq!(loaded.font_size, 18.0);
        assert_eq!(loaded.ssh_profiles, vec![profile]);
    }

    #[test]
    fn a_utf8_bom_does_not_silently_reset_the_config() {
        let _guard = lock_config_file();
        pin_config_dir();
        let path = Config::path().expect("pinned config dir");
        let text = "\u{FEFF}{\"font_size\": 21.0, \"mouse_reporting\": false}";
        write_atomic(&path, text.as_bytes()).unwrap();

        let loaded = Config::load();
        assert_eq!(loaded.font_size, 21.0);
        assert!(!loaded.mouse_reporting);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_corrupt_config_is_kept_aside_and_never_overwritten() {
        let _guard = lock_config_file();
        pin_config_dir();
        let path = Config::path().expect("pinned config dir");
        let aside = path.with_extension("json.corrupt");
        clear_quarantines(&path);
        std::fs::write(&path, "{ not json").unwrap();

        let (loaded, outcome) = Config::load_with_outcome();
        assert_eq!(outcome, LoadOutcome::Quarantined);
        assert!(loaded.quarantined, "the stand-in must say what it is");
        assert_eq!(
            std::fs::read_to_string(&aside).as_deref().ok(),
            Some("{ not json"),
            "the next save overwrites app.json wholesale, so the old \
             contents must already be parked beside it"
        );

        // The save every sidebar drag issues must not turn one typo into
        // permanent loss: a quarantined config refuses to write, and the file
        // on disk stays exactly the user's own.
        loaded.save();
        assert_eq!(
            std::fs::read_to_string(&path).as_deref().ok(),
            Some("{ not json"),
            "a quarantined config must never overwrite the file it stood in for"
        );

        // Fixing the file is what re-arms writes.
        std::fs::write(&path, r#"{"font_size": 19.0}"#).unwrap();
        let (fixed, outcome) = Config::load_with_outcome();
        assert_eq!(outcome, LoadOutcome::Parsed);
        assert!(!fixed.quarantined);
        fixed.save();
        assert!(std::fs::read_to_string(&path).unwrap().contains("19.0"));

        std::fs::remove_file(&path).ok();
        clear_quarantines(&path);
    }

    #[test]
    fn a_config_that_stays_broken_is_parked_once_not_once_per_read() {
        let _guard = lock_config_file();
        pin_config_dir();
        let path = Config::path().expect("pinned config dir");
        clear_quarantines(&path);
        std::fs::write(&path, "{ not json").unwrap();

        // Repeated launches can encounter the same broken file; a file left broken
        // is read dozens of times a session. Each read
        // used to leave another copy, filling the config directory and then
        // overwriting the oldest one.
        for _ in 0..12 {
            let _ = Config::load();
        }
        let parked: Vec<_> = quarantine_candidates(&path)
            .filter(|candidate| candidate.exists())
            .collect();
        assert_eq!(
            parked.len(),
            1,
            "one broken file, one copy — found {parked:?}"
        );

        // A *different* broken version is still worth keeping.
        std::fs::write(&path, "{ also not json").unwrap();
        let _ = Config::load();
        let parked: Vec<_> = quarantine_candidates(&path)
            .filter(|candidate| candidate.exists())
            .collect();
        assert_eq!(parked.len(), 2, "found {parked:?}");
        assert_eq!(
            std::fs::read_to_string(&parked[0]).unwrap(),
            "{ not json",
            "the first rescue copy is still the first one"
        );

        std::fs::remove_file(&path).ok();
        clear_quarantines(&path);
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_config_suppresses_writes_without_parking_a_copy() {
        use std::os::unix::fs::PermissionsExt as _;

        let _guard = lock_config_file();
        pin_config_dir();
        let path = Config::path().expect("pinned config dir");
        clear_quarantines(&path);
        std::fs::write(&path, r#"{"font_size": 21.0}"#).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_to_string(&path).is_ok() {
            std::fs::remove_file(&path).ok();
            return;
        }

        let (loaded, outcome) = Config::load_with_outcome();
        // Not `Quarantined`: nothing was parked, so the notification must not
        // point at a `app.json.corrupt` that was never written.
        assert_eq!(outcome, LoadOutcome::Unreadable);
        assert!(outcome.failed());
        assert!(
            loaded.quarantined,
            "what cannot be read must not be written"
        );
        assert!(
            quarantine_candidates(&path).all(|candidate| !candidate.exists()),
            "there was nothing readable to copy"
        );

        loaded.save();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            r#"{"font_size": 21.0}"#,
            "the file the app could not read is the file the user still has"
        );
        std::fs::remove_file(&path).ok();
    }

    fn clear_quarantines(path: &std::path::Path) {
        for candidate in quarantine_candidates(path) {
            std::fs::remove_file(candidate).ok();
        }
    }

    #[test]
    fn a_missing_config_file_is_absent_not_quarantined() {
        let _guard = lock_config_file();
        pin_config_dir();
        let path = Config::path().expect("pinned config dir");
        std::fs::remove_file(&path).ok();

        let (loaded, outcome) = Config::load_with_outcome();
        assert_eq!(outcome, LoadOutcome::Absent);
        // A first run saves its defaults without anyone calling that loss.
        assert!(!loaded.quarantined);
    }

    #[test]
    fn the_quarantined_flag_never_reaches_disk() {
        let cfg = Config {
            quarantined: true,
            ..Config::default()
        };
        let text = serde_json::to_string(&cfg).unwrap();
        assert!(!text.contains("quarantined"));
        // And a hand-written `"quarantined": true` in the file does not
        // suppress saves either — the flag belongs to the loader, not the file.
        let parsed: Config =
            serde_json::from_str(r#"{"quarantined": true, "font_size": 20.0}"#).unwrap();
        assert!(!parsed.quarantined);
        assert_eq!(parsed.font_size, 20.0);
    }

    #[test]
    fn strip_bom_only_removes_a_leading_marker() {
        assert_eq!(strip_bom("{}"), "{}");
        assert_eq!(strip_bom("\u{FEFF}{}"), "{}");
        assert_eq!(strip_bom("\u{FEFF}\u{FEFF}{}"), "\u{FEFF}{}");
        let inner = "{\"tab_title\":\"\u{FEFF}\"}";
        assert_eq!(strip_bom(inner), inner);
        assert_eq!(strip_bom(""), "");
    }

    #[test]
    fn config_path_resolves_under_the_pinned_dir() {
        pin_config_dir();
        let p = config_path("app.json").expect("config path resolves");
        assert!(p.ends_with("app.json"));
        assert_eq!(p.parent(), config_dir_path().as_deref());
    }

    #[test]
    fn prompt_cursor_style_defaults_to_following_cursor_style() {
        assert_eq!(
            Config::default().prompt_cursor_style,
            PromptCursorStyle::Follow
        );
        assert_eq!(PromptCursorStyle::Follow.shape(), None);

        let cfg: Config =
            serde_json::from_str(r#"{"cursor_style": "block", "prompt_cursor_style": "bar"}"#)
                .unwrap();
        assert_eq!(cfg.cursor_style, CursorStyle::Block);
        assert_eq!(cfg.prompt_cursor_style.shape(), Some(CursorStyle::Bar));

        // A value this build does not know falls back rather than failing the
        // whole config.
        let cfg: Config = serde_json::from_str(r#"{"prompt_cursor_style": "beam"}"#).unwrap();
        assert_eq!(cfg.prompt_cursor_style, PromptCursorStyle::Follow);
    }
}

#[cfg(test)]
fn is_real_user_config_dir(dir: Option<&std::path::Path>) -> bool {
    dir.is_some() && dir == default_config_dir().as_deref()
}

#[cfg(test)]
fn assert_scratch_config_dir(what: &str) {
    assert!(
        !is_real_user_config_dir(config_dir_path().as_deref()),
        "{what} in a test would touch the real user config dir ({}). \
         Call `crate::core::config::pin_test_config_dir()` \
         at the top of the test/harness first.",
        config_dir_path().unwrap_or_default().display(),
    );
}

#[cfg(test)]
pub(crate) fn pin_test_config_dir() {
    let dir = std::env::temp_dir().join(format!("tty7-covtest-{}", std::process::id()));
    std::fs::create_dir_all(&dir).ok();
    set_config_dir(dir);
}

pub fn gpui_font_features(features: &FontFeatures) -> gpui::FontFeatures {
    gpui::FontFeatures(std::sync::Arc::new(features.tag_value_list().to_vec()))
}

#[cfg(test)]
mod gpui_tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn the_real_config_dir_is_the_only_one_the_guard_rejects() {
        if let Some(real) = default_config_dir() {
            assert!(is_real_user_config_dir(Some(&real)));
            assert!(!is_real_user_config_dir(Some(&real.join("scratch"))));
        }
        assert!(!is_real_user_config_dir(Some(Path::new(
            "/tmp/tty7-scratch"
        ))));
        assert!(!is_real_user_config_dir(None));
    }

    #[test]
    fn pinning_lands_outside_the_real_config_dir() {
        pin_test_config_dir();
        assert!(!is_real_user_config_dir(config_dir_path().as_deref()));
    }

    #[test]
    fn font_features_match_gpui_byte_for_byte() {
        const JSON: &str = r#"{"calt":true,"liga":1,"ss01":0,"zero":false,"bad":1,"kern":null}"#;

        let ours: FontFeatures = serde_json::from_str(JSON).unwrap();
        let theirs: gpui::FontFeatures = serde_json::from_str(JSON).unwrap();

        assert_eq!(ours.tag_value_list(), theirs.tag_value_list());
        assert_eq!(ours.is_calt_enabled(), theirs.is_calt_enabled());
        assert_eq!(
            serde_json::to_string(&ours).unwrap(),
            serde_json::to_string(&theirs).unwrap()
        );
        assert_eq!(gpui_font_features(&ours), theirs);
    }
}
