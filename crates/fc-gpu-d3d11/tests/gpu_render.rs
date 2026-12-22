//! GPU rendering against the CPU mirror, on the real test clips. Needs a Direct3D 11 GPU and
//! `media/`; skips otherwise.
#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use fc_color::{BitDepth, CubeLut, ProfileRegistry, Range, YuvMatrix};
use fc_ffmpeg::FfmpegProvider;
use fc_gpu_d3d11::{AdapterPreference, D3d11Device, RenderLook, Renderer};
use fc_media::{
    DecodePreferences, FrameData, GpuDevice, HardwarePreference, MediaProvider, VideoFrame,
};
use fc_render::{
    ColorSetup, GradeSettings, LutInput, LutSetup, OutputEncoding, PlaneSetup, UvTransform,
    build_params, cpu,
};

fn media(rel: &str) -> Option<PathBuf> {
    // The run-time value first: tests run from a prebuilt archive (scripts/run-tests.sh)
    // get this checkout, while env! holds the build machine's path.
    let dir =
        std::env::var_os("CARGO_MANIFEST_DIR").unwrap_or_else(|| env!("CARGO_MANIFEST_DIR").into());
    let p = Path::new(&dir).join("../../media").join(rel);
    if p.exists() {
        Some(p)
    } else {
        eprintln!("skipping: {} missing", p.display());
        None
    }
}

fn device() -> Option<Arc<D3d11Device>> {
    match D3d11Device::new(AdapterPreference::MinimumPower) {
        Ok(d) => Some(d),
        Err(e) => {
            eprintln!("skipping: no Direct3D 11 device ({e})");
            None
        }
    }
}

fn apple_log() -> ColorSetup {
    let profile = ProfileRegistry::with_builtins()
        .get("apple-log")
        .unwrap()
        .clone();
    ColorSetup::from_profile(
        &profile,
        Some(YuvMatrix::Bt2020Ncl),
        Some(Range::Limited),
        BitDepth::TEN,
    )
}

fn first_frame(path: &Path, prefs: &DecodePreferences, skip: usize) -> VideoFrame {
    let mut s = FfmpegProvider::new().open_video(path, 0, prefs).unwrap();
    let mut f = s.next_frame().unwrap().unwrap();
    for _ in 0..skip {
        f = s.next_frame().unwrap().unwrap();
    }
    f
}

fn read_u16(plane: &[u8], stride: usize, x: usize, y: usize) -> f32 {
    let i = y * stride + x * 2;
    u16::from_le_bytes([plane[i], plane[i + 1]]) as f32
}

/// Compares a GPU render of `gpu_frame` at its native size with the CPU mirror evaluated on
/// the software-decoded `cpu_frame` (same bitstream, so identical code values).
fn compare(
    gpu: &fc_gpu_d3d11::RgbaImage,
    cpu_frame: &VideoFrame,
    look: &RenderLook,
    lut: Option<&fc_color::Lut3d>,
) -> (f32, f32) {
    let FrameData::Cpu(planes) = &cpu_frame.data else {
        panic!("cpu frame")
    };
    let setup = PlaneSetup::for_layout(&cpu_frame.layout).unwrap();
    let params = build_params(
        &setup,
        &look.color,
        &look.grade,
        look.output,
        UvTransform::new(0, (1.0, 1.0)),
        (cpu_frame.width / 2, cpu_frame.height / setup.chroma_div.1),
        None,
    )
    .unwrap();
    let mut errors = Vec::new();
    for gy in 0..32 {
        for gx in 0..32 {
            let x = ((gx * 2 + 1) * gpu.width as usize / 64) & !1;
            let y = ((gy * 2 + 1) * gpu.height as usize / 64) & !1;
            let luma = read_u16(planes.plane(0), planes.stride(0), x, y);
            let cy = y / setup.chroma_div.1 as usize;
            let cb = read_u16(planes.plane(1), planes.stride(1), x / 2, cy);
            let cr = read_u16(planes.plane(2), planes.stride(2), x / 2, cy);
            let expected = cpu::shade(&params, [luma, cb, cr], lut);
            let px = &gpu.pixels[(y * gpu.width as usize + x) * 4..][..3];
            for c in 0..3 {
                errors.push((px[c] as f32 / 255.0 - expected[c].clamp(0.0, 1.0)).abs() * 255.0);
            }
        }
    }
    errors.sort_by(f32::total_cmp);
    (errors[errors.len() / 2], errors[errors.len() * 99 / 100])
}

