//! FFmpeg's log messages, routed so expected failures stay quiet.
//!
//! Checking whether an encoder works means opening encoders that fail on this machine
//! (NVIDIA's on an AMD laptop, for example), and FFmpeg reports each failure on stderr.
//! While [`capture`] runs, messages logged on that thread are collected instead, so they can
//! explain the failure in the probe result. Every other message goes to FFmpeg's default
//! logger as before (at the level [`crate::init`] set).
//!
//! One message is also read: the HEVC decoder says only here that it skipped part of a
//! picture (see [`crate::damage`]).

use std::cell::RefCell;
use std::ffi::CStr;
use std::os::raw::{c_char, c_int, c_void};

use ffmpeg_next::ffi;

use crate::convert::cstr;
use crate::damage::{SKIPPED_NAL, note_skipped_nal};

thread_local! {
    static CAPTURED: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Installs the routing callback. Called once from [`crate::init`].
pub(crate) fn install() {
    // SAFETY: `route` has the signature FFmpeg expects and is thread-safe.
    unsafe { ffi::av_log_set_callback(Some(route)) };
}

/// Runs `f` and returns its result with the warnings and errors FFmpeg logged on this thread
/// meanwhile, one per line, instead of printing them. Nests: an inner capture takes the
/// messages logged inside it.
pub(crate) fn capture<T>(f: impl FnOnce() -> T) -> (T, Vec<String>) {
    let outer = CAPTURED.with(|c| c.replace(Some(String::new())));
    let result = f();
    let text = CAPTURED.with(|c| c.replace(outer)).unwrap_or_default();
    let lines = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    (result, lines)
}

/// The most telling of captured `lines`, for an error message: the last one.
pub(crate) fn explain(lines: &[String]) -> Option<&str> {
    lines.last().map(String::as_str)
}

/// The log callback. Its last parameter is C's `va_list`, which the bindings spell per target
/// (a pointer on Windows and macOS, `*mut __va_list_tag` on x86-64 Linux, a struct on ARM
/// Linux), so it is generic: `install` instantiates it with exactly the type the bindings
/// declare, and FFmpeg's functions that take the list back are called through pointers
/// declared with that same type.
unsafe extern "C" fn route<V>(avcl: *mut c_void, level: c_int, fmt: *const c_char, vl: V) {
    if level == ffi::AV_LOG_WARNING && starts_with(fmt, SKIPPED_NAL) {
        // SAFETY: the callback's arguments, unused afterwards: formatting uses up the list.
        let line = unsafe { format_line(avcl, level, fmt, vl) };
        if let Some(text) = cstr(line.as_ptr()) {
            // SAFETY: `avcl` is the context FFmpeg logged with, on the thread that did.
            unsafe { note_skipped_nal(avcl, &text) };
        }
        // SAFETY: the finished text goes on through this callback like any other message.
        unsafe { ffi::av_log(avcl, level, c"%s".as_ptr(), line.as_ptr()) };
        return;
    }
    let capturing = CAPTURED.try_with(|c| c.borrow().is_some()).unwrap_or(false);
    if !capturing {
        // SAFETY: `av_log_default_callback` takes the callback's arguments, with `V` being
        // the bindings' type for its `va_list` parameter; forwarded unchanged.
        unsafe {
            let default: unsafe extern "C" fn(*mut c_void, c_int, *const c_char, V) =
                std::mem::transmute_copy(&(ffi::av_log_default_callback as *const c_void));
            default(avcl, level, fmt, vl);
        }
        return;
    }
    if level > ffi::AV_LOG_WARNING {
        return;
    }
    // SAFETY: the callback's arguments, unused afterwards.
    let line = unsafe { format_line(avcl, level, fmt, vl) };
    if let Some(text) = cstr(line.as_ptr()) {
        let _ = CAPTURED.try_with(|c| {
            if let Some(buf) = c.borrow_mut().as_mut() {
                buf.push_str(&text);
            }
        });
    }
}

/// Whether the C string `s` starts with `prefix`.
fn starts_with(s: *const c_char, prefix: &[u8]) -> bool {
    // SAFETY: FFmpeg's format strings are NUL-terminated.
    !s.is_null() && unsafe { CStr::from_ptr(s) }.to_bytes().starts_with(prefix)
}

/// A message's text, truncated to fit and NUL-terminated.
///
/// # Safety
///
/// The arguments of the log callback, with `V` being the bindings' type for its `va_list`
/// parameter. The list is used up.
unsafe fn format_line<V>(
    avcl: *mut c_void,
    level: c_int,
    fmt: *const c_char,
    vl: V,
) -> [c_char; 1024] {
    type FormatLine<V> = unsafe extern "C" fn(
        *mut c_void,
        c_int,
        *const c_char,
        V,
        *mut c_char,
        c_int,
        *mut c_int,
    ) -> c_int;
    let mut line = [0 as c_char; 1024];
    // No "[context @ address]" prefix: the caller knows the context.
    let mut print_prefix: c_int = 0;
    // SAFETY: `av_log_format_line2` takes these arguments; it formats into our buffer,
    // truncating and NUL-terminating.
    unsafe {
        let format_line: FormatLine<V> =
            std::mem::transmute_copy(&(ffi::av_log_format_line2 as *const c_void));
        format_line(
            avcl,
            level,
            fmt,
            vl,
            line.as_mut_ptr(),
            line.len() as c_int,
            &mut print_prefix,
        );
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captured_messages_are_returned_not_printed() {
        crate::init();
        let ((), lines) = capture(|| {
            // SAFETY: av_log with a plain format string and no arguments.
            unsafe {
                ffi::av_log(
                    std::ptr::null_mut(),
                    ffi::AV_LOG_ERROR,
                    c"something failed\n".as_ptr(),
                );
                ffi::av_log(
                    std::ptr::null_mut(),
                    ffi::AV_LOG_VERBOSE,
                    c"chatter\n".as_ptr(),
                );
            }
        });
        assert_eq!(lines, vec!["something failed".to_string()]);
        assert_eq!(explain(&lines), Some("something failed"));
        // Nothing left capturing on this thread.
        assert!(CAPTURED.with(|c| c.borrow().is_none()));
    }
}
