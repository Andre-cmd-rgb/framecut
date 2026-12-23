//! Time queries: layers, source times, audible ranges, frame grids.

mod common;

use common::fuzz::{self, Rng};
use common::{Fx, secs, t};
use fc_core::{ClipId, FrameRate, Rational, Rounding, Time, TrackId};
use fc_timeline::{Edit, Layer, NewClip, Track, TrackFlags};

/// Source frame indices shown at timeline frames `frames`, for a source at `source_rate`.
fn source_frames(fx: &Fx, source_rate: FrameRate, frames: std::ops::Range<i64>) -> Vec<i64> {
    frames
        .map(|n| {
            let layer = fx.seq().at_frame(n).video[0];
            source_rate.frame_at(layer.source_time, Rounding::Down)
        })
        .collect()
}

#[test]
fn sixty_on_twenty_four_at_real_time_and_slow_motion() {
    let mut fx = Fx::new(FrameRate::FPS_24);
    let clip = fx
        .edit(Edit::Append {
            tracks: vec![fx.v1],
            clip: fx.shot(0, 2),
        })
        .clips[0];
    assert_eq!(
        source_frames(&fx, FrameRate::FPS_60, 0..5),
        [0, 2, 5, 7, 10]
    );

    fx.edit(Edit::SetSpeed {
        clip,
        speed: Rational::new(2, 5),
        ripple: true,
        with_linked: true,
    });
    assert_eq!(fx.clip(clip).duration, secs(5));
    // At 40% every source frame is shown exactly once, for all 120 timeline frames.
    assert_eq!(
        source_frames(&fx, FrameRate::FPS_60, 0..120),
        (0..120).collect::<Vec<_>>()
    );
    assert!(fx.seq().at_frame(120).video.is_empty());
}

#[test]
fn ntsc_rates_map_exactly() {
    // 59.94 fps source on a 23.976 fps sequence: the same pattern as 60 on 24.
    let mut fx = Fx::new(FrameRate::new(24000, 1001));
    let clip = fx
        .edit(Edit::Append {
            tracks: vec![fx.v1],
            clip: fx.shot(0, 10),
        })
        .clips[0];
    let source = FrameRate::new(60000, 1001);
    assert_eq!(source_frames(&fx, source, 0..5), [0, 2, 5, 7, 10]);
    fx.edit(Edit::SetSpeed {
        clip,
        speed: Rational::new(2, 5),
        ripple: true,
        with_linked: true,
    });
    assert_eq!(
        source_frames(&fx, source, 0..48),
        (0..48).collect::<Vec<_>>()
    );
}

#[test]
fn fifty_nine_ninety_four_has_no_drift_after_an_hour() {
    let rate = FrameRate::new(60000, 1001);
    let mut fx = Fx::new(rate);
    fx.p.media_mut(fx.shot).unwrap().duration = Some(secs(7200));
    fx.edit(Edit::Append {
        tracks: vec![fx.v1],
        clip: fx.shot(0, 3700),
    });
    let hour = rate.frame_at(secs(3600), Rounding::Down);
    assert_eq!(hour, 215_784);
    for n in [0, 1, hour - 1, hour, hour + 1] {
        let layer = fx.seq().at_frame(n).video[0];
        assert_eq!(layer.source_time, rate.time_of_frame(n));
        assert_eq!(rate.frame_at(layer.source_time, Rounding::Down), n);
    }
}

#[test]
fn source_time_includes_offsets() {
    let mut fx = Fx::new(FrameRate::FPS_24);
    let clip = fx
        .edit(Edit::Overwrite {
            tracks: vec![fx.v1],
            at: secs(2),
            clip: fx.shot(1, 3),
        })
        .clips[0];
    let m = fx.seq().at(t(5, 2));
    assert_eq!(
        m.video,
        [Layer {
            track: fx.v1,
            clip,
            media: fx.shot,
            source_time: t(3, 2),
            speed: Rational::ONE
        }]
    );
    assert_eq!(
        fx.clip(clip).source_time_at(secs(5)),
        None,
        "end is exclusive"
    );
    assert_eq!(fx.seq().at(secs(1)).video, []);
}

