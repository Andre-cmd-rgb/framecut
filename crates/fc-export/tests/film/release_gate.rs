//! The release gate's export half, automated: one film with everything an edit can hold,
//! exported from originals, decoded independently and compared, frame by frame and sound by
//! sound, with a model of the film written out by hand below. Then exported again.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use fc_color::ProfileRegistry;
use fc_core::{ClipId, FrameRate, MediaId, Rational, Time, TrackId};
use fc_export::{
    CancelToken, CpuFrameRenderer, ExportEvent, ExportJob, ExportReport, FrameRenderer, Preset,
    REC709_LIMITED, is_partial_of,
};
use fc_media::{FrameData, VideoFrame};
use fc_playback::grade::{GradeParams, LutCache};
use fc_playback::{ProbeResolver, SourceResolver};
use fc_render::{PlaneSetup, ShaderParams, cpu, place, source_params};
use fc_timeline::{
    Edge, Edit, Gain, Generator, NewClip, Opacity, Operation, Placement, Project, Sequence,
    TrackKind, TransitionKind, TransitionSpec,
};
use fc_titles::{PixelFormat, Pixels, Template, TitleSpec};

use crate::synthetic::*;

const RATE: FrameRate = FrameRate::FPS_24;
pub const SIZE: (usize, usize) = (480, 270);
/// Tiles of 30x30 pixels, which the sources' blocks, halves and flashes line up with.
const TILE: usize = 30;
const TILES: (usize, usize) = (SIZE.0 / TILE, SIZE.1 / TILE);
const FRAMES: i64 = 240;
const SOLID: Rgb = [0.1, 0.25, 0.5];
/// Largest difference of a tile's mean from the model: the encoder's loss and 10-bit rounding.
const TOLERANCE: f64 = 0.007;

/// Color mixes a LUT reproduces exactly between its points: linear, and gray stays gray, so the
/// code blocks stay black and white.
const WARM: [Rgb; 3] = [[0.8, 0.2, 0.0], [0.1, 0.8, 0.1], [0.1, 0.2, 0.7]];
const SWAP: [Rgb; 3] = [[0.2, 0.0, 0.8], [0.0, 1.0, 0.0], [0.6, 0.0, 0.4]];

fn mixed(m: &[Rgb; 3], c: Rgb) -> Rgb {
    [0, 1, 2].map(|i| m[i][0] * c[0] + m[i][1] * c[1] + m[i][2] * c[2])
}

fn lerp(a: Rgb, b: Rgb, t: f64) -> Rgb {
    [0, 1, 2].map(|i| a[i] + (b[i] - a[i]) * t)
}

fn write_lut(path: &Path, m: &[Rgb; 3]) {
    let mut text = String::from("LUT_3D_SIZE 5\n");
    for b in 0..5 {
        for g in 0..5 {
            for r in 0..5 {
                let [r, g, b] = mixed(m, [r, g, b].map(|v| f64::from(v) / 4.0));
                text += &format!("{r:.6} {g:.6} {b:.6}\n");
            }
        }
    }
    std::fs::write(path, text).unwrap();
}

fn f(n: i64) -> Time {
    RATE.time_of_frame(n)
}

/// The film: its sources, the timeline built from them, and what each frame shows.
struct Film {
    a: Source,
    b: Source,
    c: Source,
    d: Source,
    files: Vec<PathBuf>,
    seq: Arc<Sequence>,
    resolver: Arc<dyn SourceResolver>,
    title: TitleSpec,
    title_image: fc_titles::TitleImage,
    /// B's grade.
    exposed: ShaderParams,
}

/// The parameters `grade` gives pictures of `media` without a LUT.
fn grade_of(resolver: &dyn SourceResolver, media: MediaId, grade: &GradeParams) -> ShaderParams {
    let source = resolver.original(media).unwrap();
    let description = providers().probe(&source.path).unwrap();
    let setup = PlaneSetup::for_layout(&description.video().unwrap().1.pixel).unwrap();
    let whole = fc_media::Rect {
        x: 0,
        y: 0,
        width: 16,
        height: 16,
    };
    let uv = place(whole, (16, 16), 0, (1, 1), (16, 16)).uv;
    let settings = LutCache::default().settings(grade);
    source_params(&setup, &source.color, &settings, uv, (16, 16)).unwrap()
}

