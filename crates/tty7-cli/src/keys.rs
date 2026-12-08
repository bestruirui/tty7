//! Key names for `tty7 send --key`.
//!
//! `send` types text, and text is enough right up until the pane is showing
//! something that text cannot answer: a permission prompt whose options are
//! chosen with the arrow keys, a TUI to be dismissed with Escape, a build to be
//! interrupted with Ctrl-C. Those are keystrokes, not characters — the caller
//! would otherwise have to know that Ctrl-C is byte 0x03 and that Up is
//! `ESC [ A`, and write them into a shell string without a typo.
//!
//! The vocabulary is deliberately the orchestration subset rather than every
//! key a terminal can encode: the modifier-plus-function-key combinations live
//! in a much larger table (and a mode-dependent one), and nothing here needs
//! them. What is missing can still be sent as literal text.

use std::fmt;
use tty7_ghostty::*;

/// A parsed key event and its command-line spelling.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Key {
    pub name: String,
    pub key: GhosttyKey,
    pub mods: GhosttyMods,
    pub text: String,
}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.name)
    }
}

/// The named keys, in the order `--help` should list them.
const NAMED: &[(&str, GhosttyKey)] = &[
    ("enter", GHOSTTY_KEY_ENTER),
    ("escape", GHOSTTY_KEY_ESCAPE),
    ("tab", GHOSTTY_KEY_TAB),
    ("backtab", GHOSTTY_KEY_TAB),
    ("space", GHOSTTY_KEY_SPACE),
    ("backspace", GHOSTTY_KEY_BACKSPACE),
    ("delete", GHOSTTY_KEY_DELETE),
    ("up", GHOSTTY_KEY_ARROW_UP),
    ("down", GHOSTTY_KEY_ARROW_DOWN),
    ("right", GHOSTTY_KEY_ARROW_RIGHT),
    ("left", GHOSTTY_KEY_ARROW_LEFT),
    ("home", GHOSTTY_KEY_HOME),
    ("end", GHOSTTY_KEY_END),
    ("pageup", GHOSTTY_KEY_PAGE_UP),
    ("pagedown", GHOSTTY_KEY_PAGE_DOWN),
];

/// Spellings that mean one of the above. Keeping these as aliases rather than
/// entries of their own keeps the `--help` list short while accepting the name
/// whichever terminal's documentation the caller learned it from.
const ALIASES: &[(&str, &str)] = &[
    ("return", "enter"),
    ("cr", "enter"),
    ("esc", "escape"),
    ("del", "delete"),
    ("bs", "backspace"),
    ("shift-tab", "backtab"),
    ("pgup", "pageup"),
    ("pgdn", "pagedown"),
    ("pgdown", "pagedown"),
];

/// Every spelling `--key` accepts, in one line: what an unknown name is
/// answered with, and half of what `tty7 send --help` prints.
pub fn vocabulary() -> String {
    let named: Vec<&str> = NAMED.iter().map(|(name, _)| *name).collect();
    format!("{}, C-<char> (Ctrl), M-<char> (Alt)", named.join(", "))
}

/// `tty7 send --help`. Assembled from the tables above so that adding a key or
/// an alias cannot leave the help text describing the vocabulary of an older
/// build — the drift nobody notices until a caller is told a key exists and it
/// does not, or the reverse.
pub fn send_long_help() -> String {
    let aliases: Vec<&str> = ALIASES.iter().map(|(from, _)| *from).collect();
    format!(
        "Types TEXT into the pane exactly as a keyboard would.\n\n\
         --key sends a keystroke rather than characters, which is what a pane wants once \
         something is already running in it: answering a prompt that only takes arrow keys, \
         closing a TUI with escape, stopping a build with C-c. Repeat it for a sequence.\n\n\
         --enter is shorthand for --key enter: it presses Enter after TEXT, or on its own \
         when there is none, so `send %42 --enter` runs whatever is already typed in pane 42. \
         An unmarked id is not a target for it — `send 83 --enter` is refused, because it \
         reads just as much like typing 83 into your own pane; write %83 to mean the pane.\n\n\
         --stdin and --from-file take the text from there instead, byte for byte — the way \
         to send a secret, which as TEXT is visible to every local user in `ps` and lands in \
         your shell history. The one positional is then the pane.\n\n\
         --paste sends the text the way the GUI pastes: framed in bracketed paste when the \
         pane has switched it on, so a multi-line text arrives as one block of text instead \
         of running line by line. --json reports whether it was framed.\n\n\
         Keys: {}. Aliases: {}.",
        vocabulary(),
        aliases.join(", ")
    )
}

