//! Saving and loading transitions, generator clips and levels; loading 1.0 files.

mod common;

use common::{Fx, secs, t};
use fc_core::{ClipId, FrameRate, Time};
use fc_timeline::{
    Alignment, Edge, Edit, EditError, FileError, FormatVersion, Gain, Generator, LayerContent,
    Opacity, Placement, Project, TrackFlags, TrackKind, TransitionId, TransitionKind,
    TransitionSpec,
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
    assert!(loaded.dropped_transitions().is_empty());
    assert_eq!(loaded.to_json().unwrap(), json);
    assert_eq!(
        loaded.format_version(),
        FormatVersion { major: 1, minor: 4 }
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
    assert!(seq.tracks().all(|t| t.name().is_none()));
    // Saved again, only the version changes, and the identity loading derived is written.
    let mut expected = old;
    expected["format_version"]["minor"] = json!(4);
    expected["project_id"] = json!(loaded.id().to_string());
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

/// Loads `json` after `change`, expecting V1's transition to be dropped, and returns why.
/// Saved again, the project loads intact.
fn dropped(change: impl FnOnce(&mut Value)) -> EditError {
    let mut json = sample_json();
    change(&mut json);
    let loaded = Project::from_json(&json.to_string()).unwrap();
    let seq = loaded.sequence(0).unwrap();
    let v1 = seq.tracks().next().unwrap();
    assert!(v1.transitions().is_empty());
    assert_eq!(
        seq.tracks().nth(2).unwrap().transitions().len(),
        1,
        "the sound's crossfade still fits"
    );
    let [d] = loaded.dropped_transitions() else {
        panic!("{:?}", loaded.dropped_transitions());
    };
    assert_eq!((d.sequence, d.track), (0, v1.id()));
    let saved = loaded.to_json().unwrap();
    assert!(
        Project::from_json(&saved)
            .unwrap()
            .dropped_transitions()
            .is_empty()
    );
    d.reason.clone()
}

/// Transitions whose clips no longer meet, or that no longer fit them, are dropped and
/// reported (a 1.0 build edits clips without knowing about transitions). Damage no edit can
/// cause still refuses the file.
#[test]
fn transitions_are_validated_on_load() {
    let reason = dropped(|j| {
        let to = v1(j)["clips"][0]["id"].clone();
        v1(j)["transitions"][0]["to"] = to;
    });
    assert!(
        matches!(reason, EditError::TransitionNotAdjacent(_)),
        "{reason}"
    );
    let reason = dropped(|j| v1(j)["transitions"][0]["from"] = json!(99_999));
    assert!(
        matches!(reason, EditError::TransitionNotAdjacent(_)),
        "{reason}"
    );
    // A gap between the clips.
    let reason = dropped(|j| v1(j)["clips"][1]["timeline_start"] = json!([5, 1]));
    assert!(
        matches!(reason, EditError::TransitionNotAdjacent(_)),
        "{reason}"
    );
    // Clips on another track.
    let reason = dropped(|j| {
        let sound = j["sequences"][0]["tracks"][2]["clips"][1]["id"].clone();
        v1(j)["transitions"][0]["to"] = sound;
    });
    assert!(
        matches!(reason, EditError::TransitionNotAdjacent(_)),
        "{reason}"
    );
    let err = refused(|j| v1(j)["transitions"][0]["duration"] = json!([0, 1]));
    assert!(
        matches!(err, FileError::Invalid(EditError::EmptyTransition)),
        "{err}"
    );
    let reason = dropped(|j| v1(j)["transitions"][0]["duration"] = json!([10, 1]));
    assert!(
        matches!(reason, EditError::TransitionDoesNotFit { .. }),
        "{reason}"
    );
    // The incoming clip starting at the first frame of its file has no handle before it.
    let reason = dropped(|j| v1(j)["clips"][1]["source_in"] = json!([0, 1]));
    assert!(
        matches!(reason, EditError::NotEnoughHandles { edge: Edge::In, .. }),
        "{reason}"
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
    // Far longer than any handle.
    let reason = dropped(|j| v1(j)["transitions"][0]["duration"] = json!([i64::MAX, 1]));
    assert!(
        matches!(reason, EditError::NotEnoughHandles { .. }),
        "{reason}"
    );
}

/// A 1.1 file as a 1.0 build saves it after editing: the transitions are kept as unknown
/// fields, but the clips they join were moved, trimmed and deleted. Loading keeps the one
/// transition that still fits, drops and reports the others, and saving writes only what
/// was kept.
#[test]
fn stale_transitions_from_an_older_build_are_dropped() {
    let file = json!({
        "format_version": { "major": 1, "minor": 1 },
        "ids": { "next": 40 },
        "media": [{ "id": 1, "path": "shots/A001.mov", "duration": [60, 1] }],
        "sequences": [{
            "name": "Main",
            "frame_rate": [24, 1],
            "audio_sample_rate": 48000,
            "tracks": [{
                "id": 2,
                "kind": "video",
                "clips": [
                    { "id": 10, "media": 1, "timeline_start": [0, 1], "duration": [4, 1], "source_in": [10, 1] },
                    // Moved a second later: a gap after clip 10.
                    { "id": 11, "media": 1, "timeline_start": [5, 1], "duration": [4, 1], "source_in": [30, 1] },
                    // In point trimmed to the first frame of the file: no handle before it.
                    { "id": 12, "media": 1, "timeline_start": [9, 1], "duration": [4, 1], "source_in": [0, 1] },
                    { "id": 13, "media": 1, "timeline_start": [13, 1], "duration": [4, 1], "source_in": [20, 1] },
                    // Trimmed to half a second, shorter than its half of the dissolve.
                    { "id": 14, "media": 1, "timeline_start": [17, 1], "duration": [1, 2], "source_in": [40, 1] }
                ],
                "transitions": [
                    { "id": 20, "from": 10, "to": 11, "kind": "cross_dissolve", "duration": [1, 1], "alignment": "center" },
                    { "id": 21, "from": 11, "to": 12, "kind": "cross_dissolve", "duration": [1, 1], "alignment": "center" },
                    { "id": 22, "from": 12, "to": 13, "kind": "dip_to_black", "duration": [1, 1], "alignment": "center" },
                    { "id": 23, "from": 13, "to": 14, "kind": "cross_dissolve", "duration": [2, 1], "alignment": "center" },
                    // Its outgoing clip was deleted.
                    { "id": 24, "from": 15, "to": 10, "kind": "dip_to_white", "duration": [1, 1], "alignment": "end_at_cut" }
                ]
            }]
        }]
    });
    let loaded = Project::from_json(&file.to_string()).unwrap();
    let seq = loaded.sequence(0).unwrap();
    let track = seq.tracks().next().unwrap();
    let kept: Vec<u64> = track.transitions().iter().map(|tr| tr.id.0).collect();
    assert_eq!(kept, [22]);
    let dropped: Vec<(u64, &EditError)> = loaded
        .dropped_transitions()
        .iter()
        .map(|d| {
            assert_eq!((d.sequence, d.track), (0, track.id()));
            (d.transition.id.0, &d.reason)
        })
        .collect();
    assert!(
        matches!(
            dropped[..],
            [
                (20, EditError::TransitionNotAdjacent(TransitionId(20))),
                (
                    21,
                    EditError::NotEnoughHandles {
                        clip: ClipId(12),
                        edge: Edge::In,
                        ..
                    }
                ),
                (
                    23,
                    EditError::TransitionDoesNotFit {
                        transition: TransitionId(23),
                        clip: ClipId(14)
                    }
                ),
                (24, EditError::TransitionNotAdjacent(TransitionId(24))),
            ]
        ),
        "{dropped:?}"
    );
    assert_eq!(
        loaded.dropped_transitions()[3].transition.kind,
        TransitionKind::DipToWhite,
        "reported as saved"
    );
    // The kept dip plays.
    let m = seq.composite_at(secs(13));
    let LayerContent::Transition(dip) = &m.layers[0].content else {
        panic!("{m:?}");
    };
    assert_eq!(dip.transition, TransitionId(22));
    assert_eq!(dip.weights(), (0.0, 0.0));

    let saved: Value = serde_json::from_str(&loaded.to_json().unwrap()).unwrap();
    let transitions = saved["sequences"][0]["tracks"][0]["transitions"]
        .as_array()
        .unwrap();
    assert_eq!(transitions.len(), 1);
    assert_eq!(transitions[0]["id"], 22);
    let again = Project::from_json(&saved.to_string()).unwrap();
    assert!(again.dropped_transitions().is_empty());
    assert_eq!(again.sequences(), loaded.sequences());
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

/// A saved transition so short that how far it reaches past its outgoing clip can't be
/// computed blocks only the edits that change it or that clip (found by the damaged-file
/// test): the track's flags and name still change, and other clips still move.
#[test]
fn unreachable_handles_block_only_the_edits_that_touch_them() {
    let mut json = sample_json();
    let tr = &mut v1(&mut json)["transitions"][0];
    tr["alignment"] = json!("start_at_cut");
    tr["duration"] = json!([1001, i64::MAX]);
    let mut loaded = Project::from_json(&json.to_string()).unwrap();
    assert!(loaded.dropped_transitions().is_empty());
    let seq = loaded.sequence(0).unwrap();
    let track = seq.tracks().next().unwrap();
    let (id, outgoing) = (track.id(), track.clips()[0].id);
    let incoming = track.clips()[1].id;
    let flags = TrackFlags {
        muted: true,
        ..TrackFlags::default()
    };
    loaded
        .apply(0, Edit::SetTrackFlags { track: id, flags })
        .unwrap();
    let name = Some("Picture".to_owned());
    loaded
        .apply(0, Edit::RenameTrack { track: id, name })
        .unwrap();
    let trim = Edit::Trim {
        clip: incoming,
        edge: Edge::Out,
        delta: secs(-1),
        with_linked: false,
    };
    loaded.apply(0, trim).unwrap();
    // Rolling the cut changes the outgoing clip's out point.
    let roll = Edit::Roll {
        clip: outgoing,
        delta: t(-1, 2),
        with_linked: false,
    };
    assert_eq!(loaded.apply(0, roll.clone()), Err(EditError::Overflow));
    let removed = Edit::RemoveTransition {
        transition: loaded
            .sequence(0)
            .unwrap()
            .tracks()
            .next()
            .unwrap()
            .transitions()[0]
            .id,
        with_linked: false,
    };
    loaded.apply(0, removed).unwrap();
    loaded.apply(0, roll).unwrap();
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

/// JSON pointers to every clip and transition in `value`, which a 1.0 build may delete.
fn removable_paths(value: &Value, path: String, out: &mut Vec<String>) {
    match value {
        Value::Array(items) => {
            let removable = path.ends_with("/clips") || path.ends_with("/transitions");
            for (i, item) in items.iter().enumerate() {
                let here = format!("{path}/{i}");
                if removable {
                    out.push(here.clone());
                }
                removable_paths(item, here, out);
            }
        }
        Value::Object(map) => {
            for (key, item) in map {
                removable_paths(item, format!("{path}/{key}"), out);
            }
        }
        _ => {}
    }
}

/// The sample with a third picture and sound pair joined to the second by a five-frame dip
/// to black that starts at the cut (off the frame grid at 23.976 fps), on V1 and A1, and
/// names on V1 and A1.
fn fuzz_sample() -> Value {
    let mut fx = sample();
    let vb = fx.ids(fx.v1)[1];
    fx.append_av(50, 3);
    for (track, name) in [(fx.v1, "Picture"), (fx.a1, "Sound ♪")] {
        fx.edit(Edit::RenameTrack {
            track,
            name: Some(name.to_owned()),
        });
    }
    let rate = fx.seq().frame_rate();
    fx.edit(Edit::AddTransition {
        clip: vb,
        transition: TransitionSpec::new(TransitionKind::DipToBlack, rate.time_of_frame(5))
            .with_alignment(Alignment::StartAtCut),
        with_linked: true,
    });
    assert_eq!(
        fx.seq()
            .tracks()
            .map(|t| t.transitions().len())
            .sum::<usize>(),
        4
    );
    serde_json::from_str(&fx.p.to_json().unwrap()).unwrap()
}

/// Damaged files (any scalar replaced by an extreme or wrong value, clips and transitions
/// deleted as a 1.0 build would) are refused or load; nothing panics. What loads reports the
/// same dropped transitions every time, saves to a file that loads intact, accepts an edit
/// on every track, and can be queried, edited, saved and loaded again.
#[test]
fn damaged_files_never_panic() {
    let base = fuzz_sample();
    let mut paths = Vec::new();
    scalar_paths(&base, String::new(), &mut paths);
    let mut removable = Vec::new();
    removable_paths(&base, String::new(), &mut removable);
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
    let (mut loaded, mut dropped) = (0, 0);
    for _ in 0..1500 {
        let mut json = base.clone();
        for _ in 0..=next(2) {
            if next(4) == 0 {
                // Delete a clip or transition (later ones may have moved: skip those).
                let path = &removable[next(removable.len())];
                let (parent, index) = path.rsplit_once('/').unwrap();
                if let Some(items) = json.pointer_mut(parent).and_then(Value::as_array_mut) {
                    let index: usize = index.parse().unwrap();
                    if index < items.len() {
                        items.remove(index);
                    }
                }
                continue;
            }
            let (path, value) = (&paths[next(paths.len())], next(values.len()));
            if let Some(scalar) = json.pointer_mut(path) {
                *scalar = values[value].clone();
            }
        }
        let text = json.to_string();
        let outcome = std::panic::catch_unwind(|| {
            let Ok(mut project) = Project::from_json(&text) else {
                return (false, false);
            };
            // The report is the same every time, and names transitions that are gone.
            let again = Project::from_json(&text).expect("loads twice");
            assert_eq!(again.dropped_transitions(), project.dropped_transitions());
            for d in project.dropped_transitions() {
                assert!(
                    project.sequences()[d.sequence]
                        .transition(d.transition.id)
                        .is_none()
                );
                assert!(
                    matches!(
                        d.reason,
                        EditError::TransitionNotAdjacent(_)
                            | EditError::NotEnoughHandles { .. }
                            | EditError::TransitionDoesNotFit { .. }
                    ),
                    "{d:?}"
                );
            }
            // Saved right away, it loads intact.
            let saved = Project::from_json(&project.to_json().unwrap()).expect("saved loads");
            assert!(saved.dropped_transitions().is_empty());
            assert_eq!(saved.sequences(), project.sequences());
            // Nothing kept makes every edit fail: each track takes a change of its flags.
            let flags: Vec<_> = project.sequences()[0]
                .tracks()
                .map(|t| (t.id(), t.flags()))
                .collect();
            for (track, flags) in flags {
                let flags = TrackFlags {
                    muted: !flags.muted,
                    ..flags
                };
                if let Err(e) = project.apply(0, Edit::SetTrackFlags { track, flags }) {
                    panic!("{track} refuses a flag change: {e}");
                }
                assert!(project.undo());
                let name = Some(format!("{track} renamed"));
                if let Err(e) = project.apply(0, Edit::RenameTrack { track, name }) {
                    panic!("{track} refuses a new name: {e}");
                }
                assert!(project.undo());
            }
            let seq = project.sequence(0).unwrap().clone();
            let rate = seq.frame_rate();
            for n in -1..280 {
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
                    Edit::Roll {
                        clip,
                        delta: t(1, 3),
                        with_linked: true,
                    },
                    Edit::Roll {
                        clip,
                        delta: t(-1, 2),
                        with_linked: false,
                    },
                    Edit::AddTransition {
                        clip,
                        transition: TransitionSpec::new(TransitionKind::DipToWhite, t(1, 8))
                            .with_alignment(Alignment::EndAtCut),
                        with_linked: true,
                    },
                    Edit::RippleTrim {
                        clip,
                        edge: Edge::Out,
                        delta: t(-1, 3),
                        with_linked: true,
                    },
                    Edit::RippleTrim {
                        clip,
                        edge: Edge::In,
                        delta: t(-1, 2),
                        with_linked: false,
                    },
                    Edit::Slip {
                        clip,
                        delta: t(1, 4),
                        with_linked: true,
                    },
                    Edit::Slide {
                        clip,
                        delta: t(-1, 5),
                        with_linked: true,
                    },
                    Edit::RippleDelete {
                        clip,
                        with_linked: true,
                    },
                ] {
                    // A preview is what applying gives.
                    let preview = project.preview(0, &edit);
                    let result = project.apply(0, edit);
                    let applied = result.map(|c| (project.sequence(0).unwrap().clone(), c));
                    assert_eq!(preview, applied);
                }
            }
            project
                .apply(
                    0,
                    Edit::PlaceGeneratorOnNewTrack {
                        index: None,
                        placement: Placement::Overwrite(t(1, 3)),
                        generator: Generator::solid_color([1.0, 1.0, 1.0]),
                        duration: t(5, 2),
                    },
                )
                .expect("a new track always takes a generator");
            let saved =
                Project::from_json(&project.to_json().unwrap()).expect("saved projects load");
            assert!(saved.dropped_transitions().is_empty());
            (true, !project.dropped_transitions().is_empty())
        });
        match outcome {
            Ok((ok, some_dropped)) => {
                loaded += usize::from(ok);
                dropped += usize::from(some_dropped);
            }
            Err(_) => panic!("panicked on {text}"),
        }
    }
    assert!(loaded > 50, "only {loaded} damaged files loaded");
    assert!(
        dropped > 20,
        "only {dropped} damaged files lost a transition"
    );
}

/// A damaged file can hold times over huge, unrelated denominators. A clip's source times are
/// then too fine for 64 bits at most frames: they are the nearest that fit, and the picture and
/// the sound go on without a gap.
#[test]
fn times_too_fine_for_64_bits_play_without_a_gap() {
    let (p, q) = (1_000_000_007_i64, 998_244_353_i64);
    let mut json = sample_json();
    let tracks = json["sequences"][0]["tracks"].as_array_mut().unwrap();
    for track in [0, 2] {
        let clips = tracks[track]["clips"].as_array_mut().unwrap();
        clips[0]["duration"] = json!([4 * p + 1, p]);
        clips[0]["source_in"] = json!([2 * q + 1, q]);
        clips[1]["timeline_start"] = json!([4 * p + 1, p]);
        clips[1]["duration"] = json!([3, 1]);
        clips[1]["source_in"] = json!([q + 1, q]);
        tracks[track]["transitions"][0]["kind"] = json!("dip_to_black");
    }
    let loaded = Project::from_json(&json.to_string()).unwrap();
    assert!(loaded.dropped_transitions().is_empty());
    let seq = loaded.sequence(0).unwrap();
    let mut tracks = seq.tracks();
    let (picture, sound) = (tracks.next().unwrap(), tracks.nth(1).unwrap());
    let near = |time: Time, expected: f64| (time.as_secs_f64() - expected).abs() < 1e-9;
    let source = |clip: ClipId, time: Time| {
        let c = seq.clip(clip).unwrap();
        c.source_in.as_secs_f64() + time.as_secs_f64() - c.timeline_start.as_secs_f64()
    };
    let mut joined = 0;
    for n in 0..seq.frames() {
        let time = seq.frame_rate().time_of_frame(n);
        let composite = seq.composite_at_frame(n);
        let layer = composite.layers.last().unwrap();
        assert_eq!(layer.track, picture.id(), "frame {n}");
        for c in layer.clips() {
            let expected = source(c.clip, time);
            assert!(near(c.source_time, expected), "frame {n}: {c:?}");
        }
        joined += u32::from(layer.clips().count() == 2);
        assert_eq!(seq.at_frame(n).video.len(), 1, "frame {n}");

        let next = seq.frame_rate().time_of_frame(n + 1).min(sound.end());
        let parts = seq.audio_parts(time..next);
        assert_eq!(parts.iter().map(|p| p.timeline.start).min(), Some(time));
        assert_eq!(parts.iter().map(|p| p.timeline.end).max(), Some(next));
        for p in &parts {
            assert!(near(p.source.start, source(p.clip, p.timeline.start)));
        }
        assert!(!seq.audible(time..next).is_empty(), "frame {n}");
    }
    assert_eq!(joined, 24, "the transition runs for a second");
}