fn sources() -> [Source; 4] {
    let ntsc = FrameRate::new(24000, 1001);
    [
        Source {
            flash: 20,
            ..Source::new("a.mov", 0, RATE, 96)
        },
        // 4:3, so it is pillarboxed, at 23.976.
        Source {
            size: (240, 180),
            flat: [0.3, 0.5, 0.35],
            gradient: [[0.5, 0.3, 0.2], [0.3, 0.4, 0.6]],
            flash: 30,
            tone_hz: 800.0,
            ..Source::new("b.mov", 1, ntsc, 60)
        },
        Source {
            flat: [0.25, 0.35, 0.65],
            gradient: [[0.7, 0.5, 0.3], [0.2, 0.5, 0.4]],
            flash: 40,
            tone_hz: 1200.0,
            ..Source::new("c.mov", 2, FrameRate::FPS_60, 234)
        },
        // Stored on its side.
        Source {
            rotation: 90,
            flat: [0.5, 0.5, 0.2],
            gradient: [[0.3, 0.6, 0.3], [0.6, 0.3, 0.5]],
            flash: 18,
            tone_hz: 1700.0,
            ..Source::new("d.mov", 3, RATE, 48)
        },
    ]
}

fn film(dir: &Path) -> Film {
    let sources = sources();
    let mut files: Vec<PathBuf> = std::thread::scope(|s| {
        let writers: Vec<_> = sources
            .iter()
            .map(|source| s.spawn(|| source.write(dir)))
            .collect();
        writers.into_iter().map(|w| w.join().unwrap()).collect()
    });
    // Music has no picture, and its own sample rate.
    files.push(dir.join("music.wav"));
    wav(&files[4], 44_100, 11, 250.0);
    let (warm, swap) = (dir.join("warm.cube"), dir.join("swap.cube"));
    write_lut(&warm, &WARM);
    write_lut(&swap, &SWAP);

    let mut p = Project::new();
    let seq = p.add_sequence("film", RATE);
    let mut resolver = ProbeResolver::new(providers(), ProfileRegistry::with_builtins());
    let media: Vec<MediaId> = files
        .iter()
        .map(|file| {
            let m = p.add_media(file);
            resolver.insert(m, file);
            m
        })
        .collect();
    let [a, b, c, d, music] = media[..] else {
        unreachable!()
    };
    let mut edit = |e: Edit| p.apply(seq, e).unwrap();
    let mut track = |kind| edit(Edit::AddTrack { kind, index: None }).track.unwrap();
    let (v1, v2) = (track(TrackKind::Video), track(TrackKind::Video));
    let (a1, a2) = (track(TrackKind::Audio), track(TrackKind::Audio));
    let mut place = |tracks: &[TrackId], m, source_in, at, frames| -> Vec<ClipId> {
        edit(Edit::Overwrite {
            tracks: tracks.to_vec(),
            at: f(at),
            clip: NewClip::new(m, source_in, f(frames)),
        })
        .clips
    };

    // Linked shots of files at 24, 23.976 and 60 fps, two parts of one file joined by a
    // dissolve, a dip to black into a turned file, a gap.
    let shot_a = place(&[v1, a1], a, f(4), 0, 36);
    let shot_b = place(&[v1, a1], b, f(12), 36, 36);
    let shot_c = place(&[v1, a1], c, f(6), 72, 36);
    let shot_c2 = place(&[v1, a1], c, f(47), 108, 36);
    let shot_d = place(&[v1, a1], d, f(6), 144, 24);
    // A half transparent shot over a color, and a shot at double speed, sound too, that ends
    // between two frames.
    let over = place(&[v2], a, f(40), 180, 24);
    let fast = place(&[v1, a1], a, f(0), 204, 80);
    let music = place(&[a2], music, f(0), 0, FRAMES - 1);

    let mut spec = TitleSpec::new(Template::LowerThird, ["Mira Okafor", "Mountain guide"]);
    spec.fade_in = f(6);
    spec.fade_out = f(6);
    for (tracks, generator, at, frames) in [
        (
            v2,
            Generator::title(fc_titles::FORMAT_VERSION, spec.to_value()),
            24,
            36,
        ),
        (v1, Generator::solid_color(SOLID), 180, 24),
    ] {
        edit(Edit::PlaceGenerator {
            tracks: vec![tracks],
            placement: Placement::Overwrite(f(at)),
            generator,
            duration: f(frames),
        });
    }
    // The J-cut: B is heard six frames before it is seen.
    edit(Edit::Roll {
        clip: shot_a[1],
        delta: f(-6),
        with_linked: false,
    });
    for (clip, kind) in [
        (shot_c[0], TransitionKind::CrossDissolve),
        (shot_c2[0], TransitionKind::DipToBlack),
    ] {
        edit(Edit::AddTransition {
            clip,
            transition: TransitionSpec::new(kind, f(12)),
            with_linked: true,
        });
    }
    edit(Edit::SetSpeed {
        clip: fast[0],
        speed: Rational::from_int(2),
        ripple: false,
        with_linked: true,
    });
    edit(Edit::Trim {
        clip: fast[0],
        edge: Edge::Out,
        delta: Time::from_seconds(Rational::new(-9, 2 * 24)),
        with_linked: true,
    });
    edit(Edit::SetOpacity {
        clip: over[0],
        opacity: Opacity::new(0.5),
    });
    edit(Edit::SetGain {
        clip: music[0],
        gain: Gain::new(-6.0).with_fades(f(24), f(24)),
    });
    let exposed = GradeParams {
        exposure: 0.4,
        saturation: 1.2,
        ..Default::default()
    };
    let warm_grade = GradeParams {
        lut: Some(warm.clone()),
        lut_input: "log".into(),
        ..Default::default()
    };
    let swap_grade = GradeParams {
        lut: Some(swap.clone()),
        lut_input: "display".into(),
        lut_strength: 0.5,
        ..Default::default()
    };
    for (clip, grade) in [
        (shot_a[0], &warm_grade),
        (fast[0], &warm_grade),
        (shot_b[0], &exposed),
        (shot_c[0], &swap_grade),
        (shot_c2[0], &swap_grade),
    ] {
        edit(Edit::SetOperations {
            clip,
            operations: vec![Operation::new(
                1,
                fc_playback::grade::GRADE_KIND,
                1,
                serde_json::to_value(grade).unwrap(),
            )],
        });
    }
    assert_eq!(shot_d.len(), 2);

    let seq = Arc::new(p.sequence(seq).unwrap().clone());
    assert_eq!(seq.frames(), FRAMES, "ends inside the last frame");
    assert!(seq.duration() < f(FRAMES));
    files.extend([warm, swap]);
    let exposed = grade_of(&resolver, b, &exposed);
    let title_image = fc_titles::render(&spec, SIZE.0 as u32, SIZE.1 as u32, PixelFormat::Rgba16);
    let turned = d;
    let [a, b, c, d] = sources;
    Film {
        a,
        b,
        c,
        d,
        files,
        seq,
        resolver: Arc::new(Turned {
            inner: resolver,
            rotations: vec![(turned, 90)],
        }),
        title: spec,
        title_image,
        exposed,
    }
}

