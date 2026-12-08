use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;

/// Encodes a Windows string without a trailing NUL.
pub fn wide(value: impl AsRef<OsStr>) -> Vec<u16> {
    value.as_ref().encode_wide().collect()
}

/// Encodes a Windows string with one trailing NUL for Win32 APIs.
pub fn wide_z(value: impl AsRef<OsStr>) -> Vec<u16> {
    value.as_ref().encode_wide().chain([0]).collect()
}

/// Appends a CRT-quoted argument; the caller supplies separators and the final NUL.
pub fn push_quoted_arg(command_line: &mut Vec<u16>, arg: &OsStr) {
    command_line.push(b'"' as u16);
    let mut backslashes = 0usize;
    for unit in arg.encode_wide() {
        if unit == b'\\' as u16 {
            backslashes += 1;
            continue;
        }
        if unit == b'"' as u16 {
            command_line.extend(std::iter::repeat_n(b'\\' as u16, backslashes * 2 + 1));
            command_line.push(unit);
        } else {
            command_line.extend(std::iter::repeat_n(b'\\' as u16, backslashes));
            command_line.push(unit);
        }
        backslashes = 0;
    }
    // Backslashes immediately before the closing quote must be doubled so
    // they cannot escape that quote and merge adjacent arguments.
    command_line.extend(std::iter::repeat_n(b'\\' as u16, backslashes * 2));
    command_line.push(b'"' as u16);
}
