use std::io::Cursor;
use std::ptr;
use std::sync::{Arc, Mutex};

use tty7_ghostty::*;
use tty7_proto::v1::TerminalSnapshot;
use tty7_proto::v1::{
    ClipboardWrite, CursorShape, TerminalEvent, TerminalNotification, TerminalSettings,
    TerminalSize, terminal_event,
};

pub struct SnapshotTransfer {
    snapshot: TerminalSnapshot,
    sent: usize,
    record: usize,
}

impl SnapshotTransfer {
    pub fn new(snapshot: TerminalSnapshot) -> (Self, TerminalSnapshot) {
        let mut at = 10;
        loop {
            let tag = u16::from_le_bytes(snapshot.data[at..at + 2].try_into().unwrap());
            at +=
                10 + u32::from_le_bytes(snapshot.data[at + 2..at + 6].try_into().unwrap()) as usize;
            if tag == 5 {
                break;
            }
        }
        let mut records = 0;
        while u16::from_le_bytes(snapshot.data[at..at + 2].try_into().unwrap()) == 9 {
            at +=
                10 + u32::from_le_bytes(snapshot.data[at + 2..at + 6].try_into().unwrap()) as usize;
            records += 1;
        }
        let initial = TerminalSnapshot {
            data: snapshot.data[..at].to_vec(),
            generation: snapshot.generation,
            records,
        };
        (
            Self {
                snapshot,
                sent: at,
                record: at,
            },
            initial,
        )
    }

