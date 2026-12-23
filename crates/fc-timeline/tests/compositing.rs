//! Compositing queries: layers, running transitions, opacity, covered tracks and audio
//! envelopes.

mod common;

use common::{Fx, secs, t};
use fc_core::{ClipId, FrameRate, Rational, Rounding, Time, TrackId};
use fc_timeline::{
    Alignment, ClipLayer, ClipSource, Composite, Edge, Edit, EditError, Gain, Generator,
    LayerContent, NewClip, Opacity, Operation, Placement, TrackFlags, TrackKind, TransitionKind,
    TransitionLayer, TransitionSpec,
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
    // The weights themselves are tested in the crate; callers get them from the layer.
    assert_eq!(TransitionKind::DipToBlack.dip_color(), Some([0.0; 3]));
    assert_eq!(TransitionKind::DipToWhite.dip_color(), Some([1.0; 3]));
    assert_eq!(TransitionKind::CrossDissolve.dip_color(), None);
    let future = TransitionKind::from_name("wipe");
    assert_eq!(future, TransitionKind::Other("wipe".into()));
    assert_eq!(future.name(), "wipe");
    assert_eq!(future.dip_color(), None, "unknown kinds dissolve");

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

/// Setting the level a clip already has changes nothing: no undo step, and no refusal on a
/// locked track. A split leaves the left piece an opacity operation without its fade out,
/// which reads as the default.
#[test]
fn setting_the_same_level_is_no_change() {
    let mut fx = Fx::new(FrameRate::FPS_24);
    let v1 = fx.v1;
    let a = append(&mut fx, v1, 10, 4);
    let opacity = Opacity::default().with_fades(Time::ZERO, secs(1));
    fx.edit(Edit::SetOpacity { clip: a, opacity });
    fx.edit(Edit::Split {
        clip: a,
        at: secs(1),
        with_linked: true,
    });
    fx.set_locked(v1, true);
    let (before, revision) = (fx.seq().clone(), fx.p.revision());
    let opacity = Opacity::default();
    assert_eq!(fx.clip(a).opacity(), opacity);
    fx.apply(Edit::SetOpacity { clip: a, opacity }).unwrap();
    assert_eq!((fx.seq(), fx.p.revision()), (&before, revision));
}

/// Of two operations of a kind the first sets the level. Setting it to the default doesn't
/// take that one out and let the second take over.
#[test]
fn the_default_level_holds_over_a_second_operation() {
    let mut fx = Fx::new(FrameRate::FPS_24);
    let v1 = fx.v1;
    let a = append(&mut fx, v1, 10, 4);
    let opacity = |id, value| Operation::new(id, Opacity::KIND, 1, json!({ "opacity": value }));
    let operations = vec![opacity(0, 0.8), opacity(1, 0.3)];
    fx.edit(Edit::SetOperations {
        clip: a,
        operations: operations.clone(),
    });
    let default = Opacity::default();
    fx.edit(Edit::SetOpacity {
        clip: a,
        opacity: default,
    });
    assert_eq!(fx.clip(a).opacity(), default);
    assert_eq!(fx.clip(a).operations[1], operations[1]);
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

/// A 25 frame dissolve centered on a cut at 23.976 fps, from a clip at 3/2 speed into one at
/// 1/2 whose in point leaves exactly the head the dissolve plays: one tick less is refused,
/// and every frame maps both clips exactly, the blend running half a frame off the grid.
#[test]
fn dissolve_between_speed_changes_at_23_976() {
    let rate = FrameRate::new(24000, 1001);
    let f = |n| rate.time_of_frame(n);
    let (fast, slow) = (Rational::new(3, 2), Rational::new(1, 2));
    // 12.5 frames before the cut, at half speed.
    let head = f(25).scale(Rational::new(1, 4));
    let build = |head: Time| {
        let mut fx = Fx::new(rate);
        let (v1, shot) = (fx.v1, fx.shot);
        let clip = |source_in, speed| NewClip::new(shot, source_in, f(48)).with_speed(speed);
        let a = append_clip(&mut fx, v1, clip(secs(10), fast));
        let b = append_clip(&mut fx, v1, clip(head, slow));
        let add = Edit::AddTransition {
            clip: a,
            transition: TransitionSpec::cross_dissolve(f(25)),
            with_linked: false,
        };
        (fx, a, b, add)
    };
    let (mut fx, _, b, add) = build(head - t(1, 90_000));
    let err = fx.refused(add);
    assert!(
        matches!(err, EditError::NotEnoughHandles { clip, edge: Edge::In, needed, .. }
            if clip == b && needed == f(25).scale(Rational::new(1, 2))),
        "{err:?}"
    );

    let (mut fx, a, b, add) = build(head);
    fx.edit(add);
    // The span is frames 35.5..60.5: frames 36 to 60 blend, at progress (k + 1/2) / 25.
    for n in 32..64 {
        let time = f(n);
        let m = fx.seq().composite_at(time);
        if (36..=60).contains(&n) {
            let tr = running(&m, 0);
            assert_eq!(
                tr.progress,
                Rational::new(2 * (n - 36) + 1, 50),
                "frame {n}"
            );
            assert_eq!(tr.outgoing.source_time, secs(10) + time.scale(fast));
            assert_eq!(tr.incoming.source_time, head + (time - f(48)).scale(slow));
            assert!(!tr.incoming.source_time.is_negative());
        } else {
            let layer = single(&m, 0);
            assert_eq!(layer.clip, if n < 48 { a } else { b }, "frame {n}");
            let clip = fx.clip(layer.clip);
            assert_eq!(Some(layer.source_time), clip.source_time_at(time));
        }
    }
}

/// The tail a transition plays past the out point is measured at the clip's speed, exactly:
/// at 29.97 fps and double speed, a dissolve starting at the cut may last half as many
/// timeline frames as there are source frames left, and its last frame shows the file's end.
#[test]
fn tails_are_exact_at_29_97_and_double_speed() {
    let rate = FrameRate::new(30000, 1001);
    let f = |n| rate.time_of_frame(n);
    let mut fx = Fx::new(rate);
    let (v1, shot) = (fx.v1, fx.shot);
    // 30 frames at double speed ending 30 source frames before the end of the 60 s file.
    let fast = NewClip::new(shot, secs(60) - f(90), f(30)).with_speed(Rational::from_int(2));
    let a = append_clip(&mut fx, v1, fast);
    let b = append_clip(&mut fx, v1, NewClip::new(shot, secs(20), f(30)));
    let start = |n| TransitionSpec::cross_dissolve(f(n)).with_alignment(Alignment::StartAtCut);
    let err = fx.refused(Edit::AddTransition {
        clip: a,
        transition: start(16),
        with_linked: false,
    });
    assert!(
        matches!(err, EditError::NotEnoughHandles { clip, edge: Edge::Out, needed, available, .. }
            if clip == a && needed == f(16) && available == f(15)),
        "{err:?}"
    );
    fx.edit(Edit::AddTransition {
        clip: a,
        transition: start(15),
        with_linked: false,
    });
    let first = fx.seq().composite_at_frame(30);
    let first = running(&first, 0);
    assert_eq!(first.progress, Rational::ZERO);
    assert_eq!(first.outgoing.source_time, secs(60) - f(30));
    assert_eq!(first.incoming.source_time, secs(20));
    let last = fx.seq().composite_at_frame(44);
    let last = running(&last, 0);
    assert_eq!(last.progress, Rational::new(14, 15));
    assert_eq!(last.outgoing.source_time, secs(60) - f(2));
    assert_eq!(last.incoming.source_time, secs(20) + f(14));
    assert_eq!(single(&fx.seq().composite_at_frame(45), 0).clip, b);
}

/// A dip shows only its color on its middle frame (the cut, when centered), the frames either
/// side fade symmetrically, and the sound is silent at the same instant.
#[test]
fn dips_reach_their_color_on_the_middle_frame() {
    let rate = FrameRate::new(24000, 1001);
    let f = |n| rate.time_of_frame(n);
    for (frames, alignment, middle) in [
        (25, Alignment::Center, 96),
        (24, Alignment::Center, 96),
        (24, Alignment::EndAtCut, 84),
        (12, Alignment::StartAtCut, 102),
    ] {
        let mut fx = Fx::new(rate);
        let (v1, a1, shot) = (fx.v1, fx.a1, fx.shot);
        let dip =
            TransitionSpec::new(TransitionKind::DipToBlack, f(frames)).with_alignment(alignment);
        for track in [v1, a1] {
            let a = append_clip(&mut fx, track, NewClip::new(shot, f(240), f(96)));
            append_clip(&mut fx, track, NewClip::new(shot, f(720), f(96)));
            fx.edit(Edit::AddTransition {
                clip: a,
                transition: dip.clone(),
                with_linked: false,
            });
        }
        let m = fx.seq().composite_at_frame(middle);
        let tr = running(&m, 0);
        assert_eq!(tr.progress, Rational::new(1, 2), "{frames} {alignment:?}");
        assert_eq!(tr.weights(), (0.0, 0.0));
        assert!(m.layers[0].opaque, "the color covers what is below");
        let before = running(&fx.seq().composite_at_frame(middle - 1), 0).weights();
        let after = running(&fx.seq().composite_at_frame(middle + 1), 0).weights();
        assert!(before.0 > 0.0 && before.1 == 0.0, "{before:?}");
        assert!(after.0 == 0.0 && close(after.1, before.0), "{after:?}");

        let parts = fx.seq().audio_parts(f(middle - 1)..f(middle + 1));
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].timeline.end, f(middle));
        assert_eq!(parts[1].timeline.start, f(middle));
        for part in &parts {
            assert_eq!(part.envelope.gain_at(f(middle)), 0.0);
        }
        assert_eq!(tr.turn, Rational::new(1, 2), "on the grid, the midpoint");
    }
}

