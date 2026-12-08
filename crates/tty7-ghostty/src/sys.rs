use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::OnceLock;

use crate::*;

pub(crate) fn init() -> Result<(), Error> {
    static INITIALIZED: OnceLock<Result<(), Error>> = OnceLock::new();
    *INITIALIZED.get_or_init(|| {
        check(unsafe { ghostty_sys_set(GHOSTTY_SYS_OPT_DECODE_PNG, decode_png as *const c_void) })
    })
}

unsafe extern "C" fn decode_png(
    _: *mut c_void,
    allocator: *const GhosttyAllocator,
    data: *const u8,
    len: usize,
    out: *mut GhosttySysImage,
) -> bool {
    catch_unwind(AssertUnwindSafe(|| {
        let bytes = unsafe { std::slice::from_raw_parts(data, len) };
        let Ok(image) = image::load_from_memory_with_format(bytes, image::ImageFormat::Png) else {
            return false;
        };
        let pixels = image.into_rgba8();
        let buffer = unsafe { ghostty_alloc(allocator, pixels.len()) };
        if buffer.is_null() {
            return false;
        }
        unsafe {
            std::ptr::copy_nonoverlapping(pixels.as_ptr(), buffer.cast(), pixels.len());
            (*out).width = pixels.width();
            (*out).height = pixels.height();
            (*out).data = buffer.cast();
            (*out).data_len = pixels.len();
        }
        true
    }))
    .unwrap_or(false)
}
