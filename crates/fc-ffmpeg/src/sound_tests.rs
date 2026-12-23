//! How long files of nothing but sound are: what they say, what is in them, and what is left of
//! a copy that stopped halfway.

use fc_core::{Rational, Time};
use fc_media::{DamageKind, MediaError, StreamTimes};

use ffmpeg_next::ffi;

use crate::testutil::{TempFile, edit, packets, tone};

/// Silence as MPEG-1 Layer II at 48 kHz, mono, `counts` frames of 24 ms at each of the bitrates
/// `[index in the header, kbit/s]`.
fn silence(name: &str, counts: &[(u8, usize, usize)]) -> TempFile {
    let mut bytes = Vec::new();
    for (index, rate, count) in counts {
        let mut frame = vec![0; 144 * rate * 1000 / 48_000];
        frame[..4].copy_from_slice(&[0xff, 0xfd, index << 4 | 1 << 2, 0xc0]);
        bytes.extend(frame.repeat(*count));
    }
    let file = TempFile::new(name);
    std::fs::write(&*file, bytes).unwrap();
    file
}

fn end(times: &StreamTimes) -> Time {
    times.last + times.last_duration.expect("sound lasts") - times.first
}

/// Without a header that counts its packets, FFmpeg divides a song's size by its first packets'
/// bitrate. One that starts quietly would be many times as long as it is.
#[test]
fn a_song_that_does_not_say_how_long_it_is_is_measured() {
    // 2.4 s at 32 kbit/s, then 21.6 s at 192.
    let song = silence("variable.mp2", &[(1, 32, 100), (10, 192, 900)]);
    let found = crate::probe::probe(&song, "test".into()).unwrap();
    assert!(found.audio().is_some());
    assert_eq!(found.duration, None, "a guess is no length");
    assert_eq!(found.streams[0].duration, None);
    let times = crate::times::stream_times(&song, 0, None).unwrap();
    assert_eq!(end(&times), Time::from_secs_int(24));
    assert!(!times.cut_off);
}

/// A WAV file of `samples` of 48 kHz, 24-bit stereo sound whose header says that it has `said`
/// bytes of it.
fn wav(name: &str, samples: usize, said: u32) -> TempFile {
    let mut bytes = b"RIFF\xff\xff\xff\xffWAVEfmt \x10\0\0\0".to_vec();
    // Uncompressed, two channels, samples and bytes a second, bytes and bits a sample.
    bytes.extend([1, 0, 2, 0]);
    bytes.extend(48_000u32.to_le_bytes());
    bytes.extend((48_000u32 * 6).to_le_bytes());
    bytes.extend([6, 0, 24, 0]);
    bytes.extend(b"data");
    bytes.extend(said.to_le_bytes());
    bytes.resize(bytes.len() + samples * 6, 1);
    let file = TempFile::new(name);
    std::fs::write(&*file, bytes).unwrap();
    file
}

/// Recorders that write into a pipe, and all CAF files, leave out how long they are. Gigabytes
/// are not read to find that out, and not a sample is lost.
#[test]
fn uncompressed_sound_of_unknown_length_is_not_read_to_the_end() {
    use std::os::raw::{c_int, c_void};
    use std::sync::atomic::{AtomicUsize, Ordering};
    unsafe extern "C" fn count(reads: *mut c_void) -> c_int {
        // SAFETY: the counter below, which outlives the reading.
        unsafe { &*reads.cast::<AtomicUsize>() }.fetch_add(1, Ordering::Relaxed);
        0
    }
    let samples = 48_000 * 60 + 1;
    for said in [0, u32::MAX] {
        let file = wav("piped.wav", samples, said);
        assert_eq!(
            crate::probe::probe(&file, "test".into()).unwrap().duration,
            None
        );
        let reads = AtomicUsize::new(0);
        let interrupt = ffi::AVIOInterruptCB {
            callback: Some(count),
            opaque: (&raw const reads).cast_mut().cast(),
        };
        let times = crate::times::stream_times(&file, 0, Some(interrupt)).unwrap();
        let length = Time::from_seconds(Rational::new(samples as i64, 48_000));
        assert_eq!((end(&times), times.cut_off), (length, false));
        let reads = reads.into_inner();
        assert!(reads < 100, "{reads} reads of 17 MB");
    }
}