impl Film {
    /// The one source picture frame `i` shows, if it shows exactly one at full strength.
    fn single(&self, i: i64) -> Option<(&Source, i64)> {
        let at = |s: &'static str, t: Time| {
            let source = [&self.a, &self.b, &self.c, &self.d]
                .into_iter()
                .find(|x| x.name == s)
                .unwrap();
            Some((source, source.picture_at(t)))
        };
        match i {
            0..36 => at("a.mov", f(4 + i)),
            36..72 => at("b.mov", f(12 + i - 36)),
            72..=102 => at("c.mov", f(6 + i - 72)),
            114..=138 => at("c.mov", f(47 + i - 108)),
            150..168 => at("d.mov", f(6 + i - 144)),
            204..240 => at("a.mov", f(2 * (i - 204))),
            _ => None,
        }
    }

    /// `source`'s picture `n` as graded in the film, at a point of the output.
    fn graded(&self, source: &Source, n: i64, x: f64, y: f64) -> Rgb {
        // Fitted to the height; narrower pictures get black sides.
        let width = SIZE.1 as f64 * source.size.0 as f64 / source.size.1 as f64;
        let u = (x - (SIZE.0 as f64 - width) / 2.0) / width;
        if !(0.0..1.0).contains(&u) {
            return [0.0; 3];
        }
        let c = source.at(n, u, y / SIZE.1 as f64);
        match source.id {
            0 => mixed(&WARM, c),
            1 => self.exposed(c),
            2 => lerp(c, mixed(&SWAP, c), 0.5),
            _ => c,
        }
    }

    /// `c` through B's grade, by the reference color math.
    fn exposed(&self, c: Rgb) -> Rgb {
        // 10-bit limited-range code values.
        let y = 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2];
        let codes = [
            64.0 + 876.0 * y,
            512.0 + 896.0 * (c[2] - y) / 1.8556,
            512.0 + 896.0 * (c[0] - y) / 1.5748,
        ];
        cpu::grade(&self.exposed, codes.map(|v| v as f32), None).map(f64::from)
    }

    /// What output frame `i` shows at the pixel (`x`, `y`).
    fn model(&self, i: i64, x: usize, y: usize) -> Rgb {
        let (px, py) = (x as f64 + 0.5, y as f64 + 0.5);
        let show = |s: &Source, t: Time| self.graded(s, s.picture_at(t), px, py);
        let below = if let Some((source, n)) = self.single(i) {
            self.graded(source, n, px, py)
        } else {
            let half = |from: i64| (i - from) as f64 / 6.0;
            match i {
                // Linear in the picture as shown.
                103..114 => lerp(
                    show(&self.c, f(6 + i - 72)),
                    show(&self.c, f(47 + i - 108)),
                    half(102) / 2.0,
                ),
                // Down to black at the cut, then up from it.
                139..=144 => show(&self.c, f(47 + i - 108)).map(|v| v * (1.0 - half(138))),
                145..150 => show(&self.d, f(6 + i - 144)).map(|v| v * half(144)),
                168..180 => [0.0; 3],
                180..204 => {
                    let n = 40 + i - 180;
                    let c = self.a.at(n, px / SIZE.0 as f64, py / SIZE.1 as f64);
                    lerp(SOLID, c, 0.5)
                }
                _ => unreachable!("frame {i}"),
            }
        };
        if !(24..60).contains(&i) {
            return below;
        }
        let image = &self.title_image;
        let (tx, ty) = (x as i64 - image.x as i64, y as i64 - image.y as i64);
        if !(0..image.width as i64).contains(&tx) || !(0..image.height as i64).contains(&ty) {
            return below;
        }
        let Pixels::Rgba16(pixels) = &image.pixels else {
            unreachable!()
        };
        let opacity = f64::from(self.title.opacity_at(f(i - 24), f(36)));
        let texel = &pixels[(ty as usize * image.width as usize + tx as usize) * 4..][..4];
        let [r, g, b, a] = [0, 1, 2, 3].map(|c| f64::from(texel[c]) / 65535.0 * opacity);
        [0, 1, 2].map(|c| [r, g, b][c] + below[c] * (1.0 - a))
    }
}

