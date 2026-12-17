//! Statistics of real Apple Log footage through the CPU reference pipeline: code values,
//! scene light and the neutral Rec.709 view, read as the file's limited range and, for
//! comparison, as full range.
//!
//! fc-color has no decoder, so this reads raw planar 10-bit Y′CbCr frames (little-endian
//! `yuv422p10le` or `yuv420p10le`) that any decoder can write, for example:
//!
//! ```text
//! ffmpeg -i media/iphone/A001_06150832_C075.mov -vf "select='not(mod(n\,40))'" \
//!     -fps_mode passthrough -f rawvideo -pix_fmt yuv422p10le C075.yuv
//! cargo run --release -p fc-color --example apple_log_footage -- C075.yuv 3840 2160 422
//! ```
//!
//! Arguments: `<file> <width> <height> <422|420> [stride]`. Every `stride`-th pixel in each
//! direction is measured (default 2); chroma is taken from the nearest co-sited sample.

use std::fs::File;
use std::io::{BufReader, Read};

use fc_color::{
    BitDepth, Grade, OutputTransform, ProfileRegistry, Range, ReferencePipeline, YuvMatrix,
};

/// Histogram bins per stop for scene light.
const STOP_BINS: f64 = 100.0;
/// Scene light is binned from 16 stops under to 8 over 18% grey.
const STOP_MIN: f64 = -16.0;
const STOP_MAX: f64 = 8.0;

#[derive(Debug)]
struct Stats {
    name: &'static str,
    pipeline: ReferencePipeline,
    pixels: u64,
    /// Any R′G′B′ signal channel below 0 or above 1.
    signal_below: u64,
    signal_above: u64,
    /// Rec.2020 luminance of scene light at or below 0.
    scene_not_positive: u64,
    /// Scene luminance, log2 relative to 18% grey.
    scene_hist: Vec<u64>,
    /// Rec.709 output luma Y′ in thousandths.
    out_hist: Vec<u64>,
    /// Some output channel at 0 (negative or zero light) or at 1 (clipped white).
    out_any_zero: u64,
    out_any_one: u64,
    out_all_zero: u64,
}

impl Stats {
    fn new(name: &'static str, range: Range) -> Self {
        let registry = ProfileRegistry::with_builtins();
        let profile = registry.get("apple-log").expect("apple-log is built in");
        let yuv = profile.yuv_format(Some(YuvMatrix::Bt2020Ncl), Some(range), BitDepth::TEN);
        let output = OutputTransform::rec709_view(&profile.transfer);
        Stats {
            name,
            pipeline: ReferencePipeline::new(profile, yuv, Grade::NEUTRAL, output)
                .expect("apple-log has valid primaries"),
            pixels: 0,
            signal_below: 0,
            signal_above: 0,
            scene_not_positive: 0,
            scene_hist: vec![0; ((STOP_MAX - STOP_MIN) * STOP_BINS) as usize + 1],
            out_hist: vec![0; 1001],
            out_any_zero: 0,
            out_any_one: 0,
            out_all_zero: 0,
        }
    }

    fn add(&mut self, codes: [f64; 3]) {
        self.pixels += 1;
        let signal = fc_color::pipeline::decode_yuv(codes, &self.pipeline.yuv);
        self.signal_below += u64::from(signal.iter().any(|&v| v < 0.0));
        self.signal_above += u64::from(signal.iter().any(|&v| v > 1.0));
        let scene = self.pipeline.to_graded_working(codes);
        let lum = 0.2627 * scene[0] + 0.6780 * scene[1] + 0.0593 * scene[2];
        if lum <= 0.0 {
            self.scene_not_positive += 1;
        } else {
            let stops = (lum / 0.18).log2().clamp(STOP_MIN, STOP_MAX);
            self.scene_hist[((stops - STOP_MIN) * STOP_BINS) as usize] += 1;
        }
        let out = fc_color::pipeline::output_transform(scene, &self.pipeline.output);
        let y = 0.2126 * out[0] + 0.7152 * out[1] + 0.0722 * out[2];
        self.out_hist[(y.clamp(0.0, 1.0) * 1000.0).round() as usize] += 1;
        self.out_any_zero += u64::from(out.iter().any(|&v| v <= 0.0));
        self.out_any_one += u64::from(out.iter().any(|&v| v >= 1.0));
        self.out_all_zero += u64::from(out.iter().all(|&v| v <= 0.0));
    }

