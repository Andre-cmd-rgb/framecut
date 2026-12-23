//! Files whose copy was interrupted: clips go as far as picture and sound both do, so placed
//! whole they export, and the browser says to copy the file again.

use super::cut_files::{RATE, edit, find, number, numbers, size};
use super::*;
use crate::film_test::synthetic::{Source, providers};
use crate::media::Incomplete;

const PICTURES: i64 = 72;

/// Moves the sound behind the pictures, as programs that write one after the other leave it.
/// Returns where the sound starts.
fn sound_last(path: &Path) -> usize {
    let mut starts = 0;
    edit(path, |file| {
        let pictures = offsets(file, 0);
        let sound = offsets(file, 1);
        let end = file.len();
        let mut chunks: Vec<usize> = [&pictures, &sound]
            .into_iter()
            .flatten()
            .map(|c| c.1)
            .collect();
        chunks.push(end);
        chunks.sort_unstable();
        let mut moved = b"\0\0\0\0mdat".to_vec();
        starts = end + moved.len();
        for (entry, at) in sound {
            let after = chunks[chunks.partition_point(|c| *c <= at)];
            let to = (end + moved.len()) as u32;
            moved.extend_from_slice(&file[at..after]);
            file[entry..entry + 4].copy_from_slice(&to.to_be_bytes());
        }
        let len = moved.len() as u32;
        moved[..4].copy_from_slice(&len.to_be_bytes());
        file.extend(moved);
    });
    starts
}

/// Where the chunks of track `n` are: the place of each entry in the index, and the chunk's.
fn offsets(file: &[u8], n: usize) -> Vec<(usize, usize)> {
    let index = find(file, &[b"moov"])[0];
    let mut at = index + 8;
    let mut tracks = Vec::new();
    while at < index + size(file, index) {
        if &file[at + 4..at + 8] == b"trak" {
            tracks.push(at);
        }
        at += size(file, at);
    }
    let track = tracks[n];
    let inner = find(
        &file[track..],
        &[b"trak", b"mdia", b"minf", b"stbl", b"stco"],
    );
    let list = track + inner[4];
    let entries = (0..number(file, list + 12) as usize).map(|i| list + 16 + 4 * i);
    entries.map(|e| (e, number(file, e) as usize)).collect()
}

/// When picture and sound end in the file at `path`, if they are cut off.
fn ends(path: &Path) -> [Option<Time>; 2] {
    let found = providers().probe(path).unwrap();
    [0, 1].map(|s| found.streams[s].cut_off)
}

struct Half {
    name: &'static str,
    /// The browser says so.
    says: &'static str,
    has_audio: bool,
    path: PathBuf,
}

/// Interrupted copies of one recording, in `dir`.
fn halves(dir: &Path) -> Vec<Half> {
    let source = Source::new("whole.mov", 1, RATE, PICTURES);
    let whole = source.write(dir);
    let copy = |from: &Path, name: &str, len: usize| {
        let to = dir.join(name);
        std::fs::write(&to, &std::fs::read(from).unwrap()[..len]).unwrap();
        to
    };
    // Picture and sound in turns. The sound that belongs to the last picture isn't there.
    let bytes = std::fs::metadata(&whole).unwrap().len() as usize;
    let turns = (bytes / 2..bytes).step_by(97).find_map(|len| {
        let path = copy(&whole, "turns.mov", len);
        let [picture, sound] = ends(&path);
        (sound? < picture?).then_some(path)
    });
    let last = dir.join("last.mov");
    std::fs::copy(&whole, &last).unwrap();
    let sound = sound_last(&last);
    let len = std::fs::metadata(&last).unwrap().len() as usize;
    let half = |name, says, has_audio, len| Half {
        name,
        says,
        has_audio,
        path: copy(&last, name, len),
    };
    vec![
        Half {
            name: "turns.mov",
            says: "only the first ",
            has_audio: true,
            path: turns.expect("somewhere the sound ends first"),
        },
        half(
            "some sound.mov",
            "so only that much of 0:03 can be used",
            true,
            sound + (len - sound) * 2 / 5,
        ),
        half("no sound.mov", "its sound is missing", false, sound),
        half("pictures.mov", "are there, without sound", false, sound / 2),
    ]
}

#[test]
fn a_half_copied_file_is_as_long_as_its_picture_and_sound_are() {
    let dir = TempDir::new("half-copied");
    let card = dir.path().join("Card");
    std::fs::create_dir_all(&card).unwrap();
    for half in halves(&card) {
        let name = half.name;
        let [picture, sound] = ends(&half.path);
        let sound = sound.filter(|end| *end > Time::ZERO);
        let whole = RATE.time_of_frame(PICTURES);
        let length = [picture, sound].into_iter().flatten().min();
        let length = length.unwrap_or(whole);

        let mut desk = Desk::new(crate::demo::empty());
        let job = desk.library.import(vec![half.path.clone()]);
        let (summary, failed) = desk.follow(job, true);
        assert_eq!((summary.clips, failed.len()), (1, 0), "{name}");
        let item = desk.item(name).clone();
        assert_eq!(item.duration, Some(length), "{name}");
        assert_eq!(item.has_audio, half.has_audio, "{name}");
        let incomplete: Incomplete = item.incomplete.expect(name);
        assert_eq!(
            (incomplete.until, incomplete.whole),
            (length, Some(whole)),
            "{name}"
        );
        let text = incomplete.explanation("It");
        assert!(text.contains(half.says), "{name}: {text}");
        assert!(text.contains("Copy the file again"), "{text}");

        desk.apply(Edit::SetFrameRate { rate: RATE });
        desk.append(name, Marks::default());
        let frames = desk.sequence().frames();
        assert_eq!(
            frames,
            RATE.frame_at(length, fc_core::Rounding::Down),
            "{name}"
        );
        assert!(frames > PICTURES / 4, "{name}: {frames} frames");
        let heard = desk
            .sequence()
            .tracks_of(TrackKind::Audio)
            .any(|t| !t.clips().is_empty());
        assert_eq!(heard, half.has_audio, "{name}");
        let report = finished(desk.export(dir.path(), name, Preset::MasterProRes422Hq, None));
        assert_eq!(
            numbers(&report.output),
            (0..frames).collect::<Vec<_>>(),
            "{name}"
        );
    }
}
