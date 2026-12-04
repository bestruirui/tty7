//! Tracks the DEC private modes a pane's output has switched on, so a
//! re-attaching client can be told about them instead of having to find them
//! in the replayed bytes.
//!
//! A pane's screen comes back on re-attach as raw bytes out of the replay ring,
//! and the ring is a *window*: it holds the last few megabytes and drops the
//! rest from the front. That is fine for text, which is only worth what is
//! still on screen, and wrong for modes, which a full-screen program sets
//! exactly once — `btop` sends `?1049h` and its mouse modes at startup and then
//! never again, so a day of refreshes pushes the only copy of them out of the
//! ring. The client that replays what is left ends up painting an alternate
//! screen onto its primary buffer with mouse reporting off, and its wheel falls
//! back to scrolling the scrollback of a screen that should not scroll (#774).
//!
//! The server tracks modes from output removed from the replay ring. Its
//! restore_bytes prefix rebuilds those modes before the retained output,
//! including the keyboard stacks belonging to each screen.
//!
//! Only modes that change how input is routed or which buffer is on screen are
//! tracked. Cursor visibility (`?25`) and autowrap (`?7`) are deliberately left
//! out: any frame of a running TUI paints them back within milliseconds, while
//! restoring them from a stale fold could leave a shell with an invisible
//! cursor, which is a worse failure than the one being fixed.

/// The modes worth restoring.
///
/// `47`, `1047` and `1049` are the alternate screen in its three spellings —
/// the mode the wheel consults before it decides the pane has a scrollback to
/// move at all, and the one that decides which buffer the replayed frames are
/// painted into. `1000`, `1002` and `1003` are the mouse reporting level and
/// `1005`, `1006`, `1015` and `1016` its encodings: a program that negotiated
/// SGR and comes back without it reads every wheel report as a click at a
/// wrong, truncated coordinate. `1007` is alternate scroll, which is what turns
/// the wheel into arrow keys inside a full-screen program, and `1` (DECCKM)
/// decides whether those arrows are `ESC O A` or `ESC [ A`. `1004` is focus
/// reporting, which the client stops sending without it, and `2004` bracketed
/// paste — without it a paste into a restored TUI arrives as plain keystrokes,
/// which is how a paste turns into commands. `2031` is colour scheme
/// notifications: a reattached window that lost it never tells the program the
/// theme flipped.
#[rustfmt::skip]
const TRACKED: &[u16] = &[
    1, 47, 1047, 1049, 1000, 1002, 1003, 1004, 1005, 1006, 1007, 1015, 1016, 2004,
    COLOR_SCHEME_UPDATES,
];

/// DEC mode 2031: report light/dark changes as `CSI ? 997 ; 1|2 n`.
pub const COLOR_SCHEME_UPDATES: u16 = 2031;

/// Bracketed paste: whether a paste may arrive framed as `ESC[200~ … ESC[201~`.
pub const BRACKETED_PASTE: u16 = 2004;

/// The alternate screen the client's emulator swaps on. It ignores `47` and
/// `1047`, so they leave the keyboard stacks where they are.
pub const ALT_SCREEN: u16 = 1049;

/// A CSI longer than this is not a mode set; keep the buffer bounded.
const MAX_PARAMS: usize = 64;

/// How deep a keyboard flags stack gets before its bottom entry is dropped —
/// the client emulator's own limit (`KEYBOARD_MODE_STACK_MAX_DEPTH` in
/// `alacritty_terminal`), so a deep run of pushes is cut where it is cut there.
const KEYBOARD_STACK_MAX_DEPTH: usize = 4096;

/// The flag bits the protocol defines; the emulator truncates the rest.
const KEYBOARD_FLAGS: u8 = 0b1_1111;

/// The kitty keyboard flags, kept the way the client's emulator keeps them.
///
/// A program asks for the protocol with `CSI > flags u`, which pushes onto a
/// stack, and gives it back with `CSI < n u`, which pops. Each screen has a
/// stack of its own, swapped with the screen on `?1049`. `CSI = flags ; how u`
/// changes only the flags in effect, not the stack, and every push, pop and
/// swap reloads the flags in effect from the top of the stack.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct KeyboardStacks {
    primary: Vec<u8>,
    alternate: Vec<u8>,
    on_alt: bool,
    active: u8,
}

impl KeyboardStacks {
    fn current(&mut self) -> &mut Vec<u8> {
        if self.on_alt {
            &mut self.alternate
        } else {
            &mut self.primary
        }
    }

    fn reload(&mut self) {
        self.active = self.current().last().copied().unwrap_or(0);
    }

    fn push(&mut self, flags: u8) {
        let stack = self.current();
        if stack.len() >= KEYBOARD_STACK_MAX_DEPTH {
            stack.remove(0);
        }
        stack.push(flags);
        self.reload();
    }

    fn pop(&mut self, n: u16) {
        let stack = self.current();
        stack.truncate(stack.len().saturating_sub(n as usize));
        self.reload();
    }

    fn set(&mut self, flags: u8, how: u16) {
        self.active = match how {
            2 => self.active | flags,
            3 => self.active & !flags,
            _ => flags,
        };
    }

    fn swap(&mut self) {
        self.on_alt = !self.on_alt;
        self.reload();
    }

    /// Both stacks emptied and no flags in effect, on whichever screen is up
    /// — what `Term::reset_keyboard_modes` leaves in the client's emulator.
    fn clear(&mut self) {
        *self = Self {
            on_alt: self.on_alt,
            ..Self::default()
        };
    }

