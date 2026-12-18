//! Track names, generators placed on a new track, and older project files taking the new
//! edits.

mod common;

use common::{Fx, secs, t};
use fc_core::{ClipId, FrameRate, TrackId};
use fc_timeline::{Edge, Edit, EditError, FormatVersion, Generator, Placement, Project, TrackKind};
use serde_json::{Value, json};

fn rename(track: TrackId, name: Option<&str>) -> Edit {
    Edit::RenameTrack {
        track,
        name: name.map(str::to_owned),
    }
}

fn name(fx: &Fx, track: TrackId) -> Option<String> {
    fx.seq().track(track).unwrap().name().map(str::to_owned)
}

#[test]
fn tracks_are_renamed_in_one_undo_step() {
    let mut fx = Fx::new(FrameRate::FPS_24);
    let (v1, a2) = (fx.v1, fx.a2);
    let (picture, _) = fx.append_av(10, 4);
    assert_eq!(name(&fx, v1), None);
    let created = fx.edit(rename(v1, Some("Picture")));
    assert_eq!(created, Default::default());
    assert_eq!(fx.p.undo_label(), Some("Rename track"));
    assert_eq!(name(&fx, v1).as_deref(), Some("Picture"));
    let music = "Music · موسيقى ♪";
    fx.edit(rename(a2, Some(music)));
    assert_eq!(name(&fx, a2).as_deref(), Some(music));

    // The same name again adds no undo step.
    let before = fx.seq().clone();
    assert!(fx.p.undo());
    let earlier = fx.seq().clone();
    assert!(fx.p.redo());
    fx.p.apply(0, rename(a2, Some(music))).unwrap();
    assert_eq!(*fx.seq(), before);
    assert!(fx.p.undo());
    assert_eq!(*fx.seq(), earlier);
    assert!(fx.p.redo());

    // Names stay through edits to the track's clips.
    fx.edit(Edit::Trim {
        clip: picture,
        edge: Edge::Out,
        delta: secs(-1),
        with_linked: true,
    });
    assert_eq!(name(&fx, v1).as_deref(), Some("Picture"));
    // An empty name or none clears it.
    fx.edit(rename(v1, Some("")));
    assert_eq!(name(&fx, v1), None);
    fx.edit(rename(a2, None));
    assert_eq!(name(&fx, a2), None);
    fx.p.apply(0, rename(a2, Some(""))).unwrap();
    assert_eq!(fx.p.undo_label(), Some("Rename track"));
    assert!(fx.p.undo());
    assert_eq!(
        name(&fx, a2).as_deref(),
        Some(music),
        "clearing was one step"
    );
    assert!(fx.p.redo());

    // A locked track can be renamed, like its flags can change; its clips stay locked.
    fx.set_locked(v1, true);
    fx.edit(rename(v1, Some("Locked")));
    fx.refuse(
        Edit::Trim {
            clip: picture,
            edge: Edge::Out,
            delta: secs(-1),
            with_linked: false,
        },
        EditError::TrackLocked(v1),
    );
    let ghost = TrackId(9999);
    fx.refuse(rename(ghost, Some("Ghost")), EditError::NoSuchTrack(ghost));
}

