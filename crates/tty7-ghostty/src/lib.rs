#[allow(
    non_camel_case_types,
    non_snake_case,
    non_upper_case_globals,
    clippy::all
)]
mod ffi {
    include!(concat!(env!("OUT_DIR"), "/bindings.rs"));
}

pub use ffi::*;

pub const GHOSTTY_STYLE_FLAG_BOLD: GhosttyStyleFlags = 1 << 0;
pub const GHOSTTY_STYLE_FLAG_ITALIC: GhosttyStyleFlags = 1 << 1;
pub const GHOSTTY_STYLE_FLAG_FAINT: GhosttyStyleFlags = 1 << 2;
pub const GHOSTTY_STYLE_FLAG_INVERSE: GhosttyStyleFlags = 1 << 4;
pub const GHOSTTY_STYLE_FLAG_INVISIBLE: GhosttyStyleFlags = 1 << 5;
pub const GHOSTTY_STYLE_FLAG_STRIKETHROUGH: GhosttyStyleFlags = 1 << 6;

pub const GHOSTTY_MODE_MOUSE_ALTERNATE_SCROLL: GhosttyMode = 1007;
pub const GHOSTTY_MODE_BRACKETED_PASTE: GhosttyMode = 2004;
pub const GHOSTTY_MODE_FOCUS_EVENT: GhosttyMode = 1004;
pub const GHOSTTY_MODE_REPORT_COLOR_SCHEME: GhosttyMode = 2031;
pub const GHOSTTY_MODE_SYNCHRONIZED_OUTPUT: GhosttyMode = 2026;

use std::ffi::c_void;
use std::ptr;

mod callbacks;
mod input;
mod render;
mod search;
mod snapshot;
mod sys;

pub use callbacks::Callbacks;
pub use input::{
    KeyEncoder, KeyEvent, MouseEncoder, MouseEvent, color_scheme_report_encode, focus_encode,
};
pub use render::{Cells, Image, Images, RenderState, Rows};
pub use search::Search;
pub use snapshot::{Buffer, Formatter, SnapshotDecoder};

pub fn color_palette_default() -> [GhosttyColorRgb; 256] {
    let mut palette = [GhosttyColorRgb::default(); 256];
    unsafe { ghostty_color_palette_default(palette.as_mut_ptr()) };
    palette
}

impl GhosttyColorRgb {
    pub fn luminance(&self) -> f64 {
        unsafe { ghostty_color_luminance(self) }
    }

    pub fn contrast(&self, other: &Self) -> f64 {
        unsafe { ghostty_color_contrast(self, other) }
    }
}

pub fn unicode_codepoint_width(codepoint: char) -> u8 {
    unsafe { ghostty_unicode_codepoint_width(u32::from(codepoint)) }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Error(pub GhosttyResult);

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "libghostty-vt error {}", self.0)
    }
}

impl std::error::Error for Error {}

fn check(result: GhosttyResult) -> Result<(), Error> {
    if result == GHOSTTY_SUCCESS {
        Ok(())
    } else {
        Err(Error(result))
    }
}

fn optional<T>(result: GhosttyResult, value: T) -> Result<Option<T>, Error> {
    match result {
        GHOSTTY_SUCCESS => Ok(Some(value)),
        GHOSTTY_NO_VALUE => Ok(None),
        other => Err(Error(other)),
    }
}

pub struct Terminal {
    raw: GhosttyTerminal,
    search: GhosttySearch,
    gesture: GhosttySelectionGesture,
    decoder: Option<SnapshotDecoder>,
    callbacks: Option<Box<Box<dyn Callbacks>>>,
}

pub struct SelectionEvent(GhosttySelectionGestureEvent);

impl SelectionEvent {
    pub fn new(kind: GhosttySelectionGestureEventType) -> Result<Self, Error> {
        let mut raw = ptr::null_mut();
        check(unsafe { ghostty_selection_gesture_event_new(ptr::null(), &mut raw, kind) })?;
        Ok(Self(raw))
    }