/// A dip of an odd number of frames starting or ending at the cut has its midpoint between
/// two frames. It turns on the frame before the midpoint, so that frame shows only the
/// color, at 23.976 and 29.97 fps alike: progress stays exact, the first frame is the
/// outgoing picture alone and the last one already shows the incoming picture (no flash
/// frame), the weights fall to the color and rise from it, and the sound is silent at the
/// same instant. A one-frame dip is a frame of the color.
#[test]
fn odd_dips_starting_or_ending_at_the_cut_reach_their_color() {
    for rate in [FrameRate::new(24000, 1001), FrameRate::new(30000, 1001)] {
        let f = |n| rate.time_of_frame(n);
        for frames in [1, 3, 5, 25, 31] {
            for (alignment, first) in [
                (Alignment::StartAtCut, 96),
                (Alignment::EndAtCut, 96 - frames),
            ] {
                let mut fx = Fx::new(rate);
                let (v1, a1, shot) = (fx.v1, fx.a1, fx.shot);
                let dip = TransitionSpec::new(TransitionKind::DipToWhite, f(frames))
                    .with_alignment(alignment);
                for track in [v1, a1] {
                    let a = append_clip(&mut fx, track, NewClip::new(shot, f(240), f(96)));
                    append_clip(&mut fx, track, NewClip::new(shot, f(720), f(96)));
                    fx.edit(Edit::AddTransition {
                        clip: a,
                        transition: dip.clone(),
                        with_linked: false,
                    });
                }
                let case = format!("{frames} frames {alignment:?} at {rate:?}");
                let middle = first + (frames - 1) / 2;
                assert_eq!(
                    single(&fx.seq().composite_at_frame(first - 1), 0).opacity,
                    1.0
                );
                assert_eq!(
                    single(&fx.seq().composite_at_frame(first + frames), 0).opacity,
                    1.0
                );
                let mut previous = (2.0, -1.0);
                for n in first..first + frames {
                    let m = fx.seq().composite_at_frame(n);
                    let tr = running(&m, 0);
                    assert_eq!(tr.progress, Rational::new(n - first, frames), "{case} {n}");
                    assert_eq!(tr.turn, Rational::new((frames - 1) / 2, frames), "{case}");
                    let (out, inc) = tr.weights();
                    if n == middle {
                        assert_eq!((out, inc), (0.0, 0.0), "{case}: the color alone");
                    } else if n < middle {
                        assert!(inc == 0.0 && out > 0.0 && out < previous.0, "{case} {n}");
                    } else {
                        assert!(out == 0.0 && inc > previous.1 && inc < 1.0, "{case} {n}");
                    }
                    previous = (out, inc);
                }
                if frames > 1 {
                    let first_frame = fx.seq().composite_at_frame(first);
                    assert_eq!(running(&first_frame, 0).weights(), (1.0, 0.0), "{case}");
                    let last = fx.seq().composite_at_frame(first + frames - 1);
                    assert!(running(&last, 0).weights().1 > 0.0, "{case}");
                }

                // The outgoing sound ends where the picture is the color alone, the incoming
                // sound starts there.
                let parts = fx.seq().audio_parts(f(first - 1)..f(first + frames));
                assert_eq!(parts.len(), 2, "{case}");
                assert_eq!(parts[0].timeline, f(first - 1)..f(middle), "{case}");
                assert_eq!(parts[1].timeline, f(middle)..f(first + frames), "{case}");
                for part in &parts {
                    assert_eq!(part.envelope.gain_at(f(middle)), 0.0, "{case}");
                }
                assert!(parts[0].envelope.gain_at(f(middle - 1)) > 0.0, "{case}");
                assert!(parts[1].envelope.gain_at(f(middle + 1)) > 0.0, "{case}");
            }
        }
    }
}