    /// The bytes that rebuild these stacks on a fresh emulator, around `dec`
    /// (mode sets that may include the switch to the alternate screen).
    ///
    /// The primary stack is pushed first, while the emulator is still on the
    /// primary screen. The alternate one can only be pushed once `dec` has
    /// switched to it, which is what `alt_follows` says; without it the
    /// alternate stack is left out, since there is no way into the alternate
    /// screen that does not clear it.
    fn rebuild_around(&self, dec: Vec<u8>, alt_follows: bool) -> Vec<u8> {
        let mut out = Vec::new();
        push_flags(&mut out, &self.primary);
        if !self.on_alt {
            self.set_active(&mut out, &self.primary);
        }
        out.extend(dec);
        if alt_follows {
            push_flags(&mut out, &self.alternate);
            if self.on_alt {
                self.set_active(&mut out, &self.alternate);
            }
        }
        out
    }

    /// A `CSI =` set the stack does not record: only needed when the flags in
    /// effect are not the ones a push would leave.
    fn set_active(&self, out: &mut Vec<u8>, stack: &[u8]) {
        if self.active != stack.last().copied().unwrap_or(0) {
            out.extend_from_slice(format!("\x1b[={};1u", self.active).as_bytes());
        }
    }
}

fn push_flags(out: &mut Vec<u8>, stack: &[u8]) {
    for flags in stack {
        out.extend_from_slice(format!("\x1b[>{flags}u").as_bytes());
    }
}

/// The private modes currently on, in the order they were last switched on.
///
/// Order matters because the emulator treats some of these as levels rather
/// than as independent bits: setting `?1002` clears the other mouse-reporting
/// modes. Replaying them in the order the application set them therefore lands
/// on the same state the application asked for, whatever it asked for.
#[derive(Debug, Default, Clone)]
pub struct TerminalModes {
    on: Vec<u16>,
    state: State,
    params: Vec<u8>,
    /// Queries seen and not yet taken — see [`Self::take_queries`].
    queries: Vec<Query>,
    keyboard: KeyboardStacks,
}

/// A query whose answer the program waits on, which the tracker spots so
/// whoever owns the pane's input can answer it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Query {
    /// `CSI c` / `CSI 0 c`: primary device attributes.
    DeviceAttributes,
    /// `CSI ? 996 n`: is the colour scheme dark or light?
    ColorScheme,
}

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    #[default]
    Text,
    Esc,
    /// A CSI whose parameter bytes are being read. `marker` is the private
    /// marker it opened with, `0` for none: `?` makes it a DEC private mode
    /// rather than an ANSI one, and `>`, `<` and `=` before a `u` are the
    /// kitty keyboard push, pop and set.
    Csi {
        marker: u8,
    },
    Osc,
    OscEsc,
}

impl TerminalModes {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn key_flags(&self, local_conpty: bool) -> keyboard::KeyFlags {
        keyboard::KeyFlags {
            disambiguate: self.keyboard.active & 1 != 0,
            report_all_keys: self.keyboard.active & 8 != 0,
            report_text: self.keyboard.active & 16 != 0,
            app_cursor: self.is_on(1),
            local_conpty,
        }
    }

    /// Whether `mode` is on. Only ever true for a mode in [`TRACKED`].
    pub fn is_on(&self, mode: u16) -> bool {
        self.on.contains(&mode)
    }

    /// The queries fed since the last call, in the order they were asked.
    /// Every feeder must take them, or they pile up; answering is the
    /// caller's job.
    pub fn take_queries(&mut self) -> Vec<Query> {
        std::mem::take(&mut self.queries)
    }

    /// The bytes that put a freshly reset terminal back into these modes, or
    /// `None` when there is nothing to restore.
    pub fn restore_bytes(&self) -> Option<Vec<u8>> {
        let dec = Self::bytes_for(&self.on).unwrap_or_default();
        let bytes = self.keyboard.rebuild_around(dec, self.is_on(ALT_SCREEN));
        (!bytes.is_empty()).then_some(bytes)
    }

    fn bytes_for(modes: &[u16]) -> Option<Vec<u8>> {
        if modes.is_empty() {
            return None;
        }
        let mut out = Vec::with_capacity(modes.len() * 8);
        for mode in modes {
            out.extend_from_slice(b"\x1b[?");
            out.extend_from_slice(mode.to_string().as_bytes());
            out.push(b'h');
        }
        Some(out)
    }

