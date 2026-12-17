//! Generator clips (titles, solid colors) and per-clip opacity and gain.

mod common;

use common::{Fx, secs, t};
use fc_core::{FrameRate, Time};
use fc_timeline::{
    ClipSource, Edge, Edit, EditError, Gain, Generator, NO_MEDIA, NewClip, Opacity, Operation,
    Placement, Project,
};
use serde_json::{Value, json};

fn fx() -> Fx {
    Fx::new(FrameRate::FPS_24)
}

fn title(text: &str) -> Generator {
    Generator::title(3, json!({ "text": text, "style": { "size": 48 } }))
}

#[test]
fn generator_clips_edit_like_any_clip() {
    let mut fx = fx();
    let v2 = fx.v2;
    let spec = title("Opening");
    let clip = fx
        .edit(Edit::PlaceGenerator {
            tracks: vec![v2],
            placement: Placement::Overwrite(secs(5)),
            generator: spec.clone(),
            duration: secs(3),
        })
        .clips[0];
    let c = fx.clip(clip);
    assert_eq!(c.media, NO_MEDIA);
    assert_eq!(c.source(), ClipSource::Generator(&spec));
    assert!(c.is_generator());
    assert_eq!(c.source_range(), secs(0)..secs(3));

    // No length limit at either end: the generator's clock may start before zero.
    let trim = |edge, delta| Edit::Trim {
        clip,
        edge,
        delta,
        with_linked: true,
    };
    fx.edit(trim(Edge::In, secs(-5)));
    assert_eq!(fx.clip(clip).source_in, secs(-5));
    assert_eq!(fx.spans(v2), [(secs(0), secs(8))]);
    fx.edit(trim(Edge::Out, secs(3600)));
    assert_eq!(fx.clip(clip).duration, secs(3608));

    // Split pieces are independent titles.
    let right = fx
        .edit(Edit::Split {
            clip,
            at: secs(4),
            with_linked: true,
        })
        .clips[0];
    assert_eq!(fx.clip(right).generator, Some(spec.clone()));
    assert_eq!(fx.clip(right).source_in, secs(-1));
    let new = title("Chapter two");
    fx.edit(Edit::SetGenerator {
        clip: right,
        generator: new.clone(),
    });
    assert_eq!(fx.p.undo_label(), Some("Change generator"));
    assert_eq!(fx.clip(right).generator, Some(new));
    assert_eq!(fx.clip(clip).generator, Some(spec));

    // Linked to music, it moves with it.
    let music = fx
        .edit(Edit::Append {
            tracks: vec![fx.a2],
            clip: NewClip::new(fx.music, secs(0), secs(4)),
        })
        .clips[0];
    fx.edit(Edit::Link {
        clips: vec![clip, music],
    });
    fx.edit(Edit::Move {
        clip,
        to: secs(4000),
        track: None,
        with_linked: true,
    });
    assert_eq!(fx.clip(music).timeline_start, secs(4000));
    fx.edit(Edit::SetSpeed {
        clip,
        speed: fc_core::Rational::from_int(2),
        ripple: false,
        with_linked: false,
    });
    assert_eq!(fx.clip(clip).duration, secs(2));
    fx.edit(Edit::Delete {
        clips: vec![clip],
        with_linked: true,
    });
    assert!(fx.seq().clip(music).is_none());
}

