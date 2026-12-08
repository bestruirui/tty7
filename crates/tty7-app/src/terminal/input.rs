use super::view::TerminalView;
use gpui::{App, Bounds, InputHandler, Pixels, UTF16Selection, Window};
use tty7_ghostty::*;

#[cfg(target_os = "macos")]
pub(super) fn defer_to_ime(ks: &gpui::Keystroke, report_all: bool) -> bool {
    if report_all {
        return false;
    }
    let m = &ks.modifiers;
    if m.control || m.platform || m.function || m.alt {
        return false;
    }
    ks.key_char
        .as_deref()
        .is_some_and(|ch| !ch.is_empty() && ch.chars().all(|c| c >= '\u{20}' && c != '\u{7f}'))
}

pub(super) fn modifiers(mods: &gpui::Modifiers) -> GhosttyMods {
    (if mods.shift { GHOSTTY_MODS_SHIFT } else { 0 }
        | if mods.alt { GHOSTTY_MODS_ALT } else { 0 }
        | if mods.control { GHOSTTY_MODS_CTRL } else { 0 }
        | if mods.platform { GHOSTTY_MODS_SUPER } else { 0 }) as GhosttyMods
}

pub(super) fn keystroke_to_bytes(
    ks: &gpui::Keystroke,
    terminal: &Terminal,
    option_as_alt: bool,
) -> Option<Vec<u8>> {
    if ks.modifiers.platform {
        return None;
    }
    let key = match ks.key.as_str() {
        "enter" => GHOSTTY_KEY_ENTER,
        "tab" => GHOSTTY_KEY_TAB,
        "escape" => GHOSTTY_KEY_ESCAPE,
        "backspace" => GHOSTTY_KEY_BACKSPACE,
        "delete" => GHOSTTY_KEY_DELETE,
        "insert" => GHOSTTY_KEY_INSERT,
        "left" => GHOSTTY_KEY_ARROW_LEFT,
        "right" => GHOSTTY_KEY_ARROW_RIGHT,
        "up" => GHOSTTY_KEY_ARROW_UP,
        "down" => GHOSTTY_KEY_ARROW_DOWN,
        "home" => GHOSTTY_KEY_HOME,
        "end" => GHOSTTY_KEY_END,
        "pageup" => GHOSTTY_KEY_PAGE_UP,
        "pagedown" => GHOSTTY_KEY_PAGE_DOWN,
        "space" => GHOSTTY_KEY_SPACE,
        "a" => GHOSTTY_KEY_A,
        "b" => GHOSTTY_KEY_B,
        "c" => GHOSTTY_KEY_C,
        "d" => GHOSTTY_KEY_D,
        "e" => GHOSTTY_KEY_E,
        "f" => GHOSTTY_KEY_F,
        "g" => GHOSTTY_KEY_G,
        "h" => GHOSTTY_KEY_H,
        "i" => GHOSTTY_KEY_I,
        "j" => GHOSTTY_KEY_J,
        "k" => GHOSTTY_KEY_K,
        "l" => GHOSTTY_KEY_L,
        "m" => GHOSTTY_KEY_M,
        "n" => GHOSTTY_KEY_N,
        "o" => GHOSTTY_KEY_O,
        "p" => GHOSTTY_KEY_P,
        "q" => GHOSTTY_KEY_Q,
        "r" => GHOSTTY_KEY_R,
        "s" => GHOSTTY_KEY_S,
        "t" => GHOSTTY_KEY_T,
        "u" => GHOSTTY_KEY_U,
        "v" => GHOSTTY_KEY_V,
        "w" => GHOSTTY_KEY_W,
        "x" => GHOSTTY_KEY_X,
        "y" => GHOSTTY_KEY_Y,
        "z" => GHOSTTY_KEY_Z,
        "0" => GHOSTTY_KEY_DIGIT_0,
        "1" => GHOSTTY_KEY_DIGIT_1,
        "2" => GHOSTTY_KEY_DIGIT_2,
        "3" => GHOSTTY_KEY_DIGIT_3,
        "4" => GHOSTTY_KEY_DIGIT_4,
        "5" => GHOSTTY_KEY_DIGIT_5,
        "6" => GHOSTTY_KEY_DIGIT_6,
        "7" => GHOSTTY_KEY_DIGIT_7,
        "8" => GHOSTTY_KEY_DIGIT_8,
        "9" => GHOSTTY_KEY_DIGIT_9,
        "f1" => GHOSTTY_KEY_F1,
        "f2" => GHOSTTY_KEY_F2,
        "f3" => GHOSTTY_KEY_F3,
        "f4" => GHOSTTY_KEY_F4,
        "f5" => GHOSTTY_KEY_F5,
        "f6" => GHOSTTY_KEY_F6,
        "f7" => GHOSTTY_KEY_F7,
        "f8" => GHOSTTY_KEY_F8,
        "f9" => GHOSTTY_KEY_F9,
        "f10" => GHOSTTY_KEY_F10,
        "f11" => GHOSTTY_KEY_F11,
        "f12" => GHOSTTY_KEY_F12,
        "f13" => GHOSTTY_KEY_F13,
        "f14" => GHOSTTY_KEY_F14,
        "f15" => GHOSTTY_KEY_F15,
        "f16" => GHOSTTY_KEY_F16,
        "f17" => GHOSTTY_KEY_F17,
        "f18" => GHOSTTY_KEY_F18,
        "f19" => GHOSTTY_KEY_F19,
        "f20" => GHOSTTY_KEY_F20,
        "f21" => GHOSTTY_KEY_F21,
        "f22" => GHOSTTY_KEY_F22,
        "f23" => GHOSTTY_KEY_F23,
        "f24" => GHOSTTY_KEY_F24,
        _ => GHOSTTY_KEY_UNIDENTIFIED,
    };
    let text = ks.key_char.as_deref().unwrap_or("");
    let mut event = KeyEvent::new(
        GHOSTTY_KEY_ACTION_PRESS,
        key,
        modifiers(&ks.modifiers),
        text,
    )
    .ok()?;
    let mut chars = ks.key.chars();
    if let (Some(ch), None) = (chars.next(), chars.next()) {
        event.set_unshifted_codepoint(ch).ok()?;
    }
    let mut encoder = KeyEncoder::new().ok()?;
    encoder.set_from_terminal(terminal).ok()?;
    let option_as_alt = if option_as_alt {
        GHOSTTY_OPTION_AS_ALT_TRUE
    } else {
        GHOSTTY_OPTION_AS_ALT_FALSE
    };
    unsafe {
        encoder
            .set_option(
                GHOSTTY_KEY_ENCODER_OPT_MACOS_OPTION_AS_ALT,
                (&option_as_alt as *const GhosttyOptionAsAlt).cast(),
            )
            .ok()?;
    }
    let mut bytes = Vec::new();
    encoder.encode(&event, &mut bytes).ok()?;
    (!bytes.is_empty()).then_some(bytes)
}