#[test]
fn hardware_frames_render_zero_copy_and_match_cpu() {
    let (Some(dev), Some(proxy)) = (device(), media("iphone/Proxy/A001_06150832_C075.mov")) else {
        return;
    };
    eprintln!("adapter: {}", dev.adapter_name());
    let gpu_prefs = DecodePreferences {
        hardware: HardwarePreference::Require,
        device: Some(dev.clone() as Arc<dyn GpuDevice>),
        ..Default::default()
    };
    let sw_prefs = DecodePreferences {
        hardware: HardwarePreference::Avoid,
        max_threads: 4,
        keep_on_gpu: false,
        ..Default::default()
    };
    let hw = first_frame(&proxy, &gpu_prefs, 30);
    let sw = first_frame(&proxy, &sw_prefs, 30);
    assert!(hw.is_gpu(), "expected a GPU frame");
    assert_eq!(hw.pts, sw.pts);

    let mut renderer = Renderer::new(dev).unwrap();
    let look = RenderLook {
        color: apple_log(),
        grade: GradeSettings::default(),
        rotation: 0,
        pixel_aspect: (1, 1),
        output: OutputEncoding::Rec709,
    };
    let image = renderer
        .render_to_image(&hw, &look, hw.visible.width, hw.visible.height)
        .unwrap();
    let (median, p99) = compare(&image, &sw, &look, None);
    eprintln!("neutral: median error {median:.2}/255, p99 {p99:.2}/255");
    assert!(median <= 1.0 && p99 <= 4.0, "median {median} p99 {p99}");

    // Timing: draw + present-free readback is not representative; time the draws only.
    let t = Instant::now();
    for _ in 0..50 {
        renderer.render_to_image(&hw, &look, 960, 540).unwrap();
    }
    eprintln!(
        "render+readback 960x540: {:.2} ms each",
        t.elapsed().as_secs_f64() * 1000.0 / 50.0
    );
}

#[test]
fn creative_log_lut_matches_cpu() {
    let (Some(dev), Some(proxy), Some(lut_path)) = (
        device(),
        media("iphone/Proxy/A001_06150832_C075.mov"),
        media("luts/Cinema Teal.cube"),
    ) else {
        return;
    };
    let CubeLut::ThreeD(lut) = CubeLut::load(&lut_path).unwrap() else {
        panic!("3D LUT")
    };
    let lut = Arc::new(lut);
    let sw_prefs = DecodePreferences {
        hardware: HardwarePreference::Avoid,
        max_threads: 4,
        keep_on_gpu: false,
        ..Default::default()
    };
    let sw = first_frame(&proxy, &sw_prefs, 10);
    let mut renderer = Renderer::new(dev).unwrap();
    let grade = GradeSettings {
        exposure_stops: 0.3,
        lut: Some(LutSetup {
            lut: lut.clone(),
            strength: 1.0,
            input: LutInput::SourceLog,
        }),
        ..Default::default()
    };
    let look = RenderLook {
        color: apple_log(),
        grade,
        rotation: 0,
        pixel_aspect: (1, 1),
        output: OutputEncoding::Rec709,
    };
    // The software frame goes through the CPU upload path.
    let image = renderer
        .render_to_image(&sw, &look, sw.visible.width, sw.visible.height)
        .unwrap();
    let (median, p99) = compare(&image, &sw, &look, Some(&lut));
    eprintln!("Cinema Teal: median error {median:.2}/255, p99 {p99:.2}/255");
    assert!(median <= 1.0 && p99 <= 5.0, "median {median} p99 {p99}");
}

