//! Compositing queries: layers, running transitions, opacity, covered tracks and audio
//! envelopes.

mod common;

use common::{Fx, secs, t};
use fc_core::{ClipId, FrameRate, Rational, Rounding, Time, TrackId};
use fc_timeline::{
    Alignment, ClipLayer, ClipSource, Composite, Edit, Gain, Generator, LayerContent, NewClip,
    Opacity, Placement, TrackFlags, TrackKind, TransitionKind, TransitionLayer, TransitionSpec,
};
use serde_json::json;

fn append_clip(fx: &mut Fx, track: TrackId, clip: NewClip) -> ClipId {
    fx.edit(Edit::Append {
        tracks: vec![track],
        clip,
    })
    .clips[0]
}

/// Appends `dur` seconds of the shot from source second `src` on `track` alone.
fn append(fx: &mut Fx, track: TrackId, src: i64, dur: i64) -> ClipId {
    let clip = fx.shot(src, dur);
    append_clip(fx, track, clip)
}

fn single<'a>(m: &'a Composite<'_>, i: usize) -> &'a ClipLayer<'a> {
    match &m.layers[i].content {
        LayerContent::Clip(c) => c,
        other => panic!("expected a clip, got {other:?}"),
    }
}

fn running<'a>(m: &'a Composite<'_>, i: usize) -> &'a TransitionLayer<'a> {
    match &m.layers[i].content {
        LayerContent::Transition(tr) => tr,
        other => panic!("expected a transition, got {other:?}"),
    }
}

fn close(a: f32, b: f32) -> bool {
    (a - b).abs() < 1e-6
}

/// Two shots meeting on V1 at frame `len`, each `len` frames long, with a transition of
/// `frames` frames: (outgoing, incoming, rate).
fn dissolve_at(
    rate: FrameRate,
    len: i64,
    frames: i64,
    alignment: Alignment,
) -> (Fx, ClipId, ClipId) {
    let mut fx = Fx::new(rate);
    let f = |n| rate.time_of_frame(n);
    let v1 = fx.v1;
    let shot = fx.shot;
    let a = append_clip(&mut fx, v1, NewClip::new(shot, f(240), f(len)));
    let b = append_clip(&mut fx, v1, NewClip::new(shot, f(720), f(len)));
    fx.edit(Edit::AddTransition {
        clip: a,
        transition: TransitionSpec::cross_dissolve(f(frames)).with_alignment(alignment),
        with_linked: true,
    });
    (fx, a, b)
}

/// Checks every frame around the cut at frame `len`, for a transition covering frames
/// `first..end`.
fn check_frames(
    fx: &Fx,
    rate: FrameRate,
    (a, b): (ClipId, ClipId),
    len: i64,
    first: i64,
    end: i64,
) {
    let frames = end - first;
    let source = |time: Time| rate.frame_at(time, Rounding::Down);
    for n in first - 4..end + 4 {
        let m = fx.seq().composite_at_frame(n);
        assert_eq!(m.time, rate.time_of_frame(n));
        assert_eq!(m.layers.len(), 1, "frame {n}");
        assert!(m.layers[0].opaque && m.is_covered());
        if (first..end).contains(&n) {
            let tr = running(&m, 0);
            assert_eq!(*tr.kind, TransitionKind::CrossDissolve);
            assert_eq!(tr.progress, Rational::new(n - first, frames), "frame {n}");
            assert_eq!((tr.outgoing.clip, tr.incoming.clip), (a, b));
            // Both clips keep running at their own pace, into their handles.
            assert_eq!(source(tr.outgoing.source_time), 240 + n, "frame {n}");
            assert_eq!(source(tr.incoming.source_time), 720 + n - len, "frame {n}");
            let (out, inc) = tr.weights();
            assert!(close(out + inc, 1.0));
            assert!(close(inc, (n - first) as f32 / frames as f32));
            assert_eq!(m.layers[0].clips().count(), 2);
        } else {
            let layer = single(&m, 0);
            let (clip, start) = if n < len { (a, 240) } else { (b, 720 - len) };
            assert_eq!(layer.clip, clip, "frame {n}");
            assert_eq!(source(layer.source_time), start + n);
            assert_eq!(layer.opacity, 1.0);
        }
    }
}

