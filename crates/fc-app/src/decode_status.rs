//! What the status bar says about the frame on screen: its source, how it was decoded, and
//! while playback can't keep up, what it did about that and what the user can do.

use fc_media::FallbackCause;

/// The frame on screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodeStatus {
    /// `Proxy`, or `Original` with the reason when the viewer prefers proxies. Unknown for a
    /// clip the library doesn't know.
    pub source: Option<String>,
    pub size: (u32, u32),
    pub gpu: bool,
    /// Why not on the GPU, or why its frames were copied through memory.
    pub fallback: Option<FallbackCause>,
    /// The lines the preview was stepped down to, while playing.
    pub preview: Option<u32>,
    /// Playing drops frames although the preview was stepped down.
    pub dropping: bool,
    /// The viewer shows an original because the user asked for originals, and the clip has a
    /// proxy that can be used.
    pub proxy_at_hand: bool,
}

impl DecodeStatus {
    /// `Proxy 1920×1080 · GPU decode`.
    pub fn text(&self) -> String {
        let (w, h) = self.size;
        let mut text = match &self.source {
            Some(s) => format!("{s} {w}\u{d7}{h}"),
            None => format!("{w}\u{d7}{h}"),
        };
        text += if self.gpu {
            " \u{b7} GPU decode"
        } else {
            " \u{b7} CPU decode"
        };
        if let Some(lines) = self.preview {
            text += &format!(" \u{b7} preview {lines}p");
        }
        if self.dropping {
            text += " \u{b7} dropping frames";
        }
        text
    }

    /// The tooltip. `adapter` is the graphics card, if known.
    pub fn help(&self, adapter: Option<&str>) -> String {
        let card = adapter.unwrap_or("the graphics card");
        let why = self.fallback.map(|cause| match cause {
            FallbackCause::Format => format!("{card} can't decode this file's format"),
            FallbackCause::NoDevice => "no graphics card here decodes video".to_string(),
            FallbackCause::Failed => format!("{card} failed on a picture of this file"),
            FallbackCause::NotShared => format!("{card} can't decode for the viewer directly"),
        });
        let mut help = match (self.gpu, why) {
            (true, None) => {
                let on = adapter.map_or_else(String::new, |a| format!(" on {a}"));
                format!("The frame on screen: its source and how it was decoded{on}")
            }
            (true, Some(why)) => {
                format!("Decoded on the GPU, then copied through memory: {why}")
            }
            (false, None) => "The frame on screen: its source and how it was decoded".to_string(),
            (false, Some(why)) => format!("Decoded on the CPU: {why}"),
        };
        if self.dropping && self.proxy_at_hand {
            help += ". Switch the viewer to Camera proxy for smooth playback.";
        }
        help
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropped_frames_are_said_with_what_helps() {
        let steady = DecodeStatus {
            source: Some("Original".into()),
            size: (3840, 2160),
            gpu: true,
            fallback: None,
            preview: None,
            dropping: false,
            proxy_at_hand: true,
        };
        assert_eq!(steady.text(), "Original 3840×2160 · GPU decode");
        let plain = "The frame on screen: its source and how it was decoded on Card";
        assert_eq!(steady.help(Some("Card")), plain);
        let dropping = DecodeStatus {
            preview: Some(720),
            dropping: true,
            ..steady.clone()
        };
        assert_eq!(
            dropping.text(),
            "Original 3840×2160 · GPU decode · preview 720p · dropping frames"
        );
        assert_eq!(
            dropping.help(Some("Card")),
            format!("{plain}. Switch the viewer to Camera proxy for smooth playback.")
        );
        // Nothing to switch to: only what happens is said.
        let stuck = DecodeStatus {
            source: Some("Proxy".into()),
            gpu: false,
            proxy_at_hand: false,
            ..dropping
        };
        assert_eq!(
            stuck.text(),
            "Proxy 3840×2160 · CPU decode · preview 720p · dropping frames"
        );
        assert!(!stuck.help(None).contains("Switch"));
        let unknown = DecodeStatus {
            source: None,
            ..steady
        };
        assert_eq!(unknown.text(), "3840×2160 · GPU decode");
    }

    #[test]
    fn the_tooltip_says_why_the_cpu_decodes() {
        let mut status = DecodeStatus {
            source: Some("Original".into()),
            size: (3840, 2160),
            gpu: false,
            fallback: Some(FallbackCause::Format),
            preview: None,
            dropping: false,
            proxy_at_hand: true,
        };
        assert_eq!(
            status.help(Some("Card")),
            "Decoded on the CPU: Card can't decode this file's format"
        );
        assert_eq!(
            status.help(None),
            "Decoded on the CPU: the graphics card can't decode this file's format"
        );
        status.dropping = true;
        assert_eq!(
            status.help(Some("Card")),
            "Decoded on the CPU: Card can't decode this file's format. \
             Switch the viewer to Camera proxy for smooth playback."
        );
        status.dropping = false;
        status.fallback = Some(FallbackCause::NoDevice);
        assert_eq!(
            status.help(None),
            "Decoded on the CPU: no graphics card here decodes video"
        );
        // The CPU was asked for: there is no reason to give, and no card did it.
        status.fallback = None;
        assert!(!status.help(Some("Card")).contains("Card"));
        // Hardware frames that go through memory are no CPU decode.
        status.gpu = true;
        status.fallback = Some(FallbackCause::NotShared);
        assert_eq!(status.text(), "Original 3840×2160 · GPU decode");
        assert_eq!(
            status.help(Some("Card")),
            "Decoded on the GPU, then copied through memory: \
             Card can't decode for the viewer directly"
        );
    }
}