#[test]
fn software_422_original_renders() {
    let (Some(dev), Some(orig)) = (device(), media("iphone/A001_06150834_C076.mov")) else {
        return;
    };
    let sw_prefs = DecodePreferences {
        hardware: HardwarePreference::Avoid,
        max_threads: 8,
        keep_on_gpu: false,
        ..Default::default()
    };
    let frame = first_frame(&orig, &sw_prefs, 0);
    assert_eq!(frame.layout.format, "yuv422p10le");
    let mut renderer = Renderer::new(dev).unwrap();
    // Portrait clip: rotation 90 gives a tall picture letterboxed into a wide target.
    let look = RenderLook {
        color: apple_log(),
        grade: GradeSettings::default(),
        rotation: 90,
        pixel_aspect: (1, 1),
        output: OutputEncoding::Rec709,
    };
    let t = Instant::now();
    let image = renderer.render_to_image(&frame, &look, 1600, 900).unwrap();
    eprintln!("4K 4:2:2 upload + render: {:?}", t.elapsed());
    // Left and right margins stay background; the middle has picture.
    let at = |x: u32, y: u32| &image.pixels[((y * image.width + x) * 4) as usize..][..3];
    assert_eq!(at(10, 450), &[0, 0, 0]);
    assert!(at(800, 450).iter().any(|&v| v > 10));
}

/// The viewer's encoding (the Rec.709 picture as a gamma 2.4 display shows it, re-encoded for
/// an sRGB monitor) matches the CPU mirror, on a hardware frame drawn zero-copy.
#[test]
fn viewer_encoding_for_srgb_monitors_matches_cpu() {
    let (Some(dev), Some(proxy)) = (device(), media("iphone/Proxy/A001_06150832_C075.mov")) else {
        return;
    };
    let gpu_prefs = DecodePreferences {
        hardware: HardwarePreference::Require,
        device: Some(dev.clone() as Arc<dyn GpuDevice>),
        ..Default::default()
    };
    let sw_prefs = DecodePreferences {
        hardware: HardwarePreference::Avoid,
        max_threads: 4,
        keep_on_gpu: false,
        ..Default::default()
    };
    let hw = first_frame(&proxy, &gpu_prefs, 20);
    let sw = first_frame(&proxy, &sw_prefs, 20);
    assert!(hw.is_gpu() && hw.pts == sw.pts);
    let mut renderer = Renderer::new(dev).unwrap();
    let viewer = RenderLook {
        color: apple_log(),
        grade: GradeSettings {
            exposure_stops: -0.4,
            ..Default::default()
        },
        rotation: 0,
        pixel_aspect: (1, 1),
        output: OutputEncoding::Rec709OnSrgbDisplay,
    };
    let image = renderer
        .render_to_image(&hw, &viewer, hw.visible.width, hw.visible.height)
        .unwrap();
    let (median, p99) = compare(&image, &sw, &viewer, None);
    eprintln!("sRGB-monitor viewer: median error {median:.2}/255, p99 {p99:.2}/255");
    assert!(median <= 1.0 && p99 <= 4.0, "median {median} p99 {p99}");
    // And it is a different picture from the plain Rec.709 signal (darker shadows), so the
    // comparison above isn't vacuous.
    let plain = RenderLook {
        output: OutputEncoding::Rec709,
        ..viewer.clone()
    };
    let rec709 = renderer
        .render_to_image(&hw, &plain, hw.visible.width, hw.visible.height)
        .unwrap();
    let sum = |img: &fc_gpu_d3d11::RgbaImage| img.pixels.iter().map(|&v| u64::from(v)).sum::<u64>();
    assert!(
        sum(&image) < sum(&rec709),
        "the viewer encoding darkens shadows and mids"
    );
}