#[test]
fn dissolve_at_23_976() {
    let rate = FrameRate::new(24000, 1001);
    // A one-second (24 frame) dissolve centered on the cut at frame 96.
    let (fx, a, b) = dissolve_at(rate, 96, 24, Alignment::Center);
    check_frames(&fx, rate, (a, b), 96, 84, 108);
}

#[test]
fn dissolve_at_59_94() {
    let rate = FrameRate::new(60000, 1001);
    // Half a second ending at the cut: b starts 30 frames before its in point.
    let (fx, a, b) = dissolve_at(rate, 300, 30, Alignment::EndAtCut);
    check_frames(&fx, rate, (a, b), 300, 270, 300);
    let (fx, a, b) = dissolve_at(rate, 300, 31, Alignment::StartAtCut);
    check_frames(&fx, rate, (a, b), 300, 300, 331);
    // An odd frame count centered on the cut starts and ends half a frame off the grid.
    let (fx, a, b) = dissolve_at(rate, 300, 31, Alignment::Center);
    let f = |n| rate.time_of_frame(n);
    let id = fx.seq().track(fx.v1).unwrap().transitions()[0].id;
    let span = fx.seq().transition_span(id).unwrap();
    assert_eq!(
        span,
        f(300) - f(31).scale(Rational::new(1, 2))..f(300) + f(31).scale(Rational::new(1, 2))
    );
    let m = fx.seq().composite_at_frame(285);
    assert_eq!(running(&m, 0).progress, Rational::new(1, 62));
    assert_eq!(single(&fx.seq().composite_at_frame(284), 0).clip, a);
    assert_eq!(single(&fx.seq().composite_at_frame(316), 0).clip, b);
}

#[test]
fn dips_pass_through_a_color() {
    let black = TransitionKind::DipToBlack;
    assert_eq!(black.weights(0.0), (1.0, 0.0));
    assert_eq!(black.weights(0.25), (0.5, 0.0));
    assert_eq!(black.weights(0.5), (0.0, 0.0));
    assert_eq!(black.weights(0.75), (0.0, 0.5));
    assert_eq!(black.weights(2.0), (0.0, 1.0), "clamped");
    assert_eq!(black.dip_color(), Some([0.0; 3]));
    assert_eq!(TransitionKind::DipToWhite.dip_color(), Some([1.0; 3]));
    assert_eq!(TransitionKind::CrossDissolve.weights(0.25), (0.75, 0.25));
    assert_eq!(TransitionKind::CrossDissolve.dip_color(), None);
    let future = TransitionKind::from_name("wipe");
    assert_eq!(future, TransitionKind::Other("wipe".into()));
    assert_eq!(future.name(), "wipe");
    assert_eq!(future.weights(0.25), (0.75, 0.25), "unknown kinds dissolve");

    let mut fx = Fx::new(FrameRate::FPS_24);
    let v1 = fx.v1;
    let a = append(&mut fx, v1, 10, 4);
    append(&mut fx, v1, 30, 4);
    fx.edit(Edit::AddTransition {
        clip: a,
        transition: TransitionSpec::new(TransitionKind::DipToWhite, secs(2)),
        with_linked: false,
    });
    let m = fx.seq().composite_at(t(7, 2));
    let tr = running(&m, 0);
    assert_eq!(*tr.kind, TransitionKind::DipToWhite);
    assert_eq!(tr.progress, Rational::new(1, 4));
    assert_eq!(tr.weights(), (0.5, 0.0));
}

