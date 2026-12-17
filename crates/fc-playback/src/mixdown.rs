//! Mixing a timeline's audible clips into interleaved samples, for playback and export.

use std::collections::HashMap;
use std::path::PathBuf;

use fc_audio::MixInput;
use fc_core::{Rational, Time};
use fc_media::{AudioBlock, AudioFormat, AudioSession, ProviderRegistry};
use fc_power::PreviewCeiling;
use fc_timeline::Sequence;

use crate::resolve::SourceResolver;

/// One decoder per source file, positioned by media time.
struct AudioCursor {
    session: Box<dyn AudioSession>,
    /// Decoded blocks not yet fully used, in media time order.
    blocks: Vec<AudioBlock>,
    /// Media time up to which `blocks` covers.
    end: Time,
}

fn block_end(b: &AudioBlock) -> Time {
    b.start + Time::from_seconds(Rational::new(b.frames() as i64, b.format.sample_rate as i64))
}

impl AudioCursor {
    /// Makes sure decoded blocks cover `[from, to)` in media time. Returns whether it seeked.
    fn cover(&mut self, from: Time, to: Time) -> Result<bool, String> {
        let mut seeked = false;
        let rewind = self.blocks.first().is_none_or(|b| b.start > from) && self.end != from;
        if rewind || from > self.end + Time::from_secs_int(1) {
            self.session.seek(from).map_err(|e| e.to_string())?;
            seeked = true;
            self.blocks.clear();
            self.end = from;
        }
        self.blocks.retain(|b| block_end(b) > from);
        while self.end < to {
            match self.session.next_block().map_err(|e| e.to_string())? {
                Some(b) => {
                    self.end = block_end(&b);
                    self.blocks.push(b);
                }
                None => break,
            }
        }
        Ok(seeked)
    }
}

/// Renders timeline audio. Keeps one decoder per source so consecutive ranges decode
/// sequentially.
pub struct TimelineAudio {
    providers: ProviderRegistry,
    cursors: HashMap<PathBuf, AudioCursor>,
    originals: bool,
    pub seeks: u64,
    pub decode_errors: u64,
}

impl std::fmt::Debug for TimelineAudio {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TimelineAudio").field("sources", &self.cursors.len()).field("originals", &self.originals).finish()
    }
}

impl TimelineAudio {
    /// `originals`: read sound from the original files (export) instead of preview sources.
    pub fn new(providers: ProviderRegistry, originals: bool) -> TimelineAudio {
        TimelineAudio { providers, cursors: HashMap::new(), originals, seeks: 0, decode_errors: 0 }
    }

    /// Mixes `[start, start + len)` of `seq` into `out` (resized to fit) in `format`.
    pub fn render(
        &mut self,
        seq: &Sequence,
        resolver: &dyn SourceResolver,
        format: AudioFormat,
        start: Time,
        len: Time,
        out: &mut Vec<f32>,
    ) {
        let frames = (len.seconds() * Rational::from_int(format.sample_rate as i64)).round().max(0) as usize;
        out.clear();
        out.resize(frames * format.channels as usize, 0.0);
        let mut blocks: Vec<AudioBlock> = Vec::new();
        for part in seq.audible(start..start + len) {
            // Speed changes on audio need resampling; muted until then.
            if part.speed != Rational::ONE {
                continue;
            }
            let src = if self.originals {
                resolver.original(part.media)
            } else {
                resolver.preview(part.media, PreviewCeiling::ProxyAtViewerSize)
            };
            let Some(src) = src else { continue };
            let Some(stream) = src.audio_stream else { continue };
            let media_from = src.start + part.source.start;
            let media_to = src.start + part.source.end;
            let cursor = match self.cursors.get_mut(&src.path) {
                Some(c) => c,
                None => {
                    let Ok(session) = self.providers.open_audio(&src.path, stream, format) else {
                        self.decode_errors += 1;
                        continue;
                    };
                    self.cursors
                        .entry(src.path.clone())
                        .or_insert(AudioCursor { session, blocks: Vec::new(), end: Time::ZERO })
                }
            };
            match cursor.cover(media_from, media_to) {
                Ok(seeked) => self.seeks += u64::from(seeked),
                Err(_) => {
                    self.decode_errors += 1;
                    continue;
                }
            }
            // Re-time blocks from media time to timeline time.
            let shift = part.timeline.start - media_from;
            for b in &cursor.blocks {
                if b.start < media_to && block_end(b) > media_from {
                    let mut t = b.clone();
                    t.start = b.start + shift;
                    blocks.push(t);
                }
            }
        }
        let inputs: Vec<MixInput<'_>> = blocks.iter().map(|b| MixInput { block: b, gain: 1.0 }).collect();
        let _ = fc_audio::mix(out, format, start, &inputs);
    }
}