/// A display LUT whose input domain differs per channel (the shader once used the red
/// channel's for all three) matches the CPU mirror, through the CPU upload path, for both
/// output encodings and a partial strength.
#[test]
fn lut_with_a_different_domain_per_channel_matches_cpu() {
    let (Some(dev), Some(proxy)) = (device(), media("iphone/Proxy/A001_06150832_C075.mov")) else {
        return;
    };
    let f = |[r, g, b]: [f64; 3]| [g * g, 0.2 + 0.5 * b, 1.0 - r];
    let lattice = fc_color::Lut3d::from_fn(17, f).unwrap();
    let domain = fc_color::lut::Domain {
        min: [0.0, -0.25, 0.1],
        max: [1.0, 1.25, 0.9],
    };
    let lut = Arc::new(fc_color::Lut3d::new(17, lattice.table().to_vec(), domain, None).unwrap());
    let sw_prefs = DecodePreferences {
        hardware: HardwarePreference::Avoid,
        max_threads: 4,
        keep_on_gpu: false,
        ..Default::default()
    };
    let sw = first_frame(&proxy, &sw_prefs, 10);
    let mut renderer = Renderer::new(dev).unwrap();
    for (output, strength) in [
        (OutputEncoding::Rec709, 1.0),
        (OutputEncoding::Rec709OnSrgbDisplay, 1.0),
        (OutputEncoding::Rec709, 0.4),
    ] {
        let grade = GradeSettings {
            lut: Some(LutSetup {
                lut: lut.clone(),
                strength,
                input: LutInput::Display,
            }),
            ..Default::default()
        };
        let look = RenderLook {
            color: apple_log(),
            grade,
            rotation: 0,
            pixel_aspect: (1, 1),
            output,
        };
        let image = renderer
            .render_to_image(&sw, &look, sw.visible.width, sw.visible.height)
            .unwrap();
        let (median, p99) = compare(&image, &sw, &look, Some(&lut));
        eprintln!(
            "per-channel domain, {output:?} at {strength}: median {median:.2}/255, p99 {p99:.2}/255"
        );
        assert!(
            median <= 1.0 && p99 <= 5.0,
            "{output:?} {strength}: median {median} p99 {p99}"
        );
    }
    // The same table over the unit domain renders differently: the domains are honored.
    let unit = Arc::new(
        fc_color::Lut3d::new(
            17,
            lattice.table().to_vec(),
            fc_color::lut::Domain::UNIT,
            None,
        )
        .unwrap(),
    );
    let render = |lut: &Arc<fc_color::Lut3d>, r: &mut Renderer| {
        let grade = GradeSettings {
            lut: Some(LutSetup {
                lut: lut.clone(),
                strength: 1.0,
                input: LutInput::Display,
            }),
            ..Default::default()
        };
        let look = RenderLook {
            color: apple_log(),
            grade,
            rotation: 0,
            pixel_aspect: (1, 1),
            output: OutputEncoding::Rec709,
        };
        r.render_to_image(&sw, &look, 320, 180).unwrap()
    };
    let (a, b) = (render(&lut, &mut renderer), render(&unit, &mut renderer));
    let differing = a
        .pixels
        .iter()
        .zip(&b.pixels)
        .filter(|(x, y)| x.abs_diff(**y) > 4)
        .count();
    assert!(
        differing > a.pixels.len() / 20,
        "only {differing} values differ"
    );
}

