//! When the graphics device stops working (a driver update or crash, a GPU that was unplugged),
//! the engine stops video and says so; sound and editing go on. The alert here stays up until
//! the viewer has a device again.

use std::rc::Rc;

use futures::StreamExt;
use futures::channel::mpsc;
use gpui::{Context, Task};

use crate::alerts::AlertKind;
use crate::playback::PlaybackHub;
use crate::workspace::Workspace;

/// What the alert says when the device was lost for `reason`.
fn video_stopped_text(reason: &str) -> String {
    format!(
        "The graphics device stopped working, so there is no video for now. Your project is \
         fine, and sound keeps playing. Press play or move the playhead to try again. If video \
         doesn't come back, save and restart Framecut. ({reason})"
    )
}

/// Keeps the alert in step with what `hub`'s engine reports.
pub(crate) fn watch(hub: Option<&Rc<PlaybackHub>>, cx: &mut Context<Workspace>) -> Task<()> {
    // Reports come from the engine's threads, each at most a few times per lost device.
    let (tx, mut rx) = mpsc::unbounded::<Option<String>>();
    if let Some(h) = hub {
        h.on_device_loss(move |reason| {
            let _ = tx.unbounded_send(reason.map(str::to_string));
        });
    }
    cx.spawn(async move |this, cx| {
        while let Some(reason) = rx.next().await {
            let updated = this.update(cx, |this, cx| {
                let changed = match &reason {
                    Some(reason) => {
                        log::warn!("the graphics device stopped working: {reason}");
                        let text = video_stopped_text(reason);
                        this.alerts.set(AlertKind::VideoStopped, text)
                    }
                    None => {
                        log::info!("video works again");
                        this.alerts.clear(AlertKind::VideoStopped)
                    }
                };
                if changed {
                    cx.notify();
                }
            });
            if updated.is_err() {
                break;
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_alert_says_what_still_works_and_why() {
        let text = video_stopped_text("device removed");
        assert!(text.contains("sound keeps playing") && text.ends_with("(device removed)"));
    }
}