    /// Folds one chunk of pty output into the tracked state. Sequences split
    /// across chunks are carried, so the caller may feed whatever sizes the pty
    /// hands it.
    pub fn feed(&mut self, bytes: &[u8]) {
        let mut i = 0;
        while i < bytes.len() {
            if self.state == State::Text {
                let Some(off) = memchr::memchr(0x1b, &bytes[i..]) else {
                    return;
                };
                self.state = State::Esc;
                i += off + 1;
                continue;
            }
            let b = bytes[i];
            match self.state {
                State::Text => unreachable!(),
                State::Esc => match b {
                    b'[' => {
                        self.params.clear();
                        self.state = State::Csi { marker: 0 };
                    }
                    b']' => {
                        self.params.clear();
                        self.state = State::Osc;
                    }
                    // RIS. Everything this tracker knows goes back to default,
                    // exactly as it does in the client's emulator.
                    b'c' => {
                        self.on.clear();
                        self.keyboard = KeyboardStacks::default();
                        self.state = State::Text;
                    }
                    0x1b => {}
                    _ => self.state = State::Text,
                },
                State::Csi { marker } => match b {
                    b'?' | b'>' | b'<' | b'=' if marker == 0 && self.params.is_empty() => {
                        self.state = State::Csi { marker: b }
                    }
                    b'0'..=b'9' | b';' | b':' => {
                        self.params.push(b);
                        if self.params.len() > MAX_PARAMS {
                            self.state = State::Text;
                        }
                    }
                    b'h' | b'l' => {
                        if marker == b'?' {
                            self.apply(b == b'h');
                        }
                        self.state = State::Text;
                    }
                    b'u' => {
                        self.keyboard_op(marker);
                        self.state = State::Text;
                    }
                    b'n' => {
                        if marker == b'?' && self.params == b"996" {
                            self.queries.push(Query::ColorScheme);
                        }
                        self.state = State::Text;
                    }
                    b'c' => {
                        if marker == 0 && matches!(self.params.as_slice(), b"" | b"0") {
                            self.queries.push(Query::DeviceAttributes);
                        }
                        self.state = State::Text;
                    }
                    // Any other final byte — or an intermediate such as the `$`
                    // of a DECRQM query — ends a sequence that is not a mode
                    // set. Intermediates are lumped in with finals on purpose:
                    // `?…$p` is a *request*, and answering it is the emulator's
                    // job, not ours.
                    _ => self.state = State::Text,
                },
                State::Osc => match b {
                    0x07 => self.osc_end(),
                    0x1b => self.state = State::OscEsc,
                    _ if self.params.len() < 5 => self.params.push(b),
                    _ => {}
                },
                State::OscEsc => match b {
                    b'\\' => self.osc_end(),
                    0x1b => {}
                    _ => self.state = State::Osc,
                },
            }
            i += 1;
        }
    }

    /// A shell prompt mark (OSC 133 `A`, `B` or `D`) means the shell owns the
    /// terminal again, so whatever program switched 2031 on is gone — possibly
    /// killed before it could send `?2031l`. A report after that would be
    /// typed into the shell's command line.
    ///
    /// The same goes for the kitty keyboard stacks, on both screens: the
    /// client clears them at the prompt (`Term::reset_keyboard_modes`), so a
    /// replay prelude built from flags a dead program pushed before the mark
    /// would hand them straight back to the next program (#1155).
    fn osc_end(&mut self) {
        if matches!(self.params.as_slice(), b"133;A" | b"133;B" | b"133;D") {
            self.on.retain(|m| *m != COLOR_SCHEME_UPDATES);
            self.keyboard.clear();
        }
        self.params.clear();
        self.state = State::Text;
    }

    fn apply(&mut self, on: bool) {
        for param in self.params.split(|b| *b == b';') {
            let Ok(text) = std::str::from_utf8(param) else {
                continue;
            };
            let Ok(mode) = text.parse::<u16>() else {
                continue;
            };
            if !TRACKED.contains(&mode) {
                continue;
            }
            // The emulator swaps screens only when the mode actually changes,
            // and the keyboard stacks go with the screen.
            if mode == ALT_SCREEN && self.is_on(mode) != on {
                self.keyboard.swap();
            }
            // Removed either way: switching a mode on again moves it to the
            // back, so the replay repeats the application's own order.
            self.on.retain(|m| *m != mode);
            if on {
                self.on.push(mode);
            }
        }
        self.params.clear();
    }

