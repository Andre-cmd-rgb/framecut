//! What the UI calls clips, tracks and folders, so messages name them as the panels do.

use std::path::{Component, MAIN_SEPARATOR, Path, PathBuf};

use fc_core::TrackId;
use fc_timeline::{Clip, Project, Sequence, TrackKind};

use crate::media::MediaItem;

/// Display name of a clip: its media's name in the browser, else the file name.
pub fn clip_name(clip: &Clip, media: &[MediaItem], project: &Project) -> String {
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

/// A folder for narrow places: its last `keep` names, which tell folders apart, after an
/// ellipsis (`…/Lisbon/Card 1`). Tooltips give the whole path.
pub fn short_folder(folder: &Path, keep: usize) -> String {
    let names: Vec<Component<'_>> = folder
        .components()
        .filter(|c| matches!(c, Component::Normal(_)))
        .collect();
    if names.len() <= keep {
        return folder.display().to_string();
    }
    let last: PathBuf = names[names.len() - keep..].iter().collect();
    format!("\u{2026}{MAIN_SEPARATOR}{}", last.display())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_folders_keep_their_last_names() {
        let folder: PathBuf = ["films", "2026", "Lisbon", "Card 1"].iter().collect();
        let short = short_folder(&folder, 2);
        let end: PathBuf = ["Lisbon", "Card 1"].iter().collect();
        assert_eq!(short, format!("\u{2026}{MAIN_SEPARATOR}{}", end.display()));
        assert_eq!(short_folder(&folder, 4), folder.display().to_string());
        assert_eq!(short_folder(Path::new(""), 2), "");
    }
}
