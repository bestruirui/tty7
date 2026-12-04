//! What a tab looks like to someone who is not the window showing it.
//!
//! A window renders its own tabs from live terminals: OSC titles, agent
//! chatter, unread counts. Everyone else — the switcher listing a workspace
//! it does not own, `tty7 tab ls` on the other side of a socket — has only
//! the machine tree. This is the reading of that tree, kept in one place so
//! the CLI and the GUI name a tab the same way.

use crate::ui::agent_display::{AgentStatus, CLIAgent};
use uuid::Uuid as TabId;

/// Deliberately not serialisable: it is a reading of the machine tree, and
/// both sides that want one have the tree already. Putting it on the wire
/// would be sending a conclusion where the evidence has already gone.
#[derive(Debug, Clone, PartialEq)]
pub struct TabView {
    pub id: TabId,
    pub name: Option<String>,
    pub osc_title: Option<String>,
    pub cwd: Option<String>,
    pub agent: Option<CLIAgent>,
    pub status: Option<AgentStatus>,
}

/// The marks a coding agent writes in front of the title it sets while it
/// works, and which of them to take back off.
///
/// Agents animate in the terminal title and do not agree on an alphabet:
/// Claude Code cycles the quadrant circles and rests on an asterisk, others
/// step through the braille frames, some write nothing. Rendered as they
/// arrive, a column of tabs carries a mark in front of some rows and not
/// others, in three vocabularies, while the row already says what the agent is
/// doing — in one, with its status dot.
///
/// **A known alphabet, not a shape.** The obvious rule — a leading character
/// that is non-ASCII and above some code point, followed by a space — matches
/// by shape, and a tab called `🔥 build`, or `📁 ~/repo` from somebody's shell
/// integration, fits it exactly and loses its first character with no way to
/// ask for it back and no clue as to what took it. Matching a list of marks we
/// have actually seen costs the same and cannot do that. When an agent invents
/// a mark that is not here yet the failure is today's behaviour — the mark
/// stays — which is the safe direction to fail in, and adding it is a line in
/// the table below.
const STATUS_MARKS: &[char] = &[
    // Claude Code: the quadrant circles while it works, the asterisk at rest.
    '\u{25D0}', '\u{25D1}', '\u{25D2}', '\u{25D3}', '\u{2733}',
];

/// Whether `c` is one of the braille cells the common spinners are built from.
/// The whole block, because the frame sets differ between agents and every
/// cell in it is a spinner frame somewhere — none is a character a human puts
/// at the front of a tab's name.
fn is_braille_frame(c: char) -> bool {
    ('\u{2800}'..='\u{28FF}').contains(&c)
}

/// `title` with any leading status marks taken off.
///
/// A mark only counts with whitespace behind it, which is how every agent
/// writes one and is one more thing a title would have to do by accident.
/// Variation selectors and zero-width joiners ride along with the mark.
pub fn strip_status_mark(title: &str) -> &str {
    let mut rest = title;
    loop {
        let mut chars = rest.chars();
        let Some(first) = chars.next() else {
            return rest;
        };
        if !STATUS_MARKS.contains(&first) && !is_braille_frame(first) {
            return rest;
        }
        let after = chars
            .as_str()
            .trim_start_matches(|c: char| matches!(c, '\u{FE00}'..='\u{FE0F}' | '\u{200D}'));
        let trimmed = after.trim_start();
        // Nothing between the mark and the rest of the title: a title that
        // happens to start with the character, not a mark in front of one.
        if trimmed.len() == after.len() {
            return rest;
        }
        // A mark with nothing behind it is the whole title. Taking it would
        // leave an empty string, and an empty title is not a tab called
        // nothing — it is a tab that falls back to its number, which is less
        // than the mark was saying.
        if trimmed.is_empty() {
            return rest;
        }
        rest = trimmed;
    }
}

/// Whether two titles read the same on a tab: equal once the status mark in
/// front of each is taken off, which is all a spinner frame changes.
///
/// Claude Code rewrites its title every few hundred milliseconds while it
/// works, one quadrant of the circle at a time, and a tab never draws the mark
/// ([`TabView::label`]). A repaint for such a title would paint the same label
/// again. Trimmed the way `label` trims, so the two agree on what a tab shows.
pub fn same_title_ignoring_status_mark(a: &str, b: &str) -> bool {
    strip_status_mark(a.trim()) == strip_status_mark(b.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A spinner frame is the only thing that changes between two of these, so
    /// a tab that already shows one has nothing new to paint for the other.
    #[test]
    fn titles_that_differ_only_by_a_status_mark_read_the_same() {
        for (a, b) in [
            (
                "\u{25D0} fixing the switcher",
                "\u{25D1} fixing the switcher",
            ),
            ("\u{2733} fixing the switcher", "fixing the switcher"),
            ("\u{280B} building", "\u{2819} building"),
            ("  \u{25D0} fixing the switcher ", "fixing the switcher"),
        ] {
            assert!(same_title_ignoring_status_mark(a, b), "on {a:?} / {b:?}");
        }
        for (a, b) in [
            ("\u{25D0} fixing the switcher", "\u{25D1} fixing the parser"),
            ("vim", "vim \u{2014} main.rs"),
            ("", "vim"),
        ] {
            assert!(!same_title_ignoring_status_mark(a, b), "on {a:?} / {b:?}");
        }
    }

    /// The marks come off, whichever alphabet the agent picked.
    #[test]
    fn a_status_mark_comes_off_the_front_of_a_title() {
        for raw in [
            "\u{2733} fixing the switcher", // Claude Code at rest
            "\u{25D0} fixing the switcher", // and while it works
            "\u{25D3} fixing the switcher",
            "\u{280B} fixing the switcher",          // a braille frame
            "\u{28FF} fixing the switcher",          // the far end of the block
            "\u{2733}\u{FE0F} fixing the switcher",  // with an emoji selector
            "\u{2733} \u{280B} fixing the switcher", // two of them, both go
        ] {
            assert_eq!(strip_status_mark(raw), "fixing the switcher", "on {raw:?}");
        }
    }

    /// The reason this matches an alphabet rather than a shape. Every one of
    /// these fits "leading non-ASCII character above U+2000, then a space",
    /// and every one of them is somebody's title rather than an agent's mark —
    /// a shape rule eats the first character of each, silently.
    #[test]
    fn a_title_that_merely_looks_like_one_is_left_alone() {
        for raw in [
            "\u{1F525} build",        // fire, a name somebody chose
            "\u{1F4C1} ~/repo",       // folder, from a shell integration
            "\u{2192} deploy",        // an arrow
            "\u{2714} done",          // a tick
            "\u{2022} notes",         // a bullet
            "\u{4E2D}\u{6587} title", // a title in a script with no case
            "\u{2733}fixing",         // no space: part of the word
            "fixing the switcher",    // nothing to take
            "",
        ] {
            assert_eq!(strip_status_mark(raw), raw, "on {raw:?}");
        }
    }

    /// A title that is only a mark keeps it, rather than becoming empty and
    /// falling through to the tab's number.
    #[test]
    fn a_mark_on_its_own_is_still_a_title() {
        assert_eq!(strip_status_mark("\u{2733}"), "\u{2733}");
        assert_eq!(strip_status_mark("\u{2733} "), "\u{2733} ");
    }
}
