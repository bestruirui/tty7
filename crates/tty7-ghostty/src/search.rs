use std::marker::PhantomData;

use crate::*;

pub struct Search<'a> {
    raw: GhosttySearch,
    terminal: PhantomData<&'a mut Terminal>,
}

impl Terminal {
    pub fn search(&mut self) -> Result<Search<'_>, Error> {
        if self.search.is_null() {
            check(unsafe { ghostty_search_new(ptr::null(), &mut self.search, self.raw) })?;
        }
        Ok(Search {
            raw: self.search,
            terminal: PhantomData,
        })
    }
}

impl Search<'_> {
    pub fn set_needle(&mut self, needle: &str) -> Result<(), Error> {
        let needle = GhosttyString {
            ptr: needle.as_ptr(),
            len: needle.len(),
        };
        check(unsafe {
            ghostty_search_set(
                self.raw,
                GHOSTTY_SEARCH_OPT_NEEDLE,
                (&needle as *const GhosttyString).cast(),
            )
        })
    }

    pub fn feed(&mut self) -> Result<(), Error> {
        check(unsafe { ghostty_search_feed(self.raw) })
    }

    pub fn tick(&mut self) -> Result<GhosttySearchStatus, Error> {
        let mut status = GHOSTTY_SEARCH_STATUS_RUNNING;
        check(unsafe { ghostty_search_tick(self.raw, &mut status) })?;
        Ok(status)
    }

    pub fn run(&mut self) -> Result<(), Error> {
        check(unsafe { ghostty_search_run(self.raw) })
    }

    pub fn select_next(&mut self) -> Result<bool, Error> {
        match unsafe { ghostty_search_select_next(self.raw) } {
            GHOSTTY_SUCCESS => Ok(true),
            GHOSTTY_NO_VALUE => Ok(false),
            error => Err(Error(error)),
        }
    }

    pub fn select_prev(&mut self) -> Result<bool, Error> {
        match unsafe { ghostty_search_select_prev(self.raw) } {
            GHOSTTY_SUCCESS => Ok(true),
            GHOSTTY_NO_VALUE => Ok(false),
            error => Err(Error(error)),
        }
    }

    /// # Safety
    /// `out` must meet the type, capacity, and grid reference lifetime requirements of `data`.
    pub unsafe fn get(&self, data: GhosttySearchData, out: *mut c_void) -> Result<(), Error> {
        check(unsafe { ghostty_search_get(self.raw, data, out) })
    }

    pub fn matches(
        &self,
        viewport_only: bool,
        output: &mut Vec<GhosttySelection>,
    ) -> Result<(), Error> {
        let data = if viewport_only {
            GHOSTTY_SEARCH_DATA_VIEWPORT_MATCHES
        } else {
            GHOSTTY_SEARCH_DATA_MATCHES
        };
        let mut buffer = GhosttySelectionBuffer {
            ptr: output.as_mut_ptr(),
            cap: output.len(),
            len: 0,
        };
        let result = unsafe {
            ghostty_search_get(
                self.raw,
                data,
                (&mut buffer as *mut GhosttySelectionBuffer).cast(),
            )
        };
        if result == GHOSTTY_OUT_OF_SPACE {
            output.resize(buffer.len, GhosttySelection::default());
            buffer.ptr = output.as_mut_ptr();
            buffer.cap = output.len();
            unsafe { self.get(data, (&mut buffer as *mut GhosttySelectionBuffer).cast())? };
        } else {
            check(result)?;
        }
        output.truncate(buffer.len);
        Ok(())
    }
}
