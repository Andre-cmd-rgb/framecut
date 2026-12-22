use fc_core::{Rational, TimeBase};

use super::*;

const STEREO: AudioFormat = AudioFormat::STEREO_48K;

fn at(frame: i64) -> Time {
    Time::from_ticks(frame, TimeBase::new(1, 48_000))
}

fn secs(num: i64, den: i64) -> Time {
    Time::from_seconds(Rational::new(num, den))
}

/// Interleaved stereo: `left` on the left channel and `right` on the right, `n` frames.
fn pair(n: usize, left: f32, right: f32) -> Vec<f32> {
    [left, right].repeat(n)
}

fn channel(out: &[f32], c: usize) -> Vec<f32> {
    out.iter().skip(c).step_by(2).copied().collect()
}

fn ramp(start: Time, end: Time) -> Ramp {
    Ramp { start, end }
}

#[test]
fn quarter_sine_is_accurate_exact_at_its_ends_and_monotonic() {
    assert_eq!(quarter_sine(0.0), 0.0);
    assert_eq!(quarter_sine(1.0) as f32, 1.0);
    assert_eq!(quarter_sine(-0.5), 0.0, "clamped");
    assert_eq!(quarter_sine(2.0) as f32, 1.0, "clamped");
    let mut worst = 0.0f64;
    let mut prev = -1.0;
    for i in 0..=100_000 {
        let x = f64::from(i) / 100_000.0;
        let y = quarter_sine(x);
        worst = worst.max((y - (x * FRAC_PI_2).sin()).abs());
        assert!(y > prev, "not increasing at {x}");
        prev = y;
        // Equal power: the curve and its mirror image sum to one in squares.
        let power = y * y + quarter_sine(1.0 - x).powi(2);
        assert!((power - 1.0).abs() < 2e-9, "{x}: {power}");
    }
    assert!(worst < 7e-10, "worst error {worst:e}");
}

#[test]
fn constant_parts_sum_at_their_gains() {
    let a = pair(100, 0.2, -0.2);
    let b = pair(100, 0.4, 0.4);
    let mut out = vec![9.0; 200 * 2];
    let mut mix = Mix::new(&mut out, STEREO, Time::ZERO).unwrap();
    mix.add(&MixPart::new(&a, Time::ZERO)).unwrap();
    mix.add(&MixPart::new(&b, at(50)).envelope(Envelope::constant(0.5)))
        .unwrap();
    assert_eq!(mix.parts(), 2);
    let report = mix.finish();
    assert_eq!(report.blocks_used, 2);
    let (l, r) = (channel(&out, 0), channel(&out, 1));
    assert!(l[..50].iter().all(|&s| s == 0.2));
    assert!(l[50..100].iter().all(|&s| s == 0.2 + 0.2));
    assert!(r[50..100].iter().all(|&s| s == -0.2 + 0.2));
    assert!(l[100..150].iter().all(|&s| s == 0.2));
    assert!(l[150..].iter().all(|&s| s == 0.0), "cleared, then nothing");
}

#[test]
fn the_test_clips_audio_offset_lands_on_its_exact_frame() {
    // The iPhone clips' audio starts 800/48000 s (1/60 s) into the file: frame 800 at
    // 48 kHz, frame 735 at 44.1 kHz.
    for (rate, frame) in [(48_000u32, 800usize), (44_100, 735)] {
        let format = AudioFormat {
            sample_rate: rate,
            channels: 2,
        };
        let src = pair(10, 0.3, 0.3);
        let mut out = vec![0.0; 1000 * 2];
        let mut mix = Mix::new(&mut out, format, Time::ZERO).unwrap();
        mix.add(&MixPart::new(&src, secs(800, 48_000))).unwrap();
        mix.finish();
        let l = channel(&out, 0);
        assert_eq!(l.iter().position(|&s| s != 0.0), Some(frame), "{rate} Hz");
        assert_eq!(
            l.iter().rposition(|&s| s != 0.0),
            Some(frame + 9),
            "{rate} Hz"
        );
    }
    // A block that itself starts at 800/48000 s: frame 0 is the part's first.
    let src = pair(10, 0.3, 0.3);
    let mut out = vec![0.0; 20 * 2];
    let mut mix = Mix::new(&mut out, STEREO, secs(1, 60)).unwrap();
    mix.add(&MixPart::new(&src, secs(800, 48_000))).unwrap();
    mix.finish();
    assert_eq!(
        channel(&out, 0)[..11],
        [[0.3f32; 10].as_slice(), &[0.0]].concat()
    );
}

