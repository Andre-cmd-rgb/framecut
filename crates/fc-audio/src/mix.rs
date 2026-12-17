//! Summing decoded audio blocks into one output buffer.

use fc_core::{Rounding, Time, TimeBase};
use fc_media::{AudioBlock, AudioFormat};

/// Mixed samples above this magnitude are compressed smoothly towards full scale instead of
/// clipping. About -0.9 dBFS; everything quieter passes through unchanged.
pub const LIMITER_THRESHOLD: f32 = 0.9;

/// One source in a mix.
#[derive(Debug, Clone, Copy)]
pub struct MixInput<'a> {
    pub block: &'a AudioBlock,
    /// Linear gain: 1.0 leaves the block unchanged.
    pub gain: f32,
}

/// What [`mix`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MixReport {
    /// Blocks that overlapped the output range.
    pub blocks_used: usize,
    /// Output samples the limiter changed. Non-zero means the mix ran hot.
    pub limited_samples: usize,
    /// Non-finite samples replaced with silence.
    pub non_finite_samples: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum MixError {
    #[error("output of {len} samples is not a whole number of {channels}-channel frames")]
    PartialFrame { len: usize, channels: u16 },
    #[error("block from stream {stream} is {got:?} but the mix is {expected:?}")]
    FormatMismatch {
        stream: u32,
        expected: AudioFormat,
        got: AudioFormat,
    },
}

