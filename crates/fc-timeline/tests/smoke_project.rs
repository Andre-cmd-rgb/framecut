//! The project scripts/app-smoke.ps1 opens in the installed app. It is written by hand, so a
//! change of the file format must not leave the packaging test behind.

use std::path::Path;

use fc_core::Time;
use fc_timeline::{Project, TrackKind};

#[test]
fn the_packaging_smoke_test_project_loads() {
    let template =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/app-smoke-project.json");
    let template = std::fs::read_to_string(template).unwrap();
    assert_eq!(template.matches("@MOVIE@").count(), 1);
    // As the script does it: a Windows path, escaped for JSON.
    let json = template.replace("@MOVIE@", r"C:\\Tëst 测试\\smoke.mp4");
    let project = Project::from_json(&json).unwrap();
    let sequence = project.sequence(0).unwrap();
    for kind in [TrackKind::Video, TrackKind::Audio] {
        let tracks: Vec<_> = sequence.tracks_of(kind).collect();
        let clips = tracks[0].clips();
        assert_eq!((tracks.len(), clips.len()), (1, 1), "{kind:?}");
        assert_eq!(clips[0].duration, Time::from_secs_int(3));
        let media = project.media_ref(clips[0].media).unwrap();
        assert_eq!(media.path.to_str(), Some(r"C:\Tëst 测试\smoke.mp4"));
    }
}