#[test]
fn heard_ranges_round_up_to_the_sample_grid() {
    // A cut between samples: at 44.1 kHz a frame of 24000/1001 fps video ends 1839.3375
    // samples in, so the outgoing part's last frame is 1839 and the incoming's first 1840.
    let format = AudioFormat {
        sample_rate: 44_100,
        channels: 2,
    };
    let cut = secs(1001, 24_000);
    let src = pair(4000, 0.8, 0.8);
    let mut out = vec![0.0; 4000 * 2];
    let mut mix = Mix::new(&mut out, format, Time::ZERO).unwrap();
    mix.add(&MixPart::new(&src, Time::ZERO).heard(Time::ZERO..cut))
        .unwrap();
    mix.add(
        &MixPart::new(&src, Time::ZERO)
            .heard(cut..Time::from_secs_int(1))
            .envelope(Envelope::constant(0.5)),
    )
    .unwrap();
    mix.finish();
    let l = channel(&out, 0);
    assert_eq!(l[1839], 0.8);
    assert_eq!(l[1840], 0.4);
    assert!(l[..1840].iter().all(|&s| s == 0.8));
    assert!(l[1840..].iter().all(|&s| s == 0.4));
}

#[test]
fn a_hole_in_the_samples_is_silence_and_outside_parts_add_nothing() {
    let src = pair(10, 0.5, 0.5);
    let mut out = vec![0.0; 40 * 2];
    let mut mix = Mix::new(&mut out, STEREO, at(100)).unwrap();
    // Heard over the whole block, but samples only for frames 105..115.
    mix.add(&MixPart::new(&src, at(105)).heard(Time::ZERO..at(1000)))
        .unwrap();
    // Entirely before and after the block, far out, and empty.
    mix.add(&MixPart::new(&src, at(0))).unwrap();
    mix.add(&MixPart::new(&src, at(140))).unwrap();
    mix.add(&MixPart::new(&src, Time::from_secs_int(1 << 40)))
        .unwrap();
    mix.add(&MixPart::new(&src, Time::from_secs_int(-(1 << 40))))
        .unwrap();
    mix.add(&MixPart::new(&[], at(100))).unwrap();
    assert_eq!(mix.parts(), 1);
    mix.finish();
    let l = channel(&out, 0);
    assert!(l[..5].iter().all(|&s| s == 0.0));
    assert!(l[5..15].iter().all(|&s| s == 0.5));
    assert!(l[15..].iter().all(|&s| s == 0.0));
}

#[test]
fn fades_follow_the_envelope_frame_by_frame() {
    // A 2 s part with clip gain 0.8, a 0.5 s fade in and a 0.25 s fade out, mixed in 20 ms
    // blocks: every frame gets the envelope's gain at its own time.
    let env = Envelope {
        gain: 0.8,
        rise: Some(ramp(Time::ZERO, secs(1, 2))),
        fall: Some(ramp(secs(7, 4), Time::from_secs_int(2))),
    };
    let src = pair(96_000, 1.0, -0.5);
    let mut worst = 0.0f32;
    let mut out = vec![0.0; 960 * 2];
    for block in 0..100 {
        let start = at(block * 960);
        let mut mix = Mix::new(&mut out, STEREO, start).unwrap();
        mix.add(&MixPart::new(&src, Time::ZERO).envelope(env))
            .unwrap();
        mix.finish();
        for (i, f) in out.chunks(2).enumerate() {
            let t = start + at(i as i64);
            let exact = 0.8
                * (env.rise.unwrap().position(t) * FRAC_PI_2).sin()
                * ((1.0 - env.fall.unwrap().position(t)) * FRAC_PI_2).sin();
            let exact = exact as f32;
            worst = worst.max((f[0] - exact).abs());
            assert!((f[1] + 0.5 * f[0]).abs() <= 1e-7, "both channels, one gain");
            assert!((f[0] - env.gain_at(t)).abs() <= f32::EPSILON);
        }
    }
    assert!(worst <= 2.0 * f32::EPSILON, "worst error {worst:e}");
}