#[test]
fn names_are_saved_and_read_back() {
    let mut fx = Fx::new(FrameRate::new(24000, 1001));
    fx.append_av(10, 4);
    let (v1, a1) = (fx.v1, fx.a1);
    fx.edit(rename(v1, Some("Picture")));
    fx.edit(rename(a1, Some("  Sound  ")));
    let json = fx.p.to_json().unwrap();
    let loaded = Project::from_json(&json).unwrap();
    assert_eq!(loaded.sequences(), fx.p.sequences());
    assert_eq!(loaded.to_json().unwrap(), json);
    assert_eq!(
        loaded.format_version(),
        FormatVersion { major: 1, minor: 3 }
    );
    assert_eq!(FormatVersion::CURRENT, FormatVersion { major: 1, minor: 3 });

    let mut value: Value = serde_json::from_str(&json).unwrap();
    let tracks = &value["sequences"][0]["tracks"];
    assert_eq!(tracks[0]["name"], "Picture");
    assert_eq!(tracks[2]["name"], "  Sound  ", "kept as typed");
    assert!(
        tracks[1].get("name").is_none(),
        "unnamed tracks save no name"
    );

    // A saved empty name, or null, reads as none.
    value["sequences"][0]["tracks"][0]["name"] = json!("");
    value["sequences"][0]["tracks"][2]["name"] = Value::Null;
    let loaded = Project::from_json(&value.to_string()).unwrap();
    let seq = loaded.sequence(0).unwrap();
    assert!(seq.tracks().all(|t| t.name().is_none()));
    // A name that is not text is refused like any malformed field.
    value["sequences"][0]["tracks"][0]["name"] = json!(7);
    assert!(Project::from_json(&value.to_string()).is_err());
}

/// A 1.1 file (transitions, a title, levels; no names) loads unchanged and saves as 1.3 with
/// nothing else different but the identity loading derived.
#[test]
fn version_1_1_files_load_unchanged() {
    let old = json!({
        "format_version": { "major": 1, "minor": 1 },
        "ids": { "next": 30 },
        "media": [{ "id": 1, "path": "shots/A001.mov", "proxy": null, "duration": [60, 1], "metadata": null }],
        "sequences": [{
            "name": "Main",
            "frame_rate": [30000, 1001],
            "audio_sample_rate": 48000,
            "tracks": [
                {
                    "id": 2, "kind": "video", "muted": false, "solo": false, "locked": false,
                    "clips": [
                        { "id": 10, "media": 1, "timeline_start": [0, 1], "duration": [4, 1], "source_in": [10, 1], "speed": [1, 1] },
                        { "id": 11, "media": 1, "timeline_start": [4, 1], "duration": [4, 1], "source_in": [30, 1], "speed": [3, 2] }
                    ],
                    "transitions": [
                        { "id": 20, "from": 10, "to": 11, "kind": "dip_to_black", "duration": [1, 1], "alignment": "center" }
                    ]
                },
                {
                    "id": 3, "kind": "video", "muted": false, "solo": false, "locked": false,
                    "clips": [{
                        "id": 12, "timeline_start": [1, 1], "duration": [2, 1], "source_in": [0, 1], "speed": [1, 1],
                        "generator": { "kind": "title", "version": 1, "params": { "text": "Hi" } },
                        "operations": [
                            { "id": 1, "kind": "video.opacity", "version": 1, "params": { "opacity": 0.5, "fade_in": [1, 2], "fade_out": [0, 1] } }
                        ]
                    }]
                }
            ]
        }]
    });
    let loaded = Project::from_json(&old.to_string()).unwrap();
    assert!(loaded.dropped_transitions().is_empty());
    let seq = loaded.sequence(0).unwrap();
    assert!(seq.tracks().all(|t| t.name().is_none()));
    let mut expected = old;
    expected["format_version"]["minor"] = json!(3);
    expected["project_id"] = json!(loaded.id().to_string());
    let saved: Value = serde_json::from_str(&loaded.to_json().unwrap()).unwrap();
    assert_eq!(saved, expected);
}

