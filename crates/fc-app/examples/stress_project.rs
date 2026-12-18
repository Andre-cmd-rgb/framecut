//! Writes a project for measuring the timeline: about `clips` clips over three video and three
//! audio tracks, made by repeating the iPhone test clips in `media/iphone` (see
//! testdata/README.md). The project only names the files; nothing is copied or changed.
//!
//! ```text
//! cargo run -p fc-app --release --example stress_project -- <out.framecut> [clips]
//! ```
//!
//! Built elsewhere (scripts/remote.sh --artifact release), it finds the footage through
//! `FRAMECUT_REPO`, else the run-time `CARGO_MANIFEST_DIR`, else the source tree it was
//! built from.
//!
//! With `clips` at 5 it writes the small project: five shots on V1, their sound on A1.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use fc_core::{FrameRate, Rounding, Time, TrackId};
use fc_media::ProviderRegistry;
use fc_timeline::{DEFAULT_UNDO_LIMIT, Edit, NewClip, Project, TrackKind};

fn main() {
    let mut args = std::env::args().skip(1);
    let Some(out) = args.next().map(PathBuf::from) else {
        eprintln!("usage: stress_project <out.framecut> [clips]");
        std::process::exit(2);
    };
    let clips: usize = args.next().and_then(|s| s.parse().ok()).unwrap_or(200);
    let dir = match std::env::var_os("FRAMECUT_REPO") {
        Some(repo) => PathBuf::from(repo).join("media/iphone"),
        None => {
            let krate = std::env::var_os("CARGO_MANIFEST_DIR")
                .unwrap_or_else(|| env!("CARGO_MANIFEST_DIR").into());
            Path::new(&krate).join("../../media/iphone")
        }
    };
    let dir = match dir.canonicalize() {
        // Keep the path as people write it, without the verbatim prefix.
        Ok(p) => PathBuf::from(p.display().to_string().trim_start_matches(r"\\?\")),
        Err(e) => {
            eprintln!("no test footage in {}: {e}", dir.display());
            std::process::exit(1);
        }
    };
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .expect("read media/iphone")
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("mov")))
        .collect();
    files.sort();

    let mut registry = ProviderRegistry::new();
    registry.register(Arc::new(fc_ffmpeg::FfmpegProvider::new()));
    let rate = FrameRate::FPS_24;
    let mut project = Project::new();
    let seq = project.add_sequence("Sequence 01", rate);
    let mut media = Vec::new();
    for f in &files {
        let Ok(desc) = registry.probe(f) else {
            eprintln!("skipping {}: cannot probe", f.display());
            continue;
        };
        let Some(duration) = desc.duration else {
            continue;
        };
        let id = project.add_media(f);
        project.media_mut(id).expect("just added").duration = Some(duration);
        media.push((id, rate.frame_at(duration, Rounding::Down)));
    }
    assert!(!media.is_empty(), "no usable clips in {}", dir.display());

    let track = |project: &mut Project, kind| -> TrackId {
        project
            .apply(seq, Edit::AddTrack { kind, index: None })
            .expect("add track")
            .track
            .expect("new track")
    };
    let (v1, v2, v3) = (
        track(&mut project, TrackKind::Video),
        track(&mut project, TrackKind::Video),
        track(&mut project, TrackKind::Video),
    );
    let (a1, a2, a3) = (
        track(&mut project, TrackKind::Audio),
        track(&mut project, TrackKind::Audio),
        track(&mut project, TrackKind::Audio),
    );

    // A clip of `want` frames from media `i`, starting a little into it.
    let piece = |i: usize, want: i64| {
        let (id, frames) = media[i % media.len()];
        let start = (24 * (i as i64 % 3)).min((frames - 1).max(0));
        let len = want.min(frames - start).max(1);
        NewClip::new(id, rate.time_of_frame(start), rate.time_of_frame(len))
    };

    // Shots with their sound on V1 and A1, two clips each: 60% of the clips.
    let small = clips <= 10;
    let shots = if small { clips } else { clips * 3 / 10 };
    for i in 0..shots {
        let len = 48 + (i as i64 * 17) % 60;
        project
            .apply(
                seq,
                Edit::Append {
                    tracks: vec![v1, a1],
                    clip: piece(i, len),
                },
            )
            .expect("append a shot");
    }
    if !small {
        let end = project.sequence(seq).expect("sequence").duration();
        let end_frames = rate.frame_at(end, Rounding::Down);
        // Cutaways and titles' worth of layers above, sound effects and music below.
        let layers: [(TrackId, usize, i64); 4] = [
            (v2, clips * 15 / 100, 36),
            (v3, clips * 8 / 100, 30),
            (a2, clips * 10 / 100, 20),
            (a3, clips * 7 / 100, 240),
        ];
        for (n, &(track, count, len)) in layers.iter().enumerate() {
            let step = (end_frames / count.max(1) as i64).max(len + 1);
            for k in 0..count {
                let at = rate.time_of_frame(k as i64 * step + (n as i64 * 7) % 20);
                if at >= end {
                    break;
                }
                project
                    .apply(
                        seq,
                        Edit::Overwrite {
                            tracks: vec![track],
                            at,
                            clip: piece(k + n, len),
                        },
                    )
                    .expect("place a layer clip");
            }
        }
    }
    project.set_undo_limit(0);
    project.set_undo_limit(DEFAULT_UNDO_LIMIT);
    project.save(&out).expect("save the project");
    let s = project.sequence(seq).expect("sequence");
    let total: usize = s.tracks().map(|t| t.clips().len()).sum();
    println!(
        "{}: {total} clips on {} tracks, {} long",
        out.display(),
        s.tracks().count(),
        format_duration(s.duration())
    );
}

fn format_duration(t: Time) -> String {
    let secs = t.seconds().floor();
    format!("{}:{:02}", secs / 60, secs % 60)
}