/// The mean of each tile, over pixels a few away from its edges, where blocks and the encoder's
/// filtering meet.
fn tiles(rgb: impl Fn(usize, usize) -> Rgb) -> Vec<Rgb> {
    let mut out = Vec::new();
    for ty in 0..TILES.1 {
        for tx in 0..TILES.0 {
            let mut sum = [0.0; 3];
            let mut n = 0.0;
            for y in (4..TILE - 4).step_by(3) {
                for x in (4..TILE - 4).step_by(3) {
                    let c = rgb(tx * TILE + x, ty * TILE + y);
                    sum = [0, 1, 2].map(|k| sum[k] + c[k]);
                    n += 1.0;
                }
            }
            out.push(sum.map(|v| v / n));
        }
    }
    out
}

/// Reads a decoded 10-bit 4:2:2 BT.709 picture as display RGB.
pub fn decoded(frame: &VideoFrame) -> impl Fn(usize, usize) -> Rgb + '_ {
    let FrameData::Cpu(planes) = &frame.data else {
        panic!("decoded in software")
    };
    assert_eq!(
        (frame.width as usize, frame.height as usize),
        SIZE,
        "{}",
        frame.layout.format
    );
    assert_eq!(frame.layout.bit_depth, 10);
    let read = |plane: usize, x: usize, y: usize| {
        let row = &planes.plane(plane)[y * planes.stride(plane)..];
        f64::from(u16::from_le_bytes([row[2 * x], row[2 * x + 1]]))
    };
    move |x, y| {
        let l = (read(0, x, y) - 64.0) / 876.0;
        let cb = (read(1, x / 2, y) - 512.0) / 896.0;
        let cr = (read(2, x / 2, y) - 512.0) / 896.0;
        [
            l + 1.5748 * cr,
            l - 0.187_324 * cb - 0.468_124 * cr,
            l + 1.8556 * cb,
        ]
    }
}

