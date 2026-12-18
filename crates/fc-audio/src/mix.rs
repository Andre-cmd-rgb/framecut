//! Summing decoded audio blocks into one output buffer, and the final stage every mix ends
//! with.

use fc_core::Time;
use fc_media::{AudioBlock, AudioFormat};

use crate::kernel::{Envelope, Mix, MixPart, check_output};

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

/// What [`mix`] or [`Mix::finish`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MixReport {
    /// Blocks (or parts) that reached the output range.
    pub blocks_used: usize,
    /// Output samples the limiter changed. Non-zero means the mix ran hot.
    pub limited_samples: usize,
    /// Non-finite samples replaced with silence.
    pub non_finite_samples: usize,
}

/// What [`limit`] changed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LimitReport {
    /// Samples the limiter compressed.
    pub limited_samples: usize,
    /// Non-finite samples replaced with silence.
    pub non_finite_samples: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum MixError {
    #[error("{len} samples is not a whole number of {channels}-channel frames")]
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
/// outside the range are ignored. The sum goes through [`limit`] once, so the result always
/// stays within -1.0..=1.0. Allocates nothing. [`Mix`] does the same for slices of samples
/// with gain envelopes.
pub fn mix(
    out: &mut [f32],
    format: AudioFormat,
    start: Time,
    inputs: &[MixInput<'_>],
) -> Result<MixReport, MixError> {
    check_output(out, format)?;
    if let Some(bad) = inputs.iter().find(|i| i.block.format != format) {
        return Err(MixError::FormatMismatch {
            stream: bad.block.stream,
            expected: format,
            got: bad.block.format,
        });
    }
    let mut mix = Mix::new(out, format, start)?;
    for input in inputs {
        mix.add(
            &MixPart::new(&input.block.samples, input.block.start)
                .envelope(Envelope::constant(input.gain)),
        )?;
    }
    Ok(mix.finish())
}

/// The final stage of every mix, for the finished sum: non-finite samples become silence,
/// and samples above [`LIMITER_THRESHOLD`] are compressed smoothly towards full scale, so
/// the result always stays within -1.0..=1.0. Quieter samples pass through unchanged.
///
/// Run it once per block, after the last part is in: a second pass would compress loud
/// samples again. [`Mix::finish`] and [`mix`] run it for you. Allocates nothing.
pub fn limit(samples: &mut [f32]) -> LimitReport {
    // Most blocks are quiet: one pass that vectorizes (NaN fails the comparison too).
    if samples
        .iter()
        .fold(true, |quiet, s| quiet & (s.abs() <= LIMITER_THRESHOLD))
    {
        return LimitReport::default();
    }
    let mut report = LimitReport::default();
    for s in samples.iter_mut() {
        if !s.is_finite() {
            *s = 0.0;
            report.non_finite_samples += 1;
        } else if s.abs() > LIMITER_THRESHOLD {
            *s = soft_limit(*s);
            report.limited_samples += 1;
        }
    }
    report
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

    use fc_core::{Rational, TimeBase};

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
    #[test]
    fn the_limiter_runs_once_on_the_sum() {
        // Two blocks quiet on their own, loud together: the sum is limited once, as a whole.
        // Running the limiter per block would leave it unlimited; running it twice would
        // compress it again.
        let a = block(0, 0, 4, 0.7);
        let b = block(1, 0, 4, 0.6);
        let once = soft_limit(0.7 + 0.6);
        assert_ne!(
            soft_limit(once),
            once,
            "a second pass would change the result"
        );
        let inputs = [
            MixInput {
                block: &a,
                gain: 1.0,
            },
            MixInput {
                block: &b,
                gain: 1.0,
            },
        ];
        let mut out = vec![0.0; 8];
        let report = mix(&mut out, STEREO, Time::ZERO, &inputs).unwrap();
        assert_eq!(report.limited_samples, 8);
        assert!(out.iter().all(|&s| s == once), "{out:?}");

        // The kernel, part by part: the same, and `finish` is the only place it limits.
        let mut parts = vec![0.0; 8];
        let mut m = Mix::new(&mut parts, STEREO, Time::ZERO).unwrap();
        m.add(&MixPart::new(&a.samples, a.start)).unwrap();
        m.add(&MixPart::new(&b.samples, b.start)).unwrap();
        assert_eq!(m.finish().limited_samples, 8);
        assert_eq!(parts, out);

        // Summed by hand, then limited: the same again.
        let mut sum = vec![0.7f32 + 0.6; 8];
        assert_eq!(
            limit(&mut sum),
            LimitReport {
                limited_samples: 8,
                non_finite_samples: 0
            }
        );
        assert_eq!(sum, out);
    }

    #[test]
    fn limit_passes_quiet_audio_and_silences_non_finite_samples() {
        let mut quiet = [0.0, 0.5, -0.9, LIMITER_THRESHOLD, -LIMITER_THRESHOLD];
        let before = quiet;
        assert_eq!(limit(&mut quiet), LimitReport::default());
        assert_eq!(quiet, before);
        let mut bad = [f32::NAN, f32::INFINITY, -0.95, 0.25];
        let report = limit(&mut bad);
        assert_eq!(report.non_finite_samples, 2);
        assert_eq!(report.limited_samples, 1);
        assert_eq!(bad[..2], [0.0, 0.0]);
        assert!(bad[2] < -LIMITER_THRESHOLD && bad[2] > -1.0);
        assert_eq!(bad[3], 0.25);
    }
}
