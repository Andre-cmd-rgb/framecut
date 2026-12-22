//! What the UI calls clips and tracks, so messages name them as the panels do.

use fc_core::TrackId;
use fc_timeline::{Clip, Project, Sequence, TrackKind};

use crate::media::MediaItem;
use crate::titles;

/// Display name of a clip: a title's text or a solid color's value, else its media's name in
/// the browser, else the file name.
pub fn clip_name(clip: &Clip, media: &[MediaItem], project: &Project) -> String {
    if let Some(generator) = &clip.generator {
        return titles::generator_name(generator);
    }
    if let Some(item) = media.iter().find(|m| m.id == clip.media) {
        return item.name.clone();
    }
    project
        .media_ref(clip.media)
        .and_then(|m| m.path.file_stem())
        .map_or_else(
            || clip.media.to_string(),
            |s| s.to_string_lossy().into_owned(),
        )
}

/// What messages call a track: its label and its name, if it has one (`V2 Titles`).
pub fn track_title(seq: &Sequence, track: TrackId) -> String {
    let label = track_label(seq, track);
    match seq.track(track).and_then(|t| t.name()) {
        Some(name) if !name.is_empty() => format!("{label} {name}"),
        _ => label,
    }
}

/// `V1`, `V2`, `A1`... counted from the bottom video track and the top audio track. Empty for
/// a track that is not in `seq`.
pub fn track_label(seq: &Sequence, track: TrackId) -> String {
    let Some(kind) = seq.track(track).map(|t| t.kind()) else {
        return String::new();
    };
    let n = seq
        .tracks_of(kind)
        .position(|t| t.id() == track)
        .unwrap_or(0)
        + 1;
    match kind {
        TrackKind::Video => format!("V{n}"),
        TrackKind::Audio => format!("A{n}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_core::FrameRate;
    use fc_timeline::Edit;

    #[test]
    fn tracks_are_called_by_label_and_name() {
        let mut p = Project::new();
        p.add_sequence("S", FrameRate::FPS_24);
        let kinds = [TrackKind::Video, TrackKind::Video, TrackKind::Audio];
        let tracks = kinds.map(|kind| {
            let made = p.apply(0, Edit::AddTrack { kind, index: None }).unwrap();
            made.track.unwrap()
        });
        let name = Some("Titles".to_string());
        let track = tracks[1];
        p.apply(0, Edit::RenameTrack { track, name }).unwrap();
        let seq = p.sequence(0).unwrap();
        assert_eq!(tracks.map(|t| track_label(seq, t)), ["V1", "V2", "A1"]);
        assert_eq!(
            tracks.map(|t| track_title(seq, t)),
            ["V1", "V2 Titles", "A1"]
        );
        assert_eq!(track_title(seq, TrackId(999)), "");
    }
}