/// clap's `value_parser` for `--key`, so an unknown name is a usage error
/// caught before a single byte reaches the pane — sending half a key sequence
/// and then failing would leave the pane in a state nobody asked for.
pub fn parse(spelling: &str) -> Result<Key, String> {
    let trimmed = spelling.trim();
    let folded = trimmed.to_ascii_lowercase();
    let canonical = ALIASES
        .iter()
        .find_map(|(from, to)| (*from == folded).then_some(*to))
        .unwrap_or(folded.as_str());

    if let Some((_, key)) = NAMED.iter().find(|(name, _)| *name == canonical) {
        return Ok(Key {
            name: canonical.to_string(),
            key: *key,
            mods: if canonical == "backtab" {
                GHOSTTY_MODS_SHIFT as GhosttyMods
            } else {
                0
            },
            text: if canonical == "space" {
                " ".to_owned()
            } else {
                String::new()
            },
        });
    }
    if let Some(rest) = strip_modifier(canonical, &["c-", "ctrl-", "control-"]) {
        control(rest)?;
        return Ok(Key {
            name: format!("c-{rest}"),
            key: GHOSTTY_KEY_UNIDENTIFIED,
            mods: GHOSTTY_MODS_CTRL as GhosttyMods,
            text: rest.to_owned(),
        });
    }
    if let Some(rest) =
        strip_modifier(&folded, &["m-", "alt-", "meta-"]).map(|rest| as_written(trimmed, rest))
    {
        let mut chars = rest.chars();
        return match (chars.next(), chars.next()) {
            (Some(_), None) => Ok(Key {
                name: format!("m-{rest}"),
                key: GHOSTTY_KEY_UNIDENTIFIED,
                mods: GHOSTTY_MODS_ALT as GhosttyMods,
                text: rest.to_owned(),
            }),
            _ => Err(format!(
                "'{spelling}' is not a key — Alt takes a single character, as in M-x"
            )),
        };
    }
    Err(format!(
        "'{spelling}' is not a key. Known keys: {}. Anything else can be sent as text.",
        vocabulary()
    ))
}

fn strip_modifier<'a>(name: &'a str, prefixes: &[&str]) -> Option<&'a str> {
    prefixes
        .iter()
        .find_map(|prefix| name.strip_prefix(prefix))
        .filter(|rest| !rest.is_empty())
}

/// The same tail of the spelling the caller wrote, before it was folded.
///
/// Safe to index by length: `to_ascii_lowercase` is byte-for-byte, and every
/// modifier prefix is ASCII, so a suffix of the folded form is a suffix of the
/// original at the same offset and on the same char boundary.
fn as_written<'a>(original: &'a str, folded_rest: &str) -> &'a str {
    &original[original.len() - folded_rest.len()..]
}