    /// A `CSI … u` with the given private marker. Parameters are read as the
    /// emulator reads them: the first sub-parameter of each, saturating, with
    /// `0` standing for the default.
    fn keyboard_op(&mut self, marker: u8) {
        let mut params = self.params.split(|b| *b == b';').map(|param| {
            param
                .iter()
                .take_while(|b| b.is_ascii_digit())
                .fold(0u16, |n, b| {
                    n.saturating_mul(10).saturating_add(u16::from(b - b'0'))
                })
        });
        let mut next_or = |default: u16| params.next().filter(|n| *n != 0).unwrap_or(default);
        let flags = |n: u16| (n as u8) & KEYBOARD_FLAGS;
        match marker {
            b'>' => self.keyboard.push(flags(next_or(0))),
            b'<' => self.keyboard.pop(next_or(1)),
            b'=' => {
                let mode = flags(next_or(0));
                self.keyboard.set(mode, next_or(1));
            }
            _ => {}
        }
        self.params.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracks_the_alternate_screen_and_mouse_modes_a_full_screen_tool_sets() {
        let mut modes = TerminalModes::new();
        modes.feed(b"\x1b[?1049h\x1b[?1002h\x1b[?1006h");
        assert_eq!(&modes.on, &[1049, 1002, 1006]);
        assert_eq!(
            modes.restore_bytes().unwrap(),
            b"\x1b[?1049h\x1b[?1002h\x1b[?1006h".to_vec()
        );
    }

    #[test]
    fn a_mode_switched_off_is_forgotten() {
        let mut modes = TerminalModes::new();
        modes.feed(b"\x1b[?1049h\x1b[?1006h");
        modes.feed(b"\x1b[?1049l");
        assert_eq!(&modes.on, &[1006]);

        modes.feed(b"\x1b[?1006l");
        assert!(modes.on.is_empty());
        assert!(modes.restore_bytes().is_none());
    }

    #[test]
    fn one_csi_may_carry_several_modes() {
        let mut modes = TerminalModes::new();
        modes.feed(b"\x1b[?1000;1002;1006h");
        assert_eq!(&modes.on, &[1000, 1002, 1006]);
        modes.feed(b"\x1b[?1000;1002l");
        assert_eq!(&modes.on, &[1006]);
    }

    #[test]
    fn re_setting_a_mode_moves_it_behind_the_ones_set_since() {
        let mut modes = TerminalModes::new();
        // The emulator treats the reporting modes as a level, so the last one
        // set is the one that wins — the replay has to end on it too.
        modes.feed(b"\x1b[?1002h\x1b[?1003h\x1b[?1002h");
        assert_eq!(&modes.on, &[1003, 1002]);
    }

    #[test]
    fn a_sequence_split_across_chunks_is_still_seen() {
        let mut modes = TerminalModes::new();
        modes.feed(b"\x1b[?10");
        modes.feed(b"49");
        modes.feed(b"h");
        assert_eq!(&modes.on, &[1049]);
    }

    #[test]
    fn untracked_modes_and_ansi_mode_sets_are_ignored() {
        let mut modes = TerminalModes::new();
        // `?25` (cursor) and `?2026` (synchronised update) are not restored,
        // and `[4h` is ANSI insert mode, not a private one.
        modes.feed(b"\x1b[?25l\x1b[?2026h\x1b[4h\x1b[?1049h");
        assert_eq!(&modes.on, &[1049]);
    }

    #[test]
    fn a_mode_query_is_not_a_mode_set() {
        let mut modes = TerminalModes::new();
        modes.feed(b"\x1b[?1049$p");
        assert!(modes.on.is_empty());
    }

    #[test]
    fn an_osc_payload_that_looks_like_a_mode_set_is_not_one() {
        let mut modes = TerminalModes::new();
        modes.feed(b"\x1b]0;\x1b[?1049h\x07\x1b[?1002h");
        assert_eq!(&modes.on, &[1002]);
    }

    #[test]
    fn a_full_reset_clears_everything() {
        let mut modes = TerminalModes::new();
        modes.feed(b"\x1b[?1049h\x1b[?1006h");
        modes.feed(b"\x1bc");
        assert!(modes.on.is_empty());
    }

    fn keyboard(bytes: &[u8]) -> KeyboardStacks {
        let mut modes = TerminalModes::new();
        modes.feed(bytes);
        modes.keyboard
    }

    #[test]
    fn kitty_keyboard_pushes_and_pops_a_stack() {
        let k = keyboard(b"\x1b[>1u\x1b[>7u");
        assert_eq!((k.primary.as_slice(), k.active), (&[1, 7][..], 7));
        // A bare pop is one; a pop of zero is the default too.
        let k = keyboard(b"\x1b[>1u\x1b[>7u\x1b[<u");
        assert_eq!((k.primary.as_slice(), k.active), (&[1][..], 1));
        let k = keyboard(b"\x1b[>1u\x1b[>7u\x1b[<0u");
        assert_eq!(k.primary, [1]);
        let k = keyboard(b"\x1b[>1u\x1b[<5u");
        assert_eq!((k.primary.as_slice(), k.active), (&[][..], 0));
    }

    #[test]
    fn a_kitty_keyboard_set_changes_the_flags_in_effect_not_the_stack() {
        let k = keyboard(b"\x1b[>1u\x1b[=8;2u");
        assert_eq!((k.primary.as_slice(), k.active), (&[1][..], 9));
        let k = keyboard(b"\x1b[>3u\x1b[=1;3u");
        assert_eq!(k.active, 2);
        let k = keyboard(b"\x1b[>3u\x1b[=4u");
        assert_eq!(k.active, 4);
        // A pop reloads from the stack, dropping the set.
        let k = keyboard(b"\x1b[>1u\x1b[>1u\x1b[=0;1u\x1b[<u");
        assert_eq!(k.active, 1);
    }

    #[test]
    fn each_screen_keeps_its_own_kitty_keyboard_stack() {
        let k = keyboard(b"\x1b[>1u\x1b[?1049h\x1b[>7u");
        assert_eq!(
            (k.primary.as_slice(), k.alternate.as_slice(), k.active),
            (&[1][..], &[7][..], 7)
        );
        let k = keyboard(b"\x1b[>1u\x1b[?1049h\x1b[>7u\x1b[?1049l");
        assert_eq!(k.active, 1);
        // Re-entering a screen already on is no swap; `47` is none at all.
        let k = keyboard(b"\x1b[?1049h\x1b[>7u\x1b[?1049h\x1b[?47l");
        assert!(k.on_alt && k.active == 7);
    }

    #[test]
    fn other_csi_u_and_a_reset_leave_the_kitty_keyboard_stack_empty() {
        // Restore cursor, a flags query, and flag bits the protocol lacks.
        let k = keyboard(b"\x1b[u\x1b[?u\x1b[>224u");
        assert_eq!(k.primary, [0]);
        assert_eq!(keyboard(b"\x1b[>1u\x1bc"), KeyboardStacks::default());
    }

    #[test]
    fn a_kitty_keyboard_stack_is_capped_like_the_emulators() {
        let mut bytes = b"\x1b[>2u".to_vec();
        bytes.extend(b"\x1b[>1u".repeat(KEYBOARD_STACK_MAX_DEPTH));
        let k = keyboard(&bytes);
        assert_eq!(k.primary.len(), KEYBOARD_STACK_MAX_DEPTH);
        assert!(k.primary.iter().all(|f| *f == 1), "the bottom one went");
    }

    /// The primary stack is pushed before the alternate screen is entered, and
    /// the alternate one after; a set rides on the screen it was made on.
    #[test]
    fn restore_bytes_rebuild_each_kitty_keyboard_stack_on_its_own_screen() {
        let mut modes = TerminalModes::new();
        modes.feed(b"\x1b[>1u\x1b[?1049h\x1b[>7u\x1b[=3u");
        assert_eq!(
            modes.restore_bytes().unwrap(),
            b"\x1b[>1u\x1b[?1049h\x1b[>7u\x1b[=3;1u".to_vec()
        );
        let mut modes = TerminalModes::new();
        modes.feed(b"\x1b[>1u");
        assert_eq!(modes.restore_bytes().unwrap(), b"\x1b[>1u".to_vec());
    }

    /// #1155: a prompt mark forgets what the program before it pushed, on
    /// both screens, but not what is pushed after it.
    #[test]
    fn a_shell_prompt_clears_both_kitty_keyboard_stacks() {
        for mark in [
            &b"\x1b]133;A\x07"[..],
            b"\x1b]133;B\x1b\\",
            b"\x1b]133;D;0\x07",
        ] {
            let mut bytes = b"\x1b[>1u\x1b[?1049h\x1b[>7u".to_vec();
            bytes.extend_from_slice(mark);
            let k = keyboard(&bytes);
            assert_eq!(
                k,
                KeyboardStacks {
                    on_alt: true,
                    ..KeyboardStacks::default()
                },
                "the screen stays where it was; only the flags go"
            );
            bytes.extend_from_slice(b"\x1b[>1u");
            let k = keyboard(&bytes);
            assert_eq!((k.alternate.as_slice(), k.active), (&[1][..], 1));
        }
        assert_eq!(keyboard(b"\x1b[>1u\x1b]133;C\x07").active, 1);

        // A replay prelude cut past the mark has nothing left to restore.
        let mut head = TerminalModes::new();
        head.feed(b"\x1b[>7u\x1b]133;A\x07");
        assert!(head.restore_bytes().is_none());
    }

    #[test]
    fn bracketed_paste_reads_as_the_shell_last_left_it() {
        // zle switches it on to read a line and off again before running it,
        // so the answer has to follow both edges rather than latch the first.
        let mut modes = TerminalModes::new();
        assert!(!modes.is_on(BRACKETED_PASTE));
        modes.feed(b"\x1b[?2004h");
        assert!(modes.is_on(BRACKETED_PASTE));
        modes.feed(b"\x1b[?2004l");
        assert!(!modes.is_on(BRACKETED_PASTE));
    }

    #[test]
    fn spots_primary_device_attribute_queries() {
        let mut modes = TerminalModes::new();
        modes.feed(b"\x1b]11;?\x07\x1b[");
        modes.feed(b"c\x1b[0c\x1b[>c\x1b[=c\x1b[?6c");
        assert_eq!(
            modes.take_queries(),
            [Query::DeviceAttributes; 2],
            "a split DA1 counts, DA2, DA3 and a DA1 reply do not"
        );
        assert!(modes.take_queries().is_empty());
    }

    #[test]
    fn follows_colour_scheme_updates_and_spots_its_queries() {
        let mut modes = TerminalModes::new();
        modes.feed(b"\x1b[?2031h\x1b[?99");
        assert!(modes.is_on(COLOR_SCHEME_UPDATES));
        modes.feed(b"6n\x1b[?996n\x1b[996n\x1b[?997;1n");
        assert_eq!(
            modes.take_queries(),
            [Query::ColorScheme; 2],
            "a split query counts, a non-private one does not"
        );
        assert!(modes.take_queries().is_empty());
        modes.feed(b"\x1b[?2031l");
        assert!(!modes.is_on(COLOR_SCHEME_UPDATES));
    }

    #[test]
    fn a_shell_prompt_ends_colour_scheme_updates() {
        for mark in [
            &b"\x1b]133;A\x07"[..],
            b"\x1b]133;B\x1b\\",
            b"\x1b]133;D;0\x07",
        ] {
            let mut modes = TerminalModes::new();
            modes.feed(b"\x1b[?2031h\x1b[?2004h\x1b]133;C\x07");
            assert!(
                modes.is_on(COLOR_SCHEME_UPDATES),
                "a command start keeps it"
            );
            modes.feed(mark);
            assert!(!modes.is_on(COLOR_SCHEME_UPDATES));
            assert!(
                modes.is_on(BRACKETED_PASTE),
                "only 2031 is the prompt's to clear"
            );
        }
        let mut modes = TerminalModes::new();
        modes.feed(b"\x1b[?2031h\x1b]0;133;A\x07\x1b]1337;A\x07");
        assert!(
            modes.is_on(COLOR_SCHEME_UPDATES),
            "other OSCs leave it alone"
        );
    }
}

pub mod keyboard {
    #[derive(Default, PartialEq, Eq, serde::Deserialize)]
    #[serde(default)]
    pub struct Modifiers {
        pub shift: bool,
        pub alt: bool,
        pub control: bool,
        pub platform: bool,
        pub function: bool,
    }

    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct Keystroke {
        pub key: String,
        pub key_char: Option<String>,
        #[serde(default)]
        pub modifiers: Modifiers,
    }