/// A dip that lasts no whole number of frames (one second at 29.97 fps) starting at a cut on
/// the frame grid turns on the frame start nearest its midpoint (14.985 frames in: frame 15),
/// so one frame shows the color alone; before turns existed none did. Its picture and sound
/// still fall and rise monotonically, and the sound is silent at the same instant.
#[test]
fn dips_of_a_fractional_frame_count_reach_their_color() {
    let rate = FrameRate::new(30000, 1001);
    let f = |n| rate.time_of_frame(n);
    let mut fx = Fx::new(rate);
    let (v1, a1, shot) = (fx.v1, fx.a1, fx.shot);
    let dip = TransitionSpec::new(TransitionKind::DipToBlack, secs(1))
        .with_alignment(Alignment::StartAtCut);
    for track in [v1, a1] {
        let a = append_clip(&mut fx, track, NewClip::new(shot, f(240), f(96)));
        append_clip(&mut fx, track, NewClip::new(shot, f(720), f(96)));
        fx.edit(Edit::AddTransition {
            clip: a,
            transition: dip.clone(),
            with_linked: false,
        });
    }
    let turn = 96 + 15;
    let mut previous = (2.0, -1.0);
    // The dip covers frame starts 96 to 125 (it ends 29.97 frames after the cut).
    for n in 96..126 {
        let m = fx.seq().composite_at_frame(n);
        let tr = running(&m, 0);
        assert_eq!(tr.turn, Rational::new(15 * 1001, 30000));
        let (out, inc) = tr.weights();
        if n == turn {
            assert_eq!((out, inc), (0.0, 0.0), "the color alone");
        } else if n < turn {
            assert!(inc == 0.0 && out > 0.0 && out < previous.0, "{n}");
        } else {
            assert!(out == 0.0 && inc > previous.1 && inc < 1.0, "{n}");
        }
        previous = (out, inc);
    }
    assert_eq!(single(&fx.seq().composite_at_frame(126), 0).opacity, 1.0);
    let parts = fx.seq().audio_parts(f(95)..f(127));
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0].timeline.end, f(turn));
    assert_eq!(parts[1].timeline.start, f(turn));
    for part in &parts {
        assert_eq!(part.envelope.gain_at(f(turn)), 0.0);
    }
}