/// A newer minor version's names and unknown track fields load and save back unchanged.
#[test]
fn newer_files_keep_names_and_unknown_track_fields() {
    let mut fx = Fx::new(FrameRate::FPS_24);
    fx.append_av(10, 4);
    let mut json: Value = serde_json::from_str(&fx.p.to_json().unwrap()).unwrap();
    json["format_version"]["minor"] = json!(5);
    let v1 = &mut json["sequences"][0]["tracks"][0];
    v1["name"] = json!("Picture");
    v1["color"] = json!("teal");
    v1["height"] = json!({ "px": 61 });
    let mut loaded = Project::from_json(&json.to_string()).unwrap();
    assert_eq!(
        loaded.format_version(),
        FormatVersion { major: 1, minor: 5 }
    );
    let track = loaded.sequence(0).unwrap().tracks().next().unwrap();
    assert_eq!(track.name(), Some("Picture"));
    let id = track.id();
    let saved: Value = serde_json::from_str(&loaded.to_json().unwrap()).unwrap();
    assert_eq!(saved, json);
    // Renaming keeps the fields this build does not know.
    loaded.apply(0, rename(id, Some("Cam A"))).unwrap();
    let saved: Value = serde_json::from_str(&loaded.to_json().unwrap()).unwrap();
    let v1 = &saved["sequences"][0]["tracks"][0];
    assert_eq!(v1["name"], "Cam A");
    assert_eq!(v1["color"], "teal");
    assert_eq!(v1["height"], json!({ "px": 61 }));
}

