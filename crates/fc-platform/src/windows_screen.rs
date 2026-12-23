//! Keeping the screen on, with a power request of the process.
//!
//! `powercfg /requests` (as administrator) lists it with its reason while it is held.

use std::io;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Power::{
    PowerClearRequest, PowerCreateRequest, PowerRequestDisplayRequired, PowerRequestSystemRequired,
    PowerSetRequest,
};
use windows_sys::Win32::System::SystemServices::POWER_REQUEST_CONTEXT_VERSION;
use windows_sys::Win32::System::Threading::{
    POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0,
};

/// The screen, and the computer staying awake: Windows takes them as two requests.
const KINDS: [i32; 2] = [PowerRequestDisplayRequired, PowerRequestSystemRequired];

/// In force until dropped.
#[derive(Debug)]
pub struct ScreenRequest {
    request: HANDLE,
    /// Windows doesn't say whether it copies the text.
    _reason: Vec<u16>,
}

// SAFETY: a power request belongs to the process: any thread may change and close it.
unsafe impl Send for ScreenRequest {}

impl ScreenRequest {
    pub fn new(reason: &str) -> io::Result<ScreenRequest> {
        let mut reason: Vec<u16> = reason.encode_utf16().chain([0]).collect();
        let context = REASON_CONTEXT {
            Version: POWER_REQUEST_CONTEXT_VERSION,
            Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
            Reason: REASON_CONTEXT_0 {
                SimpleReasonString: reason.as_mut_ptr(),
            },
        };
        // SAFETY: `context` is complete for its flags and its text ends with a zero.
        let request = unsafe { PowerCreateRequest(&context) };
        if request.is_null() || request == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let request = ScreenRequest {
            request,
            _reason: reason,
        };
        for kind in KINDS {
            // SAFETY: the request was just created and is open.
            if unsafe { PowerSetRequest(request.request, kind) } == 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(request)
    }
}

impl Drop for ScreenRequest {
    fn drop(&mut self) {
        // SAFETY: the request is open and closed here, once. Clearing what wasn't set does
        // nothing.
        unsafe {
            for kind in KINDS {
                PowerClearRequest(self.request, kind);
            }
            CloseHandle(self.request);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_screen_can_be_asked_for_again_and_twice() {
        let first = ScreenRequest::new("Playing a film").unwrap();
        let second = ScreenRequest::new("Playing it again").unwrap();
        drop(first);
        drop(second);
        ScreenRequest::new("Más").unwrap();
    }
}
