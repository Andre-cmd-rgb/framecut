//! When Framecut can't get as far as its window: it says so in a message of the system's, and
//! ends. Without that the process stayed behind with nothing to see and nothing to close, and
//! every further try left another one.
//!
//! Two ways lead here, both on the main thread: the window can't be opened ([`failed`]), and a
//! panic before it is open ([`install`]), such as GPUI finding no graphics device. A panic later
//! is the panic hook's alone (`diagnostics.rs`). Either way the session counts as crashed: the
//! next start offers the diagnostic report.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use fc_diag::Diagnostics;

/// The process's exit code after such a message. Framecut's launcher knows it, and adds no
/// message of its own (`fc_installer::APP_EXPLAINED`).
const EXPLAINED: i32 = 70;

/// The window is open: from here on it says what goes wrong.
static OPEN: AtomicBool = AtomicBool::new(false);

pub fn opened() {
    OPEN.store(true, Ordering::Release);
}

/// Watches for panics of this thread, the main one, until the window is open. Goes after the
/// hook of `diagnostics.rs`, which records them.
pub fn install() {
    let main = std::thread::current().id();
    let record = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        record(info);
        if !OPEN.load(Ordering::Acquire) && std::thread::current().id() == main {
            let payload = info.payload();
            let why = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str));
            end(why.unwrap_or("an internal error"));
        }
    }));
}

/// The window can't be opened: `why`.
pub fn failed(diag: Option<&Diagnostics>, why: &str) -> ! {
    if let Some(d) = diag {
        d.end_failed(&format!("can't open the main window: {why}"));
    }
    end(why)
}

fn end(why: &str) -> ! {
    crate::platform::tell(&message(why, crate::paths::logs_dir().as_deref()));
    std::process::exit(EXPLAINED)
}

fn message(why: &str, logs: Option<&Path>) -> String {
    let mut text = format!(
        "Framecut couldn't open its window, so it has closed. Your projects are as they were.\n\n\
         Please start it again. If this comes back, restart the computer and update the driver \
         of its graphics card.\n\nDetails: {why}"
    );
    if let Some(logs) = logs {
        text.push_str(&format!("\nLogs: {}", logs.display()));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_message_says_what_to_do_and_why() {
        let text = message("no adapter", Some(Path::new("/data/Logs")));
        assert!(
            text.starts_with("Framecut couldn't open its window"),
            "{text}"
        );
        assert!(text.contains("graphics card"), "{text}");
        assert!(
            text.ends_with("Details: no adapter\nLogs: /data/Logs"),
            "{text}"
        );
        assert!(message("no adapter", None).ends_with("Details: no adapter"));
    }
}