#[test]
fn generators_go_on_video_tracks_only() {
    let mut fx = fx();
    let black = |tracks, placement| Edit::PlaceGenerator {
        tracks,
        placement,
        generator: Generator::solid_color([0.0, 0.0, 0.0]),
        duration: secs(2),
    };
    fx.refuse(
        black(vec![fx.a1], Placement::Append),
        EditError::WrongTrackKind {
            track: fx.a1,
            expected: fc_timeline::TrackKind::Video,
        },
    );
    fx.refuse(
        black(vec![fx.v1, fx.a2], Placement::Insert(Time::ZERO)),
        EditError::WrongTrackKind {
            track: fx.a2,
            expected: fc_timeline::TrackKind::Video,
        },
    );
    // On two video tracks it is placed twice, linked.
    let created = fx.edit(black(vec![fx.v1, fx.v2], Placement::Append));
    assert_eq!(fx.p.undo_label(), Some("Add generator"));
    assert_eq!(created.clips.len(), 2);
    assert!(fx.clip(created.clips[0]).link.is_some());
    // Inserting pushes later material right, as for a file clip.
    let created = fx.edit(black(vec![fx.v1], Placement::Insert(secs(1))));
    assert_eq!(fx.clip(created.clips[0]).timeline_start, secs(1));
    assert_eq!(fx.spans(fx.v1).last().unwrap().1, secs(4));
    let created = fx.edit(black(vec![fx.v1], Placement::Overwrite(secs(3))));
    assert_eq!(fx.spans(fx.v1).last().unwrap(), &(secs(3), secs(5)));
    assert_eq!(fx.clip(created.clips[0]).duration, secs(2));
    fx.refuse(
        Edit::PlaceGenerator {
            tracks: vec![fx.v1],
            placement: Placement::Append,
            generator: Generator::solid_color([0.0; 3]),
            duration: Time::ZERO,
        },
        EditError::EmptyClip,
    );
}

#[test]
fn bad_generators_are_refused() {
    let mut fx = fx();
    let shot = fx
        .edit(Edit::Append {
            tracks: vec![fx.v1],
            clip: fx.shot(0, 2),
        })
        .clips[0];
    fx.refuse(
        Edit::SetGenerator {
            clip: shot,
            generator: title("No"),
        },
        EditError::NotAGenerator(shot),
    );
    let v1 = fx.v1;
    let place = |generator| Edit::PlaceGenerator {
        tracks: vec![v1],
        placement: Placement::Append,
        generator,
        duration: secs(1),
    };
    let bad_color = Generator::new(Generator::SOLID_COLOR, 1, json!({ "rgb": [0, 2, 0] }));
    assert_eq!(bad_color.solid_rgb(), None);
    fx.refuse(
        place(bad_color.clone()),
        EditError::InvalidGenerator("solid_color".into()),
    );
    fx.refuse(
        place(Generator::new("", 1, Value::Null)),
        EditError::InvalidGenerator(String::new()),
    );
    let black = fx.edit(place(Generator::solid_color([0.0; 3]))).clips[0];
    fx.refuse(
        Edit::SetGenerator {
            clip: black,
            generator: bad_color,
        },
        EditError::InvalidGenerator("solid_color".into()),
    );
    // NO_MEDIA never names a file.
    fx.refuse(
        Edit::Append {
            tracks: vec![fx.v1],
            clip: NewClip::new(NO_MEDIA, Time::ZERO, secs(1)),
        },
        EditError::NoSuchMedia(NO_MEDIA),
    );
    // A future version of a solid color is kept opaque, and not assumed to cover the frame.
    let future = Generator::new(Generator::SOLID_COLOR, 2, json!({ "gradient": [] }));
    assert!(!future.is_opaque());
    fx.edit(place(future));
}

#[test]
fn generator_kinds() {
    let red = Generator::solid_color([1.0, 0.0, 0.0]);
    assert_eq!(red.solid_rgb(), Some([1.0, 0.0, 0.0]));
    assert!(red.is_opaque() && !red.is_title());
    let t = title("Hi");
    assert!(t.is_title() && !t.is_opaque());
    assert_eq!(t.version, 3);
    assert_eq!(t.params["text"], "Hi");
}