    pub fn next(&mut self, generation: u64) -> Option<TerminalSnapshot> {
        if generation != self.snapshot.generation || self.record == self.snapshot.data.len() {
            return None;
        }
        loop {
            let tag = u16::from_le_bytes(
                self.snapshot.data[self.record..self.record + 2]
                    .try_into()
                    .unwrap(),
            );
            self.record += 10
                + u32::from_le_bytes(
                    self.snapshot.data[self.record + 2..self.record + 6]
                        .try_into()
                        .unwrap(),
                ) as usize;
            if !matches!(tag, 3 | 9 | 6) {
                continue;
            }
            let mut end = self.record;
            if tag == 3 {
                let following = u16::from_le_bytes(
                    self.snapshot.data[self.record..self.record + 2]
                        .try_into()
                        .unwrap(),
                );
                if following == 10 {
                    self.record += 10
                        + u32::from_le_bytes(
                            self.snapshot.data[self.record + 2..self.record + 6]
                                .try_into()
                                .unwrap(),
                        ) as usize;
                    end = self.record;
                } else {
                    end += 10;
                }
            }
            let part = TerminalSnapshot {
                data: self.snapshot.data[self.sent..end].to_vec(),
                generation,
                records: if tag == 6 { 0 } else { 1 },
            };
            self.sent = end;
            return Some(part);
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub struct Appearance {
    pub dark: bool,
    pub foreground: GhosttyColorRgb,
    pub background: GhosttyColorRgb,
    pub cursor: GhosttyColorRgb,
    pub cursor_shape: GhosttyCursorStyle,
    pub cursor_blink: bool,
    pub palette: [GhosttyColorRgb; 256],
}

fn unpack_rgb(packed: u32) -> GhosttyColorRgb {
    GhosttyColorRgb {
        r: (packed >> 16) as u8,
        g: (packed >> 8) as u8,
        b: packed as u8,
    }
}

impl From<&TerminalSettings> for Appearance {
    fn from(settings: &TerminalSettings) -> Self {
        let colors = settings.colors.as_ref().unwrap();
        let mut palette = color_palette_default();
        for (slot, &rgb) in palette.iter_mut().zip(&colors.ansi_palette) {
            *slot = unpack_rgb(rgb);
        }
        Self {
            dark: colors.dark,
            foreground: unpack_rgb(colors.foreground),
            background: unpack_rgb(colors.background),
            cursor: unpack_rgb(colors.cursor),
            cursor_shape: match settings.cursor_shape() {
                CursorShape::Block => GHOSTTY_CURSOR_STYLE_BLOCK,
                CursorShape::Bar => GHOSTTY_CURSOR_STYLE_BAR,
                CursorShape::Underline => GHOSTTY_CURSOR_STYLE_UNDERLINE,
                CursorShape::Unspecified => unreachable!(),
            },
            cursor_blink: settings.cursor_blink,
            palette,
        }
    }
}

impl Appearance {
    fn apply(&self, terminal: &mut Terminal, effects: &mut Effects) -> Result<(), Error> {
        effects.dark = self.dark;
        unsafe {
            terminal.set_option(
                GHOSTTY_TERMINAL_OPT_COLOR_FOREGROUND,
                (&self.foreground as *const GhosttyColorRgb).cast(),
            )?;
            terminal.set_option(
                GHOSTTY_TERMINAL_OPT_COLOR_BACKGROUND,
                (&self.background as *const GhosttyColorRgb).cast(),
            )?;
            terminal.set_option(
                GHOSTTY_TERMINAL_OPT_COLOR_CURSOR,
                (&self.cursor as *const GhosttyColorRgb).cast(),
            )?;
            terminal.set_option(
                GHOSTTY_TERMINAL_OPT_DEFAULT_CURSOR_STYLE,
                (&self.cursor_shape as *const GhosttyCursorStyle).cast(),
            )?;
            terminal.set_option(
                GHOSTTY_TERMINAL_OPT_DEFAULT_CURSOR_BLINK,
                (&self.cursor_blink as *const bool).cast(),
            )?;
            terminal.set_option(
                GHOSTTY_TERMINAL_OPT_COLOR_PALETTE,
                self.palette.as_ptr().cast(),
            )?;
        }
        Ok(())
    }
}

pub struct Screen {
    pub terminal: Terminal,
    pub effects: Arc<Mutex<Effects>>,
    pub appearance: Appearance,
}

#[derive(Default)]
pub struct Effects {
    pub replies: Vec<u8>,
    pub events: Vec<TerminalEvent>,
    pub notifications: Vec<TerminalNotification>,
    pub prompts: Vec<(GhosttySemanticPromptKind, String, Option<i32>)>,
    pub program_status: Vec<ProgramReport>,
    pub progress_reports: Vec<GhosttyTerminalProgressReport>,
    pub clipboard: bool,
    pub dark: bool,
    pub size: GhosttySizeReportSize,
}

pub struct ProgramReport {
    pub state: GhosttyProgramStatusState,
    pub progress: i8,
    pub id: String,
    pub app: String,
    pub kind: GhosttyProgramStatusKind,
    pub title: String,
    pub message: String,
}

impl Screen {
    pub fn new(size: &TerminalSize, history: usize, appearance: Appearance) -> Result<Self, Error> {
        let terminal = Terminal::new(size.cols.unwrap() as u16, size.rows.unwrap() as u16)?;
        Self::attach(terminal, size, history, appearance)
    }

    pub fn restore(
        bytes: Vec<u8>,
        size: &TerminalSize,
        history: usize,
        appearance: Appearance,
    ) -> Result<Self, Error> {
        let terminal = SnapshotDecoder::new(Cursor::new(bytes))?.decode()?;
        Self::attach(terminal, size, history, appearance)
    }

    fn attach(
        mut terminal: Terminal,
        size: &TerminalSize,
        history: usize,
        appearance: Appearance,
    ) -> Result<Self, Error> {
        terminal.set_scrollback_limit(history)?;
        terminal.track_continuation(65 * 1024 * 1024)?;
        let mut effects = Effects {
            dark: appearance.dark,
            size: GhosttySizeReportSize {
                columns: size.cols.unwrap() as u16,
                rows: size.rows.unwrap() as u16,
                cell_width: size.cell_w,
                cell_height: size.cell_h,
            },
            ..Default::default()
        };
        appearance.apply(&mut terminal, &mut effects)?;
        let effects = Arc::new(Mutex::new(effects));
        terminal.set_callbacks(ScreenCallbacks(effects.clone()))?;
        Ok(Self {
            terminal,
            effects,
            appearance,
        })
    }

    pub fn set_appearance(&mut self, appearance: Appearance) -> Result<(), Error> {
        let changed = self.appearance.dark != appearance.dark;
        let mut effects = self.effects.lock().unwrap();
        appearance.apply(&mut self.terminal, &mut effects)?;
        if changed && self.terminal.mode(GHOSTTY_MODE_REPORT_COLOR_SCHEME)? {
            effects
                .replies
                .extend(color_scheme_report_encode(if appearance.dark {
                    GHOSTTY_COLOR_SCHEME_DARK
                } else {
                    GHOSTTY_COLOR_SCHEME_LIGHT
                })?);
        }
        self.appearance = appearance;
        Ok(())
    }

    pub fn resize(&mut self, size: &TerminalSize) -> Result<(), Error> {
        self.effects.lock().unwrap().size = GhosttySizeReportSize {
            columns: size.cols.unwrap() as u16,
            rows: size.rows.unwrap() as u16,
            cell_width: size.cell_w,
            cell_height: size.cell_h,
        };
        self.terminal.resize(
            size.cols.unwrap() as u16,
            size.rows.unwrap() as u16,
            size.cell_w,
            size.cell_h,
        )
    }

    pub fn clear_scrollback(&mut self) -> Result<bool, Error> {
        let mut at_prompt = false;
        unsafe {
            self.terminal.get(
                GHOSTTY_TERMINAL_DATA_CURSOR_AT_PROMPT,
                (&mut at_prompt as *mut bool).cast(),
            )?;
        }
        self.terminal.clear_selection()?;
        if at_prompt {
            self.terminal.write(b"\x1b[2J\x1b[3J\x1b[H");
        } else {
            let mut row = 0u16;
            unsafe {
                self.terminal.get(
                    GHOSTTY_TERMINAL_DATA_CURSOR_Y,
                    (&mut row as *mut u16).cast(),
                )?;
            }
            if row > 0 {
                self.terminal
                    .write(format!("\x1b[{row}S\x1b[1d").as_bytes());
            }
            self.terminal.write(b"\x1b[3J\x1b_Ga=d,d=A,q=2\x1b\\");
        }
        Ok(at_prompt)
    }

    pub fn image_generation(&self) -> Result<u64, Error> {
        let mut graphics: GhosttyKittyGraphics = ptr::null_mut();
        let mut generation = 0u64;
        unsafe {
            self.terminal.get(
                GHOSTTY_TERMINAL_DATA_KITTY_GRAPHICS,
                (&mut graphics as *mut GhosttyKittyGraphics).cast(),
            )?;
            let result = ghostty_kitty_graphics_get(
                graphics,
                GHOSTTY_KITTY_GRAPHICS_DATA_GENERATION,
                (&mut generation as *mut u64).cast(),
            );
            if result != GHOSTTY_SUCCESS {
                return Err(Error(result));
            }
        }
        Ok(generation)
    }

    pub fn cwd(&self, windows: bool) -> Result<Option<String>, Error> {
        let cwd = self.string(GHOSTTY_TERMINAL_DATA_PWD)?;
        if cwd.is_empty() {
            return Ok(None);
        }
        let Some(uri) = cwd.strip_prefix("file://") else {
            return Ok(Some(cwd));
        };
        let Some(at) = uri.find('/') else {
            return Ok(None);
        };
        let bytes = &uri.as_bytes()[at..];
        let mut decoded = Vec::with_capacity(bytes.len());
        let mut at = 0;
        while at < bytes.len() {
            if bytes[at] == b'%'
                && at + 2 < bytes.len()
                && let (Some(high), Some(low)) = (
                    (bytes[at + 1] as char).to_digit(16),
                    (bytes[at + 2] as char).to_digit(16),
                )
            {
                decoded.push((high * 16 + low) as u8);
                at += 3;
            } else {
                decoded.push(bytes[at]);
                at += 1;
            }
        }
        let path = String::from_utf8_lossy(&decoded);
        if windows
            && path.starts_with('/')
            && path.as_bytes().get(1).is_some_and(u8::is_ascii_alphabetic)
            && path.as_bytes().get(2) == Some(&b':')
        {
            return Ok(Some(path[1..].to_owned()));
        }
        Ok(Some(path.into_owned()))
    }

    pub fn string(&self, data: GhosttyTerminalData) -> Result<String, Error> {
        let mut value = GhosttyString::default();
        unsafe {
            self.terminal
                .get(data, (&mut value as *mut GhosttyString).cast())?
        };
        Ok(text(value))
    }
}

fn text(value: GhosttyString) -> String {
    if value.len == 0 {
        String::new()
    } else {
        String::from_utf8_lossy(unsafe { std::slice::from_raw_parts(value.ptr, value.len) })
            .into_owned()
    }
}

struct ScreenCallbacks(Arc<Mutex<Effects>>);

impl Callbacks for ScreenCallbacks {
    fn write_pty(&mut self, data: &[u8]) {
        self.0.lock().unwrap().replies.extend_from_slice(data);
    }

    fn semantic_prompt(&mut self, event: &GhosttyTerminalSemanticPrompt) {
        self.0.lock().unwrap().prompts.push((
            event.kind,
            text(event.command),
            event.has_exit_code.then_some(event.exit_code),
        ));
    }

    fn notification(&mut self, event: &GhosttyTerminalDesktopNotification) {
        self.0
            .lock()
            .unwrap()
            .notifications
            .push(TerminalNotification {
                title: (event.title.len > 0).then(|| text(event.title)),
                body: (event.body.len > 0).then(|| text(event.body)),
            });
    }

    fn program_status(&mut self, event: &GhosttyTerminalProgramStatus) {
        let effects = &mut *self.0.lock().unwrap();
        effects.program_status.push(ProgramReport {
            state: event.state,
            progress: event.progress,
            id: text(event.id),
            app: text(event.app),
            kind: event.kind,
            title: text(event.title),
            message: text(event.message),
        });
    }

    fn progress_report(&mut self, event: &GhosttyTerminalProgressReport) {
        self.0.lock().unwrap().progress_reports.push(*event);
    }

    fn color_scheme(&mut self) -> Option<GhosttyColorScheme> {
        Some(if self.0.lock().unwrap().dark {
            GHOSTTY_COLOR_SCHEME_DARK
        } else {
            GHOSTTY_COLOR_SCHEME_LIGHT
        })
    }

    fn size(&mut self) -> Option<GhosttySizeReportSize> {
        Some(self.0.lock().unwrap().size)
    }

    fn clipboard_write(&mut self, request: &GhosttyClipboardWrite) {
        let mut effects = self.0.lock().unwrap();
        if !effects.clipboard {
            return;
        }
        for index in 0..request.contents_len {
            let content = unsafe { &*request.contents.add(index) };
            effects.events.push(TerminalEvent {
                event: Some(terminal_event::Event::ClipboardWrite(ClipboardWrite {
                    mime: Some(text(content.mime)),
                    data: if content.data.len == 0 {
                        Vec::new()
                    } else {
                        unsafe { std::slice::from_raw_parts(content.data.ptr, content.data.len) }
                            .to_vec()
                    },
                    id: None,
                })),
            });
        }
        drop(effects);
        unsafe {
            request.reply.unwrap()(
                request,
                &GhosttyClipboardWriteReply {
                    size: size_of::<GhosttyClipboardWriteReply>(),
                    result: GHOSTTY_CLIPBOARD_WRITE_RESULT_SUCCESS,
                    remember: false,
                },
            )
        };
    }
}