/// The file and frame number in a picture's code blocks.
fn code(tiles: &[Rgb], first_block: usize) -> (usize, usize) {
    let on = |block: usize| tiles[first_block + block][1] > 0.5;
    assert!(on(0) && !on(1), "the code's white and black blocks");
    let bits = (2..BLOCKS).fold(0, |v, b| v << 1 | usize::from(on(b)));
    (bits >> 8, bits & 0xff)
}

/// Exports frames `range` of the film.
fn export(
    film: &Film,
    range: Range<i64>,
    out: &Path,
    renderer: &mut dyn FrameRenderer,
) -> ExportReport {
    let frames = (range.end - range.start) as u64;
    let range = f(range.start)..f(range.end);
    let mut job = ExportJob::new(film.seq.clone(), range, Preset::MasterProRes422Hq, out);
    job.format = Some(prores(SIZE.0 as u32, SIZE.1 as u32, RATE, REC709_LIMITED));
    let (tx, rx) = std::sync::mpsc::channel();
    let ctx = context(film.resolver.clone());
    let report = fc_export::export(&job, &ctx, renderer, Some(&tx), &CancelToken::new());
    drop(tx);
    let report = report.unwrap_or_else(|e| panic!("{e}"));
    let progress: Vec<_> = rx
        .iter()
        .filter_map(|e| match e {
            ExportEvent::Progress(p) => Some(p),
            _ => None,
        })
        .collect();
    let last = progress.last().unwrap();
    assert_eq!((last.frames_done, last.frames_total), (frames, frames));
    assert_eq!(last.remaining, Some(std::time::Duration::ZERO));
    report
}

fn check_pictures(film: &Film, pictures: &[VideoFrame]) {
    assert_eq!(pictures.len(), FRAMES as usize);
    let mut worst = (0.0, String::new());
    let mut flashes = Vec::new();
    for (i, picture) in pictures.iter().enumerate() {
        assert_eq!(picture.pts, f(i as i64), "frame {i} sits at its exact time");
        let got = tiles(decoded(picture));
        if let Some((source, n)) = film.single(i as i64) {
            // B's narrower picture starts two tiles in.
            let first = (TILES.0 - source.blocks_across() as usize) / 2;
            assert_eq!(
                code(&got, first),
                (source.id, n as usize),
                "frame {i} shows {}",
                source.name
            );
            // Away from B's black sides and from the title.
            if got[TILES.0 * (TILES.1 - 1) + 11].iter().all(|v| *v > 0.9) {
                flashes.push(i);
            }
        }
        let want = tiles(|x, y| film.model(i as i64, x, y));
        for (t, (g, w)) in got.iter().zip(&want).enumerate() {
            for c in 0..3 {
                let d = (g[c] - w[c]).abs();
                if d > worst.0 {
                    let at = (t % TILES.0, t / TILES.0);
                    worst = (d, format!("frame {i}, tile {at:?}: {g:.3?} for {w:.3?}"));
                }
            }
        }
    }
    eprintln!("worst tile: {:.4} at {}", worst.0, worst.1);
    assert!(worst.0 < TOLERANCE, "{:.4} at {}", worst.0, worst.1);
    // Each source's flash, on the frame its click sounds in.
    assert_eq!(flashes, [16, 55, 82, 156, 214]);
}

