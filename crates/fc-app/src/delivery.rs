//! The Deliver page's model: which export presets this machine can write.
//!
//! Checking a preset opens its encoders and encodes a test picture (about a second the first
//! time, then cached by the provider), so it runs on a background thread, only when the
//! Deliver page is opened, and again only if the sequence's frame rate changed.

use fc_core::FrameRate;
use fc_export::{Preset, PresetStatus, available_presets, export_threads};
use fc_media::{ChromaSubsampling, EncodePreferences};
use gpui::Context;

use crate::workspace::Workspace;

/// What is known about the presets on this machine.
#[derive(Debug, Clone, Default)]
pub enum PresetCheck {
    #[default]
    Unchecked,
    Checking(FrameRate),
    Done {
        rate: FrameRate,
        statuses: Vec<PresetStatus>,
    },
}

impl PresetCheck {
    /// The status of `preset`, once checked.
    pub fn status(&self, preset: Preset) -> Option<&PresetStatus> {
        match self {
            PresetCheck::Done { statuses, .. } => statuses.iter().find(|s| s.preset == preset),
            _ => None,
        }
    }

    pub fn is_checking(&self) -> bool {
        matches!(self, PresetCheck::Checking(_))
    }
}

/// `3840 × 2160 · HEVC · MP4` for a preset at `rate`.
pub fn preset_summary(preset: Preset, rate: FrameRate) -> String {
    let spec = preset.writer_spec(rate);
    let v = &spec.video;
    format!(
        "{} \u{00d7} {} \u{00b7} {} \u{00b7} {}",
        v.width,
        v.height,
        v.codec,
        preset.extension().to_uppercase()
    )
}

pub fn chroma_label(chroma: ChromaSubsampling) -> &'static str {
    match chroma {
        ChromaSubsampling::Cs420 => "4:2:0",
        ChromaSubsampling::Cs422 => "4:2:2",
        ChromaSubsampling::Cs444 => "4:4:4",
        ChromaSubsampling::None => "",
    }
}

impl Workspace {
    /// The preset the Deliver page has chosen.
    pub fn chosen_preset(&self) -> Preset {
        Preset::ALL[self.export_preset.min(Preset::ALL.len() - 1)]
    }

    /// Checks the presets against this machine's encoders, unless that is done or running for
    /// the sequence's frame rate.
    pub fn check_export_presets(&mut self, cx: &mut Context<Self>) {
        let rate = self.rate();
        match &self.presets {
            PresetCheck::Checking(r) | PresetCheck::Done { rate: r, .. } if *r == rate => return,
            _ => {}
        }
        self.presets = PresetCheck::Checking(rate);
        let providers = self.providers.clone();
        let prefs = EncodePreferences {
            max_threads: export_threads(&self.power),
            ..Default::default()
        };
        let probe = cx
            .background_executor()
            .spawn(async move { available_presets(&providers, rate, &prefs) });
        self.preset_task = Some(cx.spawn(async move |this, cx| {
            let statuses = probe.await;
            let _ = this.update(cx, |this, cx| {
                // A newer check for another rate replaces this one.
                if matches!(this.presets, PresetCheck::Checking(r) if r == rate) {
                    this.presets = PresetCheck::Done { rate, statuses };
                    cx.notify();
                }
            });
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preset_summaries_name_size_codec_and_container() {
        let s = preset_summary(Preset::Master4kHevc10, FrameRate::FPS_24);
        assert_eq!(s, "3840 \u{00d7} 2160 \u{00b7} HEVC \u{00b7} MP4");
        let s = preset_summary(Preset::MasterProRes422Hq, FrameRate::FPS_24);
        assert!(s.ends_with("ProRes 422 HQ \u{00b7} MOV"), "{s}");
        assert_eq!(chroma_label(ChromaSubsampling::Cs422), "4:2:2");
    }
}
