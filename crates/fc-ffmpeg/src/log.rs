//! FFmpeg's log messages, routed so expected failures stay quiet.
//!
//! Checking whether an encoder works means opening encoders that fail on this machine
//! (NVIDIA's on an AMD laptop, for example), and FFmpeg reports each failure on stderr.
//! While [`capture`] runs, messages logged on that thread are collected instead, so they can
//! explain the failure in the probe result. Every other message goes to FFmpeg's default
//! logger as before (at the level [`crate::init`] set).

use std::cell::RefCell;
use std::os::raw::{c_char, c_int, c_void};

use ffmpeg_next::ffi;

use crate::convert::cstr;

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

unsafe extern "C" fn route(avcl: *mut c_void, level: c_int, fmt: *const c_char, vl: ffi::va_list) {
    let capturing = CAPTURED.try_with(|c| c.borrow().is_some()).unwrap_or(false);
    if !capturing {
        // SAFETY: forwarding FFmpeg's own arguments unchanged.
        unsafe { ffi::av_log_default_callback(avcl, level, fmt, vl) };
        return;
    }
    if level > ffi::AV_LOG_WARNING {
        return;
    }
    let mut line = [0 as c_char; 1024];
    // No "[context @ address]" prefix: the caller knows the context.
    let mut print_prefix = 0;
    // SAFETY: formats into our buffer; FFmpeg truncates and NUL-terminates.
    unsafe {
        ffi::av_log_format_line2(
            avcl,
            level,
            fmt,
            vl,
            line.as_mut_ptr(),
            line.len() as c_int,
            &mut print_prefix,
        )
    };
    if let Some(text) = cstr(line.as_ptr()) {
        let _ = CAPTURED.try_with(|c| {
            if let Some(buf) = c.borrow_mut().as_mut() {
                buf.push_str(&text);
            }
        });
    }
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