/// Writes into a FLAC file how many samples it has: the last 36 bits before the checksum.
/// Zero, as a program leaves them that can't go back to fill them in, says nothing.
fn say_length(file: &mut [u8], length: Time) {
    assert_eq!(&file[..4], b"fLaC");
    let samples = (length.as_secs_f64() * 48_000.0).round() as u32;
    file[22..26].copy_from_slice(&samples.to_be_bytes());
}

#[test]
fn half_a_copy_of_sound_says_so_and_where_it_ends() {
    for (muxer, name) in [(c"flac", "half.flac"), (c"matroska", "half.mka")] {
        let Some(file) = tone(c"flac", muxer, name) else {
            continue;
        };
        let whole = crate::times::stream_times(&file, 0, None).unwrap();
        assert!(!whole.cut_off, "{name}");
        let length = end(&whole);
        assert!(length > Time::from_secs_int(1), "{name}");
        if muxer == c"flac" {
            // Without a length there is none it falls short of.
            edit(&file, |b| say_length(b, Time::ZERO));
            let unsaid = crate::probe::probe(&file, "test".into()).unwrap();
            assert_eq!(unsaid.duration, None);
            let times = crate::times::stream_times(&file, 0, None).unwrap();
            assert_eq!((end(&times), times.cut_off), (length, false));
            edit(&file, |b| say_length(b, length));
        }

        let packets = packets(&file, 0);
        edit(&file, |b| b.truncate(packets[2].pos + packets[2].size / 2));
        let said = crate::probe::probe(&file, "test".into()).unwrap();
        assert!(said.duration >= Some(length), "{name}: {:?}", said.duration);
        let half = crate::times::stream_times(&file, 0, None).unwrap();
        assert!(half.cut_off, "{name}: {half:?} of {length}");
        let kept = end(&half);
        assert!(
            kept > Time::ZERO && kept < length.scale(Rational::new(1, 4)),
            "{name}: {kept}"
        );
    }
}

/// A copy that stopped right after the header probes as a whole file.
#[test]
fn a_header_with_nothing_after_it_is_damaged() {
    let Some(file) = tone(c"flac", c"flac", "header.flac") else {
        return;
    };
    edit(&file, |b| {
        say_length(b, Time::from_secs_int(2));
        let media = b.windows(2).position(|w| w == [0xff, 0xf8]).unwrap();
        b.truncate(media);
    });
    let found = crate::probe::probe(&file, "test".into()).unwrap();
    assert_eq!(found.duration, Some(Time::from_secs_int(2)));
    match crate::times::stream_times(&file, 0, None) {
        Err(MediaError::Damaged { kind, .. }) => assert_eq!(kind, DamageKind::EndsEarly),
        other => panic!("{other:?}"),
    }
}

/// Songs carry their album's cover as a picture, which is no film.
#[test]
fn a_cover_is_no_picture_to_edit() {
    let Some(file) = tone(c"flac", c"flac", "cover.flac") else {
        return;
    };
    // Kind, type, no description, 8 x 8 pixels of 24 bits, no palette, then the picture.
    let picture = b"\x89PNG\r\n\x1a\n and more";
    let mut block = [
        &3u32.to_be_bytes(),
        &9u32.to_be_bytes(),
        b"image/png".as_slice(),
    ]
    .concat();
    for n in [0, 8, 8, 24, 0, picture.len() as u32] {
        block.extend(n.to_be_bytes());
    }
    block.extend(picture);
    edit(&file, |b| {
        // After the first block, which has 34 bytes; its successor stays the last.
        let head = [&[6, 0, 0, block.len() as u8], block.as_slice()].concat();
        b.splice(42..42, head);
    });
    let found = crate::probe::probe(&file, "test".into()).unwrap();
    assert_eq!(found.streams.len(), 2, "FFmpeg has a stream for the cover");
    assert!(found.audio().is_some());
    assert!(found.video().is_none(), "{:?}", found.streams[1]);
}