#[test]
fn a_crossfade_keeps_equal_power_with_any_clip_gains() {
    // The outgoing part on the left channel, the incoming on the right, both at full
    // scale, over a 4800-frame crossfade starting mid-block. Divided by their clip gains,
    // their squared gains sum to one on every frame of it.
    let fade = ramp(at(300), at(5100));
    let out_gain = 0.5;
    let in_gain = 0.75;
    let outgoing = pair(6000, 1.0, 0.0);
    let incoming = pair(6000, 0.0, 1.0);
    let mut out = vec![0.0; 6000 * 2];
    let mut mix = Mix::new(&mut out, STEREO, Time::ZERO).unwrap();
    mix.add(
        &MixPart::new(&outgoing, Time::ZERO)
            .heard(Time::ZERO..at(5100))
            .envelope(Envelope {
                gain: out_gain,
                rise: None,
                fall: Some(fade),
            }),
    )
    .unwrap();
    mix.add(
        &MixPart::new(&incoming, Time::ZERO)
            .heard(at(300)..at(6000))
            .envelope(Envelope {
                gain: in_gain,
                rise: Some(fade),
                fall: None,
            }),
    )
    .unwrap();
    mix.finish();
    let (a, b) = (channel(&out, 0), channel(&out, 1));
    assert!(a[..300].iter().all(|&s| s == out_gain) && b[..300].iter().all(|&s| s == 0.0));
    assert!(a[5100..].iter().all(|&s| s == 0.0) && b[5100..].iter().all(|&s| s == in_gain));
    for n in 300..5100 {
        let (x, y) = (f64::from(a[n] / out_gain), f64::from(b[n] / in_gain));
        assert!((x * x + y * y - 1.0).abs() < 1e-6, "frame {n}: {x}² + {y}²");
        assert!(
            a[n] <= a[n - 1] && b[n] >= b[n - 1],
            "frame {n} not monotonic"
        );
    }
    // The midpoint is -3 dB on both sides.
    assert!((a[2700] / out_gain - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-6);
}

#[test]
fn a_dip_is_silent_at_its_turn() {
    // A dip to black over frames 1000..2000 turning at 1500: the outgoing part falls to
    // silence at the turn and stops there; the incoming rises from silence at the turn.
    // The frame at the turn is exactly silent, and its neighbours are not.
    let turn = at(1500);
    let src = pair(3000, 0.9, 0.9);
    let mut out = vec![0.0; 3000 * 2];
    let mut mix = Mix::new(&mut out, STEREO, Time::ZERO).unwrap();
    mix.add(
        &MixPart::new(&src, Time::ZERO)
            .heard(Time::ZERO..turn)
            .envelope(Envelope {
                fall: Some(ramp(at(1000), turn)),
                ..Envelope::UNITY
            }),
    )
    .unwrap();
    mix.add(
        &MixPart::new(&src, Time::ZERO)
            .heard(turn..at(3000))
            .envelope(Envelope {
                rise: Some(ramp(turn, at(2000))),
                ..Envelope::UNITY
            }),
    )
    .unwrap();
    mix.finish();
    let l = channel(&out, 0);
    assert_eq!(l[1500], 0.0);
    assert_eq!(channel(&out, 1)[1500], 0.0);
    assert!(l[1499] > 0.0 && l[1501] > 0.0);
    assert!(l[1499] < 1e-2 && l[1501] < 1e-2);
    assert_eq!(l[999], 0.9);
    assert_eq!(l[2000], 0.9);

    // A turn between samples (29.97 fps frames are not on the 48 kHz grid): the outgoing
    // part stops at the last frame before it, the incoming starts at the first after it,
    // and both are all but silent there.
    let turn = secs(3003, 30_000); // three 29.97 fps frames: 4804.8 audio frames
    let src = pair(6000, 0.9, 0.9);
    let mut out = vec![0.0; 6000 * 2];
    let mut mix = Mix::new(&mut out, STEREO, Time::ZERO).unwrap();
    for (heard, env) in [
        (
            Time::ZERO..turn,
            Envelope {
                fall: Some(ramp(at(4000), turn)),
                ..Envelope::UNITY
            },
        ),
        (
            turn..at(6000),
            Envelope {
                rise: Some(ramp(turn, at(5600))),
                ..Envelope::UNITY
            },
        ),
    ] {
        mix.add(
            &MixPart::new(&src[..], Time::ZERO)
                .heard(heard)
                .envelope(env),
        )
        .unwrap();
    }
    mix.finish();
    let l = channel(&out, 0);
    assert!(l[4804] > 0.0 && l[4804] < 2e-3, "{}", l[4804]);
    assert!(l[4805] > 0.0 && l[4805] < 2e-3, "{}", l[4805]);
    assert!(l[4800..4810].iter().all(|&s| s < 0.01));
}

#[test]
fn a_zero_length_ramp_is_a_step_and_overlapping_fades_multiply() {
    let src = pair(100, 0.5, 0.5);
    let mut out = vec![0.0; 100 * 2];
    let mut mix = Mix::new(&mut out, STEREO, Time::ZERO).unwrap();
    mix.add(&MixPart::new(&src, Time::ZERO).envelope(Envelope {
        rise: Some(ramp(at(40), at(40))),
        ..Envelope::UNITY
    }))
    .unwrap();
    mix.finish();
    let l = channel(&out, 0);
    assert!(l[..40].iter().all(|&s| s == 0.0));
    assert!(l[40..].iter().all(|&s| s == 0.5));

    // A clip shorter than its two fades: both apply at once, and the middle is quieter.
    let env = Envelope {
        gain: 1.0,
        rise: Some(ramp(Time::ZERO, at(80))),
        fall: Some(ramp(at(20), at(100))),
    };
    let mut mix = Mix::new(&mut out, STEREO, Time::ZERO).unwrap();
    mix.add(&MixPart::new(&src, Time::ZERO).envelope(env))
        .unwrap();
    mix.finish();
    for (n, f) in out.chunks(2).enumerate() {
        assert!(
            (f[0] - 0.5 * env.gain_at(at(n as i64))).abs() <= f32::EPSILON,
            "frame {n}"
        );
    }
    assert!(channel(&out, 0)[50] < 0.375);
}

#[test]
fn irregular_blocks_give_exactly_the_samples_of_one() {
    // One second of a part with fades on both ends, the fade in off the grid (a third of a
    // sample past a frame), mixed once as one block and again as blocks of
    // irregular sizes starting at 800/48000 s: the samples are bit for bit the same.
    let env = Envelope {
        gain: 0.7,
        rise: Some(ramp(
            secs(1, 60) + secs(1, 144_000),
            secs(1, 3) + secs(1, 144_000),
        )),
        fall: Some(ramp(secs(3, 4), Time::from_secs_int(1))),
    };
    let src: Vec<f32> = (0..48_000 * 2)
        .map(|i| ((i as f32) * 0.001).sin() * 0.5)
        .collect();
    let part = MixPart::new(&src, Time::ZERO)
        .heard(secs(1, 60)..Time::from_secs_int(1))
        .envelope(env);
    let base = secs(1, 60);
    let total = 48_000 - 800;
    let mut whole = vec![0.0; total * 2];
    let mut mix = Mix::new(&mut whole, STEREO, base).unwrap();
    mix.add(&part).unwrap();
    mix.finish();

    let mut pieces = vec![0.0; total * 2];
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut done = 0;
    while done < total {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let n = (1 + seed % 1500) as usize;
        let n = n.min(total - done);
        let out = &mut pieces[done * 2..(done + n) * 2];
        let mut mix = Mix::new(out, STEREO, base + at(done as i64)).unwrap();
        mix.add(&part).unwrap();
        mix.finish();
        done += n;
    }
    let differ = whole
        .iter()
        .zip(&pieces)
        .filter(|(a, b)| a.to_bits() != b.to_bits())
        .count();
    assert_eq!(differ, 0);
    assert!(whole.iter().any(|&s| s != 0.0));
}

#[test]
fn mono_and_many_channels_mix_the_same_way() {
    let env = Envelope {
        gain: 1.0,
        rise: Some(ramp(Time::ZERO, at(64))),
        fall: None,
    };
    for channels in [1u16, 2, 6] {
        let format = AudioFormat {
            sample_rate: 48_000,
            channels,
        };
        let c = usize::from(channels);
        let src = vec![0.5; 64 * c];
        let mut out = vec![0.0; 64 * c];
        let mut mix = Mix::new(&mut out, format, Time::ZERO).unwrap();
        mix.add(&MixPart::new(&src, Time::ZERO).envelope(env))
            .unwrap();
        mix.finish();
        for (n, f) in out.chunks(c).enumerate() {
            let g = 0.5 * env.gain_at(at(n as i64));
            assert!(
                f.iter().all(|&s| (s - g).abs() <= f32::EPSILON),
                "{channels}: {n}"
            );
        }
    }
}

#[test]
fn rejects_partial_frames() {
    let mut out = vec![0.0; 8];
    let mut mix = Mix::new(&mut out, STEREO, Time::ZERO).unwrap();
    assert_eq!(
        mix.add(&MixPart::new(&[0.0; 3], Time::ZERO)),
        Err(MixError::PartialFrame {
            len: 3,
            channels: 2
        })
    );
    assert!(Mix::new(&mut out[..3], STEREO, Time::ZERO).is_err());
    let none = AudioFormat {
        sample_rate: 0,
        channels: 2,
    };
    assert!(Mix::new(&mut out, none, Time::ZERO).is_err());
}

#[test]
fn rounding_matches_the_core_rounding() {
    use fc_core::Rounding;
    for num in -40..=40i64 {
        for den in [1i64, 2, 3, 4, 7, 10] {
            let t = Time::from_seconds(Rational::new(num, den * 48_000));
            let mut out = [0.0; 2];
            let mix = Mix::new(&mut out, STEREO, Time::ZERO).unwrap();
            let base = TimeBase::new(1, 48_000);
            assert_eq!(
                mix.grid(t, false),
                t.to_ticks(base, Rounding::Nearest),
                "{num}/{den}"
            );
            assert_eq!(
                mix.grid(t, true),
                t.to_ticks(base, Rounding::Up),
                "{num}/{den}"
            );
        }
    }
}

#[test]
fn the_frames_of_a_range_are_those_the_mix_fills() {
    // Bounds off the grid, before the block, past it, and an empty range.
    let start = secs(1001, 30_000);
    for range in [
        secs(1, 30)..secs(1, 29),
        secs(-1, 1)..secs(1, 29),
        secs(1, 29)..secs(9, 1),
        secs(5, 1)..secs(9, 1),
        secs(1, 29)..secs(1, 29),
    ] {
        let frames = frames_in(start, 48_000, 200, &range);
        let ones = pair(200, 1.0, 1.0);
        let mut out = vec![0.0; 400];
        let mut mix = Mix::new(&mut out, STEREO, start).unwrap();
        mix.add_at(0, &ones, Some(&range), Envelope::constant(0.5))
            .unwrap();
        mix.finish();
        for (n, s) in channel(&out, 0).iter().enumerate() {
            assert_eq!(*s != 0.0, frames.contains(&n), "frame {n} of {range:?}");
        }
    }
}