/// Mixes `inputs` into `out`, which holds `out.len() / channels` interleaved frames in
/// `format` starting at timeline time `start`.
///
/// Each block lands at its own start time, rounded to the nearest output sample, so blocks
/// on the sample grid (such as audio at 800/48000 s) are placed exactly. Parts of a block
/// outside the range are ignored. The sum goes through a soft limiter (see
/// [`LIMITER_THRESHOLD`]), so the result always stays within -1.0..=1.0. Allocates nothing.
pub fn mix(
    out: &mut [f32],
    format: AudioFormat,
    start: Time,
    inputs: &[MixInput<'_>],
) -> Result<MixReport, MixError> {
    let channels = usize::from(format.channels);
    if channels == 0 || !out.len().is_multiple_of(channels) {
        return Err(MixError::PartialFrame {
            len: out.len(),
            channels: format.channels,
        });
    }
    if let Some(bad) = inputs.iter().find(|i| i.block.format != format) {
        return Err(MixError::FormatMismatch {
            stream: bad.block.stream,
            expected: format,
            got: bad.block.format,
        });
    }

    out.fill(0.0);
    let mut report = MixReport::default();
    let out_frames = (out.len() / channels) as i64;
    let sample = TimeBase::new(1, i64::from(format.sample_rate.max(1)));
    for input in inputs {
        let block = input.block;
        // Output frame of the block's first frame.
        let offset = (block.start - start).to_ticks(sample, Rounding::Nearest);
        let first = offset.max(0);
        let last = (offset + block.frames() as i64).min(out_frames);
        if first >= last {
            continue;
        }
        report.blocks_used += 1;
        let src = &block.samples[(first - offset) as usize * channels..]
            [..(last - first) as usize * channels];
        let dst = &mut out[first as usize * channels..last as usize * channels];
        for (d, s) in dst.iter_mut().zip(src) {
            *d += s * input.gain;
        }
    }

    for s in out.iter_mut() {
        if !s.is_finite() {
            *s = 0.0;
            report.non_finite_samples += 1;
        } else if s.abs() > LIMITER_THRESHOLD {
            *s = soft_limit(*s);
            report.limited_samples += 1;
        }
    }
    Ok(report)
}

/// Identity up to the threshold, then a tanh knee that approaches full scale without
/// reaching it. Continuous with a continuous slope at the threshold, and monotonic.
fn soft_limit(x: f32) -> f32 {
    let headroom = 1.0 - LIMITER_THRESHOLD;
    let over = (x.abs() - LIMITER_THRESHOLD) / headroom;
    (LIMITER_THRESHOLD + headroom * over.tanh()).copysign(x)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use fc_core::Rational;

    use super::*;

    const STEREO: AudioFormat = AudioFormat::STEREO_48K;

    fn block(stream: u32, start_frame: i64, frames: usize, value: f32) -> AudioBlock {
        AudioBlock {
            stream,
            start: Time::from_ticks(start_frame, TimeBase::new(1, 48_000)),
            format: STEREO,
            samples: Arc::from(vec![value; frames * 2]),
        }
    }

    fn left(out: &[f32]) -> Vec<f32> {
        out.iter().step_by(2).copied().collect()
    }

    #[test]
    fn sums_blocks_with_gain_at_their_sample_offsets() {
        let a = block(0, 0, 100, 0.2);
        let b = block(1, 50, 100, 0.4);
        let mut out = vec![9.0; 200 * 2];
        let report = mix(
            &mut out,
            STEREO,
            Time::ZERO,
            &[
                MixInput {
                    block: &a,
                    gain: 1.0,
                },
                MixInput {
                    block: &b,
                    gain: 0.5,
                },
            ],
        )
        .unwrap();
        let l = left(&out);
        assert!(l[..50].iter().all(|&s| s == 0.2));
        assert!(l[50..100].iter().all(|&s| (s - 0.4).abs() < 1e-6));
        assert!(l[100..150].iter().all(|&s| s == 0.2));
        assert!(l[150..].iter().all(|&s| s == 0.0));
        assert_eq!(
            report,
            MixReport {
                blocks_used: 2,
                limited_samples: 0,
                non_finite_samples: 0
            }
        );
    }

    #[test]
    fn clips_blocks_to_the_output_range() {
        // Starts before the range and ends after it.
        let a = block(0, -30, 100, 0.1);
        // Entirely before, entirely after.
        let before = block(1, -500, 100, 0.5);
        let after = block(2, 1000, 100, 0.5);
        let mut out = vec![0.0; 40 * 2];
        let start = Time::from_ticks(10, TimeBase::new(1, 48_000));
        let report = mix(
            &mut out,
            STEREO,
            start,
            &[
                MixInput {
                    block: &a,
                    gain: 1.0,
                },
                MixInput {
                    block: &before,
                    gain: 1.0,
                },
                MixInput {
                    block: &after,
                    gain: 1.0,
                },
            ],
        )
        .unwrap();
        assert_eq!(report.blocks_used, 1);
        assert!(out.iter().all(|&s| s == 0.1));
    }

    #[test]
    fn places_the_test_clips_audio_offset_exactly() {
        // The iPhone clips' audio starts at 800/48000 s.
        let a = AudioBlock {
            start: Time::from_seconds(Rational::new(800, 48_000)),
            ..block(0, 0, 10, 0.3)
        };
        let mut out = vec![0.0; 1000 * 2];
        mix(
            &mut out,
            STEREO,
            Time::ZERO,
            &[MixInput {
                block: &a,
                gain: 1.0,
            }],
        )
        .unwrap();
        let l = left(&out);
        assert_eq!(l.iter().position(|&s| s != 0.0), Some(800));
        assert_eq!(l.iter().rposition(|&s| s != 0.0), Some(809));
    }

    #[test]
    fn limiter_keeps_the_mix_in_range_and_quiet_audio_intact() {
        let loud = block(0, 0, 4, 0.8);
        let quiet = block(1, 4, 4, 0.3);
        let mut out = vec![0.0; 8 * 2];
        let inputs = [
            MixInput {
                block: &loud,
                gain: 1.0,
            },
            MixInput {
                block: &loud,
                gain: 1.0,
            },
            MixInput {
                block: &quiet,
                gain: 1.0,
            },
        ];
        let report = mix(&mut out, STEREO, Time::ZERO, &inputs).unwrap();
        assert_eq!(report.limited_samples, 8);
        let l = left(&out);
        assert!(
            l[..4].iter().all(|&s| s > LIMITER_THRESHOLD && s < 1.0),
            "{l:?}"
        );
        assert!(l[4..].iter().all(|&s| s == 0.3));

        // Monotonic, bounded and continuous at the knee.
        let mut prev = 0.0;
        for i in 0..=1000 {
            let x = i as f32 * 0.01;
            let y = soft_limit(x.max(LIMITER_THRESHOLD));
            assert!(y >= prev && y <= 1.0 && y.is_finite(), "{x} -> {y}");
            prev = y;
        }
        assert!((soft_limit(-LIMITER_THRESHOLD - 1e-6) + LIMITER_THRESHOLD).abs() < 1e-5);
        assert!(soft_limit(-100.0) >= -1.0);
    }

    #[test]
    fn rejects_mismatched_formats_and_partial_frames() {
        let mono = AudioBlock {
            format: AudioFormat {
                sample_rate: 48_000,
                channels: 1,
            },
            ..block(7, 0, 4, 0.1)
        };
        let mut out = vec![0.0; 8];
        assert_eq!(
            mix(
                &mut out,
                STEREO,
                Time::ZERO,
                &[MixInput {
                    block: &mono,
                    gain: 1.0
                }]
            ),
            Err(MixError::FormatMismatch {
                stream: 7,
                expected: STEREO,
                got: mono.format
            })
        );
        assert!(matches!(
            mix(&mut out[..3], STEREO, Time::ZERO, &[]),
            Err(MixError::PartialFrame {
                len: 3,
                channels: 2
            })
        ));
    }

    #[test]
    fn non_finite_input_becomes_silence() {
        let bad = block(0, 0, 2, f32::NAN);
        let mut out = vec![0.0; 4];
        let report = mix(
            &mut out,
            STEREO,
            Time::ZERO,
            &[MixInput {
                block: &bad,
                gain: 1.0,
            }],
        )
        .unwrap();
        assert_eq!(out, [0.0; 4]);
        assert_eq!(report.non_finite_samples, 4);
    }
}