    /// Everything about the terminal's current state that changes how a keystroke
    /// is encoded: keyboard modes and the PTY that receives the bytes.
    #[derive(Clone, Copy, Default)]
    pub struct KeyFlags {
        pub disambiguate: bool,
        pub report_all_keys: bool,
        pub report_text: bool,
        /// DECCKM. ncurses apps turn this on via `smkx` and then only recognise the
        /// SS3 form of the arrow keys, because that is what `kcuu1` & co. spell.
        pub app_cursor: bool,
        pub local_conpty: bool,
    }

    impl KeyFlags {
        pub fn kitty_active(self) -> bool {
            self.disambiguate || self.report_all_keys
        }

        pub fn escape_bytes(self) -> &'static [u8] {
            if self.local_conpty {
                b"\x1b[27;1;27;1;0;1_\x1b[27;1;27;0;0;1_"
            } else if self.kitty_active() {
                b"\x1b[27u"
            } else {
                b"\x1b"
            }
        }

        pub fn legacy_newline_bytes(self) -> &'static [u8] {
            if self.local_conpty {
                // ConPTY decodes bare LF as Ctrl+Enter. Explicit Ctrl+J events
                // preserve the key for native readers and still produce LF for
                // VT readers such as ssh and WSL.
                b"\x1b[74;36;10;1;8;1_\x1b[74;36;10;0;8;1_"
            } else {
                b"\n"
            }
        }
    }

    pub fn keystroke_to_bytes(ks: &Keystroke, flags: KeyFlags) -> Option<Vec<u8>> {
        if ks.key == "tab" && !ks.modifiers.control && !ks.modifiers.alt && !ks.modifiers.platform {
            return Some(tab_bytes(ks.modifiers.shift, flags));
        }
        if ks.key == "escape" && ks.modifiers == Modifiers::default() {
            return Some(flags.escape_bytes().to_vec());
        }
        if flags.kitty_active() && !ks.modifiers.platform {
            if let Some(bytes) = encode_kitty(ks, flags) {
                return Some(bytes);
            }
        }
        legacy_keystroke_to_bytes(ks, flags)
    }

    pub fn tab_bytes(shift: bool, flags: KeyFlags) -> Vec<u8> {
        if flags.kitty_active() && (shift || flags.report_all_keys) {
            if shift {
                b"\x1b[9;2u".to_vec()
            } else {
                b"\x1b[9u".to_vec()
            }
        } else if shift {
            b"\x1b[Z".to_vec()
        } else {
            b"\t".to_vec()
        }
    }

    /// xterm's modifier parameter: 1 plus a bitmask of shift/alt/control. The
    /// platform (cmd) modifier has no xterm encoding and is deliberately left out.
    fn xterm_mods(m: &Modifiers) -> u32 {
        1 + u32::from(m.shift) + 2 * u32::from(m.alt) + 4 * u32::from(m.control)
    }

    fn encode_kitty(ks: &Keystroke, kitty: KeyFlags) -> Option<Vec<u8>> {
        let m = &ks.modifiers;
        let mods = xterm_mods(m);

        if ks.key.as_str() == "escape" {
            return Some(csi_u(27, mods, None));
        }

        let legacy_ctrl_code = match ks.key.as_str() {
            "enter" => Some(13u32),
            "tab" => Some(9),
            "backspace" => Some(127),
            _ => None,
        };
        if let Some(code) = legacy_ctrl_code {
            if mods == 1 && !kitty.report_all_keys {
                return None;
            }
            return Some(csi_u(code, mods, None));
        }

        // F3 is the one function key the kitty protocol does not share with
        // terminfo. Its first version allowed both `CSI R` and `CSI 13~`, then
        // dropped the letter form outright: `CSI 1;2R` is also a Cursor Position
        // Report for row 1, column 2, so a client that negotiated the protocol
        // cannot tell Shift+F3 from an answer to its own DSR. The table gives F3
        // as `CSI 13~` alone -- the VT220 `kf3` -- so that is what an app that
        // asked for the protocol is told, while the legacy path below keeps the
        // `\EOR` our `$TERM` spells.
        if ks.key.as_str() == "f3" {
            let s = if mods == 1 {
                "\x1b[13~".to_string()
            } else {
                format!("\x1b[13;{mods}~")
            };
            return Some(s.into_bytes());
        }

        if let Some(seq) = functional_key(ks.key.as_str(), mods, kitty.app_cursor) {
            return Some(seq);
        }

        if let Some(code) = kitty_function_key(ks.key.as_str()) {
            return Some(csi_u(code, mods, None));
        }

        let modified = m.control || m.alt;
        if modified || kitty.report_all_keys {
            if let Some(code) = text_key_code(ks) {
                let text = kitty.report_text.then(|| associated_text(ks)).flatten();
                return Some(csi_u(code, mods, text.as_deref()));
            }
        }

        None
    }

    fn csi_u(code: u32, mods: u32, text: Option<&[u32]>) -> Vec<u8> {
        let mut s = format!("\x1b[{code}");
        match text {
            Some(cps) => {
                let joined = cps.iter().map(u32::to_string).collect::<Vec<_>>().join(":");
                s.push_str(&format!(";{mods};{joined}"));
            }
            None if mods != 1 => s.push_str(&format!(";{mods}")),
            None => {}
        }
        s.push('u');
        s.into_bytes()
    }

    /// The cursor, editing and function keys, encoded the way `xterm-256color`'s terminfo
    /// says they are — which is what we advertise in `$TERM`, and what ncurses
    /// matches against byte for byte.
    ///
    /// Unmodified, the letter keys follow DECCKM: `CSI A` normally, `SS3 A` once
    /// the app has turned on application cursor keys (`smkx`). Modified, they are
    /// always the `CSI 1;<mods>A` form — xterm ignores DECCKM there, and so does
    /// terminfo (`kUP3=\E[1;3A` and friends).
    fn functional_key(key: &str, mods: u32, app_cursor: bool) -> Option<Vec<u8>> {
        let letter = match key {
            "up" => Some('A'),
            "down" => Some('B'),
            "right" => Some('C'),
            "left" => Some('D'),
            "home" => Some('H'),
            "end" => Some('F'),
            _ => None,
        };
        if let Some(l) = letter {
            let s = match (mods, app_cursor) {
                (1, false) => format!("\x1b[{l}"),
                (1, true) => format!("\x1bO{l}"),
                _ => format!("\x1b[1;{mods}{l}"),
            };
            return Some(s.into_bytes());
        }
        if let Some(form) = function_key(key) {
            let s = match form {
                // `kf1=\EOP` .. `kf4=\EOS`, and modified the `CSI 1;<mods>` form
                // the cursor keys use — terminfo spells Shift+F1 `kf13=\E[1;2P`.
                // DECCKM has no say here: unlike `kcuu1`, `kf1` is SS3 under both
                // `smkx` and `rmkx`.
                FunctionKey::Ss3(l) if mods == 1 => format!("\x1bO{l}"),
                FunctionKey::Ss3(l) => format!("\x1b[1;{mods}{l}"),
                FunctionKey::Tilde(n) if mods == 1 => format!("\x1b[{n}~"),
                FunctionKey::Tilde(n) => format!("\x1b[{n};{mods}~"),
            };
            return Some(s.into_bytes());
        }
        let num = match key {
            "insert" => Some(2u32),
            "delete" => Some(3),
            "pageup" => Some(5),
            "pagedown" => Some(6),
            _ => None,
        };
        if let Some(n) = num {
            let s = if mods != 1 {
                format!("\x1b[{n};{mods}~")
            } else {
                format!("\x1b[{n}~")
            };
            return Some(s.into_bytes());
        }
        None
    }

    /// The two shapes `xterm-256color` gives a function key.
    enum FunctionKey {
        /// `SS3 <letter>` unmodified, `CSI 1;<mods> <letter>` with a modifier.
        Ss3(char),
        /// `CSI <n> ~`, or `CSI <n>;<mods> ~` with a modifier.
        Tilde(u32),
    }

    /// `f1`..`f12` — the name clients use for these keys on all three platforms, and
    /// the range `xterm-256color` gives a key of its own.
    ///
    /// The numbering is the PC-style table xterm has used since patch #94 and the
    /// one `kf5`..`kf12` spell: it starts at 15 and skips both 16 and 22, because
    /// those two were DEC's "do" and "help" on the VT220 keypad. Guessing a
    /// contiguous run here is the classic way to make F6 arrive as F5.
    ///
    /// This deliberately stops at F12. In the entry we advertise, `kf13` onwards
    /// are not further keys — they are the *modified* forms of F1..F8 (`kf13` is
    /// `\E[1;2P`, Shift+F1), which the `mods` parameter above already produces.
    /// A physical F13 therefore has no encoding of its own under this `$TERM`;
    /// sending the VT220 `\E[25~` for it would hand ncurses a sequence its own
    /// table reads back as Shift+F1, which is worse than sending nothing.
    /// `kitty_function_key` picks them up for the one protocol that *can* name
    /// them without that clash.
    fn function_key(key: &str) -> Option<FunctionKey> {
        Some(match key {
            "f1" => FunctionKey::Ss3('P'),
            "f2" => FunctionKey::Ss3('Q'),
            "f3" => FunctionKey::Ss3('R'),
            "f4" => FunctionKey::Ss3('S'),
            "f5" => FunctionKey::Tilde(15),
            "f6" => FunctionKey::Tilde(17),
            "f7" => FunctionKey::Tilde(18),
            "f8" => FunctionKey::Tilde(19),
            "f9" => FunctionKey::Tilde(20),
            "f10" => FunctionKey::Tilde(21),
            "f11" => FunctionKey::Tilde(23),
            "f12" => FunctionKey::Tilde(24),
            _ => return None,
        })
    }

    /// `f13`..`f24`, encodable only once the kitty protocol is negotiated. Kitty
    /// gives them codepoints of its own in the private use area — `CSI 57376 u` is
    /// F13, up to `CSI 57387 u` for F24 — so the ambiguity that stops
    /// `function_key` at F12 does not arise: nothing else in that protocol spells
    /// 57376. An app that never asked for the protocol still gets nothing, because
    /// there is nothing in `xterm-256color` to send it.
    fn kitty_function_key(key: &str) -> Option<u32> {
        let n: u32 = key.strip_prefix('f')?.parse().ok()?;
        (13..=24).contains(&n).then(|| 57376 + (n - 13))
    }

    fn text_key_code(ks: &Keystroke) -> Option<u32> {
        match ks.key.as_str() {
            "space" => Some(0x20),
            key => {
                let mut chars = key.chars();
                let c = chars.next()?;
                if chars.next().is_some() {
                    return None;
                }
                Some(c.to_ascii_lowercase() as u32)
            }
        }
    }

    fn associated_text(ks: &Keystroke) -> Option<Vec<u32>> {
        let ch = ks.key_char.as_deref()?;
        let cps: Vec<u32> = ch
            .chars()
            .map(|c| c as u32)
            .filter(|&c| c >= 0x20 && !(0x7f..=0x9f).contains(&c))
            .collect();
        (!cps.is_empty()).then_some(cps)
    }

    /// The C0 control byte a `Ctrl+<key>` chord stands for, or `None` when the
    /// chord is not a control code at all.
    ///
    /// The letters fold onto `0x01..=0x1A` — `Ctrl+A` is 1, `Ctrl+Z` is 26 — which
    /// is the whole alphabet in one line instead of twenty-six. The rest is the
    /// VT-220 table (chapter 3.2.5): the digits 2..8, and beside each the
    /// punctuation that shares its key, because `Ctrl+^` is typed as Ctrl+Shift+6
    /// and every platform hands that over as `^` with the Shift already spent.
    ///
    /// `Ctrl+/` is not in that table. xterm and every terminal since encode it as
    /// US and editors bind against it — vim's `<C-/>` — but unlike `Ctrl+[` and
    /// its neighbours no keyboard layer folds it into a control byte for us, so it
    /// has to be spelled out here. `Ctrl+-` is deliberately absent: off macOS that
    /// is Decrease Font Size, and the chord this table owes readline's undo is
    /// `Ctrl+_`, which arrives as `_`.
    fn ctrl_c0(key: &str) -> Option<u8> {
        if let [b] = key.as_bytes()
            && b.is_ascii_alphabetic()
        {
            return Some(b.to_ascii_uppercase() & 0x1f);
        }
        Some(match key {
            "space" | "2" | "@" => 0x00,
            "3" | "[" => 0x1b,
            "4" | "\\" => 0x1c,
            "5" | "]" => 0x1d,
            "6" | "^" => 0x1e,
            "7" | "_" | "/" => 0x1f,
            "8" | "?" => 0x7f,
            _ => return None,
        })
    }

    fn legacy_keystroke_to_bytes(ks: &Keystroke, flags: KeyFlags) -> Option<Vec<u8>> {
        let m = &ks.modifiers;
        let key = ks.key.as_str();

        if m.control && !m.platform {
            if let Some(b) = ctrl_c0(key) {
                if b == b'\n' && !m.alt && !m.shift {
                    return Some(flags.legacy_newline_bytes().to_vec());
                }
                if m.alt {
                    return Some(vec![0x1b, b]);
                }
                return Some(vec![b]);
            }
        }

        if let Some(seq) = functional_key(key, xterm_mods(m), flags.app_cursor) {
            return Some(seq);
        }

        let seq: Option<&[u8]> = match key {
            "enter" if m.shift && !m.control && !m.alt && !m.platform => {
                Some(flags.legacy_newline_bytes())
            }
            "enter" => Some(b"\r"),
            "tab" => Some(b"\t"),
            "backspace" => Some(b"\x7f"),
            "escape" => Some(b"\x1b"),
            _ => None,
        };
        if let Some(seq) = seq {
            if m.alt {
                let mut v = vec![0x1b];
                v.extend_from_slice(seq);
                return Some(v);
            }
            return Some(seq.to_vec());
        }

        if m.platform {
            return None;
        }
        if let Some(ch) = &ks.key_char {
            if !ch.is_empty() {
                let mut v = Vec::new();
                if m.alt {
                    v.push(0x1b);
                }
                v.extend_from_slice(ch.as_bytes());
                return Some(v);
            }
        }
        None
    }
}