    /// # Safety
    /// `value` must match the option's type and lifetime. Grid references must remain valid through use.
    pub unsafe fn set_option(
        &mut self,
        option: GhosttySelectionGestureEventOption,
        value: *const c_void,
    ) -> Result<(), Error> {
        check(unsafe { ghostty_selection_gesture_event_set(self.0, option, value) })
    }
}

impl Drop for SelectionEvent {
    fn drop(&mut self) {
        unsafe { ghostty_selection_gesture_event_free(self.0) };
    }
}

unsafe impl Send for Terminal {}

impl Terminal {
    pub fn new(cols: u16, rows: u16) -> Result<Self, Error> {
        sys::init()?;
        let mut raw = ptr::null_mut();
        check(unsafe { ghostty_terminal_new(ptr::null(), &mut raw, cols, rows) })?;
        let mut terminal = Self {
            raw,
            search: ptr::null_mut(),
            gesture: ptr::null_mut(),
            decoder: None,
            callbacks: None,
        };
        let grapheme_cluster = GhosttyTerminalModeConfig {
            mode: 2027,
            value: true,
        };
        unsafe {
            terminal.set_option(
                GHOSTTY_TERMINAL_OPT_MODE_DEFAULT,
                ptr::from_ref(&grapheme_cluster).cast(),
            )?;
        }
        Ok(terminal)
    }

    pub fn as_raw(&self) -> GhosttyTerminal {
        self.raw
    }

    /// # Safety
    /// `value` must match the option's type and lifetime. Callbacks must not unwind
    /// or reenter the terminal, and their context must be safe to move between threads.
    pub unsafe fn set_option(
        &mut self,
        option: GhosttyTerminalOption,
        value: *const c_void,
    ) -> Result<(), Error> {
        check(unsafe { ghostty_terminal_set(self.raw, option, value) })
    }

    /// # Safety
    /// `out` must meet the requested data's type, capacity, and lifetime requirements.
    pub unsafe fn get(&self, data: GhosttyTerminalData, out: *mut c_void) -> Result<(), Error> {
        check(unsafe { ghostty_terminal_get(self.raw, data, out) })
    }

    pub fn write(&mut self, bytes: &[u8]) {
        unsafe { ghostty_terminal_vt_write(self.raw, bytes.as_ptr(), bytes.len()) };
    }

    pub fn write_until(
        &mut self,
        bytes: &[u8],
        boundaries: u32,
    ) -> Result<GhosttyTerminalWriteStop, Error> {
        let mut stop = GhosttyTerminalWriteStop {
            size: size_of::<GhosttyTerminalWriteStop>(),
            ..Default::default()
        };
        let result = unsafe {
            ghostty_terminal_vt_write_until(
                self.raw,
                bytes.as_ptr(),
                bytes.len(),
                boundaries,
                &mut stop,
            )
        };
        if result != GHOSTTY_NO_VALUE {
            check(result)?;
        }
        Ok(stop)
    }

    pub fn resize(
        &mut self,
        cols: u16,
        rows: u16,
        cell_width: u32,
        cell_height: u32,
    ) -> Result<(), Error> {
        check(unsafe { ghostty_terminal_resize(self.raw, cols, rows, cell_width, cell_height) })
    }

    pub fn reset(&mut self) {
        unsafe { ghostty_terminal_reset(self.raw) };
    }

    pub fn set_scrollback_limit(&mut self, lines: usize) -> Result<(), Error> {
        unsafe {
            self.set_option(
                GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_BYTES,
                (&usize::MAX as *const usize).cast(),
            )?;
            self.set_option(
                GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_LINES,
                (&lines as *const usize).cast(),
            )
        }
    }

    pub fn track_continuation(&mut self, bytes: usize) -> Result<(), Error> {
        unsafe {
            self.set_option(
                GHOSTTY_TERMINAL_OPT_CONTINUATION_MAX_BYTES,
                (&bytes as *const usize).cast(),
            )
        }
    }

