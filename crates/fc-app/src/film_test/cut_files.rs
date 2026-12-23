//! Files cut without encoding, as phones, messengers and trimming tools write them: what they
//! say of their length isn't where their pictures end. Placed whole, they export as the
//! preview shows them, up to the last picture.

use super::*;
use crate::film_test::synthetic::{BLOCKS, Source, pictures};

pub(super) const RATE: FrameRate = FrameRate::FPS_24;
const PICTURES: i64 = 48;

/// Where the box named by the last of `path` starts, each in the one before, and where those
/// start. The first of each name, which is the picture's track in our writer's files.
pub(super) fn find(file: &[u8], path: &[&[u8; 4]]) -> Vec<usize> {
    let mut found = Vec::new();
    let mut at = 0;
    for name in path {
        while &file[at + 4..at + 8] != *name {
            at += size(file, at);
        }
        found.push(at);
        at += 8;
    }
    found
}

pub(super) fn number(file: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(file[at..at + 4].try_into().unwrap())
}

pub(super) fn size(file: &[u8], at: usize) -> usize {
    number(file, at) as usize
}

pub(super) fn edit(path: &Path, change: impl FnOnce(&mut Vec<u8>)) {
    let mut file = std::fs::read(path).unwrap();
    change(&mut file);
    std::fs::write(path, file).unwrap();
}

/// Shows the last picture `late` frames later than the one before it ends: pictures shown
/// between them came after it in the file, and were cut off.
fn leave_out(path: &Path, late: u32) {
    edit(path, |file| {
        // The index grows, so it moves to the end of the file, where nothing is behind it.
        let index = find(file, &[b"moov"])[0];
        let moved = file[index..index + size(file, index)].to_vec();
        file[index + 4..index + 8].copy_from_slice(b"free");
        file.extend(moved);
        let names = [b"moov", b"trak", b"mdia", b"minf", b"stbl", b"stts"];
        let boxes = find(file, &names);
        let [parents @ .., times] = &boxes[..] else {
            unreachable!()
        };
        assert_eq!(number(file, times + 12), 1, "an even rate");
        let (count, length) = (number(file, times + 16), number(file, times + 20));
        let mut offsets = b"\0\0\0\0ctts".to_vec();
        for v in [0, 2, count - 1, 0, 1, late * length] {
            offsets.extend(v.to_be_bytes());
        }
        let added = offsets.len() as u32;
        offsets[..4].copy_from_slice(&added.to_be_bytes());
        for at in parents {
            let grown = number(file, *at) + added;
            file[*at..at + 4].copy_from_slice(&grown.to_be_bytes());
        }
        let after = times + size(file, *times);
        file.splice(after..after, offsets);
    });
}

/// Makes the picture's track start `skipped` frames into its pictures and last `frames`.
fn say(path: &Path, skipped: i64, frames: i64) {
    edit(path, |file| {
        let list = find(file, &[b"moov", b"trak", b"edts", b"elst"])[3];
        assert_eq!(
            (file[list + 8], number(file, list + 12)),
            (0, 1),
            "one edit"
        );
        let movie = find(file, &[b"moov", b"mvhd"])[1];
        let media = find(file, &[b"moov", b"trak", b"mdia", b"mdhd"])[3];
        for (at, frames, header) in [(16, frames, movie), (20, skipped, media)] {
            let scale = i64::from(number(file, header + 20));
            let units = (RATE.time_of_frame(frames).seconds() * Rational::from_int(scale)).round();
            file[list + at..][..4].copy_from_slice(&(units as u32).to_be_bytes());
        }
    });
}

/// The number written on each picture of an export.
pub(super) fn numbers(path: &Path) -> Vec<i64> {
    let number = |frame: &VideoFrame| {
        let at = rgb(frame);
        let block = SIZE.1 / 9;
        let bits = (BLOCKS - 8..BLOCKS).map(|b| at(b * block + block / 2, block)[1] > 0.5);
        bits.fold(0, |n, bit| n << 1 | i64::from(bit))
    };
    pictures(path).iter().map(number).collect()
}