/// Each side of a crossfade keeps its own gain: at the midpoint it is 3 dB below that gain,
/// and the two sides' powers, relative to their gains, always sum to one.
#[test]
fn crossfades_scale_with_each_clips_gain() {
    let mut fx = Fx::new(FrameRate::FPS_24);
    let a1 = fx.a1;
    let a = append(&mut fx, a1, 10, 4);
    let b = append(&mut fx, a1, 30, 4);
    fx.edit(Edit::SetGain {
        clip: a,
        gain: Gain::new(-6.0),
    });
    fx.edit(Edit::SetGain {
        clip: b,
        gain: Gain::new(4.5),
    });
    fx.edit(Edit::AddTransition {
        clip: a,
        transition: TransitionSpec::cross_dissolve(secs(2)),
        with_linked: false,
    });
    let parts = fx.seq().audio_parts(secs(3)..secs(5));
    let (out, inc) = (parts[0].envelope, parts[1].envelope);
    assert!(close(out.gain, Gain::new(-6.0).linear() as f32));
    assert!(close(inc.gain, Gain::new(4.5).linear() as f32));
    let db = |x: f32, gain: f32| 20.0 * (x / gain).log10();
    assert!((db(out.gain_at(secs(4)), out.gain) + 3.0103).abs() < 1e-3);
    assert!((db(inc.gain_at(secs(4)), inc.gain) + 3.0103).abs() < 1e-3);
    for n in 0..=16 {
        let time = secs(3) + t(n, 8);
        let (x, y) = (out.gain_at(time) / out.gain, inc.gain_at(time) / inc.gain);
        assert!((x * x + y * y - 1.0).abs() < 1e-5, "{time}: {x} {y}");
    }
}

/// The queries that refill a caller's list give the same answers and, once the list has
/// room, allocate nothing.
#[test]
fn queries_into_reused_lists_match() {
    let mut fx = Fx::new(FrameRate::FPS_24);
    let (v1, v2, a1) = (fx.v1, fx.v2, fx.a1);
    let a = append(&mut fx, v1, 10, 4);
    append(&mut fx, v1, 30, 4);
    let s = append(&mut fx, a1, 10, 4);
    append(&mut fx, a1, 30, 4);
    for clip in [a, s] {
        fx.edit(Edit::AddTransition {
            clip,
            transition: TransitionSpec::cross_dissolve(secs(1)),
            with_linked: false,
        });
    }
    fx.edit(Edit::PlaceGenerator {
        tracks: vec![v2],
        placement: Placement::Overwrite(secs(2)),
        generator: Generator::title(1, json!({ "text": "Hi" })),
        duration: secs(4),
    });
    let seq = fx.seq();
    let (mut layers, mut parts) = (Vec::with_capacity(2), Vec::with_capacity(2));
    for n in 0..200 {
        let time = FrameRate::FPS_24.time_of_frame(n);
        seq.composite_into(time, &mut layers);
        assert_eq!(layers, seq.composite_at(time).layers, "frame {n}");
        let range = time..time + t(1, 24);
        seq.audio_parts_into(range.clone(), &mut parts);
        assert_eq!(parts, seq.audio_parts(range), "frame {n}");
    }
    assert_eq!((layers.capacity(), parts.capacity()), (2, 2));
}
