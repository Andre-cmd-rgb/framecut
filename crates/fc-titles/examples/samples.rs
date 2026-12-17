//! Renders sample titles to PNG files and times a 4K lower third. Headless: writes files,
//! opens nothing. The files go to the folder given as the first argument, or to
//! `framecut-titles` in the system temp directory.
//!
//! ```text
//! cargo run --release -p fc-titles --example samples [output folder]
//! ```

use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::time::Instant;

use fc_titles::{
    Align, PixelFormat, Pixels, Template, TitleImage, TitleLine, TitleSpec, layout, render,
    render_layout,
};

fn main() {
    let dir = std::env::args_os().nth(1).map_or_else(
        || std::env::temp_dir().join("framecut-titles"),
        PathBuf::from,
    );
    std::fs::create_dir_all(&dir).expect("create the output directory");

    let centered = TitleSpec::new(Template::CenteredTitle, ["Morocco", "Summer 2026"]);
    let lower_third = TitleSpec::new(
        Template::LowerThird,
        ["Amina Haddad", "Fisherman, Essaouira harbour"],
    );
    let place = TitleSpec::new(
        Template::PlaceAndDate,
        ["Essaouira, Morocco", "12 June 2026"],
    );
    let mut wrapped = TitleSpec::new(
        Template::CenteredTitle,
        ["Three weeks along the Atlantic coast, from Tangier to Taghazout"],
    );
    wrapped.lines[0].weight = Some(700);
    let mut right = lower_third.clone();
    right.align = Some(Align::Right);
    right
        .lines
        .push(TitleLine::new("Interviewed 14 June").size(0.024));
    // Arabic and Tifinagh come from the bundled Noto Sans fallbacks: the Arabic reads right
    // to left with its letters joined (and untracked), next to tracked Latin and Tifinagh.
    let mixed = TitleSpec::new(
        Template::PlaceAndDate,
        [
            "Essaouira · الصويرة · ⵙⵡⵉⵔⴰ",
            "12 June 2026 · ١٢ يونيو ٢٠٢٦",
        ],
    );
    // An Arabic lower third: the template's default alignment is mirrored, so it starts on
    // the right, box and all.
    let arabic = TitleSpec::new(Template::LowerThird, ["أمينة حداد", "صيادة، ميناء الصويرة"]);
    // Mixed lines in one block: a Latin name (the block starts on the left), an Arabic line
    // starting on the right of the block, and an Amazigh line in Tifinagh.
    let mut mixed_lines = TitleSpec::new(
        Template::LowerThird,
        ["Amina Haddad", "أمينة حداد", "ⴰⵎⵉⵏⴰ ⵃⴰⴷⴷⴰⴷ"],
    );
    mixed_lines.lines[2].size = Some(0.03);

    let samples: [(&str, &TitleSpec, u32, u32); 9] = [
        ("centered_1920x1080", &centered, 1920, 1080),
        ("lower_third_1920x1080", &lower_third, 1920, 1080),
        ("place_and_date_1920x1080", &place, 1920, 1080),
        ("lower_third_portrait_1080x1920", &lower_third, 1080, 1920),
        ("centered_wrapped_4x3_1440x1080", &wrapped, 1440, 1080),
        ("lower_third_right_portrait_1080x1920", &right, 1080, 1920),
        ("place_and_date_mixed_scripts_1920x1080", &mixed, 1920, 1080),
        ("lower_third_arabic_1920x1080", &arabic, 1920, 1080),
        (
            "lower_third_mixed_lines_1920x1080",
            &mixed_lines,
            1920,
            1080,
        ),
    ];
    for (name, spec, w, h) in samples {
        let image = render(spec, w, h, PixelFormat::Rgba16);
        let path = dir.join(format!("{name}.png"));
        write_over_background(&image, &path);
        println!("{}", path.display());
    }

    // The transparent title itself: 16-bit RGBA, straight alpha as PNG requires.
    let image = render(&lower_third, 3840, 2160, PixelFormat::Rgba16);
    let path = dir.join("lower_third_3840x2160_rgba16.png");
    write_transparent(&image, &path);
    println!("{}", path.display());

    // Timing: a 4K lower third, cold (font tables parsed on first use) and warm.
    for format in [PixelFormat::Rgba16, PixelFormat::Rgba8] {
        let cold = Instant::now();
        let image = render(&lower_third, 3840, 2160, format);
        let cold = cold.elapsed();
        let mut times: Vec<f64> = (0..21)
            .map(|_| {
                let t = Instant::now();
                std::hint::black_box(render(&lower_third, 3840, 2160, format));
                t.elapsed().as_secs_f64() * 1e3
            })
            .collect();
        times.sort_by(f64::total_cmp);
        println!(
            "4K lower third {format:?}: {}x{} px at ({}, {}), first {:.2} ms, median {:.2} ms, min {:.2} ms",
            image.width,
            image.height,
            image.x,
            image.y,
            cold.as_secs_f64() * 1e3,
            times[times.len() / 2],
            times[0],
        );
    }
    let mut times: Vec<f64> = (0..21)
        .map(|_| {
            let t = Instant::now();
            std::hint::black_box(render(&centered, 3840, 2160, PixelFormat::Rgba16));
            t.elapsed().as_secs_f64() * 1e3
        })
        .collect();
    times.sort_by(f64::total_cmp);
    println!(
        "4K centered title with shadow Rgba16: median {:.2} ms",
        times[times.len() / 2]
    );
    let median = |mut v: Vec<f64>| {
        v.sort_by(f64::total_cmp);
        v[v.len() / 2]
    };
    let layout_ms = median(
        (0..21)
            .map(|_| {
                let t = Instant::now();
                std::hint::black_box(layout(&lower_third, 3840, 2160));
                t.elapsed().as_secs_f64() * 1e3
            })
            .collect(),
    );
    let laid_out = layout(&lower_third, 3840, 2160);
    let raster_ms = median(
        (0..21)
            .map(|_| {
                let t = Instant::now();
                std::hint::black_box(render_layout(
                    &lower_third,
                    &laid_out,
                    3840,
                    2160,
                    PixelFormat::Rgba16,
                ));
                t.elapsed().as_secs_f64() * 1e3
            })
            .collect(),
    );
    println!("  of which layout {layout_ms:.2} ms, rasterization {raster_ms:.2} ms (medians)");
}

