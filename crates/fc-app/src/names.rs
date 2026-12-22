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