#[test]
fn layers_are_top_to_bottom_and_respect_flags() {
    let mut fx = Fx::new(FrameRate::FPS_24);
    let (low, sound) = fx.append_av(0, 4);
    let high = fx
        .edit(Edit::Overwrite {
            tracks: vec![fx.v2],
            at: secs(1),
            clip: fx.shot(20, 2),
        })
        .clips[0];
    let music = fx
        .edit(Edit::Append {
            tracks: vec![fx.a2],
            clip: NewClip::new(fx.music, secs(0), secs(10)),
        })
        .clips[0];

    let m = fx.seq().at(secs(2));
    let clips = |layers: &[Layer]| layers.iter().map(|l| l.clip).collect::<Vec<_>>();
    assert_eq!(clips(&m.video), [high, low]);
    assert_eq!(m.video[0].source_time, secs(21));
    assert_eq!(clips(&m.audio), [sound, music]);

    // Muting a video track hides it; soloing an audio track silences the others.
    fx.edit(Edit::SetTrackFlags {
        track: fx.v2,
        flags: TrackFlags {
            muted: true,
            ..Default::default()
        },
    });
    fx.edit(Edit::SetTrackFlags {
        track: fx.a2,
        flags: TrackFlags {
            solo: true,
            ..Default::default()
        },
    });
    let m = fx.seq().at(secs(2));
    assert_eq!(clips(&m.video), [low]);
    assert_eq!(clips(&m.audio), [music]);
}

#[test]
fn cuts_switch_on_the_boundary() {
    let mut fx = Fx::new(FrameRate::FPS_24);
    let a = fx
        .edit(Edit::Append {
            tracks: vec![fx.v1],
            clip: fx.shot(0, 1),
        })
        .clips[0];
    let b = fx
        .edit(Edit::Append {
            tracks: vec![fx.v1],
            clip: fx.shot(30, 1),
        })
        .clips[0];
    assert_eq!(fx.seq().at_frame(23).video[0].clip, a);
    let first_of_b = fx.seq().at_frame(24).video[0];
    assert_eq!((first_of_b.clip, first_of_b.source_time), (b, secs(30)));
}

#[test]
fn audible_ranges_cover_the_request() {
    let mut fx = Fx::new(FrameRate::FPS_24);
    let (_, a) = fx.append_av(10, 2);
    let slow = NewClip::new(fx.shot, secs(0), secs(5)).with_speed(Rational::new(2, 5));
    let b = fx
        .edit(Edit::Append {
            tracks: vec![fx.a1],
            clip: slow,
        })
        .clips[0];
    let muted = fx
        .edit(Edit::Append {
            tracks: vec![fx.a2],
            clip: NewClip::new(fx.music, secs(0), secs(60)),
        })
        .clips[0];
    fx.edit(Edit::SetTrackFlags {
        track: fx.a2,
        flags: TrackFlags {
            muted: true,
            ..Default::default()
        },
    });

    // One 48 kHz block that straddles the cut at 2 s.
    let block = Time::from_ticks(1024, fc_core::TimeBase::new(1, 48000));
    let start = secs(2) - block;
    let parts = fx.seq().audible(start..secs(2) + block);
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0].clip, a);
    assert_eq!(parts[0].timeline, start..secs(2));
    assert_eq!(parts[0].source, secs(12) - block..secs(12));
    assert_eq!(parts[1].clip, b);
    assert_eq!(parts[1].source, secs(0)..block.scale(Rational::new(2, 5)));
    assert!(parts.iter().all(|p| p.clip != muted));
    assert!(fx.seq().audible(secs(30)..secs(31)).is_empty());
}

#[test]
fn duration_and_snapping() {
    let mut fx = Fx::new(FrameRate::new(24000, 1001));
    assert_eq!(fx.seq().duration(), Time::ZERO);
    fx.edit(Edit::Overwrite {
        tracks: vec![fx.a2],
        at: secs(3),
        clip: NewClip::new(fx.music, secs(0), secs(7)),
    });
    fx.edit(Edit::Append {
        tracks: vec![fx.v1],
        clip: fx.shot(0, 4),
    });
    assert_eq!(fx.seq().duration(), secs(10));

    let seq = fx.seq();
    let frame = t(1001, 24000);
    let inside = t(1001, 24000) + t(1, 1000);
    assert_eq!(seq.snap(inside, Rounding::Down), frame);
    assert_eq!(seq.snap(inside, Rounding::Up), frame + frame);
    assert_eq!(seq.snap(frame, Rounding::Nearest), frame);
    assert_eq!(seq.audio_sample_rate(), 48_000);
}