/// A renderer device without video support (the fallback of adapters that can't create one)
/// gets CPU frames, decoded on a separate device or in software, with the reason in the
/// session info. Never another device's textures: drawing those is undefined in the driver.
#[test]
fn device_without_video_gets_cpu_frames_gpu() {
    let Some(proxy) = media("iphone/Proxy/A001_06150832_C075.mov") else {
        return;
    };
    let dev = match D3d11Device::without_video(AdapterPreference::MinimumPower) {
        Ok(d) => d,
        Err(e) => return eprintln!("skipping: no Direct3D 11 device ({e})"),
    };
    assert!(!dev.supports_video());
    let prefs = DecodePreferences {
        hardware: HardwarePreference::Prefer,
        device: Some(dev.clone() as Arc<dyn GpuDevice>),
        ..Default::default()
    };
    let mut s = FfmpegProvider::new().open_video(&proxy, 0, &prefs).unwrap();
    let info = s.info().clone();
    eprintln!("{info:?}");
    assert!(
        !matches!(
            info.path,
            fc_media::DecodePath::Hardware {
                gpu_frames: true,
                ..
            }
        ),
        "{info:?}"
    );
    let reason = info.fallback_reason.clone().unwrap_or_default();
    assert!(reason.contains("video support"), "{info:?}");
    let mut renderer = Renderer::new(dev).unwrap();
    let look = RenderLook {
        color: apple_log(),
        grade: GradeSettings::default(),
        rotation: 0,
        pixel_aspect: (1, 1),
        output: OutputEncoding::Rec709,
    };
    for _ in 0..10 {
        let f = s.next_frame().unwrap().unwrap();
        assert!(
            !f.is_gpu(),
            "a GPU frame reached a renderer whose device can't decode"
        );
        renderer.render_to_image(&f, &look, 320, 180).unwrap();
    }
    assert_eq!(renderer.cached_decoder_views(), 0);
}

/// Frames a decoder made on its own device (no renderer device given) are refused by a
/// renderer on another device, with an error instead of a driver crash.
#[test]
fn frames_of_a_decoders_own_device_are_refused_gpu() {
    let (Some(dev), Some(proxy)) = (device(), media("iphone/Proxy/A001_06150832_C075.mov")) else {
        return;
    };
    let own_device = DecodePreferences {
        hardware: HardwarePreference::Prefer,
        keep_on_gpu: true,
        ..Default::default()
    };
    let frame = first_frame(&proxy, &own_device, 0);
    if !frame.is_gpu() {
        return eprintln!("skipping: no hardware decoder here");
    }
    let mut renderer = Renderer::new(dev).unwrap();
    let look = RenderLook {
        color: apple_log(),
        grade: GradeSettings::default(),
        rotation: 0,
        pixel_aspect: (1, 1),
        output: OutputEncoding::Rec709,
    };
    let err = renderer
        .render_to_image(&frame, &look, 320, 180)
        .unwrap_err();
    assert!(
        err.to_string().contains("another Direct3D 11 device"),
        "{err}"
    );
}

