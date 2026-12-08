use std::marker::PhantomData;

use crate::*;

impl Terminal {
    pub fn paste_text(
        &mut self,
        source: GhosttyPasteSource,
        data: &[u8],
        allow_unsafe: bool,
    ) -> Result<bool, Error> {
        unsafe extern "C" fn read(
            data: *mut c_void,
            _: GhosttyString,
            writer: GhosttyWriter,
        ) -> bool {
            let bytes = unsafe { &*data.cast::<&[u8]>() };
            bytes.is_empty()
                || unsafe { writer.write.unwrap()(writer.userdata, bytes.as_ptr(), bytes.len()) }
        }
        let mime = GhosttyString {
            ptr: b"text/plain".as_ptr(),
            len: 10,
        };
        let paste = GhosttyPaste {
            size: size_of::<GhosttyPaste>(),
            location: GHOSTTY_CLIPBOARD_LOCATION_STANDARD,
            source,
            mimes: &mime,
            mimes_len: 1,
            reader: GhosttyMimeReader {
                read: Some(read),
                userdata: (&data as *const &[u8]).cast_mut().cast(),
            },
            allow_unsafe,
        };
        let mut pasted = false;
        check(unsafe { ghostty_terminal_paste(self.raw, &paste, &mut pasted) })?;
        Ok(pasted)
    }
}

pub fn color_scheme_report_encode(scheme: GhosttyColorScheme) -> Result<Vec<u8>, Error> {
    let mut output = Vec::new();
    encode(&mut output, |buffer, capacity, written| unsafe {
        ghostty_color_scheme_report_encode(scheme, buffer, capacity, written)
    })?;
    Ok(output)
}

pub fn focus_encode(event: GhosttyFocusEvent) -> Result<Vec<u8>, Error> {
    let mut output = Vec::new();
    encode(&mut output, |buffer, capacity, written| unsafe {
        ghostty_focus_encode(event, buffer, capacity, written)
    })?;
    Ok(output)
}

fn encode(
    output: &mut Vec<u8>,
    mut call: impl FnMut(*mut u8, usize, *mut usize) -> GhosttyResult,
) -> Result<(), Error> {
    let mut written = 0;
    let result = call(output.as_mut_ptr(), output.len(), &mut written);
    if result == GHOSTTY_OUT_OF_SPACE {
        output.resize(written, 0);
        check(call(output.as_mut_ptr(), output.len(), &mut written))?;
    } else {
        check(result)?;
    }
    output.truncate(written);
    Ok(())
}

pub struct KeyEvent<'a> {
    raw: GhosttyKeyEvent,
    text: PhantomData<&'a str>,
}

impl<'a> KeyEvent<'a> {
    pub fn new(
        action: GhosttyKeyAction,
        key: GhosttyKey,
        mods: GhosttyMods,
        text: &'a str,
    ) -> Result<Self, Error> {
        let mut event = Self {
            raw: ptr::null_mut(),
            text: PhantomData,
        };
        unsafe {
            check(ghostty_key_event_new(ptr::null(), &mut event.raw))?;
            check(ghostty_key_event_set_action(event.raw, action))?;
            check(ghostty_key_event_set_key(event.raw, key))?;
            check(ghostty_key_event_set_mods(event.raw, mods))?;
            check(ghostty_key_event_set_utf8(
                event.raw,
                GhosttyString {
                    ptr: text.as_ptr(),
                    len: text.len(),
                },
            ))?;
        }
        Ok(event)
    }

    pub fn as_raw(&self) -> GhosttyKeyEvent {
        self.raw
    }

    pub fn set_unshifted_codepoint(&mut self, codepoint: char) -> Result<(), Error> {
        check(unsafe { ghostty_key_event_set_unshifted_codepoint(self.raw, u32::from(codepoint)) })
    }
}

impl Drop for KeyEvent<'_> {
    fn drop(&mut self) {
        unsafe { ghostty_key_event_free(self.raw) };
    }
}

pub struct KeyEncoder(GhosttyKeyEncoder);

impl KeyEncoder {
    pub fn new() -> Result<Self, Error> {
        let mut raw = ptr::null_mut();
        check(unsafe { ghostty_key_encoder_new(ptr::null(), &mut raw) })?;
        Ok(Self(raw))
    }

    pub fn set_from_terminal(&mut self, terminal: &Terminal) -> Result<(), Error> {
        check(unsafe { ghostty_key_encoder_set_from_terminal(self.0, terminal.raw) })
    }

    /// # Safety
    /// `value` must point to the type required by `option`.
    pub unsafe fn set_option(
        &mut self,
        option: GhosttyKeyEncoderOption,
        value: *const c_void,
    ) -> Result<(), Error> {
        check(unsafe { ghostty_key_encoder_set(self.0, option, value) })
    }