#[test]
fn snapshots_can_go_to_other_threads() {
    fn send_sync<T: Send + Sync + 'static>(_: &T) {}
    let mut fx = Fx::new(FrameRate::FPS_24);
    fx.edit(Edit::Append {
        tracks: vec![fx.v1],
        clip: fx.shot(0, 2),
    });
    let snapshot = fx.seq().clone();
    send_sync(&snapshot);
    // Editing continues while the snapshot keeps its view.
    fx.edit(Edit::Append {
        tracks: vec![fx.v1],
        clip: fx.shot(10, 2),
    });
    let playback = std::thread::spawn(move || snapshot.duration());
    assert_eq!(playback.join().unwrap(), secs(2));
    assert_eq!(fx.seq().duration(), secs(4));
}

#[test]
fn a_frame_exists_when_it_starts_before_the_last_clip_ends() {
    for rate in [
        FrameRate::FPS_24,
        FrameRate::FPS_60,
        FrameRate::new(24000, 1001),
    ] {
        let mut fx = Fx::new(rate);
        assert_eq!(fx.seq().frames(), 0, "an empty sequence");
        let grid = rate.time_of_frame(10);
        let sliver = t(1, 1_000_000);
        for (end, frames) in [(grid - sliver, 10), (grid, 10), (grid + sliver, 11)] {
            let created = fx.edit(Edit::Append {
                tracks: vec![fx.v1],
                clip: NewClip::new(fx.shot, Time::ZERO, end),
            });
            assert_eq!(fx.seq().frames(), frames, "{rate:?} ending at {end:?}");
            // Every one of those frames has a picture, and the next one doesn't.
            assert_eq!(fx.seq().at_frame(frames - 1).video.len(), 1);
            assert!(fx.seq().at_frame(frames).video.is_empty());
            fx.edit(Edit::Delete {
                clips: created.clips,
                with_linked: true,
            });
        }
        // Ranges that meet between two frame starts share no frame and skip none.
        let cut = rate.time_of_frame(4) + rate.frame_duration().scale(Rational::new(1, 3));
        let seq = fx.seq();
        assert_eq!(seq.frame_range(Time::ZERO..cut), 0..5);
        assert_eq!(seq.frame_range(cut..grid), 5..10);
        assert_eq!(seq.frame_range(cut..cut), 5..5);
        assert!(seq.frame_range(grid..cut).is_empty());
    }
}

/// The tracks an insert is said to move are those it changes, and no others: on each that has
/// something after the point, it moves.
#[test]
fn the_tracks_an_insert_moves_are_known_before() {
    let mut linked = 0;
    for seed in fuzz::seeds(400) {
        let rng = &mut Rng::new(seed ^ 0x1235);
        let mut p = fuzz::project(rng);
        for _ in 0..rng.below(60) {
            let edit = fuzz::edit(rng, &p, p.sequence(0).unwrap());
            let _ = p.apply(0, edit);
        }
        let seq = p.sequence(0).unwrap();
        let tracks: Vec<TrackId> = seq.tracks().map(|t| t.id()).collect();
        let Some(media) = p.media().first().map(|m| m.id()) else {
            continue;
        };
        for track in tracks {
            let at = fuzz::place(rng, seq);
            let insert = Edit::Insert {
                tracks: vec![track],
                at,
                clip: NewClip::new(media, Time::ZERO, Time::from_secs_int(1)),
            };
            let Ok((after, created)) = p.preview(0, &insert) else {
                continue;
            };
            let moved = seq.moved_by_insert(&[track], at).unwrap();
            linked += usize::from(moved.len() > 1);
            for before in seq.tracks() {
                let places = |t: &Track| -> Vec<(ClipId, Time, Time)> {
                    let clips = t.clips().iter().filter(|c| !created.clips.contains(&c.id));
                    clips
                        .map(|c| (c.id, c.timeline_start, c.duration))
                        .collect()
                };
                let changed = places(before) != places(after.track(before.id()).unwrap());
                let later = before.clips().iter().any(|c| c.timeline_end() > at);
                let told = moved.contains(&before.id());
                assert_eq!(changed, told && later, "seed {seed}: {:?}", before.id());
            }
        }
    }
    assert!(linked > 50, "{linked} moved linked clips on other tracks");
}