/// A dissolve between a hardware frame, sampled from the decoder's texture, and a software
/// frame of another moment of the same clip, one side through a creative LUT, matches the
/// CPU mirror within the footage limits: each side graded on its own, blended in the Rec.709
/// signal.
#[test]
fn footage_dissolve_matches_cpu() {
    use fc_gpu_d3d11::{Composition, FileInput, SideInput};
    use fc_render::{Finish, Group, Input, Side, place, source_params};
    let (Some(dev), Some(proxy), Some(lut_path)) = (
        device(),
        media("iphone/Proxy/A001_06150832_C075.mov"),
        media("luts/Cinema Teal.cube"),
    ) else {
        return;
    };
    let CubeLut::ThreeD(lut) = CubeLut::load(&lut_path).unwrap() else {
        panic!("3D LUT")
    };
    let lut = Arc::new(lut);
    let gpu_prefs = DecodePreferences {
        hardware: HardwarePreference::Require,
        device: Some(dev.clone() as Arc<dyn GpuDevice>),
        ..Default::default()
    };
    let sw_prefs = DecodePreferences {
        hardware: HardwarePreference::Avoid,
        max_threads: 4,
        keep_on_gpu: false,
        ..Default::default()
    };
    let hw = first_frame(&proxy, &gpu_prefs, 30);
    let sw_a = first_frame(&proxy, &sw_prefs, 30);
    let sw_b = first_frame(&proxy, &sw_prefs, 10);
    assert!(hw.is_gpu() && hw.pts == sw_a.pts);
    let (w, h) = (hw.visible.width, hw.visible.height);
    let color = apple_log();
    let ga = GradeSettings {
        lut: Some(LutSetup {
            lut: lut.clone(),
            strength: 1.0,
            input: LutInput::SourceLog,
        }),
        ..Default::default()
    };
    let gb = GradeSettings {
        exposure_stops: -0.3,
        ..Default::default()
    };
    let fit = |f: &VideoFrame| place(f.visible, (f.width, f.height), 0, (1, 1), (w, h)).fit;
    let groups = [Group::dissolve(
        Side::opaque(Input::File { fit: fit(&hw) }),
        Side::opaque(Input::File { fit: fit(&sw_b) }),
        [0.5, 0.5],
    )];
    let side = |frame, grade| {
        SideInput::File(FileInput {
            frame,
            lease: None,
            color: &color,
            grade,
            rotation: 0,
            pixel_aspect: (1, 1),
        })
    };
    let inputs = vec![[side(&hw, &ga), side(&sw_b, &gb)]];
    let c = Composition {
        groups: &groups,
        inputs: &inputs,
        width: w,
        height: h,
        finish: Finish::DELIVERY,
        matte: [0.0; 3],
    };
    let mut renderer = Renderer::new(dev).unwrap();
    renderer.begin_composition_rgba16(&c).unwrap();
    let mut out = Vec::new();
    renderer.finish_rgba16(&mut out).unwrap();

    // Each side's signal from the software frames' codes at the same pixel, limited to 0-1.
    let setup = PlaneSetup::for_layout(&sw_a.layout).unwrap();
    let chroma = (w / 2, h / setup.chroma_div.1);
    let identity = UvTransform::new(0, (1.0, 1.0));
    let pa = source_params(&setup, &color, &ga, identity, chroma).unwrap();
    let pb = source_params(&setup, &color, &gb, identity, chroma).unwrap();
    let codes = |f: &VideoFrame, x: usize, y: usize| {
        let FrameData::Cpu(planes) = &f.data else {
            panic!("cpu frame")
        };
        let cy = y / setup.chroma_div.1 as usize;
        [
            read_u16(planes.plane(0), planes.stride(0), x, y),
            read_u16(planes.plane(1), planes.stride(1), x / 2, cy),
            read_u16(planes.plane(2), planes.stride(2), x / 2, cy),
        ]
    };
    let mut errors = Vec::new();
    for gy in 0..32 {
        for gx in 0..32 {
            let x = ((gx * 2 + 1) * w as usize / 64) & !1;
            let y = ((gy * 2 + 1) * h as usize / 64) & !1;
            let a = cpu::grade(&pa, codes(&sw_a, x, y), Some(&lut));
            let b = cpu::grade(&pb, codes(&sw_b, x, y), None);
            let px = &out[(y * w as usize + x) * 4..][..3];
            for c in 0..3 {
                let expected = 0.5 * a[c].clamp(0.0, 1.0) + 0.5 * b[c].clamp(0.0, 1.0);
                errors.push((f32::from(px[c]) / 65535.0 - expected).abs() * 255.0);
            }
        }
    }
    errors.sort_by(f32::total_cmp);
    let (median, p99) = (errors[errors.len() / 2], errors[errors.len() * 99 / 100]);
    eprintln!("footage dissolve: median error {median:.2}/255, p99 {p99:.2}/255");
    assert!(median <= 1.0 && p99 <= 5.0, "median {median} p99 {p99}");
    assert_eq!(
        renderer.cached_decoder_views(),
        1,
        "the hardware side was sampled from its texture"
    );
}
