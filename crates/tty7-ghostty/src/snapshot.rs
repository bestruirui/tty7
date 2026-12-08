use std::io::{Read, Write};
use std::marker::PhantomData;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::slice;

use crate::*;

pub struct Buffer {
    ptr: *mut u8,
    len: usize,
}

impl Buffer {
    fn allocate(
        call: impl FnOnce(*mut *mut u8, *mut usize) -> GhosttyResult,
    ) -> Result<Self, Error> {
        let mut buffer = Self {
            ptr: ptr::null_mut(),
            len: 0,
        };
        check(call(&mut buffer.ptr, &mut buffer.len))?;
        Ok(buffer)
    }
}

impl AsRef<[u8]> for Buffer {
    fn as_ref(&self) -> &[u8] {
        if self.len == 0 {
            &[]
        } else {
            unsafe { slice::from_raw_parts(self.ptr, self.len) }
        }
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe { ghostty_free(ptr::null(), self.ptr, self.len) };
        }
    }
}

// 内存由 Ghostty 独占分配，跨线程移动不改变分配器或指针的生命周期。
unsafe impl Send for Buffer {}
unsafe impl Sync for Buffer {}

unsafe extern "C" fn write_bytes<W: Write>(
    data: *mut c_void,
    bytes: *const u8,
    len: usize,
) -> bool {
    catch_unwind(AssertUnwindSafe(|| {
        unsafe { &mut *data.cast::<W>() }
            .write_all(unsafe { slice::from_raw_parts(bytes, len) })
            .is_ok()
    }))
    .unwrap_or(false)
}

pub struct SnapshotDecoder {
    raw: GhosttySnapshotDecoder,
    // 外层 Box 固定 userdata 地址，内层 trait object 保留读取器的 vtable。
    reader: Box<Box<dyn Read + Send>>,
}

unsafe extern "C" fn read_bytes(
    data: *mut c_void,
    buffer: *mut u8,
    capacity: usize,
    read: *mut usize,
) -> bool {
    catch_unwind(AssertUnwindSafe(|| {
        let source = unsafe { &mut *data.cast::<Box<dyn Read + Send>>() };
        let buffer = unsafe { slice::from_raw_parts_mut(buffer, capacity) };
        loop {
            match source.read(buffer) {
                Ok(len) if len <= capacity => {
                    unsafe { *read = len };
                    return true;
                }
                Ok(_) => return false,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return false,
            }
        }
    }))
    .unwrap_or(false)
}

impl SnapshotDecoder {
    /// 读取同步进行；Read 返回 0 表示永久 EOF，不能表示网络数据暂未到达。
    pub fn new(reader: impl Read + Send + 'static) -> Result<Self, Error> {
        crate::sys::init()?;
        let mut decoder = Self {
            raw: ptr::null_mut(),
            reader: Box::new(Box::new(reader)),
        };
        let source = GhosttyReader {
            read: Some(read_bytes),
            userdata: (&mut *decoder.reader as *mut Box<dyn Read + Send>).cast(),
        };
        check(unsafe { ghostty_snapshot_decoder_new(ptr::null(), &mut decoder.raw, source) })?;
        Ok(decoder)
    }

    /// # Safety
    /// value 必须符合 Ghostty 对 option 的类型和生命周期要求。
    pub unsafe fn set_option(
        &mut self,
        option: GhosttySnapshotDecoderOption,
        value: *const c_void,
    ) -> Result<(), Error> {
        check(unsafe { ghostty_snapshot_decoder_set(self.raw, option, value) })
    }

    pub fn ready(self) -> Result<Terminal, Error> {
        let mut raw = ptr::null_mut();
        check(unsafe { ghostty_snapshot_decoder_ready(self.raw, &mut raw) })?;
        Ok(Terminal {
            raw,
            search: ptr::null_mut(),
            gesture: ptr::null_mut(),
            decoder: Some(self),
            callbacks: None,
        })
    }

    pub fn decode(self) -> Result<Terminal, Error> {
        let mut raw = ptr::null_mut();
        check(unsafe { ghostty_snapshot_decoder_decode(self.raw, &mut raw) })?;
        Ok(Terminal {
            raw,
            search: ptr::null_mut(),
            gesture: ptr::null_mut(),
            decoder: None,
            callbacks: None,
        })
    }
}

impl Drop for SnapshotDecoder {
    fn drop(&mut self) {
        unsafe { ghostty_snapshot_decoder_free(self.raw) };
    }
}

impl Terminal {
    pub fn snapshot(&mut self) -> Result<Buffer, Error> {
        Buffer::allocate(|out, len| unsafe {
            ghostty_snapshot_encode_alloc(self.raw, ptr::null(), out, len)
        })
    }

    pub fn write_snapshot<W: Write>(&mut self, mut writer: W) -> Result<(), Error> {
        check(unsafe {
            ghostty_snapshot_encode(
                self.raw,
                GhosttyWriter {
                    write: Some(write_bytes::<W>),
                    userdata: (&mut writer as *mut W).cast(),
                },
            )
        })
    }

    pub fn decode_next(&mut self) -> Result<bool, Error> {
        let decoder = self.decoder.as_ref().ok_or(Error(GHOSTTY_INVALID_VALUE))?;
        match unsafe { ghostty_snapshot_decoder_next(decoder.raw) } {
            GHOSTTY_SUCCESS => Ok(true),
            GHOSTTY_NO_VALUE => Ok(false),
            error => Err(Error(error)),
        }
    }

    /// # Safety
    /// out 必须符合 Ghostty 对 data 的输出类型和容量要求。
    pub unsafe fn snapshot_data(
        &self,
        data: GhosttySnapshotDecoderData,
        out: *mut c_void,
    ) -> Result<(), Error> {
        let decoder = self.decoder.as_ref().ok_or(Error(GHOSTTY_INVALID_VALUE))?;
        check(unsafe { ghostty_snapshot_decoder_get(decoder.raw, data, out) })
    }

    pub fn finish_decode(&mut self) {
        self.decoder.take();
    }

    pub fn formatter(&self) -> Result<Formatter<'_>, Error> {
        let mut raw = ptr::null_mut();
        check(unsafe { ghostty_formatter_terminal_new(ptr::null(), &mut raw, self.raw) })?;
        Ok(Formatter {
            raw,
            terminal: PhantomData,
        })
    }
}

pub struct Formatter<'a> {
    raw: GhosttyFormatter,
    terminal: PhantomData<&'a Terminal>,
}

impl Formatter<'_> {
    /// # Safety
    /// value 必须符合 Ghostty 对 option 的要求；选择范围必须属于借用的终端且仍有效。
    pub unsafe fn set_option(
        &mut self,
        option: GhosttyFormatterOption,
        value: *const c_void,
    ) -> Result<(), Error> {
        check(unsafe { ghostty_formatter_set(self.raw, option, value) })
    }

    pub fn format(&mut self) -> Result<Buffer, Error> {
        Buffer::allocate(|out, len| unsafe {
            ghostty_formatter_format_alloc(self.raw, ptr::null(), out, len)
        })
    }

    pub fn write<W: Write>(&mut self, mut writer: W) -> Result<(), Error> {
        check(unsafe {
            ghostty_formatter_format(
                self.raw,
                GhosttyWriter {
                    write: Some(write_bytes::<W>),
                    userdata: (&mut writer as *mut W).cast(),
                },
            )
        })
    }
}

impl Drop for Formatter<'_> {
    fn drop(&mut self) {
        unsafe { ghostty_formatter_free(self.raw) };
    }
}