fn control(rest: &str) -> Result<(), String> {
    let mut chars = rest.chars();
    let (Some(ch), None) = (chars.next(), chars.next()) else {
        return Err(format!(
            "'{rest}' is not a Ctrl chord — it takes a single character, as in C-c"
        ));
    };
    match ch {
        'a'..='z' | '@' | '[' | '\\' | ']' | '^' | '_' | '?' => Ok(()),
        _ => Err(format!(
            "Ctrl-{ch} is not a control character — Ctrl takes a-z or one of @ [ \\ ] ^ _ ?"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(spelling: &str) -> Vec<u8> {
        let key = parse(spelling).unwrap_or_else(|e| panic!("{spelling} should parse: {e}"));
        let terminal = Terminal::new(80, 24).unwrap();
        let mut event =
            KeyEvent::new(GHOSTTY_KEY_ACTION_PRESS, key.key, key.mods, &key.text).unwrap();
        let mut chars = key.text.chars();
        if let (Some(ch), None) = (chars.next(), chars.next()) {
            event.set_unshifted_codepoint(ch).unwrap();
        }
        let mut encoder = KeyEncoder::new().unwrap();
        encoder.set_from_terminal(&terminal).unwrap();
        unsafe {
            encoder
                .set_option(
                    GHOSTTY_KEY_ENCODER_OPT_MACOS_OPTION_AS_ALT,
                    (&GHOSTTY_OPTION_AS_ALT_TRUE as *const GhosttyOptionAsAlt).cast(),
                )
                .unwrap();
        }
        let mut bytes = Vec::new();
        encoder.encode(&event, &mut bytes).unwrap();
        bytes
    }

    #[test]
    fn the_keys_an_orchestrator_actually_reaches_for() {
        // Interrupting a runaway command, and answering a prompt that only
        // takes keystrokes: the two things text alone cannot do.
        assert_eq!(bytes("C-c"), vec![0x03]);
        assert_eq!(bytes("escape"), vec![0x1b]);
        assert_eq!(bytes("up"), b"\x1b[A".to_vec());
        assert_eq!(bytes("down"), b"\x1b[B".to_vec());
        assert_eq!(bytes("enter"), b"\r".to_vec());
        assert_eq!(bytes("tab"), b"\t".to_vec());
    }

    #[test]
    fn spelling_is_forgiving_but_the_bytes_are_not() {
        // Case and the common aliases all land on the same key, because the
        // caller learned the name from whichever terminal they came from.
        for spelling in ["enter", "Enter", "ENTER", "return", "CR"] {
            assert_eq!(bytes(spelling), b"\r".to_vec(), "{spelling}");
        }
        for spelling in ["C-c", "c-c", "ctrl-c", "Control-C"] {
            assert_eq!(bytes(spelling), vec![0x03], "{spelling}");
        }
        assert_eq!(bytes("shift-tab"), b"\x1b[Z".to_vec());
        assert_eq!(bytes("pgdn"), b"\x1b[6~".to_vec());
    }

    #[test]
    fn control_chords_follow_terminal_encoding() {
        assert_eq!(bytes("C-a"), vec![0x01]);
        assert_eq!(bytes("C-d"), vec![0x04], "end of input");
        assert_eq!(bytes("C-l"), vec![0x0c], "clear");
        assert_eq!(bytes("C-z"), vec![0x1a], "suspend");
        assert_eq!(
            bytes("C-["),
            b"\x1b[91;5u",
            "Ctrl-[ is distinct from Escape"
        );
        assert_eq!(bytes("C-?"), vec![0x7f], "the one that is not 0x00..0x1f");
    }

    #[test]
    fn alt_is_a_prefixed_escape() {
        assert_eq!(bytes("M-x"), vec![0x1b, b'x']);
        assert_eq!(bytes("alt-b"), vec![0x1b, b'b']);
    }

    /// Ctrl can be folded and Alt cannot: the ASCII rule throws the case away
    /// either way for a control byte, while Alt carries the character through
    /// as itself, so `M-X` and `M-x` are two different keys and must stay so.
    #[test]
    fn alt_keeps_the_case_the_caller_wrote() {
        assert_eq!(bytes("M-X"), vec![0x1b, b'X']);
        assert_eq!(bytes("Meta-X"), vec![0x1b, b'X']);
        assert_eq!(bytes("M-x"), vec![0x1b, b'x']);
        assert_eq!(parse("M-X").unwrap().name, "m-X");
        // Non-ASCII rides through as its own UTF-8, and the prefix arithmetic
        // must not land mid-character doing it.
        assert_eq!(bytes("M-ä"), vec![0x1b, 0xc3, 0xa4]);
    }

    /// The help text is generated from the tables, so it cannot describe a
    /// vocabulary the parser does not have. This is the assertion that the
    /// generating is real rather than a second copy that happens to agree.
    #[test]
    fn the_help_text_lists_every_key_the_parser_takes() {
        let help = send_long_help();
        for (name, _) in NAMED {
            assert!(help.contains(name), "`{name}` is missing from --help");
        }
        for (alias, _) in ALIASES {
            assert!(help.contains(alias), "`{alias}` is missing from --help");
        }
        assert!(
            help.contains("C-<char>") && help.contains("M-<char>"),
            "{help}"
        );
    }

    /// An unknown name has to fail before anything is written: a key sequence
    /// half-delivered into a live pane is worse than one not delivered at all.
    /// So the error names the vocabulary rather than just refusing.
    #[test]
    fn an_unknown_key_is_refused_with_the_list() {
        let err = parse("f7").expect_err("f7 is outside the vocabulary");
        assert!(err.contains("not a key"), "{err}");
        assert!(
            err.contains("escape"),
            "the error should list what is known: {err}"
        );

        let err = parse("C-cc").expect_err("a Ctrl chord takes one character");
        assert!(err.contains("single character"), "{err}");

        let err = parse("C-1").expect_err("Ctrl-1 is not a control character");
        assert!(err.contains("a-z"), "{err}");
    }
}