fn check_sound(sound: &[f32]) {
    let expected = sample_at(f(FRAMES));
    let frame = sample_at(f(1));
    assert!(
        (sound.len() as i64 - expected).abs() <= frame,
        "{} samples for {expected}",
        sound.len()
    );
    // Whole cycles of every tone fit in a tenth of a second, 2.4 frames.
    let tone = |hz: f64, from: i64| {
        let from = sample_at(f(from)) as usize;
        amplitude(&sound[from..from + 4800], hz)
    };
    // `level` is by the timeline's time in frames.
    let at_level = |hz: f64, from: i64, level: &dyn Fn(f64) -> f64| {
        let a = tone(hz, from);
        let steps = (0..24).map(|i| level(from as f64 + (f64::from(i) + 0.5) / 10.0));
        let want = 0.1 * steps.sum::<f64>() / 24.0;
        assert!(
            (a - want).abs() < 0.003,
            "{hz} Hz at frame {from}: {a} for {want}"
        );
    };
    let heard = |hz: f64, from: i64| at_level(hz, from, &|_| 1.0);
    let silent = |hz: f64, from: i64| {
        let a = tone(hz, from);
        assert!(a < 0.002, "{hz} Hz at frame {from}: {a}");
    };
    // Equal power: a quarter of a sine up from silence at `from` to full at `to`.
    let ramp = |at: f64, from: f64, to: f64| {
        let along = ((at - from) / (to - from)).clamp(0.0, 1.0);
        (along * std::f64::consts::FRAC_PI_2).sin()
    };
    heard(500.0, 5);
    heard(500.0, 27);
    silent(800.0, 27);
    // The J-cut: B sounds while A still shows, and A doesn't.
    heard(800.0, 31);
    silent(500.0, 31);
    heard(800.0, 60);
    silent(1200.0, 60);
    heard(1200.0, 90);
    silent(800.0, 90);
    heard(1200.0, 125);
    heard(1700.0, 160);
    // The dissolve joins two parts of C five frames of its time apart, 250 of its waves: they
    // add up.
    for from in [102, 105, 107, 111] {
        at_level(1200.0, from, &|t| {
            ramp(t, 102.0, 114.0) + ramp(t, 114.0, 102.0)
        });
    }
    // The dip is silent where the picture is black.
    for from in [138, 141] {
        at_level(1200.0, from, &|t| ramp(t, 144.0, 138.0));
        silent(1700.0, from);
    }
    for from in [144, 147] {
        at_level(1700.0, from, &|t| ramp(t, 144.0, 150.0));
        silent(1200.0, from);
    }
    // The gap and the color have only music.
    for hz in [500.0, 800.0, 1000.0, 1200.0, 1700.0] {
        silent(hz, 170);
        silent(hz, 190);
    }
    // A at double speed is an octave higher.
    for from in [205, 220, 236] {
        heard(1000.0, from);
        silent(500.0, from);
    }
    // Music 6 dB down, with a second's fade at both ends.
    let music = |t: f64| 10f64.powf(-6.0 / 20.0) * ramp(t, 0.0, 24.0) * ramp(t, 239.0, 215.0);
    for from in [0, 4, 10, 20, 50, 100, 170, 190, 214, 222, 230, 236] {
        at_level(250.0, from, &music);
    }

    // Clicks start where the sources' flashes start, to a few milliseconds.
    let window = 240;
    let loud: Vec<f64> = (0..sound.len() - window)
        .step_by(48)
        .filter(|&s| amplitude(&sound[s..s + window], CLICK_HZ) > CLICK / 2.0)
        // Half the window is inside the click by then.
        .map(|s| (s + window / 2) as f64 / f64::from(SOUND.sample_rate))
        .collect();
    let mut starts: Vec<f64> = Vec::new();
    for (i, t) in loud.iter().enumerate() {
        if i == 0 || t - loud[i - 1] > 0.01 {
            starts.push(*t);
        }
    }
    // B's flash is picture 30 at 23.976, a little after the timeline's frame 54 starts.
    let b = 36.0 / 24.0 + 30.0 * 1001.0 / 24000.0 - 12.0 / 24.0;
    let clicks = [16.0 / 24.0, b, 82.0 / 24.0, 156.0 / 24.0];
    assert_eq!(starts.len(), clicks.len(), "{starts:?} for {clicks:?}");
    for (got, want) in starts.iter().zip(clicks) {
        assert!((got - want).abs() < 0.004, "{starts:?} for {clicks:?}");
    }
    // The last one, at double speed, is as much higher and shorter: half a frame.
    let from = sample_at(f(214)) as usize;
    let click = |s: i64| {
        let from = (from as i64 + s) as usize;
        amplitude(&sound[from..from + 1000], 2.0 * CLICK_HZ)
    };
    let level = click(0);
    assert!((level - CLICK).abs() < 0.03, "the last click: {level}");
    assert!(click(-1100) < 0.02 && click(1100) < 0.02, "and only there");
    // And so within a frame of the flashes check_pictures found.
    for (got, flash) in starts.iter().zip([16.0, 55.0, 82.0, 156.0]) {
        assert!(
            (got - flash / 24.0).abs() <= 1.0 / 24.0,
            "{got} for {flash}"
        );
    }
}

