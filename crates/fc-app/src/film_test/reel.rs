//! Footage for whole films: small files as phones, cameras and musicians make them, whose
//! every picture says which file and picture it is and whose sound clicks while a flash shows.
//!
//! A picture's upper half is three rows of eight blocks, white for 1: a white and a black one,
//! six bits of file number, sixteen of picture number. Below is a band in the file's color and
//! a dark strip, which flashes white for the first tenth of every second. The sound is a tone
//! of the file's own, with a click for exactly as long as the flash shows.

use std::io::Write;
use std::path::{Path, PathBuf};

use fc_core::{FrameRate, Rational, Time};
use fc_export::REC709_LIMITED;
use fc_ffmpeg::FfmpegProvider;
use fc_media::{
    AudioCodec, AudioEncoding, ChromaSubsampling, Container, EncodePreferences, MediaProvider,
    ProResProfile, RateControl, Rgba16Picture, VideoCodec, VideoEncoding, WriterSpec,
};

use super::synthetic::{CLICK, CLICK_HZ, Rgb, SOUND, sample_at};

pub const COLUMNS: usize = 8;
/// Rows of the code, over the upper half.
pub const ROWS: usize = 3;
pub const BITS: usize = COLUMNS * ROWS;
/// Where the file's color starts and ends, from the top.
pub const BAND: (f64, f64) = (0.5, 0.8);
pub const TONE: f64 = 0.1;
const PRORES: VideoCodec = VideoCodec::ProRes(ProResProfile::Standard);

/// How the pictures of a file follow each other.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Pace {
    Steady(FrameRate),
    /// A phone in changing light: pictures stay for one to four 60ths of a second.
    Uneven,
}

/// A file to write, and a model of what it shows and plays.
#[derive(Debug, Clone)]
pub struct Shot {
    pub name: &'static str,
    /// 0 to 63, in the code.
    pub id: usize,
    /// Upright size, in whole blocks of 8 pixels: small HEVC encoders take nothing else.
    pub size: (usize, usize),
    /// Stored on its side, with a tag to turn it a quarter clockwise.
    pub turned: bool,
    pub codec: VideoCodec,
    pub color: Rgb,
    /// 0 writes no sound.
    pub tone_hz: f64,
    /// Flashes, with a click each, or not at all.
    pub flash: bool,
    /// Has its index in front, as files sent from a phone do, instead of at the end, where
    /// cameras write it.
    pub index_first: bool,
    timescale: FrameRate,
    /// When each picture starts, in frames of `timescale`, and the last one's end.
    ticks: Vec<i64>,
}

impl Shot {
    pub fn new(name: &'static str, id: usize, codec: VideoCodec, pace: Pace, seconds: i64) -> Shot {
        let (timescale, ticks) = match pace {
            Pace::Steady(rate) => {
                let frames = (rate.as_rational() * Rational::from_int(seconds)).floor();
                (rate, (0..=frames).collect())
            }
            Pace::Uneven => {
                let holds = [2, 2, 1, 2, 3, 2, 1, 1, 2, 4, 2];
                let mut at = 0;
                let starts = holds.iter().cycle().map(|hold| {
                    at += hold;
                    at - hold
                });
                let ticks = starts.take_while(|t| *t <= 60 * seconds).collect();
                (FrameRate::FPS_60, ticks)
            }
        };
        Shot {
            name,
            id,
            size: (256, 144),
            turned: false,
            codec,
            // Different enough to tell any two files apart by eye.
            color: [
                0.25 + 0.5 * ((id * 37 % 10) as f64 / 10.0),
                0.25 + 0.5 * ((id * 53 % 10) as f64 / 10.0),
                0.25 + 0.5 * ((id * 71 % 10) as f64 / 10.0),
            ],
            tone_hz: 400.0 + 100.0 * id as f64,
            flash: true,
            index_first: false,
            timescale,
            ticks,
        }
    }

    pub fn pictures(&self) -> i64 {
        self.ticks.len() as i64 - 1
    }

    /// The time picture `n` starts showing; the end of the file for the one after the last.
    pub fn start(&self, n: i64) -> Time {
        self.timescale.time_of_frame(self.ticks[n as usize])
    }

    pub fn end(&self) -> Time {
        self.start(self.pictures())
    }

    /// The picture showing at `t`: the last one that started by then.
    pub fn picture_at(&self, t: Time) -> i64 {
        let ticks = (t.seconds() * self.timescale.as_rational()).floor();
        let after = self.ticks.partition_point(|s| *s <= ticks) as i64;
        (after - 1).clamp(0, self.pictures() - 1)
    }

    /// Whether picture `n` flashes: it starts in the first tenth of a second of a second.
    pub fn flashes(&self, n: i64) -> bool {
        let t = self.start(n).seconds();
        self.flash && t - Rational::from_int(t.floor()) < Rational::new(1, 10)
    }