/// A dusk sky over the sea, display-encoded, to judge titles against light and dark areas.
fn background(x: u32, y: u32, w: u32, h: u32) -> [f32; 3] {
    let v = y as f32 / h as f32;
    let u = x as f32 / w as f32;
    let horizon = 0.62;
    if v < horizon {
        let t = v / horizon;
        let glow = (-((u - 0.7) * (u - 0.7)) * 8.0).exp() * (1.0 - t) * 0.25;
        [
            (0.95 - 0.25 * t + glow).min(1.0),
            (0.78 - 0.35 * t + glow * 0.8).min(1.0),
            (0.55 - 0.25 * t + glow * 0.3).min(1.0),
        ]
    } else {
        let t = (v - horizon) / (1.0 - horizon);
        let ripple = ((y as f32 * 0.35).sin() * (x as f32 * 0.013).cos()) * 0.03;
        [
            0.20 - 0.12 * t + ripple,
            0.27 - 0.14 * t + ripple,
            0.30 - 0.12 * t + ripple,
        ]
    }
}

fn write_over_background(image: &TitleImage, path: &Path) {
    let (w, h) = (image.frame_width, image.frame_height);
    let mut rgb = Vec::with_capacity((w * h * 3) as usize);
    for y in 0..h {
        for x in 0..w {
            let bg = background(x, y, w, h);
            let p = image.pixel(x, y);
            for c in 0..3 {
                // The compositor's blend: premultiplied, in display space.
                let v = p[c] + (1.0 - p[3]) * bg[c];
                rgb.push((v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8);
            }
        }
    }
    let mut encoder = png_encoder(path, w, h);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder
        .write_header()
        .and_then(|mut writer| writer.write_image_data(&rgb))
        .expect("write the PNG");
}

fn write_transparent(image: &TitleImage, path: &Path) {
    let (w, h) = (image.frame_width, image.frame_height);
    let Pixels::Rgba16(_) = &image.pixels else {
        panic!("expected 16-bit pixels")
    };
    let mut bytes = Vec::with_capacity((w * h * 8) as usize);
    for y in 0..h {
        for x in 0..w {
            let p = image.pixel(x, y);
            let a = p[3];
            let straight = |v: f32| if a > 0.0 { (v / a).min(1.0) } else { 0.0 };
            for v in [straight(p[0]), straight(p[1]), straight(p[2]), a] {
                bytes.extend_from_slice(&((v * 65535.0 + 0.5) as u16).to_be_bytes());
            }
        }
    }
    let mut encoder = png_encoder(path, w, h);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Sixteen);
    encoder
        .write_header()
        .and_then(|mut writer| writer.write_image_data(&bytes))
        .expect("write the PNG");
}

fn png_encoder(path: &Path, w: u32, h: u32) -> png::Encoder<'static, BufWriter<File>> {
    let file = File::create(PathBuf::from(path)).expect("create the PNG file");
    // Untagged: viewers show the display-encoded values as they are, like a video player.
    png::Encoder::new(BufWriter::new(file), w, h)
}