/// The 1.0 file from `compositing_files.rs`: V1 holds clip 5 (linked to clip 6 on a locked
/// audio track) and clip 8 at 2/5 speed.
fn version_1_0_file() -> Value {
    json!({
        "format_version": { "major": 1, "minor": 0 },
        "ids": { "next": 9 },
        "media": [
            { "id": 1, "path": "shots/A001.mov", "proxy": null, "duration": [60, 1], "metadata": null }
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
                            "source_in": [10, 1], "speed": [1, 1], "link": 7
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
    })
}

#[test]
fn older_files_take_the_new_edits() {
    let mut p = Project::from_json(&version_1_0_file().to_string()).unwrap();
    let (v1, sound) = (TrackId(3), TrackId(4));
    let (first, second) = (ClipId(5), ClipId(8));
    let ripple = |clip, edge, delta, with_linked| Edit::RippleTrim {
        clip,
        edge,
        delta,
        with_linked,
    };
    // The linked sound's track is locked.
    assert_eq!(
        p.apply(0, ripple(first, Edge::Out, secs(-1), true)),
        Err(EditError::TrackLocked(sound))
    );
    p.apply(0, ripple(first, Edge::Out, secs(-1), false))
        .unwrap();
    let seq = p.sequence(0).unwrap();
    assert_eq!(seq.clip(second).unwrap().timeline_start, secs(3));
    p.apply(
        0,
        Edit::Slip {
            clip: second,
            delta: secs(1),
            with_linked: true,
        },
    )
    .unwrap();
    assert_eq!(
        p.sequence(0).unwrap().clip(second).unwrap().source_in,
        t(102, 5)
    );
    p.apply(
        0,
        Edit::Slide {
            clip: second,
            delta: t(1, 2),
            with_linked: true,
        },
    )
    .unwrap();
    assert_eq!(
        p.sequence(0).unwrap().clip(first).unwrap().duration,
        t(7, 2)
    );
    p.apply(0, rename(sound, Some("Sound"))).unwrap();
    let created = p
        .apply(
            0,
            Edit::PlaceGeneratorOnNewTrack {
                index: None,
                placement: Placement::Overwrite(secs(1)),
                generator: Generator::title(1, json!({ "text": "Old file" })),
                duration: secs(2),
            },
        )
        .unwrap();
    assert!(
        created.track.unwrap().0 >= 9,
        "new IDs follow the saved ones"
    );
    for _ in 0..5 {
        assert!(p.undo());
    }
    assert!(!p.undo());
    let loaded = Project::from_json(&version_1_0_file().to_string()).unwrap();
    assert_eq!(
        p.sequences(),
        loaded.sequences(),
        "undo walks back to the file"
    );
    for _ in 0..5 {
        assert!(p.redo());
    }
    let json = p.to_json().unwrap();
    let again = Project::from_json(&json).unwrap();
    assert_eq!(again.sequences(), p.sequences());
    assert_eq!(again.format_version(), FormatVersion::CURRENT);
    let value: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(value["sequences"][0]["tracks"][2]["name"], "Sound");
    let _ = v1;
}

#[test]
fn a_generator_on_a_new_track_is_one_undo_step() {
    let mut fx = Fx::new(FrameRate::new(30000, 1001));
    fx.append_av(10, 4);
    let (v1, v2) = (fx.v1, fx.v2);
    let title = Generator::title(1, json!({ "text": "Hello" }));
    let before = fx.seq().clone();
    let created = fx.edit(Edit::PlaceGeneratorOnNewTrack {
        index: None,
        placement: Placement::Overwrite(secs(1)),
        generator: title.clone(),
        duration: secs(4),
    });
    assert_eq!(fx.p.undo_label(), Some("Add generator"));
    let top = created.track.unwrap();
    let [clip] = created.clips[..] else {
        panic!("{created:?}");
    };
    let video = |fx: &Fx| {
        fx.seq()
            .tracks_of(TrackKind::Video)
            .map(|t| t.id())
            .collect::<Vec<_>>()
    };
    assert_eq!(video(&fx), [v1, v2, top], "on top of the video tracks");
    assert_eq!(fx.seq().track_of(clip).unwrap().id(), top);
    let c = fx.clip(clip);
    assert_eq!(c.generator.as_ref(), Some(&title));
    assert_eq!(
        (c.timeline_start, c.duration, c.source_in),
        (secs(1), secs(4), secs(0))
    );
    assert!(created.transitions.is_empty() && created.removed_transitions.is_empty());
    // One undo removes the clip and the track (`Fx::edit` checked it restores the sequence).
    assert!(fx.p.undo());
    assert_eq!(*fx.seq(), before);
    assert!(fx.p.redo());

    // At the bottom, inserted: nothing else moves, as the new track is empty and unlinked.
    let spans = [v1, fx.a1].map(|t| fx.spans(t));
    let frame = fx.seq().frame_rate().frame_duration();
    let color = Generator::solid_color([0.1, 0.1, 0.1]);
    let created = fx.edit(Edit::PlaceGeneratorOnNewTrack {
        index: Some(0),
        placement: Placement::Insert(secs(2)),
        generator: color,
        duration: frame,
    });
    let bottom = created.track.unwrap();
    assert_eq!(video(&fx), [bottom, v1, v2, top]);
    assert_eq!([v1, fx.a1].map(|t| fx.spans(t)), spans);
    assert_eq!(fx.spans(bottom), [(secs(2), secs(2) + frame)]);
    // Appended to a new track: it starts at zero.
    let created = fx.edit(Edit::PlaceGeneratorOnNewTrack {
        index: Some(99),
        placement: Placement::Append,
        generator: title.clone(),
        duration: t(1, 2),
    });
    assert_eq!(fx.spans(created.track.unwrap()), [(secs(0), t(1, 2))]);
    assert_eq!(video(&fx).last(), created.track.as_ref());

    // Refused edits add no track and must not consume its ID or change the saved file.
    let before = fx.p.to_json().unwrap();
    let on_new = |generator, placement, duration| Edit::PlaceGeneratorOnNewTrack {
        index: None,
        placement,
        generator,
        duration,
    };
    let overwrite = Placement::Overwrite(secs(0));
    let valid = on_new(title.clone(), overwrite, secs(1));
    let (preview, ids) = fx.p.preview(0, &valid).unwrap();
    fx.refuse(
        on_new(title.clone(), overwrite, secs(0)),
        EditError::EmptyClip,
    );
    fx.refuse(
        on_new(
            Generator::new(Generator::SOLID_COLOR, 1, json!({ "rgb": [2, 0, 0] })),
            overwrite,
            secs(1),
        ),
        EditError::InvalidGenerator(Generator::SOLID_COLOR.to_owned()),
    );
    fx.refuse(
        on_new(title, Placement::Overwrite(secs(-1)), secs(1)),
        EditError::NegativeTime(secs(-1)),
    );
    assert_eq!(fx.p.to_json().unwrap(), before);
    assert_eq!(fx.edit(valid), ids);
    assert_eq!(*fx.seq(), preview);
}
