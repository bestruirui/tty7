use std::marker::PhantomData;
use std::slice;

use crate::*;

pub struct RenderState {
    raw: GhosttyRenderState,
    held_since: Option<std::time::Instant>,
}

unsafe impl Send for RenderState {}

impl RenderState {
    pub fn new() -> Result<Self, Error> {
        let mut raw = ptr::null_mut();
        check(unsafe { ghostty_render_state_new(ptr::null(), &mut raw) })?;
        Ok(Self {
            raw,
            held_since: None,
        })
    }

    /// # Safety
    /// `terminal` must be valid and exclusively held for this call or supplied by `render_hold`.
    pub unsafe fn hold(&mut self, terminal: GhosttyTerminal, held: bool) -> Result<(), Error> {
        if held {
            check(unsafe { ghostty_render_state_update(self.raw, terminal) })?;
            self.held_since = Some(std::time::Instant::now());
        } else {
            self.held_since = None;
        }
        Ok(())
    }

    pub fn hold_remaining(&self) -> Option<std::time::Duration> {
        self.held_since
            .map(|start| std::time::Duration::from_secs(1).saturating_sub(start.elapsed()))
    }

    pub fn release_hold(&mut self, terminal: &mut Terminal) -> Result<(), Error> {
        terminal.set_mode(GHOSTTY_MODE_SYNCHRONIZED_OUTPUT, false)?;
        self.held_since = None;
        Ok(())
    }

    pub fn update(&mut self, terminal: &mut Terminal) -> Result<(), Error> {
        if let Some(remaining) = self.hold_remaining() {
            if !remaining.is_zero() {
                return Ok(());
            }
            self.release_hold(terminal)?;
        }
        check(unsafe { ghostty_render_state_update(self.raw, terminal.raw) })
    }

    pub fn clean(&mut self) -> Result<(), Error> {
        check(unsafe { ghostty_render_state_clean(self.raw) })
    }

    pub fn overscan(&mut self, overscan: GhosttyRenderStateOverscan) -> Result<(), Error> {
        if self
            .hold_remaining()
            .is_some_and(|remaining| !remaining.is_zero())
        {
            return Ok(());
        }
        check(unsafe {
            ghostty_render_state_set(
                self.raw,
                GHOSTTY_RENDER_STATE_OPT_OVERSCAN,
                (&overscan as *const GhosttyRenderStateOverscan).cast(),
            )
        })
    }

    /// # Safety
    /// `out` must meet the requested data's type, capacity, and lifetime requirements.
    /// Iterators expire when this render state is updated or dropped.
    pub unsafe fn get(&self, data: GhosttyRenderStateData, out: *mut c_void) -> Result<(), Error> {
        check(unsafe { ghostty_render_state_get(self.raw, data, out) })
    }

    pub fn cursor(&self) -> Result<GhosttyRenderStateCursor, Error> {
        let mut cursor = GhosttyRenderStateCursor {
            size: size_of::<GhosttyRenderStateCursor>(),
            ..Default::default()
        };
        unsafe {
            self.get(
                GHOSTTY_RENDER_STATE_DATA_CURSOR,
                (&mut cursor as *mut GhosttyRenderStateCursor).cast(),
            )?
        };
        Ok(cursor)
    }

    pub fn colors(&self) -> Result<GhosttyRenderStateColors, Error> {
        let mut colors = GhosttyRenderStateColors {
            size: size_of::<GhosttyRenderStateColors>(),
            ..Default::default()
        };
        unsafe {
            self.get(
                GHOSTTY_RENDER_STATE_DATA_COLORS,
                (&mut colors as *mut GhosttyRenderStateColors).cast(),
            )?
        };
        Ok(colors)
    }