pub mod paste {
    /// Opens a bracketed paste (DEC mode 2004).
    pub const START: &[u8] = b"\x1b[200~";
    /// Closes one.
    pub const END: &[u8] = b"\x1b[201~";

    /// `payload` inside paste brackets, with every ESC taken out.
    ///
    /// The stripping is the point, not a cleanup: a payload that carries its own
    /// `ESC[201~` would otherwise end the paste early, and whatever follows it
    /// would reach the shell as typed input — which is how pasted text turns into
    /// commands. No escape sequence survives the strip, so none can close the
    /// bracket from inside.
    pub fn bracket(payload: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(START.len() + payload.len() + END.len());
        bytes.extend_from_slice(START);
        bytes.extend(payload.iter().copied().filter(|&b| b != 0x1b));
        bytes.extend_from_slice(END);
        bytes
    }

    /// The bytes a paste of `text` sends, for a pane that has (`bracketed`) or has
    /// not switched bracketed paste on.
    ///
    /// CRLF folds to one line break either way, so a Windows clipboard pastes like
    /// any other. Framed, the breaks stay `\n` and the shell inserts them as text.
    /// Unframed there is no way to say "text" to a pty, so each break goes as the
    /// `\r` a keyboard's Enter sends — the lines run one at a time, which is what
    /// pasting into a terminal without the mode has always meant.
    pub fn paste_bytes(text: &[u8], bracketed: bool) -> Vec<u8> {
        let mut folded = Vec::with_capacity(text.len());
        let mut i = 0;
        while i < text.len() {
            if text[i] == b'\r' && text.get(i + 1) == Some(&b'\n') {
                folded.push(b'\n');
                i += 2;
            } else {
                folded.push(text[i]);
                i += 1;
            }
        }
        if bracketed {
            bracket(&folded)
        } else {
            for b in &mut folded {
                if *b == b'\n' {
                    *b = b'\r';
                }
            }
            folded
        }
    }
}