#[test]
fn covered_layers_are_left_out() {
    let mut fx = Fx::new(FrameRate::FPS_24);
    let v3 = fx
        .edit(Edit::AddTrack {
            kind: TrackKind::Video,
            index: None,
        })
        .track
        .unwrap();
    let (v1, v2) = (fx.v1, fx.v2);
    let low = append(&mut fx, v1, 0, 4);
    let mid = append(&mut fx, v2, 10, 4);
    let title = Generator::title(1, json!({ "text": "Hello" }));
    let top = fx
        .edit(Edit::PlaceGenerator {
            tracks: vec![v3],
            placement: Placement::Append,
            generator: title.clone(),
            duration: secs(4),
        })
        .clips[0];
    fx.edit(Edit::SetOpacity {
        clip: mid,
        opacity: Opacity::new(0.5),
    });
    let tracks = |m: &Composite| m.layers.iter().map(|l| l.track).collect::<Vec<_>>();
    let opaque = |m: &Composite| m.layers.iter().map(|l| l.opaque).collect::<Vec<_>>();

    let m = fx.seq().composite_at(secs(1));
    assert_eq!(tracks(&m), [v3, v2, v1]);
    assert_eq!(opaque(&m), [false, false, true]);
    assert!(m.is_covered());
    let layer = single(&m, 0);
    assert_eq!(layer.clip, top);
    assert_eq!(layer.source, ClipSource::Generator(&title));
    assert_eq!(layer.source_time, secs(1));
    assert_eq!(single(&m, 1).opacity, 0.5);
    assert_eq!(single(&m, 2).source, ClipSource::Media(fx.shot));
    assert_eq!(single(&m, 2).clip, low);

    // Fully opaque, V2 hides V1: it is never reported, so never decoded.
    fx.edit(Edit::SetOpacity {
        clip: mid,
        opacity: Opacity::default(),
    });
    let m = fx.seq().composite_at(secs(1));
    assert_eq!(tracks(&m), [v3, v2]);
    // Muted, V2 is hidden and V1 shows again.
    fx.edit(Edit::SetTrackFlags {
        track: v2,
        flags: TrackFlags {
            muted: true,
            ..TrackFlags::default()
        },
    });
    assert_eq!(tracks(&fx.seq().composite_at(secs(1))), [v3, v1]);
    // A solid color covers the frame; a title or an unknown generator does not.
    for (generator, covers) in [
        (Generator::solid_color([0.1, 0.2, 0.3]), true),
        (Generator::new("particles", 1, json!({})), false),
        (title, false),
    ] {
        fx.edit(Edit::SetGenerator {
            clip: top,
            generator,
        });
        let m = fx.seq().composite_at(secs(1));
        assert_eq!(m.layers.len(), if covers { 1 } else { 2 });
        assert!(m.is_covered());
    }
    // Past the end of every clip there is nothing.
    let m = fx.seq().composite_at(secs(4));
    assert!(m.layers.is_empty() && !m.is_covered());
}

#[test]
fn transitions_are_opaque_only_between_opaque_clips() {
    let mut fx = Fx::new(FrameRate::FPS_24);
    let v1 = fx.v1;
    let a = append(&mut fx, v1, 10, 4);
    let b = append(&mut fx, v1, 30, 4);
    fx.edit(Edit::AddTransition {
        clip: a,
        transition: TransitionSpec::cross_dissolve(secs(1)),
        with_linked: false,
    });
    assert!(fx.seq().composite_at(secs(4)).layers[0].opaque);
    fx.edit(Edit::SetOpacity {
        clip: b,
        opacity: Opacity::new(0.5),
    });
    let m = fx.seq().composite_at(secs(4));
    assert!(!m.layers[0].opaque);
    assert_eq!(running(&m, 0).incoming.opacity, 0.5);
    assert!(fx.seq().composite_at(secs(1)).layers[0].opaque);
}

