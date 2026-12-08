use tty7_ghostty::*;

use crate::backend::CaptureSegment;

pub fn render(segments: &[CaptureSegment]) -> anyhow::Result<String> {
    let mut output = String::new();
    for segment in segments {
        let mut terminal = Terminal::new(
            segment.size.cols.unwrap() as u16,
            segment.size.rows.unwrap() as u16,
        )?;
        terminal.set_scrollback_limit(100_000)?;
        terminal.write(&segment.bytes);
        let text = format(&terminal, true)?;
        let text = String::from_utf8_lossy(text.as_ref());
        let text = text.trim_matches(['\r', '\n']);
        if text.is_empty() {
            continue;
        }
        if !output.is_empty() {
            output.push('\n');
        }
        output.push_str(text);
    }
    Ok(output)
}

pub fn format(terminal: &Terminal, plain: bool) -> Result<Buffer, Error> {
    let mut formatter = terminal.formatter()?;
    unsafe {
        formatter.set_option(
            GHOSTTY_FORMATTER_OPT_EMIT,
            (&if plain {
                GHOSTTY_FORMATTER_FORMAT_PLAIN
            } else {
                GHOSTTY_FORMATTER_FORMAT_VT
            } as *const GhosttyFormatterFormat)
                .cast(),
        )?;
        formatter.set_option(GHOSTTY_FORMATTER_OPT_UNWRAP, (&true as *const bool).cast())?;
    }
    formatter.format()
}
