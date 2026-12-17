//! Saving and loading transitions, generator clips and levels; loading 1.0 files.

mod common;

use common::{Fx, secs, t};
use fc_core::{ClipId, FrameRate};
use fc_timeline::{
    Edge, Edit, EditError, FileError, FormatVersion, Gain, Generator, LayerContent, Opacity,
    Placement, Project, TrackFlags, TrackKind, TransitionKind, TransitionSpec,
};
use serde_json::{Value, json};

/// Two linked picture and sound pairs with a dissolve (and its crossfade), a title, an
/// opacity and a gain.
fn sample() -> Fx {
    let mut fx = Fx::new(FrameRate::new(24000, 1001));
    let (va, aa) = fx.append_av(10, 4);
    fx.append_av(30, 4);
    fx.edit(Edit::AddTransition {
        clip: va,
        transition: TransitionSpec::cross_dissolve(secs(1)),
        with_linked: true,
    });
    let title = Generator::title(1, json!({ "text": "Lower third", "box": [0.1, 0.8] }));
    let clip = fx
        .edit(Edit::PlaceGenerator {
            tracks: vec![fx.v2],
            placement: Placement::Overwrite(secs(1)),
            generator: title,
            duration: secs(2),
        })
        .clips[0];
    fx.edit(Edit::SetOpacity {
        clip,
        opacity: Opacity::new(0.9).with_fades(t(1, 2), t(1, 2)),
    });
    fx.edit(Edit::SetGain {
        clip: aa,
        gain: Gain::new(-6.0).with_fades(Default::default(), secs(1)),
    });
    fx
}

fn sample_json() -> Value {
    serde_json::from_str(&sample().p.to_json().unwrap()).unwrap()
}

fn v1(json: &mut Value) -> &mut Value {
    &mut json["sequences"][0]["tracks"][0]
}

/// Loads `json` after `change`, expecting an error and no panic.
fn refused(change: impl FnOnce(&mut Value)) -> FileError {
    let mut json = sample_json();
    change(&mut json);
    let text = json.to_string();
    match std::panic::catch_unwind(|| Project::from_json(&text)) {
        Ok(result) => result.expect_err("loaded"),
        Err(_) => panic!("loading panicked"),
    }
}

#[test]
fn compositing_survives_save_and_load() {
    let fx = sample();
    let json = fx.p.to_json().unwrap();
    let loaded = Project::from_json(&json).unwrap();
    assert_eq!(loaded.sequences(), fx.p.sequences());
    assert_eq!(loaded.to_json().unwrap(), json);
    assert_eq!(
        loaded.format_version(),
        FormatVersion { major: 1, minor: 1 }
    );

    let value: Value = serde_json::from_str(&json).unwrap();
    let tracks = &value["sequences"][0]["tracks"];
    let tr = &tracks[0]["transitions"][0];
    assert_eq!(tr["kind"], "cross_dissolve");
    assert_eq!(tr["alignment"], "center");
    assert_eq!(tr["duration"], json!([1, 1]));
    assert_eq!(tracks[2]["transitions"].as_array().unwrap().len(), 1);
    assert!(
        tracks[1].get("transitions").is_none(),
        "empty lists are not saved"
    );
    assert_eq!(tracks[1]["clips"][0]["generator"]["kind"], "title");
}