#[test]
fn opacity_fades_ramp_linearly() {
    let mut fx = Fx::new(FrameRate::FPS_24);
    let v1 = fx.v1;
    let a = append(&mut fx, v1, 10, 4);
    fx.edit(Edit::SetOpacity {
        clip: a,
        opacity: Opacity::new(0.8).with_fades(secs(1), secs(2)),
    });
    let opacity = |fx: &Fx, time| single(&fx.seq().composite_at(time), 0).opacity;
    for (time, expected) in [
        (secs(0), 0.0),
        (t(1, 2), 0.4),
        (secs(1), 0.8),
        (secs(2), 0.8),
        (secs(3), 0.4),
        (t(7, 2), 0.2),
    ] {
        assert!(
            close(opacity(&fx, time), expected),
            "{time}: {}",
            opacity(&fx, time)
        );
    }
    // Opaque once the fade in is over.
    fx.edit(Edit::SetOpacity {
        clip: a,
        opacity: Opacity::default().with_fades(secs(1), Time::ZERO),
    });
    assert!(!fx.seq().composite_at(t(1, 2)).layers[0].opaque);
    assert!(fx.seq().composite_at(secs(2)).layers[0].opaque);
    // A trim leaves the fade longer than the clip; the query shortens it to the clip.
    fx.edit(Edit::SetOpacity {
        clip: a,
        opacity: Opacity::default().with_fades(secs(3), Time::ZERO),
    });
    fx.edit(Edit::Trim {
        clip: a,
        edge: fc_timeline::Edge::Out,
        delta: secs(-2),
        with_linked: true,
    });
    assert_eq!(fx.clip(a).opacity().fade_in, secs(3), "trims keep fades");
    assert!(close(opacity(&fx, secs(1)), 0.5));

    // An edge with a transition ignores its fade.
    let b = append(&mut fx, v1, 30, 4);
    fx.edit(Edit::SetOpacity {
        clip: a,
        opacity: Opacity::default().with_fades(Time::ZERO, secs(1)),
    });
    fx.edit(Edit::SetOpacity {
        clip: b,
        opacity: Opacity::default().with_fades(secs(1), Time::ZERO),
    });
    assert!(close(opacity(&fx, t(7, 4)), 0.25));
    fx.edit(Edit::AddTransition {
        clip: a,
        transition: TransitionSpec::cross_dissolve(secs(1)),
        with_linked: false,
    });
    let m = fx.seq().composite_at(t(7, 4));
    let tr = running(&m, 0);
    assert_eq!((tr.outgoing.opacity, tr.incoming.opacity), (1.0, 1.0));
}

#[test]
fn single_layer_queries_leave_generators_out() {
    let mut fx = Fx::new(FrameRate::FPS_24);
    let (v1, v2) = (fx.v1, fx.v2);
    let shot = append(&mut fx, v1, 0, 4);
    fx.edit(Edit::PlaceGenerator {
        tracks: vec![v2],
        placement: Placement::Overwrite(secs(1)),
        generator: Generator::title(1, json!({ "text": "Hi" })),
        duration: secs(2),
    });
    let m = fx.seq().at(secs(2));
    assert_eq!(m.video.len(), 1);
    assert_eq!(m.video[0].clip, shot);
    assert_eq!(fx.seq().composite_at(secs(2)).layers.len(), 2);
}

