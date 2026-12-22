//! Scripted timelines from the test media (the parts of `fc-bench`'s script this tool needs).

use std::path::{Path, PathBuf};

use fc_core::{FrameRate, MediaId, Rational, Rounding, Time};
use fc_playback::grade::GradeParams;
use fc_timeline::{Edit, NewClip, Project, TrackKind};

/// Test clips from `testdata/manifest.json` with their originals and usable lengths.
pub struct TestClip {
    pub id: &'static str,
    pub file: &'static str,
    /// Usable seconds (a little under the clip's length).
    pub seconds: f64,
}

pub const CLIPS: &[TestClip] = &[
    TestClip {
        id: "C075",
        file: "iphone/A001_06150832_C075.mov",
        seconds: 6.5,
    },
    TestClip {
        id: "C076",
        file: "iphone/A001_06150834_C076.mov",
        seconds: 25.0,
    },
    TestClip {
        id: "C057",
        file: "iphone/A001_06101859_C057.mov",
        seconds: 10.0,
    },
    TestClip {
        id: "C053",
        file: "iphone/A001_06101310_C053.mov",
        seconds: 2.8,
    },
    TestClip {
        id: "C705",
        file: "iphone/A001_08082106_C705.mov",
        seconds: 3.0,
    },
    TestClip {
        id: "C451",
        file: "iphone/A001_07292119_C451.mov",
        seconds: 3.6,
    },
    TestClip {
        id: "C119",
        file: "iphone/A001_07201956_C119.mov",
        seconds: 5.0,
    },
    TestClip {
        id: "C128",
        file: "iphone/A001_07230629_C128.mov",
        seconds: 4.6,
    },
    TestClip {
        id: "C120",
        file: "iphone/A001_07201958_C120.mov",
        seconds: 3.4,
    },
];

pub struct Script {
    pub project: Project,
    pub sequence: usize,
    /// Media ids and their original files, for the resolver.
    pub media: Vec<(MediaId, PathBuf)>,
    /// The originals the timeline actually uses, in order of first use.
    pub sources: Vec<PathBuf>,
    pub description: String,
}

fn secs(v: f64) -> Time {
    Time::from_seconds(Rational::new((v * 1000.0).round() as i64, 1000))
}

/// Builds a timeline:
/// - `single:<clip>`: one clip for `length` seconds, repeated back to back if it is shorter;
/// - `cuts`: 3-second segments cycling through every test clip until `length` seconds.
///
/// Every picture gets `grade` when one is given.
pub fn build(
    name: &str,
    rate: FrameRate,
    length: f64,
    media_root: &Path,
    grade: Option<&GradeParams>,
) -> Result<Script, String> {
    let mut project = Project::new();
    let seq = project
        .try_add_sequence(name, rate)
        .map_err(|e| e.to_string())?;
    let v1 = project
        .apply(
            seq,
            Edit::AddTrack {
                kind: TrackKind::Video,
                index: None,
            },
        )
        .map_err(|e| e.to_string())?;
    let v1 = v1.track.ok_or("no track")?;
    let a1 = project
        .apply(
            seq,
            Edit::AddTrack {
                kind: TrackKind::Audio,
                index: None,
            },
        )
        .map_err(|e| e.to_string())?;
    let a1 = a1.track.ok_or("no track")?;
    let mut media = Vec::new();
    let mut ids = Vec::new();
    for c in CLIPS {
        let path = media_root.join(c.file);
        if !path.exists() {
            return Err(format!("missing test media {}", path.display()));
        }
        let id = project.add_media(&path);
        media.push((id, path));
        ids.push(id);
    }
    let media_paths = media.clone();
    let snap = |t: Time| rate.time_of_frame(rate.frame_at(t, Rounding::Down));
    let mut sources: Vec<PathBuf> = Vec::new();
    let mut append = |media: MediaId, source_in: f64, dur: f64| -> Result<(), String> {
        if let Some((_, path)) = media_paths.iter().find(|(id, _)| *id == media)
            && !sources.contains(path)
        {
            sources.push(path.clone());
        }
        let created = project
            .apply(
                seq,
                Edit::Append {
                    tracks: vec![v1, a1],
                    clip: NewClip::new(media, secs(source_in), snap(secs(dur))),
                },
            )
            .map_err(|e| e.to_string())?;
        // The picture's clip is the first one; a look means nothing to its sound.
        if let Some(g) = grade {
            for clip in created.clips.into_iter().take(1) {
                project
                    .apply(
                        seq,
                        Edit::SetOperations {
                            clip,
                            operations: vec![g.to_operation(1)],
                        },
                    )
                    .map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    };
    let description = if let Some(id) = name.strip_prefix("single:") {
        let i = CLIPS
            .iter()
            .position(|c| c.id == id)
            .ok_or_else(|| format!("unknown clip {id}"))?;
        let mut total = 0.0;
        while total + 0.01 < length {
            let dur = (length - total).min(CLIPS[i].seconds);
            append(ids[i], 0.0, dur)?;
            total += dur;
        }
        format!("{id} for {total:.1} s")
    } else if name == "cuts" {
        let mut total = 0.0;
        let mut n = 0;
        while total + 0.5 < length {
            let i = n % CLIPS.len();
            let dur = 3.0f64.min(CLIPS[i].seconds).min(length - total);
            // Start a little into the clip on later passes so cuts land on different frames.
            let start = ((n / CLIPS.len()) as f64 * 0.37) % (CLIPS[i].seconds - dur).max(0.01);
            append(ids[i], start, dur)?;
            total += dur;
            n += 1;
        }
        format!(
            "{n} segments ({} cuts) over {total:.1} s, cycling all test clips",
            n - 1
        )
    } else {
        return Err(format!(
            "unknown script {name} (use cuts or single:<clip id>)"
        ));
    };
    Ok(Script {
        project,
        sequence: seq,
        media,
        sources,
        description,
    })
}
