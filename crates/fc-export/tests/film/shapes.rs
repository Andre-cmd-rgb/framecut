//! Pictures keep their shape in a film whatever they are stored as: wide and narrow pixels (HDV,
//! DV, anamorphic lenses) and sizes that aren't even.

use std::path::Path;

use fc_color::ProfileRegistry;
use fc_core::FrameRate;
use fc_export::{CancelToken, CpuFrameRenderer, ExportJob, Preset, REC709_LIMITED};
use fc_playback::ProbeResolver;
use fc_timeline::{Edit, NewClip, Project, TrackKind};

use crate::release_gate::{SIZE, decoded};
use crate::synthetic::*;

const RATE: FrameRate = FrameRate::FPS_24;
const FRAMES: i64 = 3;

/// A source, how much of its picture counts, the shape of its pixels, and where the picture
/// belongs in the film: left, top, width and height, worked out by hand.
struct Shape {
    source: Source,
    /// Our writer takes even sizes only; an odd one leaves out a row or column of this file.
    shown: (usize, usize),
    pixel: (u32, u32),
    at: [f64; 4],
}

fn shapes() -> [Shape; 5] {
    let shape = |name, shown: (usize, usize), pixel, at| Shape {
        source: Source {
            size: (shown.0.next_multiple_of(2), shown.1.next_multiple_of(2)),
            tone_hz: 0.0,
            ..Source::new(name, 1, RATE, FRAMES)
        },
        shown,
        pixel,
        at,
    };
    [
        // As HDV: 4:3 pixels make 1440x1080 a 16:9 picture.
        shape("hdv.mov", (240, 180), (4, 3), [0.0, 0.0, 480.0, 270.0]),
        // As NTSC DV: pixels narrower than high.
        shape("dv.mov", (240, 180), (8, 9), [80.0, 0.0, 320.0, 270.0]),
        // A 2x anamorphic lens on a 4:3 sensor: wider than the film, bars above and below.
        shape("lens.mov", (240, 180), (2, 1), [0.0, 45.0, 480.0, 180.0]),
        // An odd height, a little taller than 16:9, and an upright one with wide pixels.
        shape("odd.mov", (320, 185), (1, 1), [6.49, 0.0, 467.03, 270.0]),
        shape("tall.mov", (121, 217), (4, 3), [139.63, 0.0, 200.74, 270.0]),
    ]
}

/// Changes the size a MOV of ProRes says its pictures have, in its header and in each picture.
/// They stay in whole blocks of 16 by 16 pixels, so nothing else depends on it.
fn set_size(path: &Path, from: (usize, usize), to: (usize, usize)) {
    let mut file = std::fs::read(path).unwrap();
    let mut change = |tag: &[u8], at: usize, bytes: usize, times: usize| {
        let find = |file: &[u8], from| {
            let rest: &[u8] = &file[from..];
            Some(from + rest.windows(tag.len()).position(|w| w == tag)?)
        };
        let (mut next, mut found) = (0, 0);
        while let Some(i) = find(&file, next) {
            let size = &mut file[i + at..][..2 * bytes];
            for (field, (from, to)) in size.chunks_mut(bytes).zip([(from.0, to.0), (from.1, to.1)])
            {
                assert_eq!(field[..2], (from as u16).to_be_bytes(), "{tag:?} at {i}");
                field[..2].copy_from_slice(&(to as u16).to_be_bytes());
            }
            (next, found) = (i + tag.len(), found + 1);
        }
        assert_eq!(found, times, "{tag:?}");
    };
    // The track (in 16.16 bits), the sample description, and the header of every picture.
    change(b"tkhd", 80, 4, 1);
    change(b"apch", 28, 2, 1);
    change(b"icpf", 12, 2, FRAMES as usize);
    std::fs::write(path, file).unwrap();
}

/// Our writer writes square pixels; the container says otherwise after this.
fn set_pixel_shape(path: &Path, (w, h): (u32, u32)) {
    let mut file = std::fs::read(path).unwrap();
    let square = [&b"pasp"[..], &[0, 0, 0, 1], &[0, 0, 0, 1]].concat();
    let found: Vec<usize> = (0..file.len() - square.len())
        .filter(|&i| file[i..].starts_with(&square))
        .collect();
    let [at] = found[..] else {
        panic!("{found:?}: one pixel shape per file");
    };
    file[at + 4..at + 8].copy_from_slice(&w.to_be_bytes());
    file[at + 8..at + 12].copy_from_slice(&h.to_be_bytes());
    std::fs::write(path, file).unwrap();
}