#[test]
fn version_1_0_files_load_unchanged() {
    let old = json!({
        "format_version": { "major": 1, "minor": 0 },
        "ids": { "next": 9 },
        "media": [
            {
                "id": 1,
                "path": "shots/A001.mov",
                "proxy": "proxies/A001.mov",
                "duration": [60, 1],
                "metadata": { "codec": "hevc" }
            },
            { "id": 2, "path": "audio/music.wav", "proxy": null, "duration": null, "metadata": null }
        ],
        "sequences": [{
            "name": "Main",
            "frame_rate": [24000, 1001],
            "audio_sample_rate": 48000,
            "tracks": [
                {
                    "id": 3, "kind": "video", "muted": false, "solo": false, "locked": false,
                    "clips": [
                        {
                            "id": 5, "media": 1, "timeline_start": [0, 1], "duration": [4, 1],
                            "source_in": [10, 1], "speed": [1, 1], "link": 7,
                            "operations": [
                                { "id": 1, "kind": "color.grade", "version": 2, "params": { "exposure": 0.5 } }
                            ]
                        },
                        {
                            "id": 8, "media": 1, "timeline_start": [4, 1], "duration": [5, 1],
                            "source_in": [20, 1], "speed": [2, 5]
                        }
                    ]
                },
                {
                    "id": 4, "kind": "audio", "muted": false, "solo": true, "locked": true,
                    "clips": [{
                        "id": 6, "media": 1, "timeline_start": [0, 1], "duration": [4, 1],
                        "source_in": [10, 1], "speed": [1, 1], "link": 7
                    }]
                }
            ]
        }]
    });
    let loaded = Project::from_json(&old.to_string()).unwrap();
    let seq = loaded.sequence(0).unwrap();
    assert_eq!(seq.tracks().count(), 2);
    assert!(seq.tracks().all(|t| t.transitions().is_empty()));
    let clip = seq.clip(ClipId(5)).unwrap();
    assert!(!clip.is_generator());
    assert_eq!(clip.opacity(), Opacity::default());
    assert_eq!(seq.linked(ClipId(5)), [ClipId(5), ClipId(6)]);
    // Saved again, only the version changes.
    let mut expected = old;
    expected["format_version"]["minor"] = json!(1);
    let saved: Value = serde_json::from_str(&loaded.to_json().unwrap()).unwrap();
    assert_eq!(saved, expected);
}

#[test]
fn unknown_transition_kinds_and_fields_survive() {
    let mut json = sample_json();
    let tr = &mut v1(&mut json)["transitions"][0];
    tr["kind"] = json!("wipe");
    tr["wipe_direction"] = json!("left");
    let loaded = Project::from_json(&json.to_string()).unwrap();
    let seq = loaded.sequence(0).unwrap();
    let tr = &seq.tracks().next().unwrap().transitions()[0];
    assert_eq!(tr.kind, TransitionKind::Other("wipe".into()));
    // It plays as a dissolve until this build knows better.
    let m = seq.composite_at(secs(4));
    let LayerContent::Transition(running) = &m.layers.last().unwrap().content else {
        panic!("{m:?}");
    };
    assert_eq!(running.weights(), (0.5, 0.5));
    let saved: Value = serde_json::from_str(&loaded.to_json().unwrap()).unwrap();
    assert_eq!(saved, json);
}

