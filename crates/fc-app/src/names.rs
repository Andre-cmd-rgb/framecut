//! What the UI calls clips, tracks and folders, so messages name them as the panels do.

use std::collections::HashMap;
use std::path::{Component, MAIN_SEPARATOR, Path, PathBuf};

use fc_core::{MediaId, TrackId};
use fc_timeline::{Clip, MediaRef, Project, Sequence, TrackKind};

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
        .map_or_else(|| clip.media.to_string(), file_name)
}

/// The name of a file the browser doesn't list.
fn file_name(media: &MediaRef) -> String {
    media.path.file_stem().map_or_else(
        || media.id().to_string(),
        |s| s.to_string_lossy().into_owned(),
    )
}

/// The name [`clip_name`] gives clips of each file of the project.
pub fn media_names(media: &[MediaItem], project: &Project) -> HashMap<MediaId, String> {
    let of_file = project.media().iter().map(|m| (m.id(), file_name(m)));
    let in_browser = media.iter().map(|m| (m.id, m.name.clone()));
    // The browser's name wins.
    of_file.chain(in_browser).collect()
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

/// Names in a sentence: `V1`, `V1 and A1`, `V1, V2 and A1`.
pub fn list(names: &[String]) -> String {
    match names.split_last() {
        None => String::new(),
        Some((one, [])) => one.clone(),
        Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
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

    #[test]
    fn names_are_listed_as_in_a_sentence() {
        let names = ["V1", "V2", "A1"].map(String::from);
        assert_eq!(list(&[]), "");
        assert_eq!(list(&names[..1]), "V1");
        assert_eq!(list(&names[..2]), "V1 and V2");
        assert_eq!(list(&names), "V1, V2 and A1");
    }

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