pub struct TerminalInputHandler {
    view: gpui::Entity<TerminalView>,
    cursor_bounds: Option<Bounds<Pixels>>,
}

impl TerminalInputHandler {
    pub fn new(view: gpui::Entity<TerminalView>, cursor_bounds: Option<Bounds<Pixels>>) -> Self {
        Self {
            view,
            cursor_bounds,
        }
    }
}

impl InputHandler for TerminalInputHandler {
    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: 0..0,
            reversed: false,
        })
    }

    fn marked_text_range(
        &mut self,
        _window: &mut Window,
        cx: &mut App,
    ) -> Option<std::ops::Range<usize>> {
        let marked = &self.view.read(cx).marked_text;
        if marked.is_empty() {
            None
        } else {
            Some(0..marked.encode_utf16().count())
        }
    }

    fn text_for_range(
        &mut self,
        _range_utf16: std::ops::Range<usize>,
        _adjusted: &mut Option<std::ops::Range<usize>>,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Option<String> {
        None
    }

    fn replace_text_in_range(
        &mut self,
        _replacement_range: Option<std::ops::Range<usize>>,
        text: &str,
        _window: &mut Window,
        cx: &mut App,
    ) {
        let text = text.to_string();
        self.view.update(cx, |view, cx| {
            view.clear_marked_text(cx);
            view.commit_text(&text, cx);
        });
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _range_utf16: Option<std::ops::Range<usize>>,
        new_text: &str,
        _new_selected_range: Option<std::ops::Range<usize>>,
        _window: &mut Window,
        cx: &mut App,
    ) {
        let new_text = new_text.to_string();
        self.view
            .update(cx, |view, cx| view.set_marked_text(new_text, cx));
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut App) {
        self.view.update(cx, |view, cx| view.clear_marked_text(cx));
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: std::ops::Range<usize>,
        _window: &mut Window,
        cx: &mut App,
    ) -> Option<Bounds<Pixels>> {
        let mut bounds = self.cursor_bounds?;
        let cell_width = self.view.read(cx).cell_width;
        bounds.origin.x += cell_width * range_utf16.start as f32;
        Some(bounds)
    }

    fn character_index_for_point(
        &mut self,
        _point: gpui::Point<Pixels>,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Option<usize> {
        None
    }

    fn apple_press_and_hold_enabled(&mut self) -> bool {
        false
    }

    fn prefers_ime_for_printable_keys(&mut self, window: &mut Window, cx: &mut App) -> bool {
        if self.view.read(cx).report_all_keys() {
            return false;
        }
        if window.has_pending_keystrokes() {
            return false;
        }
        !cfg!(target_os = "linux")
    }
}