    pub fn rows(&self) -> Result<Rows<'_>, Error> {
        let mut rows = Rows {
            raw: ptr::null_mut(),
            state: PhantomData,
        };
        check(unsafe { ghostty_render_state_row_iterator_new(ptr::null(), &mut rows.raw) })?;
        unsafe {
            self.get(
                GHOSTTY_RENDER_STATE_DATA_ROW_ITERATOR,
                (&mut rows.raw as *mut GhosttyRenderStateRowIterator).cast(),
            )?
        };
        Ok(rows)
    }

    pub fn images(&self) -> Result<Images<'_>, Error> {
        let mut images = Images {
            raw: ptr::null_mut(),
            state: PhantomData,
        };
        check(unsafe { ghostty_render_state_image_iterator_new(ptr::null(), &mut images.raw) })?;
        unsafe {
            self.get(
                GHOSTTY_RENDER_STATE_DATA_IMAGE_ITERATOR,
                (&mut images.raw as *mut GhosttyRenderStateImageIterator).cast(),
            )?
        };
        Ok(images)
    }
}

impl Drop for RenderState {
    fn drop(&mut self) {
        unsafe { ghostty_render_state_free(self.raw) };
    }
}

pub struct Rows<'a> {
    raw: GhosttyRenderStateRowIterator,
    state: PhantomData<&'a RenderState>,
}

impl Rows<'_> {
    pub fn advance(&mut self) -> bool {
        unsafe { ghostty_render_state_row_iterator_next(self.raw) }
    }

    pub fn advance_dirty(&mut self) -> Option<u16> {
        let mut row = 0;
        unsafe { ghostty_render_state_row_iterator_next_dirty(self.raw, &mut row) }.then_some(row)
    }

    /// # Safety
    /// The iterator must be on a row. `out` must match the requested data's type and lifetime.
    pub unsafe fn get(
        &self,
        data: GhosttyRenderStateRowData,
        out: *mut c_void,
    ) -> Result<(), Error> {
        check(unsafe { ghostty_render_state_row_get(self.raw, data, out) })
    }

    /// # Safety
    /// The iterator must be on a valid row.
    pub unsafe fn cells(&self) -> Result<Cells<'_>, Error> {
        let mut cells = Cells {
            raw: ptr::null_mut(),
            row: PhantomData,
        };
        check(unsafe { ghostty_render_state_row_cells_new(ptr::null(), &mut cells.raw) })?;
        unsafe {
            self.get(
                GHOSTTY_RENDER_STATE_ROW_DATA_CELLS,
                (&mut cells.raw as *mut GhosttyRenderStateRowCells).cast(),
            )?
        };
        Ok(cells)
    }

    /// # Safety
    /// The iterator must be on a valid row.
    pub unsafe fn selection(&self) -> Result<Option<GhosttyRenderStateRowSelection>, Error> {
        let mut selection = GhosttyRenderStateRowSelection {
            size: size_of::<GhosttyRenderStateRowSelection>(),
            ..Default::default()
        };
        optional(
            unsafe {
                ghostty_render_state_row_get(
                    self.raw,
                    GHOSTTY_RENDER_STATE_ROW_DATA_SELECTION,
                    (&mut selection as *mut GhosttyRenderStateRowSelection).cast(),
                )
            },
            selection,
        )
    }
}

impl Drop for Rows<'_> {
    fn drop(&mut self) {
        unsafe { ghostty_render_state_row_iterator_free(self.raw) };
    }
}

pub struct Cells<'a> {
    raw: GhosttyRenderStateRowCells,
    row: PhantomData<&'a ()>,
}

impl Cells<'_> {
    pub fn advance(&mut self) -> bool {
        unsafe { ghostty_render_state_row_cells_next(self.raw) }
    }

    pub fn select(&mut self, column: u16) -> Result<(), Error> {
        check(unsafe { ghostty_render_state_row_cells_select(self.raw, column) })
    }

    /// # Safety
    /// The iterator must be on a cell. `out` must match the required type, capacity, and lifetime.
    pub unsafe fn get(
        &self,
        data: GhosttyRenderStateRowCellsData,
        out: *mut c_void,
    ) -> Result<(), Error> {
        check(unsafe { ghostty_render_state_row_cells_get(self.raw, data, out) })
    }

    /// # Safety
    /// The iterator must be on a valid cell.
    pub unsafe fn style(&self) -> Result<GhosttyStyle, Error> {
        let mut style = GhosttyStyle::default();
        unsafe {
            self.get(
                GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_STYLE,
                (&mut style as *mut GhosttyStyle).cast(),
            )?
        };
        Ok(style)
    }

    /// # Safety
    /// The iterator must be on a valid cell.
    pub unsafe fn text(&self, output: &mut Vec<u8>) -> Result<(), Error> {
        let mut buffer = GhosttyBuffer {
            ptr: output.as_mut_ptr(),
            cap: output.len(),
            len: 0,
        };
        let result = unsafe {
            ghostty_render_state_row_cells_get(
                self.raw,
                GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_GRAPHEMES_UTF8,
                (&mut buffer as *mut GhosttyBuffer).cast(),
            )
        };
        if result == GHOSTTY_OUT_OF_SPACE {
            output.resize(buffer.len, 0);
            buffer.ptr = output.as_mut_ptr();
            buffer.cap = output.len();
            unsafe {
                self.get(
                    GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_GRAPHEMES_UTF8,
                    (&mut buffer as *mut GhosttyBuffer).cast(),
                )?
            };
        } else {
            check(result)?;
        }
        output.truncate(buffer.len);
        Ok(())
    }
}