    /// The times the flash comes on and goes off again.
    pub fn flash_times(&self) -> Vec<(Time, Time)> {
        let mut out: Vec<(Time, Time)> = Vec::new();
        for n in (0..self.pictures()).filter(|n| self.flashes(*n)) {
            let (on, off) = (self.start(n), self.start(n + 1));
            match out.last_mut() {
                Some(last) if last.1 == on => last.1 = off,
                _ => out.push((on, off)),
            }
        }
        out
    }

    pub fn bit(&self, n: i64, block: usize) -> bool {
        let code = 1 << 23 | (self.id << 16) | n as usize;
        code >> (BITS - 1 - block) & 1 == 1
    }

    /// Picture `n` at (`u`, `v`) in 0..1 of the upright picture.
    pub fn at(&self, n: i64, u: f64, v: f64) -> Rgb {
        if v < BAND.0 {
            let row = (v / BAND.0 * ROWS as f64) as usize;
            let on = self.bit(n, row * COLUMNS + (u * COLUMNS as f64) as usize);
            [f64::from(u8::from(on)); 3]
        } else if v < BAND.1 {
            self.color
        } else {
            [if self.flashes(n) { 1.0 } else { 0.1 }; 3]
        }
    }

    pub fn write(&self, path: &Path) {
        self.write_as(path, 1, |_| {});
    }

    /// A camera proxy: `1/shrink` of the size, with sound, and green where the original has
    /// its color, so that a film made from it by mistake shows.
    pub fn write_proxy(&self, path: &Path, shrink: usize) {
        self.write_as(path, shrink, |s| s.color = [0.1, 0.9, 0.1]);
    }

    fn write_as(&self, path: &Path, shrink: usize, change: impl Fn(&mut Shot)) {
        let mut shot = self.clone();
        change(&mut shot);
        let (w, h) = (shot.size.0 / shrink, shot.size.1 / shrink);
        let (sw, sh) = if shot.turned { (h, w) } else { (w, h) };
        let prefs = EncodePreferences {
            max_threads: 2,
            ..EncodePreferences::default()
        };
        let provider = FfmpegProvider::new();
        // Machines without an encoder for a format get the footage in the next best one.
        let codecs = [shot.codec, VideoCodec::H264, PRORES];
        let works = |c: &VideoCodec| {
            let video = shot.spec(*c, sw as u32, sh as u32).video;
            provider.probe_encoder(&video, &prefs).chosen().is_some()
        };
        let codec = codecs.into_iter().find(works).expect("ProRes always works");
        if codec != shot.codec {
            eprintln!("{}: {codec:?}, for want of {:?}", shot.name, shot.codec);
        }
        let mut writer = provider
            .create_writer(path, &shot.spec(codec, sw as u32, sh as u32), &prefs)
            .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let mut upright = vec![[u16::MAX; 4]; w * h];
        let mut pixels = vec![u16::MAX; sw * sh * 4];
        for n in 0..shot.pictures() {
            // Rows of the same part are the same.
            let part = |y: usize| {
                let v = (y as f64 + 0.5) / h as f64;
                let row = (v / BAND.0 * ROWS as f64) as usize;
                if v < BAND.0 {
                    row
                } else {
                    ROWS + usize::from(v >= BAND.1)
                }
            };
            for y in 0..h {
                if y > 0 && part(y) == part(y - 1) {
                    upright.copy_within((y - 1) * w..y * w, y * w);
                    continue;
                }
                for x in 0..w {
                    let (u, v) = ((x as f64 + 0.5) / w as f64, (y as f64 + 0.5) / h as f64);
                    let rgb = shot.at(n, u, v).map(|c| (c * 65535.0).round() as u16);
                    upright[y * w + x][..3].copy_from_slice(&rgb);
                }
            }
            if shot.turned {
                // Turning the stored picture clockwise shows it upright.
                for (i, pixel) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let (x, y) = (i % sw, i / sw);
                    pixel.copy_from_slice(&upright[x * w + sh - 1 - y]);
                }
            } else {
                pixels.copy_from_slice(upright.as_flattened());
            }
            let picture = Rgba16Picture {
                width: sw as u32,
                height: sh as u32,
                pixels: &pixels,
            };
            writer.write_video(shot.start(n), picture).unwrap();
            if shot.tone_hz > 0.0 {
                writer.write_audio(&shot.sound(n)).unwrap();
            }
        }
        writer.finish().unwrap();
        if shot.turned {
            turn_clockwise(path);
        }
    }

    /// The samples of picture `n`: the tone, and the click while the flash shows.
    fn sound(&self, n: i64) -> Vec<f32> {
        let click = if self.flashes(n) { CLICK } else { 0.0 };
        let mut out = Vec::new();
        for s in sample_at(self.start(n))..sample_at(self.start(n + 1)) {
            let t = s as f64 / f64::from(SOUND.sample_rate);
            let wave = |hz: f64| (t * hz * std::f64::consts::TAU).sin();
            let v = TONE * wave(self.tone_hz) + click * wave(CLICK_HZ);
            out.extend([v as f32; 2]);
        }
        out
    }

    fn spec(&self, codec: VideoCodec, width: u32, height: u32) -> WriterSpec {
        let prores = codec == PRORES;
        WriterSpec {
            container: Container::Mov,
            video: VideoEncoding {
                codec,
                width,
                height,
                frame_rate: self.timescale,
                bit_depth: if prores { 10 } else { 8 },
                chroma: if prores {
                    ChromaSubsampling::Cs422
                } else {
                    ChromaSubsampling::Cs420
                },
                color: REC709_LIMITED,
                rate: if prores {
                    RateControl::CodecDefined
                } else {
                    RateControl::Vbr {
                        average_bps: 1_500_000,
                        peak_bps: 3_000_000,
                    }
                },
                // As phones do: a seek into a clip decodes up to a second of it.
                keyframe_interval: if prores { 1 } else { 30 },
            },
            audio: (self.tone_hz > 0.0).then_some(AudioEncoding {
                codec: AudioCodec::Aac,
                format: SOUND,
                bitrate: 192_000,
            }),
            fast_start: self.index_first,
        }
    }
}

