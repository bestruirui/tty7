#[cfg(test)]
use tty7_common::term_modes::paste::{END, START};
pub use tty7_common::term_modes::paste::{bracket, paste_bytes};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_payload_cannot_close_its_own_bracket() {
        let out = bracket(b"a\x1b[201~; rm -rf /\nb");
        let inner = &out[START.len()..out.len() - END.len()];
        assert!(out.starts_with(START) && out.ends_with(END));
        assert!(!inner.contains(&0x1b), "{inner:?}");
        assert_eq!(inner, b"a[201~; rm -rf /\nb");
    }

    #[test]
    fn crlf_folds_before_either_framing() {
        assert_eq!(paste_bytes(b"a\r\nb\n", true), b"\x1b[200~a\nb\n\x1b[201~");
        assert_eq!(paste_bytes(b"a\r\nb\nc", false), b"a\rb\rc");
    }

    #[test]
    fn a_lone_cr_is_left_alone() {
        assert_eq!(paste_bytes(b"a\rb", true), b"\x1b[200~a\rb\x1b[201~");
        assert_eq!(paste_bytes(b"a\rb", false), b"a\rb");
    }

    #[test]
    fn unframed_paste_keeps_escapes() {
        // Only the frame needs protecting; without one there is nothing to
        // close, and the GUI has always sent these bytes through untouched.
        assert_eq!(paste_bytes(b"a\x1b[201~b", false), b"a\x1b[201~b");
    }

    #[test]
    fn bytes_that_are_not_utf8_survive() {
        assert_eq!(
            paste_bytes(b"\xff\xfe", true),
            b"\x1b[200~\xff\xfe\x1b[201~"
        );
    }
}
