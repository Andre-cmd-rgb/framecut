//! Files that end before they say they do, as a copy that stopped halfway leaves them, and
//! whole ones that are built in ways that could look like it. A whole file taken for a cut one
//! would keep a film from being exported.

use std::ops::Range;
use std::path::{Path, PathBuf};

use fc_core::{FrameRate, Rational, Time};
use fc_ffmpeg::FfmpegProvider;
use fc_media::{
    AudioCodec, AudioEncoding, AudioFormat, ChromaSubsampling, ColorPrimaries, ColorRange,
    ColorTags, Container, DamagePolicy, DecodePreferences, EncodePreferences, HardwarePreference,
    MatrixCoefficients, MediaProvider, ProResProfile, RateControl, Rgba16Picture,
    TransferCharacteristic, VideoCodec, VideoEncoding, WriterSpec,
};

const FRAMES: i64 = 48;
const RATE: FrameRate = FrameRate::FPS_24;

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> TempDir {
        let name = format!("framecut-cut-off-{name}-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Two seconds of ProRes with sound, with the index in front or, as cameras write it, last.
fn write_mov(path: &Path, fast_start: bool) {
    let spec = WriterSpec {
        container: Container::Mov,
        video: VideoEncoding {
            codec: VideoCodec::ProRes(ProResProfile::Lt),
            width: 64,
            height: 64,
            frame_rate: RATE,
            bit_depth: 10,
            chroma: ChromaSubsampling::Cs422,
            color: ColorTags {
                matrix: MatrixCoefficients::Bt709,
                primaries: ColorPrimaries::Bt709,
                transfer: TransferCharacteristic::Bt709,
                range: ColorRange::Limited,
            },
            rate: RateControl::CodecDefined,
            keyframe_interval: 1,
        },
        audio: Some(AudioEncoding {
            codec: AudioCodec::Aac,
            format: AudioFormat::STEREO_48K,
            bitrate: 128_000,
        }),
        fast_start,
    };
    let provider = FfmpegProvider::new();
    let mut writer = provider
        .create_writer(path, &spec, &EncodePreferences::default())
        .unwrap();
    for i in 0..FRAMES {
        // Another picture each time, so that they take about as much space each.
        let pixels: Vec<u16> = (0..64 * 64 * 4u32)
            .map(|n| (n.wrapping_mul(2_654_435_761) >> 17) as u16 ^ (i * 997) as u16)
            .collect();
        let picture = Rgba16Picture {
            width: 64,
            height: 64,
            pixels: &pixels,
        };
        writer.write_video(RATE.time_of_frame(i), picture).unwrap();
        writer.write_audio(&[0.1; 4000]).unwrap();
    }
    writer.finish().unwrap();
}

/// The pictures of `path` up to where reading fails.
fn pictures(path: &Path) -> i64 {
    let prefs = DecodePreferences {
        hardware: HardwarePreference::Avoid,
        keep_on_gpu: false,
        damage: DamagePolicy::Report,
        ..DecodePreferences::default()
    };
    let mut session = FfmpegProvider::new().open_video(path, 0, &prefs).unwrap();
    std::iter::from_fn(|| session.next_frame().ok().flatten()).count() as i64
}

#[test]
fn a_half_copied_movie_says_where_it_ends() {
    let dir = TempDir::new("mov");
    let whole = dir.0.join("whole.mov");
    write_mov(&whole, true);
    let provider = FfmpegProvider::new();
    let desc = provider.probe(&whole).unwrap();
    assert_eq!(desc.cut_off(), None);
    assert_eq!(pictures(&whole), FRAMES);
    let bytes = std::fs::read(&whole).unwrap();
    for part in [0.4, 0.7, 0.95] {
        let half = dir.0.join("half.mov");
        std::fs::write(&half, &bytes[..(bytes.len() as f64 * part) as usize]).unwrap();
        let found = provider.probe(&half).unwrap();
        // The file says as much as before.
        assert_eq!(found.duration, desc.duration);
        assert_eq!(found.streams[0].frame_count, Some(FRAMES as u64));
        let there = pictures(&half);
        assert!((1..FRAMES).contains(&there), "{there} pictures of {part}");
        assert_eq!(
            found.streams[0].cut_off,
            Some(RATE.time_of_frame(there)),
            "the first picture that is not there"
        );
        let (picture, sound) = (found.streams[0].cut_off, found.streams[1].cut_off);
        assert_eq!(found.cut_off(), picture.min(sound));
        let away = sound.unwrap() - picture.unwrap();
        assert!(away < Time::from_secs_int(1) && -away < Time::from_secs_int(1));
    }
}

/// The boxes at the top of a movie: their names, and where each one is.
fn boxes(file: &[u8]) -> Vec<([u8; 4], Range<usize>)> {
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(head) = file.get(at..at + 8) {
        let size = u32::from_be_bytes(head[..4].try_into().unwrap()) as usize;
        let end = match size {
            0 => file.len(),
            1 => at + u64::from_be_bytes(file[at + 8..at + 16].try_into().unwrap()) as usize,
            size => at + size,
        };
        out.push((head[4..].try_into().unwrap(), at..end));
        at = end;
    }
    out
}

fn place(file: &[u8], name: &[u8; 4]) -> Range<usize> {
    let found = boxes(file).into_iter().find(|(n, _)| n == name);
    let name = String::from_utf8_lossy(name);
    found.unwrap_or_else(|| panic!("no {name}")).1
}

fn a_box(name: &[u8; 4], content: &[u8]) -> Vec<u8> {
    let size = (content.len() as u32 + 8).to_be_bytes();
    [&size, name.as_slice(), content].concat()
}

/// `from` written again by FFmpeg's MOV muxer with `options` and a start timecode.
fn rewrap(from: &Path, to: &Path, options: &[(&str, &str)]) {
    use ffmpeg_next::{Dictionary, codec, encoder, format};
    ffmpeg_next::init().unwrap();
    let mut input = format::input(from).unwrap();
    let mut output = format::output_as(to, "mov").unwrap();
    let bases: Vec<_> = input.streams().map(|s| s.time_base()).collect();
    for stream in input.streams() {
        let mut new = output.add_stream(encoder::find(codec::Id::None)).unwrap();
        new.set_parameters(stream.parameters());
        new.set_time_base(stream.time_base());
        new.set_avg_frame_rate(stream.avg_frame_rate());
    }
    let mut tags = Dictionary::new();
    tags.set("timecode", "10:00:00:00");
    output.set_metadata(tags);
    {
        let options = options.iter().copied().collect();
        let left = output.write_header_with(options).unwrap();
        assert_eq!(left.iter().count(), 0, "options nobody took");
    }
    for (stream, mut packet) in input.packets() {
        let i = stream.index();
        packet.rescale_ts(bases[i], output.stream(i).unwrap().time_base());
        packet.set_position(-1);
        packet.write_interleaved(&mut output).unwrap();
    }
    output.write_trailer().unwrap();
}

/// Replaces every `from` in `file`.
fn replace(file: &mut [u8], from: &[u8; 4], to: &[u8; 4]) -> usize {
    let places: Vec<usize> = (0..file.len() - 4)
        .filter(|i| &file[*i..i + 4] == from)
        .collect();
    for at in &places {
        file[*at..at + 4].copy_from_slice(to);
    }
    places.len()
}

#[test]
fn whole_movies_are_not_cut_off_however_they_are_built() {
    let dir = TempDir::new("whole");
    let path = |name: &str| dir.0.join(format!("{name}.mov"));
    write_mov(&path("index first"), true);
    write_mov(&path("index last"), false);
    let first = std::fs::read(path("index first")).unwrap();
    let last = std::fs::read(path("index last")).unwrap();
    let names = |file: &[u8]| boxes(file).iter().map(|(n, _)| *n).collect::<Vec<_>>();
    assert_eq!(names(&first), [*b"ftyp", *b"moov", *b"wide", *b"mdat"]);
    assert_eq!(names(&last), [*b"ftyp", *b"wide", *b"mdat", *b"moov"]);

    let mut files: Vec<(&str, Vec<u8>)> = Vec::new();
    // As a recording is that is written to the end of the file.
    let media = place(&first, b"mdat");
    let mut open = first.clone();
    open[media.start..media.start + 4].fill(0);
    files.push(("media to the end", open));
    // The size of the media in 64 bits, for which the box before it leaves room.
    for (name, file) in [("large size", &first), ("large size, index last", &last)] {
        let media = place(file, b"mdat");
        let mut large = file.clone();
        let size = (media.len() as u64 + 8).to_be_bytes();
        let head = [&[0, 0, 0, 1], b"mdat".as_slice(), &size].concat();
        large[media.start - 8..media.start + 8].copy_from_slice(&head);
        files.push((name, large));
    }
    // Unused space between the media and the index, and empty boxes.
    let index = place(&last, b"moov");
    let space = [a_box(b"free", &[0; 5000]), a_box(b"wide", &[])].concat();
    let mut spaced = last.clone();
    spaced.splice(index.start..index.start, space.iter().copied());
    files.push(("space before the index", spaced));
    for (name, file) in [("tags last", &first), ("tags last, index last", &last)] {
        let tags = [
            a_box(b"uuid", &[7; 300]),
            a_box(b"free", &[]),
            space.clone(),
        ]
        .concat();
        files.push((name, [file.as_slice(), &tags].concat()));
    }
    // More in the media than the index knows of, and after it what isn't even a box.
    let mut more = first.clone();
    let size = (media.len() as u32 + 999).to_be_bytes();
    more[media.start..media.start + 4].copy_from_slice(&size);
    more.extend([0xa5; 999]);
    files.push(("unused media", more));
    files.push(("junk last", [first.as_slice(), &[0xa5; 777]].concat()));
    for (name, file) in &files {
        std::fs::write(path(name), file).unwrap();
    }

    // A timecode track beside picture and sound, edit lists, and movies in fragments.
    let wrapped = [
        ("timecode", vec![("movflags", "+faststart")]),
        ("no edit list", vec![("use_editlist", "0")]),
        ("fragments", vec![("movflags", "+frag_keyframe+empty_moov")]),
        (
            "fragments of their own",
            vec![("movflags", "+frag_every_frame+empty_moov+default_base_moof")],
        ),
        (
            "fragments with an index",
            vec![(
                "movflags",
                "+frag_keyframe+empty_moov+default_base_moof+global_sidx",
            )],
        ),
        (
            "fragments, index last",
            vec![("movflags", "+frag_keyframe")],
        ),
    ];
    for (name, options) in &wrapped {
        rewrap(&path("index first"), &path(name), options);
    }
    // What phones add: a track of metadata, here where the file no longer has anything.
    let mut phone = std::fs::read(path("timecode")).unwrap();
    assert!(replace(&mut phone, b"tmcd", b"mebx") >= 2);
    std::fs::write(path("metadata track"), &phone).unwrap();
    // Its track is the last one.
    let chunk = phone.windows(4).rposition(|w| w == b"stco").unwrap();
    phone[chunk + 12..chunk + 16].copy_from_slice(&0x7fff_0000u32.to_be_bytes());
    std::fs::write(path("metadata gone"), &phone).unwrap();

    let provider = FfmpegProvider::new();
    let all = [
        "index first",
        "index last",
        "metadata track",
        "metadata gone",
    ];
    let all = all
        .into_iter()
        .chain(files.iter().map(|(name, _)| *name))
        .chain(wrapped.iter().map(|(name, _)| *name));
    for name in all {
        let file = path(name);
        let desc = provider
            .probe(&file)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(desc.cut_off(), None, "{name}");
        assert_eq!(pictures(&file), FRAMES, "{name}: all of it is there");
    }
}

/// How the sound of a WAV file is said to be: with these chunks before and after it.
struct Wav {
    head: &'static [u8; 4],
    before: Vec<u8>,
    /// Bytes of sound, as the header says.
    claimed: u32,
    sound: Vec<u8>,
    after: Vec<u8>,
}

fn a_chunk(name: &[u8; 4], content: &[u8]) -> Vec<u8> {
    let size = (content.len() as u32).to_le_bytes();
    let pad = vec![0; content.len() % 2];
    [name.as_slice(), &size, content, &pad].concat()
}

impl Wav {
    /// `seconds` of 16-bit stereo at 8 kHz.
    fn new(seconds: usize) -> Wav {
        Wav {
            head: b"RIFF",
            before: Vec::new(),
            claimed: seconds as u32 * 32_000,
            sound: vec![7; seconds * 32_000],
            after: Vec::new(),
        }
    }

    fn bytes(&self) -> Vec<u8> {
        let mut format = b"\x01\0\x02\0".to_vec();
        format.extend(8_000u32.to_le_bytes());
        format.extend(32_000u32.to_le_bytes());
        format.extend(b"\x04\0\x10\0");
        let mut out = [self.head.as_slice(), &[0; 4], b"WAVE", &self.before].concat();
        out.extend(a_chunk(b"fmt ", &format));
        out.extend(b"data");
        out.extend(self.claimed.to_le_bytes());
        out.extend(&self.sound);
        out.extend(&self.after);
        let size = match self.head {
            b"RIFF" => out.len() as u32 - 8,
            _ => u32::MAX,
        };
        out[4..8].copy_from_slice(&size.to_le_bytes());
        out
    }
}

/// An MXF file with the pictures of the movie `video` and sound whose samples say where they
/// are: the left ones count up to 2^15, the right ones how often they did.
fn write_mxf(path: &Path, video: &Path, sound: &Path) {
    use ffmpeg_next::{codec, encoder, format};
    let samples = (0..FRAMES * 2000).flat_map(|n| [(n & 0x7fff) as i16, (n >> 15) as i16]);
    let samples: Vec<u8> = samples.flat_map(i16::to_le_bytes).collect();
    let mut wav = Wav {
        claimed: samples.len() as u32,
        sound: samples,
        ..Wav::new(0)
    }
    .bytes();
    wav[24..28].copy_from_slice(&48_000u32.to_le_bytes());
    wav[28..32].copy_from_slice(&192_000u32.to_le_bytes());
    std::fs::write(sound, wav).unwrap();

    let mut inputs = [video, sound].map(|p| format::input(p).unwrap());
    let mut output = format::output_as(path, "mxf").unwrap();
    for input in &inputs {
        let stream = input.stream(0).unwrap();
        let mut new = output.add_stream(encoder::find(codec::Id::None)).unwrap();
        new.set_parameters(stream.parameters());
        // SAFETY: the parameters just copied; MXF has its own tags.
        unsafe { (*new.parameters().as_mut_ptr()).codec_tag = 0 };
        new.set_time_base(stream.time_base());
        new.set_avg_frame_rate(stream.avg_frame_rate());
        new.set_rate(stream.avg_frame_rate());
    }
    output.write_header().unwrap();
    for (i, input) in inputs.iter_mut().enumerate() {
        let base = input.stream(0).unwrap().time_base();
        for (_, mut packet) in input.packets().filter(|(s, _)| s.index() == 0) {
            packet.rescale_ts(base, output.stream(i).unwrap().time_base());
            packet.set_stream(i);
            packet.set_position(-1);
            packet.write_interleaved(&mut output).unwrap();
        }
    }
    output.write_trailer().unwrap();
}

/// The index of an MXF file comes last. FFmpeg goes to about the right place in a file without
/// it, and says that it is the one asked for.
#[test]
fn half_copied_mxf_files_show_and_play_what_was_asked_for() {
    let dir = TempDir::new("mxf");
    let [movie, sound, whole, half] =
        ["a.mov", "a.wav", "whole.mxf", "half.mxf"].map(|name| dir.0.join(name));
    write_mov(&movie, true);
    write_mxf(&whole, &movie, &sound);
    let bytes = std::fs::read(&whole).unwrap();
    std::fs::write(&half, &bytes[..bytes.len() * 5 / 8]).unwrap();
    let provider = FfmpegProvider::new();
    let found = provider.stream_times(&half, 0).unwrap();
    assert!(found.cut_off && found.last > RATE.time_of_frame(FRAMES / 2));
    let prefs = DecodePreferences {
        hardware: HardwarePreference::Avoid,
        keep_on_gpu: false,
        damage: DamagePolicy::Report,
        ..DecodePreferences::default()
    };
    for path in [&whole, &half] {
        let open = || provider.open_video(path, 0, &prefs).unwrap();
        let there = pictures(path);
        let mut in_order = open();
        let reference: Vec<_> = (0..there)
            .map(|_| in_order.next_frame().unwrap().unwrap())
            .collect();
        let pixels = |f: &fc_media::VideoFrame| match &f.data {
            fc_media::FrameData::Cpu(f) => f.plane(0).to_vec(),
            _ => panic!("decoded on the GPU"),
        };
        let mut video = open();
        let mut audio = provider
            .open_audio_with(path, 1, AudioFormat::STEREO_48K, DamagePolicy::Report)
            .unwrap();
        for i in [27, 7, 28, 0, 12] {
            let time = RATE.time_of_frame(i);
            video.seek(time).unwrap();
            let picture = video.next_frame().unwrap().unwrap();
            let expected = &reference[i as usize];
            assert_eq!((picture.pts, expected.pts), (time, time));
            assert!(pixels(&picture) == pixels(expected), "picture {i}");
            audio.seek(time).unwrap();
            let block = audio.next_block().unwrap().unwrap();
            assert_eq!(block.start, time);
            let says = |n: usize| (block.samples[n] * 32768.0) as i64;
            assert_eq!(says(0) + (says(1) << 15), i * 2000, "sound at picture {i}");
        }
    }
}

/// The sizes of an RF64 file with `sound` bytes of 16-bit stereo.
fn large_sizes(sound: u64) -> Vec<u8> {
    let sizes = [sound + 72, sound, sound / 4].map(u64::to_le_bytes);
    a_chunk(b"ds64", &[sizes.as_flattened(), &[0; 4]].concat())
}

#[test]
fn whole_sound_is_not_cut_off_whatever_is_around_it() {
    let dir = TempDir::new("whole-wav");
    let path = dir.0.join("song.wav");
    let provider = FfmpegProvider::new();
    let cut_off = |bytes: &[u8]| {
        std::fs::write(&path, bytes).unwrap();
        let desc = provider.probe(&path).unwrap();
        assert_eq!(desc.streams.len(), 1);
        desc.cut_off()
    };
    let five = || Wav::new(5);
    let notes = a_chunk(
        b"LIST",
        &[b"INFOIART\x05\0\0\0Mira\0\0".as_slice(), &[0; 5000]].concat(),
    );
    let name = a_chunk(b"bext", &[0; 603]);
    let mut odd = Wav {
        before: [a_chunk(b"junk", &[1, 2, 3]), name.clone()].concat(),
        after: notes.clone(),
        ..five()
    };
    assert_eq!(
        cut_off(&odd.bytes()),
        None,
        "chunks of odd sizes, notes last"
    );
    // An odd number of bytes of sound, with and without the one that should fill it up.
    (odd.claimed, odd.sound) = (159_999, vec![7; 159_999]);
    odd.after.insert(0, 0);
    assert_eq!(cut_off(&odd.bytes()), None);
    odd.after.clear();
    assert_eq!(cut_off(&odd.bytes()), None);
    // The sound is all there, only the notes behind it are not.
    let noted = Wav {
        after: notes,
        ..five()
    };
    let bytes = noted.bytes();
    assert_eq!(cut_off(&bytes[..bytes.len() - 4000]), None);
    // A program that took them out and left the size of the file as it was.
    let mut stripped = five().bytes();
    stripped[4..8].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
    assert_eq!(cut_off(&stripped), None);
    // More than fits into 32 bits, as far as the header goes.
    for head in [b"RF64", b"BW64"] {
        let large = Wav {
            head,
            before: large_sizes(160_000),
            claimed: u32::MAX,
            ..five()
        };
        assert_eq!(cut_off(&large.bytes()), None);
    }
}

#[test]
fn a_half_copied_wav_ends_where_its_sound_does() {
    let dir = TempDir::new("half-wav");
    let path = dir.0.join("song.wav");
    let provider = FfmpegProvider::new();
    let sound = 160_000u64;
    let count = a_chunk(b"fact", &(sound as u32 / 4).to_le_bytes());
    let large = |head| Wav {
        head,
        before: large_sizes(sound),
        claimed: u32::MAX,
        ..Wav::new(5)
    };
    let files = [
        ("plain", Wav::new(5)),
        // These say how long they are in another place too, which FFmpeg then believes.
        (
            "counted",
            Wav {
                before: count,
                ..Wav::new(5)
            },
        ),
        ("RF64", large(b"RF64")),
        ("BW64", large(b"BW64")),
    ];
    for (name, file) in files {
        let bytes = file.bytes();
        let header = bytes.len() - file.sound.len();
        // Two and a half seconds and three bytes: half a sample.
        std::fs::write(&path, &bytes[..header + 80_003]).unwrap();
        let desc = provider.probe(&path).unwrap();
        let half = Time::from_seconds(Rational::new(5, 2));
        assert_eq!(desc.cut_off(), Some(half), "{name}");
    }
}

/// A WAV file of 8 kHz mono that says it holds `data` bytes of sound and holds `there` seconds.
fn wav(data: u32, there: u32) -> Vec<u8> {
    let mut out = b"RIFF".to_vec();
    out.extend(data.saturating_add(36).to_le_bytes());
    out.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    out.extend(8_000u32.to_le_bytes());
    out.extend(16_000u32.to_le_bytes());
    out.extend(b"\x02\0\x10\0data");
    out.extend(data.to_le_bytes());
    out.extend(std::iter::repeat_n(7, there as usize * 16_000));
    out
}

#[test]
fn a_half_copied_wav_says_where_it_ends() {
    let dir = TempDir::new("wav");
    let path = dir.0.join("song.wav");
    let provider = FfmpegProvider::new();
    let cut_off = |data, there| {
        std::fs::write(&path, wav(data, there)).unwrap();
        let desc = provider.probe(&path).unwrap();
        assert_eq!(desc.streams.len(), 1);
        desc.cut_off()
    };
    assert_eq!(cut_off(5 * 16_000, 5), None);
    assert_eq!(cut_off(5 * 16_000, 2), Some(Time::from_secs_int(2)));
    // What programs write that send sound through a pipe and don't know how much will come.
    for unknown in [0, 0x7fff_f000, 0x7fff_ffff, 0x8000_0000, u32::MAX] {
        assert_eq!(cut_off(unknown, 2), None, "{unknown:#x}");
    }
}