    pub fn encode(&mut self, event: &KeyEvent<'_>, output: &mut Vec<u8>) -> Result<(), Error> {
        encode(output, |buffer, len, written| unsafe {
            ghostty_key_encoder_encode(self.0, event.raw, buffer, len, written)
        })
    }
}

impl Drop for KeyEncoder {
    fn drop(&mut self) {
        unsafe { ghostty_key_encoder_free(self.0) };
    }
}

pub struct MouseEvent(GhosttyMouseEvent);

impl MouseEvent {
    pub fn new(
        action: GhosttyMouseAction,
        button: Option<GhosttyMouseButton>,
        mods: GhosttyMods,
        position: GhosttyMousePosition,
    ) -> Result<Self, Error> {
        let mut event = Self(ptr::null_mut());
        unsafe {
            check(ghostty_mouse_event_new(ptr::null(), &mut event.0))?;
            check(ghostty_mouse_event_set_action(event.0, action))?;
            if let Some(button) = button {
                check(ghostty_mouse_event_set_button(event.0, button))?;
            }
            check(ghostty_mouse_event_set_mods(event.0, mods))?;
            check(ghostty_mouse_event_set_position(event.0, position))?;
        }
        Ok(event)
    }
}

impl Drop for MouseEvent {
    fn drop(&mut self) {
        unsafe { ghostty_mouse_event_free(self.0) };
    }
}

pub struct MouseEncoder(GhosttyMouseEncoder);

impl MouseEncoder {
    pub fn new() -> Result<Self, Error> {
        let mut raw = ptr::null_mut();
        check(unsafe { ghostty_mouse_encoder_new(ptr::null(), &mut raw) })?;
        Ok(Self(raw))
    }

    pub fn set_from_terminal(&mut self, terminal: &Terminal) -> Result<(), Error> {
        check(unsafe { ghostty_mouse_encoder_set_from_terminal(self.0, terminal.raw) })
    }

    /// # Safety
    /// `value` must point to the type required by `option`.
    pub unsafe fn set_option(
        &mut self,
        option: GhosttyMouseEncoderOption,
        value: *const c_void,
    ) -> Result<(), Error> {
        check(unsafe { ghostty_mouse_encoder_set(self.0, option, value) })
    }

    /// Sets the rendered terminal size context used to map surface positions into cell coordinates.
    pub fn set_size(
        &mut self,
        screen_width: u32,
        screen_height: u32,
        cell_width: u32,
        cell_height: u32,
    ) -> Result<(), Error> {
        let size = GhosttyMouseEncoderSize {
            size: size_of::<GhosttyMouseEncoderSize>(),
            screen_width,
            screen_height,
            cell_width,
            cell_height,
            ..Default::default()
        };
        unsafe {
            self.set_option(
                GHOSTTY_MOUSE_ENCODER_OPT_SIZE,
                (&size as *const GhosttyMouseEncoderSize).cast(),
            )
        }
    }

    pub fn encode(&mut self, event: &MouseEvent, output: &mut Vec<u8>) -> Result<(), Error> {
        encode(output, |buffer, len, written| unsafe {
            ghostty_mouse_encoder_encode(self.0, event.0, buffer, len, written)
        })
    }

    pub fn reset(&mut self) -> Result<(), Error> {
        check(unsafe { ghostty_mouse_encoder_reset(self.0) })
    }
}

impl Drop for MouseEncoder {
    fn drop(&mut self) {
        unsafe { ghostty_mouse_encoder_free(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mouse_encoder_encodes_motion_and_press_with_size() {
        let mut term = Terminal::new(80, 24).unwrap();
        // Enable mode 1003 (any-event mouse tracking) and mode 1006 (SGR format).
        term.write(b"\x1b[?1003;1006h");

        let mut encoder = MouseEncoder::new().unwrap();
        encoder.set_from_terminal(&term).unwrap();
        let (cols, rows) = term.size().unwrap();
        encoder.set_size(cols as u32, rows as u32, 1, 1).unwrap();

        let motion = MouseEvent::new(
            GHOSTTY_MOUSE_ACTION_MOTION,
            None,
            0,
            GhosttyMousePosition { x: 4.5, y: 2.5 },
        )
        .unwrap();
        let mut bytes = Vec::new();
        encoder.encode(&motion, &mut bytes).unwrap();
        assert_eq!(bytes, b"\x1b[<35;5;3M");

        let press = MouseEvent::new(
            GHOSTTY_MOUSE_ACTION_PRESS,
            Some(GHOSTTY_MOUSE_BUTTON_LEFT),
            0,
            GhosttyMousePosition { x: 4.5, y: 2.5 },
        )
        .unwrap();
        bytes.clear();
        encoder.encode(&press, &mut bytes).unwrap();
        assert_eq!(bytes, b"\x1b[<0;5;3M");
    }
}