/// Tags the picture of a MOV as stored on its side: its track's matrix turns it a quarter
/// clockwise, as phones held upright write it. Our writer has no such option.
fn turn_clockwise(path: &Path) {
    let mut file = std::fs::read(path).unwrap();
    let at = file.windows(4).position(|w| w == b"tkhd").unwrap() + 4;
    assert_eq!(file[at], 0, "a version 0 track header");
    let height = u32::from_be_bytes(file[at + 80..at + 84].try_into().unwrap());
    let one = 1u32 << 16;
    let matrix = [0, one, 0, one.wrapping_neg(), 0, 0, height, 0, 1 << 30];
    for (i, v) in matrix.into_iter().enumerate() {
        file[at + 40 + i * 4..][..4].copy_from_slice(&v.to_be_bytes());
    }
    std::fs::write(path, file).unwrap();
}

/// Writes a song as phones and shops store them: AAC in a file without a picture.
pub fn aac_music(path: &Path, seconds: i64, tone_hz: f64) {
    let pace = Pace::Steady(FrameRate::FPS_24);
    let song = Shot {
        size: (64, 64),
        tone_hz,
        flash: false,
        ..Shot::new("song", 0, VideoCodec::H264, pace, seconds)
    };
    song.write(path);
    // Our writer always has a picture: its track becomes unused space.
    let mut file = std::fs::read(path).unwrap();
    let at = file.windows(4).position(|w| w == b"trak").unwrap();
    file[at..at + 4].copy_from_slice(b"free");
    std::fs::write(path, file).unwrap();
}

/// The first `part` of the file at `from`, as a copy that was interrupted leaves it.
pub fn half_copied(from: &Path, to: &Path, part: f64) {
    let whole = std::fs::read(from).unwrap();
    let len = (whole.len() as f64 * part) as usize;
    std::fs::File::create(to)
        .and_then(|mut f| f.write_all(&whole[..len]))
        .unwrap();
}

/// The files of a shoot, in the order they were recorded.
pub fn shots(seconds: i64) -> Vec<Shot> {
    use Pace::{Steady, Uneven};
    let ntsc = |fps: i64| Steady(FrameRate::new(fps * 1000, 1001));
    let (h264, hevc) = (VideoCodec::H264, VideoCodec::Hevc);
    vec![
        Shot::new("IMG_0001.MOV", 1, h264, ntsc(24), seconds),
        Shot::new("IMG_0002.MOV", 2, h264, ntsc(30), seconds),
        // Upright.
        Shot {
            size: (144, 256),
            turned: true,
            ..Shot::new("IMG_0003 portrait.MOV", 3, hevc, ntsc(30), seconds)
        },
        Shot::new("IMG_0004 slow.MOV", 4, hevc, ntsc(60), seconds),
        Shot::new("IMG_0005 dusk.MOV", 5, h264, Uneven, seconds),
        // No microphone.
        Shot {
            tone_hz: 0.0,
            ..Shot::new("DJI_0006.MOV", 6, h264, Steady(FrameRate::FPS_25), seconds)
        },
        Shot {
            size: (192, 144),
            ..Shot::new(
                "A001_C007.mov",
                7,
                PRORES,
                Steady(FrameRate::FPS_24),
                seconds,
            )
        },
        Shot::new(
            "Ñandú 🦤 8.mov",
            8,
            h264,
            Steady(FrameRate::FPS_30),
            seconds,
        ),
    ]
}

/// Writes `shots` into `dir`, proxies of the first two into its `Proxy` folder.
pub fn write_all(shots: &[Shot], dir: &Path) -> Vec<PathBuf> {
    let proxies = dir.join("Proxy");
    std::fs::create_dir_all(&proxies).unwrap();
    std::thread::scope(|s| {
        for (i, shot) in shots.iter().enumerate() {
            let proxies = &proxies;
            s.spawn(move || {
                shot.write(&dir.join(shot.name));
                if i < 2 {
                    shot.write_proxy(&proxies.join(shot.name), 2);
                }
            });
        }
    });
    shots.iter().map(|s| dir.join(s.name)).collect()
}