#[test]
fn wide_pixels_and_odd_sizes_keep_their_shape() {
    let dir = scratch("shapes");
    let mut p = Project::new();
    let seq = p.add_sequence("shapes", RATE);
    let mut resolver = ProbeResolver::new(providers(), ProfileRegistry::with_builtins());
    let kind = TrackKind::Video;
    let v1 = p.apply(seq, Edit::AddTrack { kind, index: None });
    let v1 = v1.unwrap().track.unwrap();
    let shapes = shapes();
    for shape in &shapes {
        let path = shape.source.write(&dir);
        if shape.shown != shape.source.size {
            set_size(&path, shape.source.size, shape.shown);
        }
        if shape.pixel != (1, 1) {
            set_pixel_shape(&path, shape.pixel);
        }
        let media = p.add_media(&path);
        resolver.insert(media, &path);
        let clip = NewClip::new(media, RATE.time_of_frame(0), RATE.time_of_frame(FRAMES));
        let tracks = vec![v1];
        p.apply(seq, Edit::Append { tracks, clip }).unwrap();
    }
    let sequence = std::sync::Arc::new(p.sequence(seq).unwrap().clone());
    let out = dir.join("film.mov");
    let range = RATE.time_of_frame(0)..sequence.duration();
    let mut job = ExportJob::new(sequence, range, Preset::MasterProRes422Hq, &out);
    let mut format = prores(SIZE.0 as u32, SIZE.1 as u32, RATE, REC709_LIMITED);
    format.audio = None;
    job.format = Some(format);
    let ctx = context(std::sync::Arc::new(resolver));
    let mut renderer = CpuFrameRenderer::new(4);
    fc_export::export(&job, &ctx, &mut renderer, None, &CancelToken::new())
        .unwrap_or_else(|e| panic!("{e}"));

    let film = pictures(&out);
    assert_eq!(film.len(), shapes.len() * FRAMES as usize);
    for (i, picture) in film.iter().enumerate() {
        let shape = &shapes[i / FRAMES as usize];
        let n = i as i64 % FRAMES;
        let [left, top, width, height] = shape.at;
        let got = decoded(picture);
        // The picture shown at (`u`, `v`) of the part that counts.
        let (stored, shown) = (shape.source.size, shape.shown);
        let crop = (
            shown.0 as f64 / stored.0 as f64,
            shown.1 as f64 / stored.1 as f64,
        );
        let color = |u: f64, v: f64| shape.source.at(n, u * crop.0, v * crop.1);
        // Around a point: the encoder blurs what is next to an edge.
        let near = |x: f64, y: f64| {
            let (x, y) = (x as usize, y as usize);
            let all = [(0, 0), (2, 0), (0, 2), (2, 2)].map(|(a, b)| got(x + a, y + b));
            [0, 1, 2].map(|c| all.iter().map(|p| p[c]).sum::<f64>() / 4.0)
        };
        let same = |x: f64, y: f64, want: Rgb| {
            let got = near(x, y);
            assert!(
                got.iter().zip(want).all(|(g, w)| (g - w).abs() < 0.02),
                "{} frame {n} at {x:.0},{y:.0}: {got:.3?} for {want:.3?}",
                shape.source.name
            );
        };
        // The code says which picture it is, at the size it belongs.
        let blocks = shape.source.blocks_across() * crop.0;
        for block in 0..BLOCKS.min(blocks as usize) {
            let u = (block as f64 + 0.5) / blocks;
            let want = color(u, CODE / 2.0);
            same(left + u * width, top + CODE / 2.0 * height, want);
        }
        // Colors across it, and up to its very edges.
        let edge = 6.0;
        let (right, bottom) = (left + width, top + height);
        for x in [
            left + edge,
            left + 0.3 * width,
            left + 0.8 * width,
            right - edge,
        ] {
            for y in [top + 0.4 * height, bottom - edge] {
                let want = color((x + 1.5 - left) / width, (y - top) / height);
                same(x, y, want);
            }
        }
        // Black around it.
        let (w, h) = (SIZE.0 as f64, SIZE.1 as f64);
        let middle = (w / 2.0, h / 2.0);
        for (room, x, y) in [
            (left, left - edge - 2.0, middle.1),
            (w - right, right + edge, middle.1),
            (top, middle.0, top - edge - 2.0),
            (h - bottom, middle.0, bottom + edge),
        ] {
            if room > 2.0 * edge {
                same(x, y, [0.0; 3]);
            }
        }
    }
    let _ = std::fs::remove_dir_all(dir);
}
