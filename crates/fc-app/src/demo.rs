//! A small demo project so the editor can be exercised without footage (`--demo` only), and the
//! empty project everyone else starts with.

use fc_core::{FrameRate, MediaId, Rational, Time, TrackId};
use fc_timeline::{DEFAULT_UNDO_LIMIT, Edit, NewClip, Project, TrackKind};

use crate::media::{MediaItem, SOUND_DAY};

pub struct Demo {
    pub project: Project,
    pub media: Vec<MediaItem>,
}

fn secs(s: i64) -> Time {
    Time::from_secs_int(s)
}

fn frames(n: i64) -> Time {
    FrameRate::FPS_24.time_of_frame(n)
}

/// One 24 fps sequence with picture and sound on V1/A1, B-roll on V2 and music on A2.
pub fn demo() -> Demo {
    let mut project = Project::new();
    let seq = project.add_sequence("Sequence 01", FrameRate::FPS_24);
    let mut track = |kind| -> TrackId {
        project
            .apply(seq, Edit::AddTrack { kind, index: None })
            .expect("add track")
            .track
            .expect("new track id")
    };
    let v1 = track(TrackKind::Video);
    let v2 = track(TrackKind::Video);
    let a1 = track(TrackKind::Audio);
    let a2 = track(TrackKind::Audio);

    let shots: [(&str, &str, i64); 8] = [
        ("Arrival", "2026-07-25", 18),
        ("Market", "2026-07-25", 26),
        ("Street", "2026-07-26", 14),
        ("Coast", "2026-08-01", 31),
        ("Sea arch", "2026-08-05", 22),
        ("Sunset", "2026-08-05", 19),
        ("Lagoon", "2026-08-06", 16),
        ("Music", SOUND_DAY, 95),
    ];
    let mut media = Vec::new();
    let mut ids: Vec<MediaId> = Vec::new();
    for (name, day, len) in shots {
        let path = format!("demo/{name}.mov");
        let id = project.add_media(&path);
        if let Some(m) = project.media_mut(id) {
            m.duration = Some(secs(len));
        }
        ids.push(id);
        let music = name == "Music";
        media.push(MediaItem {
            duration: Some(secs(len)),
            day: day.to_string(),
            // Said on every clip: nothing here is footage.
            proxy_status: "Demo clip".into(),
            has_video: !music,
            ..MediaItem::new(id, path)
        });
    }

    // Picture and sound, linked, one after another.
    let cuts: [(usize, i64, i64); 5] = [
        (0, 48, 5 * 24 + 6),
        (1, 72, 7 * 24),
        (3, 120, 6 * 24 + 12),
        (4, 24, 5 * 24),
        (6, 96, 4 * 24 + 18),
    ];
    for (shot, source_in, len) in cuts {
        let clip = NewClip::new(ids[shot], frames(source_in), frames(len));
        project
            .apply(
                seq,
                Edit::Append {
                    tracks: vec![v1, a1],
                    clip,
                },
            )
            .expect("append demo shot");
    }
    // B-roll over the market and the coast.
    for (shot, at, source_in, len) in [(2, 7 * 24, 24, 3 * 24), (5, 18 * 24, 48, 3 * 24 + 12)] {
        let clip = NewClip::new(ids[shot], frames(source_in), frames(len));
        project
            .apply(
                seq,
                Edit::Overwrite {
                    tracks: vec![v2],
                    at: frames(at),
                    clip,
                },
            )
            .expect("place demo b-roll");
    }
    // Music under everything, from one second in.
    let music = NewClip::new(ids[7], secs(4), frames(27 * 24)).with_speed(Rational::ONE);
    project
        .apply(
            seq,
            Edit::Overwrite {
                tracks: vec![a2],
                at: secs(1),
                clip: music,
            },
        )
        .expect("place demo music");

    // The demo starts with a clean undo history.
    project.set_undo_limit(0);
    project.set_undo_limit(DEFAULT_UNDO_LIMIT);
    Demo { project, media }
}

/// An empty project with one 24 fps sequence and two video and two audio tracks.
pub fn empty() -> Project {
    let mut project = Project::new();
    add_default_sequence(&mut project);
    project
}

/// Adds "Sequence 01" (24 fps, two video and two audio tracks) and clears the undo history,
/// for new projects and for opened files that have no sequence.
pub fn add_default_sequence(project: &mut Project) -> usize {
    let seq = project.add_sequence("Sequence 01", FrameRate::FPS_24);
    for kind in [
        TrackKind::Video,
        TrackKind::Video,
        TrackKind::Audio,
        TrackKind::Audio,
    ] {
        project
            .apply(seq, Edit::AddTrack { kind, index: None })
            .expect("add track");
    }
    project.set_undo_limit(0);
    project.set_undo_limit(DEFAULT_UNDO_LIMIT);
    seq
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn demo_is_valid_and_has_no_undo_history() {
        let d = demo();
        let seq = d.project.sequence(0).unwrap();
        assert_eq!(seq.frame_rate(), FrameRate::FPS_24);
        assert_eq!(seq.tracks().count(), 4);
        assert!(seq.tracks().all(|t| !t.clips().is_empty()));
        assert_eq!(d.project.undo_label(), None);
        assert_eq!(d.media.len(), 8);
        // Survives a save and load.
        let json = d.project.to_json().unwrap();
        assert!(Project::from_json(&json).is_ok());
        assert_eq!(empty().sequence(0).unwrap().tracks().count(), 4);
    }
}