#[test]
fn transitions_are_validated_on_load() {
    let err = refused(|j| {
        let to = v1(j)["clips"][0]["id"].clone();
        v1(j)["transitions"][0]["to"] = to;
    });
    assert!(
        matches!(err, FileError::Invalid(EditError::TransitionNotAdjacent(_))),
        "{err}"
    );
    let err = refused(|j| v1(j)["transitions"][0]["from"] = json!(99_999));
    assert!(
        matches!(err, FileError::Invalid(EditError::TransitionNotAdjacent(_))),
        "{err}"
    );
    // A gap between the clips.
    let err = refused(|j| v1(j)["clips"][1]["timeline_start"] = json!([5, 1]));
    assert!(
        matches!(err, FileError::Invalid(EditError::TransitionNotAdjacent(_))),
        "{err}"
    );
    // Clips on another track.
    let err = refused(|j| {
        let sound = j["sequences"][0]["tracks"][2]["clips"][1]["id"].clone();
        v1(j)["transitions"][0]["to"] = sound;
    });
    assert!(
        matches!(err, FileError::Invalid(EditError::TransitionNotAdjacent(_))),
        "{err}"
    );
    let err = refused(|j| v1(j)["transitions"][0]["duration"] = json!([0, 1]));
    assert!(
        matches!(err, FileError::Invalid(EditError::EmptyTransition)),
        "{err}"
    );
    let err = refused(|j| v1(j)["transitions"][0]["duration"] = json!([10, 1]));
    assert!(
        matches!(
            err,
            FileError::Invalid(EditError::TransitionDoesNotFit { .. })
        ),
        "{err}"
    );
    // The incoming clip starting at the first frame of its file has no handle before it.
    let err = refused(|j| v1(j)["clips"][1]["source_in"] = json!([0, 1]));
    assert!(
        matches!(
            err,
            FileError::Invalid(EditError::NotEnoughHandles { edge: Edge::In, .. })
        ),
        "{err}"
    );
    // Two transitions on one cut.
    let err = refused(|j| {
        let mut copy = v1(j)["transitions"][0].clone();
        copy["id"] = json!(77_777);
        v1(j)["transitions"].as_array_mut().unwrap().push(copy);
    });
    assert!(
        matches!(err, FileError::Invalid(EditError::TransitionExists(_))),
        "{err}"
    );
    let err = refused(|j| {
        let id = v1(j)["transitions"][0]["id"].clone();
        j["sequences"][0]["tracks"][2]["transitions"][0]["id"] = id;
    });
    assert!(
        matches!(err, FileError::Invalid(EditError::DuplicateId(_))),
        "{err}"
    );
    let err = refused(|j| v1(j)["transitions"][0]["alignment"] = json!("sideways"));
    assert!(matches!(err, FileError::Json(_)), "{err}");
    let err = refused(|j| v1(j)["transitions"][0]["duration"] = json!([i64::MAX, 1]));
    assert!(matches!(err, FileError::Invalid(_)), "{err}");
}

#[test]
fn generators_and_levels_are_validated_on_load() {
    // A generator on an audio track.
    let err = refused(|j| {
        let sound = &mut j["sequences"][0]["tracks"][2]["clips"][0];
        sound.as_object_mut().unwrap().remove("media");
        sound["generator"] = json!({ "kind": "title", "version": 1, "params": {} });
    });
    assert!(
        matches!(
            err,
            FileError::Invalid(EditError::WrongTrackKind {
                expected: TrackKind::Video,
                ..
            })
        ),
        "{err}"
    );
    // A generator that also names media.
    let err = refused(|j| j["sequences"][0]["tracks"][1]["clips"][0]["media"] = json!(1));
    assert!(
        matches!(err, FileError::Invalid(EditError::InvalidGenerator(_))),
        "{err}"
    );
    // A file clip without media.
    let err = refused(|j| {
        v1(j)["clips"][0].as_object_mut().unwrap().remove("media");
    });
    assert!(
        matches!(err, FileError::Invalid(EditError::NoSuchMedia(_))),
        "{err}"
    );
    let err = refused(|j| {
        j["sequences"][0]["tracks"][1]["clips"][0]["operations"][0]["params"]["opacity"] = json!(3);
    });
    assert!(
        matches!(err, FileError::Invalid(EditError::InvalidOpacity { .. })),
        "{err}"
    );
}

#[test]
fn transition_ids_are_observed() {
    let mut json = sample_json();
    v1(&mut json)["transitions"][0]["id"] = json!(5000);
    let mut loaded = Project::from_json(&json.to_string()).unwrap();
    let a1 = loaded.sequence(0).unwrap().tracks().nth(2).unwrap().id();
    let created = loaded
        .apply(
            0,
            Edit::AddTrack {
                kind: TrackKind::Audio,
                index: None,
            },
        )
        .unwrap();
    assert!(created.track.unwrap().0 > 5000);
    assert!(loaded.sequence(0).unwrap().track(a1).is_some());
}