struct Case {
    source: Source,
    change: fn(&Path),
    /// Frames of a clip of all of it in projects saved before the pictures were measured.
    before: i64,
    /// What it shows, placed whole: picture numbers.
    shows: Vec<i64>,
}

fn cases() -> [Case; 4] {
    let source = |name| Source::new(name, 1, RATE, PICTURES);
    let last = PICTURES - 1;
    [
        // Its last pictures in decoding order are gone; the one before the hole stays.
        Case {
            source: source("trimmed.mov"),
            change: |path| {
                leave_out(path, 3);
                say(path, 0, PICTURES + 3);
            },
            before: PICTURES,
            shows: (0..last).chain([last - 1; 3]).chain([last]).collect(),
        },
        // Its start is hidden.
        Case {
            source: source("phone.mov"),
            change: |path| say(path, 5, PICTURES - 5),
            before: PICTURES - 5,
            shows: (5..PICTURES).collect(),
        },
        // And it says it goes on after its last picture.
        Case {
            source: source("messenger.mov"),
            change: |path| say(path, 5, PICTURES - 2),
            before: PICTURES - 2,
            shows: (5..PICTURES).collect(),
        },
        // Its sound was cut later than its pictures.
        Case {
            source: Source {
                sound_frames: PICTURES + 20,
                ..source("sound.mov")
            },
            change: |_| {},
            before: PICTURES,
            shows: (0..PICTURES).collect(),
        },
    ]
}

/// A new project with `case`'s file in it, and the file's name.
fn imported(dir: &Path, case: &Case) -> (Desk, &'static str) {
    let card = dir.join(format!("Card {}", case.source.name));
    std::fs::create_dir_all(&card).unwrap();
    (case.change)(&case.source.write(&card));
    let mut desk = Desk::new(crate::demo::empty());
    let job = desk.library.import(vec![card]);
    let (summary, failed) = desk.follow(job, true);
    assert_eq!((summary.clips, failed.len()), (1, 0));
    desk.apply(Edit::SetFrameRate { rate: RATE });
    (desk, case.source.name)
}

#[test]
fn a_file_cut_without_encoding_exports_whole() {
    let dir = TempDir::new("cut-files");
    for case in cases() {
        let (mut desk, name) = imported(dir.path(), &case);
        let whole = RATE.time_of_frame(case.shows.len() as i64);
        assert_eq!(desk.item(name).duration, Some(whole), "{name}");
        assert_eq!(desk.item(name).incomplete, None, "{name}");
        desk.append(name, Marks::default());
        let report = finished(desk.export(dir.path(), name, Preset::MasterProRes422Hq, None));
        assert_eq!(numbers(&report.output), case.shows, "{name}");
    }
}

/// A project keeps its clips as they were cut, whatever their files turn out to hold.
#[test]
fn clips_as_long_as_their_files_said_still_export() {
    let dir = TempDir::new("cut-files-saved");
    for case in cases() {
        let (mut desk, name) = imported(dir.path(), &case);
        let before = Some(RATE.time_of_frame(case.before));
        let item = desk.media.iter_mut().find(|m| m.duration.is_some());
        let item = item.unwrap();
        item.duration = before;
        desk.project.media_mut(item.id).unwrap().duration = before;
        desk.append(name, Marks::default());
        let project = dir.path().join(format!("{name}.framecut"));
        desk.save(&project);

        let (desk, missing) = Desk::open(&project);
        assert_eq!(missing, [""; 0].map(PathBuf::from));
        assert_eq!(desk.sequence().frames(), case.before, "{name}");
        let report = finished(desk.export(dir.path(), name, Preset::MasterProRes422Hq, None));
        let held = case.shows.last().copied();
        let mut shows = case.shows.clone();
        shows.resize(shows.len().max(case.before as usize), held.unwrap());
        shows.truncate(case.before as usize);
        assert_eq!(numbers(&report.output), shows, "{name}");
    }
}