    pub fn scroll(&mut self, behavior: GhosttyTerminalScrollViewport) -> Result<(), Error> {
        check(unsafe { ghostty_terminal_scroll_viewport(self.raw, behavior) })
    }

    pub fn scrollbar(&self) -> Result<GhosttyTerminalScrollbar, Error> {
        let mut bar = GhosttyTerminalScrollbar::default();
        unsafe {
            self.get(
                GHOSTTY_TERMINAL_DATA_SCROLLBAR,
                (&mut bar as *mut GhosttyTerminalScrollbar).cast(),
            )?
        };
        Ok(bar)
    }

    pub fn size(&self) -> Result<(u16, u16), Error> {
        let (mut cols, mut rows) = (0u16, 0u16);
        unsafe {
            self.get(GHOSTTY_TERMINAL_DATA_COLS, (&mut cols as *mut u16).cast())?;
            self.get(GHOSTTY_TERMINAL_DATA_ROWS, (&mut rows as *mut u16).cast())?;
        }
        Ok((cols, rows))
    }

    pub fn mode(&self, mode: GhosttyMode) -> Result<bool, Error> {
        let mut config = GhosttyTerminalModeConfig { mode, value: false };
        unsafe {
            self.get(
                GHOSTTY_TERMINAL_DATA_MODE,
                (&mut config as *mut GhosttyTerminalModeConfig).cast(),
            )?
        };
        Ok(config.value)
    }

    pub fn set_mode(&mut self, mode: GhosttyMode, value: bool) -> Result<(), Error> {
        unsafe {
            self.set_option(
                GHOSTTY_TERMINAL_OPT_MODE,
                (&GhosttyTerminalModeConfig { mode, value } as *const GhosttyTerminalModeConfig)
                    .cast(),
            )
        }
    }

    pub fn grid_ref(&self, point: GhosttyPoint) -> Result<GhosttyGridRef, Error> {
        let mut reference = GhosttyGridRef::default();
        check(unsafe { ghostty_terminal_grid_ref(self.raw, point, &mut reference) })?;
        Ok(reference)
    }

    pub fn select_all(&mut self) -> Result<(), Error> {
        let mut selection = GhosttySelection::default();
        check(unsafe { ghostty_terminal_select_all(self.raw, &mut selection) })?;
        unsafe {
            self.set_option(
                GHOSTTY_TERMINAL_OPT_SELECTION,
                (&selection as *const GhosttySelection).cast(),
            )
        }
    }

    pub fn clear_selection(&mut self) -> Result<(), Error> {
        self.reset_selection_gesture();
        unsafe { self.set_option(GHOSTTY_TERMINAL_OPT_SELECTION, ptr::null()) }
    }

    /// # Safety
    /// The event's grid references and buffers must be valid and belong to this terminal.
    pub unsafe fn selection_gesture(
        &mut self,
        event: &SelectionEvent,
    ) -> Result<Option<GhosttySelection>, Error> {
        if self.gesture.is_null() {
            check(unsafe { ghostty_selection_gesture_new(ptr::null(), &mut self.gesture) })?;
        }
        let mut selection = GhosttySelection::default();
        let result = unsafe {
            ghostty_selection_gesture_event(self.gesture, self.raw, event.0, &mut selection)
        };
        optional(result, selection)
    }

    pub fn reset_selection_gesture(&mut self) {
        if !self.gesture.is_null() {
            unsafe { ghostty_selection_gesture_reset(self.gesture, self.raw) };
        }
    }

    /// # Safety
    /// `out` must match the requested data's type and borrow lifetime.
    pub unsafe fn selection_gesture_data(
        &self,
        data: GhosttySelectionGestureData,
        out: *mut c_void,
    ) -> Result<(), Error> {
        if self.gesture.is_null() {
            return Err(Error(GHOSTTY_NO_VALUE));
        }
        check(unsafe { ghostty_selection_gesture_get(self.gesture, self.raw, data, out) })
    }