fn contents(files: &[PathBuf]) -> Vec<Vec<u8>> {
    files.iter().map(|f| std::fs::read(f).unwrap()).collect()
}

/// Every sample of every picture equal, at the same times but for `later`.
fn same_pictures(a: &[VideoFrame], b: &[VideoFrame], later: Time) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(a, b)| {
            let (FrameData::Cpu(x), FrameData::Cpu(y)) = (&a.data, &b.data) else {
                return false;
            };
            a.pts == b.pts + later && (0..x.plane_count()).all(|p| x.plane(p) == y.plane(p))
        })
}

#[test]
fn a_whole_film_exports_exactly_as_edited_and_twice_the_same() {
    let dir = scratch("gate");
    let started = std::time::Instant::now();
    let film = film(&dir);
    let originals = contents(&film.files);
    eprintln!("sources and timeline: {:.1?}", started.elapsed());

    let out = dir.join("film.mov");
    let report = export(&film, 0..FRAMES, &out, &mut CpuFrameRenderer::new(3));
    eprintln!(
        "exported in {:.1?} (decode {:.1?}, render {:.1?})",
        report.wall, report.times.decode, report.times.render
    );
    let v = &report.validation;
    assert_eq!((report.frames, v.frames), (240, 240));
    assert_eq!(report.duration, f(FRAMES));
    assert_eq!(v.color, REC709_LIMITED);
    assert_eq!((v.width as usize, v.height as usize), SIZE);
    for source in ["a.mov", "b.mov", "c.mov", "d.mov"] {
        let used = report.decode.iter().filter(|d| d.starts_with(source));
        assert_eq!(used.count(), 1, "{:?}", report.decode);
    }

    let first = (pictures(&out), sound(&out));
    check_pictures(&film, &first.0);
    check_sound(&first.1);

    // Again, with the work split differently: the same film.
    let again = dir.join("again.mov");
    export(&film, 0..FRAMES, &again, &mut CpuFrameRenderer::new(2));
    let second = (pictures(&again), sound(&again));
    let same = same_pictures(&first.0, &second.0, Time::ZERO);
    assert!(same, "the same pictures");
    assert!(first.1 == second.1, "the same sound");

    // Only a part, from inside the dissolve to inside the dip: its frames of the film.
    let part = dir.join("part.mov");
    export(&film, 106..142, &part, &mut CpuFrameRenderer::new(2));
    let same = same_pictures(&first.0[106..142], &pictures(&part), f(106));
    assert!(same, "the film's pictures");

    assert!(contents(&film.files) == originals, "originals unchanged");
    let left = std::fs::read_dir(&dir).unwrap().flatten();
    let partial = |p: &Path| is_partial_of(p, &out) || is_partial_of(p, &again);
    assert_eq!(left.filter(|e| partial(&e.path())).count(), 0);
    eprintln!("all: {:.1?}", started.elapsed());
    let _ = std::fs::remove_dir_all(dir);
}

/// The same film through the GPU, where there is one: the CPU renderer stands for it above.
#[cfg(windows)]
#[test]
fn the_gpu_draws_the_same_film() {
    let mut gpu = match fc_export::d3d11::D3d11FrameRenderer::new() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("skipping: no Direct3D 11 renderer: {e}");
            return;
        }
    };
    let dir = scratch("gate-gpu");
    let film = film(&dir);
    let out = dir.join("film.mov");
    let report = export(&film, 0..FRAMES, &out, &mut gpu);
    eprintln!("{}: {:.1?}", report.renderer, report.wall);
    check_pictures(&film, &pictures(&out));
    check_sound(&sound(&out));
    let _ = std::fs::remove_dir_all(dir);
}