#[test]
fn opacity_and_gain_are_operations() {
    let mut fx = fx();
    let (v, a) = fx.append_av(0, 4);
    let grade = Operation::new(1, "color.grade", 2, json!({ "exposure": 0.5 }));
    fx.edit(Edit::SetOperations {
        clip: v,
        operations: vec![grade.clone()],
    });
    let half = Opacity::new(0.5).with_fades(secs(1), Time::ZERO);
    fx.edit(Edit::SetOpacity {
        clip: v,
        opacity: half,
    });
    assert_eq!(fx.p.undo_label(), Some("Change opacity"));
    assert_eq!(fx.clip(v).opacity(), half);
    assert_eq!(
        fx.clip(v).operations,
        [
            grade.clone(),
            Operation::new(
                2,
                Opacity::KIND,
                1,
                json!({ "opacity": 0.5, "fade_in": [1, 1] })
            )
        ]
    );
    // Back to the default, the operation goes away.
    fx.edit(Edit::SetOpacity {
        clip: v,
        opacity: Opacity::default(),
    });
    assert_eq!(fx.clip(v).operations, [grade]);
    assert_eq!(fx.clip(v).opacity(), Opacity::default());

    let gain = Gain::new(-3.5).with_fades(t(1, 2), t(1, 4));
    fx.edit(Edit::SetGain { clip: a, gain });
    assert_eq!(fx.p.undo_label(), Some("Change gain"));
    assert_eq!(fx.clip(a).gain(), gain);
    assert_eq!(
        fx.clip(a).operations,
        [Operation::new(
            1,
            Gain::KIND,
            1,
            json!({ "gain_db": -3.5, "fade_in": [1, 2], "fade_out": [1, 4] })
        )]
    );
    // The same value again is no change.
    let label = fx.p.undo_label();
    fx.apply(Edit::SetGain { clip: a, gain }).unwrap();
    assert_eq!(fx.p.undo_label(), label);
}

#[test]
fn levels_keep_params_they_do_not_know() {
    let mut fx = fx();
    let (v, _) = fx.append_av(0, 4);
    let future = Operation::new(
        7,
        Opacity::KIND,
        1,
        json!({ "opacity": 0.25, "keyframes": [[0, 1]] }),
    );
    fx.edit(Edit::SetOperations {
        clip: v,
        operations: vec![future],
    });
    assert_eq!(fx.clip(v).opacity().value, 0.25);
    fx.edit(Edit::SetOpacity {
        clip: v,
        opacity: Opacity::default(),
    });
    assert_eq!(
        fx.clip(v).operations,
        [Operation::new(
            7,
            Opacity::KIND,
            1,
            json!({ "keyframes": [[0, 1]] })
        )]
    );
    // A version this build does not read is kept and ignored.
    let v2 = Operation::new(8, Opacity::KIND, 2, json!("anything"));
    fx.edit(Edit::SetOperations {
        clip: v,
        operations: vec![v2],
    });
    assert_eq!(fx.clip(v).opacity(), Opacity::default());
}

#[test]
fn bad_levels_are_refused() {
    let mut fx = fx();
    let (v, a) = fx.append_av(0, 4);
    let opacity = |opacity| Edit::SetOpacity { clip: v, opacity };
    for bad in [1.5, -0.1, f64::NAN, f64::INFINITY] {
        fx.refuse(
            opacity(Opacity::new(bad)),
            EditError::InvalidOpacity { clip: v },
        );
    }
    fx.refuse(
        opacity(Opacity::default().with_fades(secs(-1), Time::ZERO)),
        EditError::InvalidFade { clip: v },
    );
    fx.refuse(
        opacity(Opacity::default().with_fades(secs(2), t(5, 2))),
        EditError::InvalidFade { clip: v },
    );
    fx.edit(opacity(Opacity::default().with_fades(secs(2), secs(2))));
    let gain = |gain| Edit::SetGain { clip: a, gain };
    for bad in [24.5, f64::NAN, f64::NEG_INFINITY] {
        fx.refuse(gain(Gain::new(bad)), EditError::InvalidGain { clip: a });
    }
    fx.edit(gain(Gain::new(Gain::MAX_DB)));
    fx.edit(gain(Gain::new(-120.0)));
    // Each on its own kind of track.
    fx.refuse(
        Edit::SetOpacity {
            clip: a,
            opacity: Opacity::new(0.5),
        },
        EditError::WrongTrackKind {
            track: fx.a1,
            expected: fc_timeline::TrackKind::Video,
        },
    );
    fx.refuse(
        Edit::SetGain {
            clip: v,
            gain: Gain::new(-1.0),
        },
        EditError::WrongTrackKind {
            track: fx.v1,
            expected: fc_timeline::TrackKind::Audio,
        },
    );
    // Through plain operations too.
    let set = |params| Edit::SetOperations {
        clip: v,
        operations: vec![Operation::new(1, Opacity::KIND, 1, params)],
    };
    fx.refuse(
        set(json!({ "opacity": 2 })),
        EditError::InvalidOpacity { clip: v },
    );
    fx.refuse(
        set(json!({ "opacity": "half" })),
        EditError::InvalidOpacity { clip: v },
    );
    fx.refuse(set(json!([1])), EditError::InvalidOpacity { clip: v });
    fx.refuse(
        set(json!({ "fade_in": [-1, 1] })),
        EditError::InvalidFade { clip: v },
    );
    fx.refuse(
        set(json!({ "fade_in": "soon" })),
        EditError::InvalidOpacity { clip: v },
    );
}