    pub fn active_screen(&self) -> Result<GhosttyTerminalScreen, Error> {
        let mut screen = GHOSTTY_TERMINAL_SCREEN_PRIMARY;
        unsafe {
            self.get(
                GHOSTTY_TERMINAL_DATA_ACTIVE_SCREEN,
                (&mut screen as *mut GhosttyTerminalScreen).cast(),
            )?
        };
        Ok(screen)
    }

    pub fn selection(&self) -> Result<Option<GhosttySelection>, Error> {
        let mut selection = GhosttySelection::default();
        optional(
            unsafe {
                ghostty_terminal_get(
                    self.raw,
                    GHOSTTY_TERMINAL_DATA_SELECTION,
                    (&mut selection as *mut GhosttySelection).cast(),
                )
            },
            selection,
        )
    }

    pub fn coordinate(
        &self,
        point: GhosttyPoint,
        tag: GhosttyPointTag,
    ) -> Result<GhosttyPointCoordinate, Error> {
        let reference = self.grid_ref(point)?;
        let mut coordinate = GhosttyPointCoordinate::default();
        check(unsafe {
            ghostty_terminal_point_from_grid_ref(self.raw, &reference, tag, &mut coordinate)
        })?;
        Ok(coordinate)
    }

    pub fn selection_text(&self, trim: bool) -> Result<Option<Buffer>, Error> {
        let Some(selection) = self.selection()? else {
            return Ok(None);
        };
        let mut formatter = self.formatter()?;
        unsafe {
            formatter.set_option(
                GHOSTTY_FORMATTER_OPT_SELECTION,
                (&selection as *const GhosttySelection).cast(),
            )?;
            formatter.set_option(GHOSTTY_FORMATTER_OPT_UNWRAP, (&true as *const bool).cast())?;
            formatter.set_option(GHOSTTY_FORMATTER_OPT_TRIM, (&trim as *const bool).cast())?;
        }
        formatter.format().map(Some)
    }

    pub fn text(
        &self,
        start: GhosttyPoint,
        end: GhosttyPoint,
        unwrap: bool,
    ) -> Result<Buffer, Error> {
        let selection = GhosttySelection {
            start: self.grid_ref(start)?,
            end: self.grid_ref(end)?,
            rectangle: false,
        };
        let mut formatter = self.formatter()?;
        unsafe {
            formatter.set_option(
                GHOSTTY_FORMATTER_OPT_SELECTION,
                (&selection as *const GhosttySelection).cast(),
            )?;
            formatter.set_option(
                GHOSTTY_FORMATTER_OPT_UNWRAP,
                (&unwrap as *const bool).cast(),
            )?;
        }
        formatter.format()
    }

    pub fn hyperlink(&self, point: GhosttyPoint) -> Result<Option<String>, Error> {
        let reference = self.grid_ref(point)?;
        let mut len = 0;
        let result =
            unsafe { ghostty_grid_ref_hyperlink_uri(&reference, ptr::null_mut(), 0, &mut len) };
        // Ghostty reports an unlinked cell as SUCCESS with zero bytes.
        if result == GHOSTTY_NO_VALUE || (result == GHOSTTY_SUCCESS && len == 0) {
            return Ok(None);
        }
        if result != GHOSTTY_OUT_OF_SPACE {
            check(result)?;
        }
        let mut bytes = vec![0; len];
        check(unsafe {
            ghostty_grid_ref_hyperlink_uri(
                &reference,
                bytes.as_mut_ptr().cast(),
                bytes.len(),
                &mut len,
            )
        })?;
        bytes.truncate(len);
        Ok(Some(
            String::from_utf8(bytes).map_err(|_| Error(GHOSTTY_INVALID_VALUE))?,
        ))
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        self.decoder.take();
        unsafe {
            ghostty_search_free(self.search);
            if !self.gesture.is_null() {
                ghostty_selection_gesture_free(self.gesture, self.raw);
            }
            ghostty_terminal_free(self.raw);
        }
    }
}
