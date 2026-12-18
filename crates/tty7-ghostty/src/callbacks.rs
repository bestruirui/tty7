use crate::*;

pub trait Callbacks: Send + 'static {
    fn write_pty(&mut self, _bytes: &[u8]) {}
    fn bell(&mut self) {}
    fn title_changed(&mut self) {}
    fn pwd_changed(&mut self) {}
    fn semantic_prompt(&mut self, _event: &GhosttyTerminalSemanticPrompt) {}
    fn notification(&mut self, _event: &GhosttyTerminalDesktopNotification) {}
    fn progress_report(&mut self, _event: &GhosttyTerminalProgressReport) {}
    fn program_status(&mut self, _event: &GhosttyTerminalProgramStatus) {}
    fn clipboard_write(&mut self, _request: &GhosttyClipboardWrite) {}
    fn color_scheme(&mut self) -> Option<GhosttyColorScheme> {
        None
    }
    fn size(&mut self) -> Option<GhosttySizeReportSize> {
        None
    }
    /// # Safety
    /// `_terminal` is valid only during the callback. Capture render state without reentering writes.
    unsafe fn render_hold(&mut self, _terminal: GhosttyTerminal, _held: bool) {}
}

impl Terminal {
    pub fn set_callbacks(&mut self, callbacks: impl Callbacks) -> Result<(), Error> {
        let callbacks = self.callbacks.insert(Box::new(Box::new(callbacks)));
        let userdata = (&mut **callbacks as *mut Box<dyn Callbacks>).cast();
        unsafe {
            check(ghostty_terminal_set(
                self.raw,
                GHOSTTY_TERMINAL_OPT_USERDATA,
                userdata,
            ))?;
            for (option, callback) in [
                (GHOSTTY_TERMINAL_OPT_WRITE_PTY, write_pty as *const c_void),
                (GHOSTTY_TERMINAL_OPT_BELL, bell as *const c_void),
                (
                    GHOSTTY_TERMINAL_OPT_TITLE_CHANGED,
                    title_changed as *const c_void,
                ),
                (
                    GHOSTTY_TERMINAL_OPT_PWD_CHANGED,
                    pwd_changed as *const c_void,
                ),
                (
                    GHOSTTY_TERMINAL_OPT_SEMANTIC_PROMPT,
                    semantic_prompt as *const c_void,
                ),
                (
                    GHOSTTY_TERMINAL_OPT_DESKTOP_NOTIFICATION,
                    notification as *const c_void,
                ),
                (
                    GHOSTTY_TERMINAL_OPT_PROGRESS_REPORT,
                    progress_report as *const c_void,
                ),
                (
                    GHOSTTY_TERMINAL_OPT_PROGRAM_STATUS,
                    program_status as *const c_void,
                ),
                (
                    GHOSTTY_TERMINAL_OPT_CLIPBOARD_WRITE,
                    clipboard_write as *const c_void,
                ),
                (
                    GHOSTTY_TERMINAL_OPT_COLOR_SCHEME,
                    color_scheme as *const c_void,
                ),
                (GHOSTTY_TERMINAL_OPT_SIZE, size as *const c_void),
                (
                    GHOSTTY_TERMINAL_OPT_RENDER_HOLD,
                    render_hold as *const c_void,
                ),
            ] {
                check(ghostty_terminal_set(self.raw, option, callback))?;
            }
        }
        Ok(())
    }
}

unsafe extern "C" fn write_pty(
    _: GhosttyTerminal,
    userdata: *mut c_void,
    bytes: *const u8,
    len: usize,
) {
    let bytes = if len == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(bytes, len) }
    };
    unsafe { &mut *userdata.cast::<Box<dyn Callbacks>>() }.write_pty(bytes);
}

unsafe extern "C" fn bell(_: GhosttyTerminal, userdata: *mut c_void) {
    unsafe { &mut *userdata.cast::<Box<dyn Callbacks>>() }.bell();
}

unsafe extern "C" fn title_changed(_: GhosttyTerminal, userdata: *mut c_void) {
    unsafe { &mut *userdata.cast::<Box<dyn Callbacks>>() }.title_changed();
}

unsafe extern "C" fn pwd_changed(_: GhosttyTerminal, userdata: *mut c_void) {
    unsafe { &mut *userdata.cast::<Box<dyn Callbacks>>() }.pwd_changed();
}

unsafe extern "C" fn semantic_prompt(
    _: GhosttyTerminal,
    userdata: *mut c_void,
    event: *const GhosttyTerminalSemanticPrompt,
) {
    unsafe { &mut *userdata.cast::<Box<dyn Callbacks>>() }.semantic_prompt(unsafe { &*event });
}

unsafe extern "C" fn notification(
    _: GhosttyTerminal,
    userdata: *mut c_void,
    event: *const GhosttyTerminalDesktopNotification,
) {
    unsafe { &mut *userdata.cast::<Box<dyn Callbacks>>() }.notification(unsafe { &*event });
}

unsafe extern "C" fn progress_report(
    _: GhosttyTerminal,
    userdata: *mut c_void,
    event: *const GhosttyTerminalProgressReport,
) {
    unsafe { &mut *userdata.cast::<Box<dyn Callbacks>>() }.progress_report(unsafe { &*event });
}

unsafe extern "C" fn program_status(
    _: GhosttyTerminal,
    userdata: *mut c_void,
    event: *const GhosttyTerminalProgramStatus,
) {
    unsafe { &mut *userdata.cast::<Box<dyn Callbacks>>() }.program_status(unsafe { &*event });
}

unsafe extern "C" fn clipboard_write(
    _: GhosttyTerminal,
    userdata: *mut c_void,
    request: *const GhosttyClipboardWrite,
) {
    unsafe { &mut *userdata.cast::<Box<dyn Callbacks>>() }.clipboard_write(unsafe { &*request });
}

unsafe extern "C" fn color_scheme(
    _: GhosttyTerminal,
    userdata: *mut c_void,
    scheme: *mut GhosttyColorScheme,
) -> bool {
    match unsafe { &mut *userdata.cast::<Box<dyn Callbacks>>() }.color_scheme() {
        Some(value) => {
            unsafe { *scheme = value };
            true
        }
        None => false,
    }
}

unsafe extern "C" fn size(
    _: GhosttyTerminal,
    userdata: *mut c_void,
    size: *mut GhosttySizeReportSize,
) -> bool {
    match unsafe { &mut *userdata.cast::<Box<dyn Callbacks>>() }.size() {
        Some(value) => {
            unsafe { *size = value };
            true
        }
        None => false,
    }
}

unsafe extern "C" fn render_hold(terminal: GhosttyTerminal, userdata: *mut c_void, held: bool) {
    unsafe { (&mut *userdata.cast::<Box<dyn Callbacks>>()).render_hold(terminal, held) };
}