#[test]
fn crossfades_keep_power_and_extend_into_handles() {
    let mut fx = Fx::new(FrameRate::FPS_24);
    let a1 = fx.a1;
    let a = append(&mut fx, a1, 10, 4);
    let b = append(&mut fx, a1, 30, 4);
    let id = fx
        .edit(Edit::AddTransition {
            clip: a,
            transition: TransitionSpec::cross_dissolve(secs(2)),
            with_linked: false,
        })
        .transitions[0];
    let parts = fx.seq().audio_parts(secs(2)..secs(6));
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0].clip, a);
    assert_eq!(parts[0].timeline, secs(2)..secs(5));
    assert_eq!(parts[0].source, secs(12)..secs(15), "past a's out point");
    assert_eq!(parts[1].clip, b);
    assert_eq!(parts[1].timeline, secs(3)..secs(6));
    assert_eq!(parts[1].source, secs(29)..secs(32), "before b's in point");
    let ramp = fc_timeline::Ramp {
        start: secs(3),
        end: secs(5),
    };
    assert_eq!(parts[0].envelope.fall, Some(ramp));
    assert_eq!(parts[1].envelope.rise, Some(ramp));
    for n in 0..=8 {
        let time = secs(3) + t(n, 4);
        let (x, y) = (
            parts[0].envelope.gain_at(time),
            parts[1].envelope.gain_at(time),
        );
        assert!(close(x * x + y * y, 1.0), "{time}: {x} {y}");
    }
    assert_eq!(parts[0].envelope.gain_at(secs(3)), 1.0);
    assert_eq!(parts[1].envelope.gain_at(secs(3)), 0.0);
    assert!(close(parts[0].envelope.gain_at(secs(4)), 0.5f32.sqrt()));
    assert_eq!(parts[0].envelope.gain_at(secs(5)), 0.0);
    // The single-layer query still reports plain cuts.
    let plain = fx.seq().audible(secs(2)..secs(6));
    assert_eq!(plain[0].timeline, secs(2)..secs(4));
    assert_eq!(plain[1].timeline, secs(4)..secs(6));
    // A request inside the incoming clip's lead-in finds both clips.
    let parts = fx.seq().audio_parts(t(7, 2)..t(15, 4));
    assert_eq!(parts.len(), 2);

    // A dip fades the first clip out, then the second in: each is heard for half.
    fx.edit(Edit::SetTransition {
        transition: id,
        spec: TransitionSpec::new(TransitionKind::DipToBlack, secs(2)),
        with_linked: false,
    });
    let parts = fx.seq().audio_parts(secs(2)..secs(6));
    assert_eq!(parts[0].timeline, secs(2)..secs(4));
    assert_eq!(parts[1].timeline, secs(4)..secs(6));
    assert!(close(parts[0].envelope.gain_at(t(7, 2)), 0.5f32.sqrt()));
    assert!(close(parts[1].envelope.gain_at(t(9, 2)), 0.5f32.sqrt()));
    assert!(
        fx.seq()
            .audio_parts(secs(4)..t(9, 2))
            .iter()
            .all(|p| p.clip == b)
    );
}

#[test]
fn gain_and_fades_shape_the_envelope() {
    let mut fx = Fx::new(FrameRate::FPS_24);
    let a1 = fx.a1;
    let a = append(&mut fx, a1, 10, 4);
    fx.edit(Edit::SetGain {
        clip: a,
        gain: Gain::new(-6.0).with_fades(secs(1), secs(2)),
    });
    let parts = fx.seq().audio_parts(secs(0)..secs(4));
    let envelope = parts[0].envelope;
    assert!(close(envelope.gain, 0.501_187_2), "{}", envelope.gain);
    assert_eq!(envelope.gain_at(secs(0)), 0.0);
    assert!(close(
        envelope.gain_at(t(1, 2)),
        envelope.gain * 0.5f32.sqrt()
    ));
    assert_eq!(envelope.gain_at(secs(1)), envelope.gain);
    assert_eq!(envelope.gain_at(secs(2)), envelope.gain);
    assert!(close(
        envelope.gain_at(secs(3)),
        envelope.gain * 0.5f32.sqrt()
    ));
    assert_eq!(envelope.gain_at(secs(4)), 0.0);
    assert!(close(Gain::new(6.0).linear() as f32, 1.995_262_3));
    // Muted tracks are silent.
    fx.edit(Edit::SetTrackFlags {
        track: a1,
        flags: TrackFlags {
            muted: true,
            ..TrackFlags::default()
        },
    });
    assert!(fx.seq().audio_parts(secs(0)..secs(4)).is_empty());
}