#[test]
fn shortened_media_keeps_projects_loadable_and_editable() {
    // The catalog later finds the file ends right at the outgoing clip's out point.
    let mut json = sample_json();
    json["media"][0]["duration"] = json!([14, 1]);
    let mut loaded = Project::from_json(&json.to_string()).unwrap();
    let seq = loaded.sequence(0).unwrap();
    let v1 = seq.tracks().next().unwrap();
    let (track, id) = (v1.id(), v1.transitions()[0].id);
    loaded
        .apply(
            0,
            Edit::SetTrackFlags {
                track,
                flags: TrackFlags {
                    muted: true,
                    ..TrackFlags::default()
                },
            },
        )
        .unwrap();
    // Reaching further past the end is refused; reaching less far is not.
    let set = |seconds| Edit::SetTransition {
        transition: id,
        spec: TransitionSpec::cross_dissolve(seconds),
        with_linked: false,
    };
    let err = loaded.apply(0, set(secs(2))).unwrap_err();
    assert!(
        matches!(err, EditError::NotEnoughHandles { edge: Edge::Out, available, .. } if available == secs(0)),
        "{err}"
    );
    loaded.apply(0, set(t(1, 2))).unwrap();
}

/// JSON pointers to every scalar in `value`.
fn scalar_paths(value: &Value, path: String, out: &mut Vec<String>) {
    match value {
        Value::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                scalar_paths(item, format!("{path}/{i}"), out);
            }
        }
        Value::Object(map) => {
            for (key, item) in map {
                scalar_paths(item, format!("{path}/{key}"), out);
            }
        }
        _ => out.push(path),
    }
}

/// Damaged files (any scalar replaced by an extreme or wrong value) are refused or load;
/// nothing panics, and what loads can be queried, edited, saved and loaded again.
#[test]
fn damaged_files_never_panic() {
    let base = sample_json();
    let mut paths = Vec::new();
    scalar_paths(&base, String::new(), &mut paths);
    let values = [
        json!(0),
        json!(1),
        json!(-1),
        json!(2),
        json!(1001),
        json!(i64::MAX),
        json!(i64::MIN),
        json!(u64::MAX),
        json!(0.5),
        json!(1e300),
        json!("wipe"),
        json!(null),
    ];
    // xorshift64*: deterministic, no dependencies.
    let mut state = 0x2545_F491_4F6C_DD1D_u64;
    let mut next = move |n: usize| {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        (state.wrapping_mul(0x2545_F491_4F6C_DD1D) % n as u64) as usize
    };
    let mut loaded = 0;
    for _ in 0..1500 {
        let mut json = base.clone();
        for _ in 0..=next(2) {
            let path = &paths[next(paths.len())];
            *json.pointer_mut(path).unwrap() = values[next(values.len())].clone();
        }
        let text = json.to_string();
        let outcome = std::panic::catch_unwind(|| {
            let Ok(mut project) = Project::from_json(&text) else {
                return false;
            };
            let seq = project.sequence(0).unwrap().clone();
            let rate = seq.frame_rate();
            for n in -1..150 {
                for layer in seq.composite_at_frame(n).layers {
                    if let LayerContent::Transition(tr) = layer.content {
                        tr.weights();
                    }
                }
                let start = rate.time_of_frame(n);
                for part in seq.audio_parts(start..start + t(1, 25)) {
                    part.envelope.gain_at(start);
                }
            }
            let clips: Vec<ClipId> = seq
                .tracks()
                .flat_map(|t| t.clips().iter().map(|c| c.id))
                .collect();
            for clip in clips {
                for edit in [
                    Edit::Split {
                        clip,
                        at: t(5, 2),
                        with_linked: true,
                    },
                    Edit::AddTransition {
                        clip,
                        transition: TransitionSpec::cross_dissolve(t(1, 2)),
                        with_linked: true,
                    },
                    Edit::RippleDelete {
                        clip,
                        with_linked: true,
                    },
                ] {
                    let _ = project.apply(0, edit);
                }
            }
            Project::from_json(&project.to_json().unwrap()).expect("saved projects load");
            true
        });
        match outcome {
            Ok(ok) => loaded += usize::from(ok),
            Err(_) => panic!("panicked on {text}"),
        }
    }
    assert!(loaded > 50, "only {loaded} damaged files loaded");
}