impl Drop for Cells<'_> {
    fn drop(&mut self) {
        unsafe { ghostty_render_state_row_cells_free(self.raw) };
    }
}

pub struct Images<'a> {
    raw: GhosttyRenderStateImageIterator,
    state: PhantomData<&'a RenderState>,
}

impl Images<'_> {
    pub fn advance(&mut self) -> bool {
        unsafe { ghostty_render_state_image_iterator_next(self.raw) }
    }

    /// # Safety
    /// The iterator must be on a valid placement. `out` must have the required type and capacity.
    pub unsafe fn get(
        &self,
        data: GhosttyRenderStateImageData,
        out: *mut c_void,
    ) -> Result<(), Error> {
        check(unsafe { ghostty_render_state_image_get(self.raw, data, out) })
    }
}

pub struct Image<'a> {
    raw: GhosttyKittyGraphicsImage,
    terminal: PhantomData<&'a Terminal>,
}

impl Terminal {
    pub fn animation_tick(&mut self, now_ms: u64) -> Result<Option<u64>, Error> {
        let mut graphics: GhosttyKittyGraphics = ptr::null_mut();
        unsafe {
            self.get(
                GHOSTTY_TERMINAL_DATA_KITTY_GRAPHICS,
                (&mut graphics as *mut GhosttyKittyGraphics).cast(),
            )?
        };
        let mut next_ms = 0;
        optional(
            unsafe { ghostty_kitty_graphics_animation_tick(graphics, now_ms, &mut next_ms) },
            next_ms,
        )
    }

    pub fn image(&self, id: u32) -> Result<Option<Image<'_>>, Error> {
        let mut graphics: GhosttyKittyGraphics = ptr::null_mut();
        unsafe {
            self.get(
                GHOSTTY_TERMINAL_DATA_KITTY_GRAPHICS,
                (&mut graphics as *mut GhosttyKittyGraphics).cast(),
            )?
        };
        let raw = unsafe { ghostty_kitty_graphics_image(graphics, id) };
        Ok((!raw.is_null()).then_some(Image {
            raw,
            terminal: PhantomData,
        }))
    }
}

impl Image<'_> {
    /// # Safety
    /// `out` must match the requested data's type and borrow lifetime.
    pub unsafe fn get(
        &self,
        data: GhosttyKittyGraphicsImageData,
        out: *mut c_void,
    ) -> Result<(), Error> {
        check(unsafe { ghostty_kitty_graphics_image_get(self.raw, data, out) })
    }

    pub fn pixels(&self) -> Result<Option<&[u8]>, Error> {
        let mut pixels = GhosttyString::default();
        let result = unsafe {
            ghostty_kitty_graphics_image_get(
                self.raw,
                GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_PIXELS,
                (&mut pixels as *mut GhosttyString).cast(),
            )
        };
        optional(result, pixels).map(|pixels| {
            pixels.map(|pixels| {
                if pixels.len == 0 {
                    &[][..]
                } else {
                    unsafe { slice::from_raw_parts(pixels.ptr, pixels.len) }
                }
            })
        })
    }
}

impl Drop for Images<'_> {
    fn drop(&mut self) {
        unsafe { ghostty_render_state_image_iterator_free(self.raw) };
    }
}