    fn report(&self) {
        let pct = |n: u64| 100.0 * n as f64 / self.pixels as f64;
        let q = [0.001, 0.01, 0.5, 0.99, 0.999];
        let scene: Vec<String> = q
            .iter()
            .map(|&f| {
                percentile(&self.scene_hist, f, self.scene_not_positive).map_or_else(
                    || "≤0".to_string(),
                    |i| format!("{:+.2}", STOP_MIN + i as f64 / STOP_BINS),
                )
            })
            .collect();
        let out: Vec<String> = q
            .iter()
            .map(|&f| {
                format!(
                    "{:.3}",
                    percentile(&self.out_hist, f, 0).unwrap() as f64 / 1000.0
                )
            })
            .collect();
        println!("  {} range:", self.name);
        println!(
            "    signal P: {:.3}% of pixels have a channel < 0, {:.3}% > 1",
            pct(self.signal_below),
            pct(self.signal_above)
        );
        println!(
            "    scene luminance, stops vs 18% (p0.1 p1 p50 p99 p99.9): {}; {:.3}% at or below 0",
            scene.join(" "),
            pct(self.scene_not_positive)
        );
        println!(
            "    Rec.709 view luma Y′ (p0.1 p1 p50 p99 p99.9): {}",
            out.join(" ")
        );
        println!(
            "    Rec.709 view: {:.3}% have a channel at 0, {:.4}% all channels at 0, {:.4}% a channel at 1",
            pct(self.out_any_zero),
            pct(self.out_all_zero),
            pct(self.out_any_one)
        );
    }
}

/// Index of the bin holding fraction `f` of all samples, where `below` samples sit under
/// the first bin. `None` if the percentile falls among those.
fn percentile(hist: &[u64], f: f64, below: u64) -> Option<usize> {
    let total = below + hist.iter().sum::<u64>();
    let target = (f * total as f64).ceil() as u64;
    if target <= below {
        return None;
    }
    let mut seen = below;
    for (i, &n) in hist.iter().enumerate() {
        seen += n;
        if seen >= target {
            return Some(i);
        }
    }
    Some(hist.len() - 1)
}

fn read_plane(r: &mut impl Read, samples: usize) -> std::io::Result<Vec<u16>> {
    let mut bytes = vec![0u8; samples * 2];
    r.read_exact(&mut bytes)?;
    let (pairs, _) = bytes.as_chunks::<2>();
    Ok(pairs.iter().map(|&b| u16::from_le_bytes(b)).collect())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 4 {
        eprintln!("usage: apple_log_footage <file> <width> <height> <422|420> [stride]");
        std::process::exit(2);
    }
    let width: usize = args[1].parse().expect("width");
    let height: usize = args[2].parse().expect("height");
    let vertical_sub = match args[3].as_str() {
        "422" => 1,
        "420" => 2,
        other => panic!("chroma must be 422 or 420, not {other}"),
    };
    let stride: usize = args.get(4).map_or(2, |s| s.parse().expect("stride"));
    let (cw, ch) = (width / 2, height / vertical_sub);

    let mut file = BufReader::new(File::open(&args[0]).expect("open input"));
    let mut stats = [
        Stats::new("limited (as tagged)", Range::Limited),
        Stats::new("full (for comparison)", Range::Full),
    ];
    let mut code_hist = vec![0u64; 1024];
    let mut frames = 0;
    while let Ok(y) = read_plane(&mut file, width * height) {
        let u = read_plane(&mut file, cw * ch).expect("Cb plane");
        let v = read_plane(&mut file, cw * ch).expect("Cr plane");
        frames += 1;
        let (mut lo, mut hi) = (u16::MAX, 0);
        for row in (0..height).step_by(stride) {
            for col in (0..width).step_by(stride) {
                let luma = y[row * width + col];
                let c = (row / vertical_sub) * cw + col / 2;
                let codes = [f64::from(luma), f64::from(u[c]), f64::from(v[c])];
                code_hist[usize::from(luma.min(1023))] += 1;
                lo = lo.min(luma);
                hi = hi.max(luma);
                for s in &mut stats {
                    s.add(codes);
                }
            }
        }
        println!("frame {frames}: Y′ codes {lo}–{hi}");
    }
    if frames == 0 {
        eprintln!("no complete frame in {}", args[0]);
        std::process::exit(1);
    }

    let total: u64 = code_hist.iter().sum();
    let pct = |n: u64| 100.0 * n as f64 / total as f64;
    let codes: Vec<String> = [0.001, 0.01, 0.5, 0.99, 0.999]
        .iter()
        .map(|&f| percentile(&code_hist, f, 0).unwrap().to_string())
        .collect();
    println!(
        "{frames} frames, {total} pixels measured; Y′ codes p0.1 p1 p50 p99 p99.9: {}",
        codes.join(" ")
    );
    println!(
        "  Y′ below 64: {:.4}%, above 940 (P > 1): {:.4}%, at 1023: {:.4}%",
        pct(code_hist[..64].iter().sum()),
        pct(code_hist[941..].iter().sum()),
        pct(code_hist[1023])
    );
    for s in &stats {
        s.report();
    }
}