#[test]
fn cuts_leave_new_edges_without_fades() {
    let mut fx = fx();
    let (v, a) = fx.append_av(0, 4);
    let fades = (secs(1), secs(1));
    fx.edit(Edit::SetOpacity {
        clip: v,
        opacity: Opacity::new(0.5).with_fades(fades.0, fades.1),
    });
    fx.edit(Edit::SetGain {
        clip: a,
        gain: Gain::new(-2.0).with_fades(fades.0, fades.1),
    });
    let created = fx
        .edit(Edit::Split {
            clip: v,
            at: secs(2),
            with_linked: true,
        })
        .clips;
    let (v_right, a_right) = (created[0], created[1]);
    assert_eq!(
        fx.clip(v).opacity(),
        Opacity::new(0.5).with_fades(secs(1), Time::ZERO)
    );
    assert_eq!(
        fx.clip(v_right).opacity(),
        Opacity::new(0.5).with_fades(Time::ZERO, secs(1))
    );
    assert_eq!(
        fx.clip(a).gain(),
        Gain::new(-2.0).with_fades(secs(1), Time::ZERO)
    );
    assert_eq!(
        fx.clip(a_right).gain(),
        Gain::new(-2.0).with_fades(Time::ZERO, secs(1))
    );
    // Overwriting the middle of a clip cuts it the same way; trims keep fades.
    fx.edit(Edit::Overwrite {
        tracks: vec![fx.v1],
        at: t(1, 2),
        clip: fx.shot(30, 1),
    });
    let ids = fx.ids(fx.v1);
    assert_eq!(fx.clip(ids[0]).opacity().fade_in, secs(1));
    assert_eq!(fx.clip(ids[0]).opacity().fade_out, Time::ZERO);
    assert_eq!(fx.clip(ids[2]).opacity().fade_in, Time::ZERO);
    fx.edit(Edit::Trim {
        clip: v_right,
        edge: Edge::Out,
        delta: secs(-1),
        with_linked: false,
    });
    assert_eq!(fx.clip(v_right).opacity().fade_out, secs(1));
}

#[test]
fn generator_clips_save_without_media() {
    let mut fx = fx();
    let clip = fx
        .edit(Edit::PlaceGenerator {
            tracks: vec![fx.v2],
            placement: Placement::Append,
            generator: title("Saved"),
            duration: secs(2),
        })
        .clips[0];
    let json: Value = serde_json::from_str(&fx.p.to_json().unwrap()).unwrap();
    let saved = &json["sequences"][0]["tracks"][1]["clips"][0];
    assert_eq!(saved["id"], json!(clip.0));
    assert!(saved.get("media").is_none(), "{saved}");
    assert_eq!(saved["generator"]["kind"], "title");
    assert_eq!(saved["generator"]["version"], 3);
    assert_eq!(saved["generator"]["params"]["text"], "Saved");
    let loaded = Project::from_json(&json.to_string()).unwrap();
    assert_eq!(loaded.sequences(), fx.p.sequences());
}
