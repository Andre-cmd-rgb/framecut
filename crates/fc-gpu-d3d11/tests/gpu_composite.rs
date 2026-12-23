//! Compositing on the GPU against fc-render's CPU mirror, with synthetic frames (no footage):
//! single groups straight into the target, layered frames through the accumulator, the
//! viewer's finish, the direct path, upload rotation, the LUT and title caches, export
//! readback holding and releasing frames, device checks, and a frame plan built by
//! fc-playback. Needs a Direct3D 11 device (WARP will do). Offscreen only.
#![cfg(windows)]

mod common;

use std::any::Any;
use std::path::PathBuf;
use std::sync::Arc;

use fc_color::{BitDepth, Lut3d, ProfileRegistry, Range, YuvMatrix};
use fc_core::{FrameRate, MediaId, Time};
use fc_gpu_d3d11::{
    Composition, D3d11Device, FileInput, RenderError, Renderer, Resources, SideInput,
};
use fc_media::{
    ChromaSubsampling, ColorTags, CpuPlanes, DecodePath, FrameData, GpuApi, GpuSurface,
    NativeTexture, PixelLayout, Rect, VideoFrame, VideoSessionInfo,
};
use fc_playback::plan::{FramePool, TitleView};
use fc_render::cpu::{self, SideSample};
use fc_render::{
    ColorSetup, CompositeParams, Finish, GradeSettings, Group, Input, LutInput, LutSetup, Mix,
    OutputEncoding, PixelRect, PlaneSetup, RenderLook, ShaderParams, Shape, Side, place,
    source_params,
};
use fc_titles::{Pixels, TitleImage};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::{IUnknown_Vtbl, Interface};

use common::{device, skipped};

/// How the pictures these tests make up were decoded.
fn decoded() -> Arc<VideoSessionInfo> {
    Arc::new(VideoSessionInfo {
        provider: "test",
        decoder: "made up".into(),
        path: DecodePath::Software { threads: 1 },
        fallback_reason: None,
    })
}

const W: u32 = 64;
const H: u32 = 36;

const VIEWER: Finish = Finish {
    output: OutputEncoding::Rec709OnSrgbDisplay,
    dither_bits: Some(8),
};

// ----------------------------------------------------------------------------------------
// Synthetic frames, titles and looks
// ----------------------------------------------------------------------------------------

#[derive(Debug)]
struct Planes(Vec<(Vec<u8>, usize)>);

impl CpuPlanes for Planes {
    fn plane_count(&self) -> usize {
        self.0.len()
    }
    fn plane(&self, i: usize) -> &[u8] {
        self.0.get(i).map_or(&[], |p| &p.0)
    }
    fn stride(&self, i: usize) -> usize {
        self.0.get(i).map_or(0, |p| p.1)
    }
}

#[derive(Debug, Clone, Copy)]
enum Layout {
    /// 10-bit 4:2:0, two planes, codes in the high bits.
    P010,
    /// 8-bit 4:2:0, three planes.
    Yuv420p,
    /// 10-bit 4:2:2, three planes, codes in the low bits.
    Yuv422p10,
}

impl Layout {
    fn pixel_layout(self) -> PixelLayout {
        let (format, bit_depth, chroma) = match self {
            Layout::P010 => ("p010le", 10, ChromaSubsampling::Cs420),
            Layout::Yuv420p => ("yuv420p", 8, ChromaSubsampling::Cs420),
            Layout::Yuv422p10 => ("yuv422p10le", 10, ChromaSubsampling::Cs422),
        };
        PixelLayout {
            format: format.into(),
            bit_depth,
            chroma,
            planar: true,
            alpha: false,
        }
    }
}

fn whole(size: (u32, u32)) -> Rect {
    Rect {
        x: 0,
        y: 0,
        width: size.0,
        height: size.1,
    }
}

/// A CPU frame whose code values at luma pixel (x, y) are `codes(x, y)`; each chroma texel
/// takes the chroma codes of the top-left luma pixel of its area.
fn cpu_frame(
    layout: Layout,
    size: (u32, u32),
    visible: Rect,
    codes: impl Fn(u32, u32) -> [u16; 3],
) -> VideoFrame {
    let (w, h) = size;
    let pixel_layout = layout.pixel_layout();
    let setup = PlaneSetup::for_layout(&pixel_layout).unwrap();
    let (cw, ch) = setup.plane_size(1, w, h);
    let (dx, dy) = setup.chroma_div;
    let luma: Vec<u16> = (0..h)
        .flat_map(|y| (0..w).map(move |x| (x, y)))
        .map(|(x, y)| codes(x, y)[0])
        .collect();
    let chroma = |i: usize| -> Vec<u16> {
        (0..ch)
            .flat_map(|y| (0..cw).map(move |x| (x, y)))
            .map(|(x, y)| codes(x * dx, y * dy)[i])
            .collect()
    };
    let le16 = |v: &[u16], shift: u32| -> Vec<u8> {
        v.iter().flat_map(|c| (c << shift).to_le_bytes()).collect()
    };
    let planes = match layout {
        Layout::P010 => {
            let (cb, cr) = (chroma(1), chroma(2));
            let pairs: Vec<u16> = cb.iter().zip(&cr).flat_map(|(b, r)| [*b, *r]).collect();
            vec![
                (le16(&luma, 6), w as usize * 2),
                (le16(&pairs, 6), cw as usize * 4),
            ]
        }
        Layout::Yuv420p => {
            let bytes = |v: Vec<u16>| v.into_iter().map(|c| c as u8).collect::<Vec<u8>>();
            vec![
                (bytes(luma), w as usize),
                (bytes(chroma(1)), cw as usize),
                (bytes(chroma(2)), cw as usize),
            ]
        }
        Layout::Yuv422p10 => vec![
            (le16(&luma, 0), w as usize * 2),
            (le16(&chroma(1), 0), cw as usize * 2),
            (le16(&chroma(2), 0), cw as usize * 2),
        ],
    };
    VideoFrame {
        stream: 0,
        pts: Time::ZERO,
        duration: None,
        width: w,
        height: h,
        visible,
        layout: pixel_layout,
        color: ColorTags::UNKNOWN,
        data: FrameData::Cpu(Arc::new(Planes(planes))),
    }
}

fn flat(layout: Layout, size: (u32, u32), codes: [u16; 3]) -> VideoFrame {
    cpu_frame(layout, size, whole(size), move |_, _| codes)
}

fn color(id: &str, depth: BitDepth) -> ColorSetup {
    ColorSetup::from_profile(
        ProfileRegistry::with_builtins().get(id).unwrap(),
        Some(YuvMatrix::Bt709),
        Some(Range::Limited),
        depth,
    )
}

fn with_lut(lut: &Arc<Lut3d>, strength: f64, input: LutInput) -> GradeSettings {
    GradeSettings {
        lut: Some(LutSetup {
            lut: lut.clone(),
            strength,
            input,
        }),
        ..Default::default()
    }
}

fn lut_a() -> Arc<Lut3d> {
    Arc::new(Lut3d::from_fn(17, |[r, g, b]| [0.8 * g + 0.1, b, r * r]).unwrap())
}

fn lut_b() -> Arc<Lut3d> {
    Arc::new(Lut3d::from_fn(9, |[r, g, b]| [1.0 - 0.7 * r, 0.5 * g + 0.25, b]).unwrap())
}

/// A premultiplied title crop with every coverage from transparent to opaque.
fn title_image(crop: PixelRect, tint: [f32; 3]) -> Arc<TitleImage> {
    let mut pixels = Vec::with_capacity(crop.width as usize * crop.height as usize * 4);
    for y in 0..crop.height {
        for x in 0..crop.width {
            let a = ((x + 3 * y) % 17) as f32 / 16.0;
            let code = |v: f32| (v * 65535.0).round() as u16;
            pixels.extend([
                code(a * tint[0]),
                code(a * tint[1] * x as f32 / crop.width as f32),
                code(a * tint[2]),
                code(a),
            ]);
        }
    }
    Arc::new(TitleImage {
        frame_width: W,
        frame_height: H,
        x: crop.x as u32,
        y: crop.y as u32,
        width: crop.width,
        height: crop.height,
        pixels: Pixels::Rgba16(pixels),
    })
}

fn title_view(image: &Arc<TitleImage>) -> TitleView<'_> {
    let Pixels::Rgba16(pixels) = &image.pixels else {
        panic!("RGBA16")
    };
    TitleView {
        crop: PixelRect {
            x: image.x as i32,
            y: image.y as i32,
            width: image.width,
            height: image.height,
        },
        pixels,
        image,
    }
}

fn texel(image: &TitleImage, x: u32, y: u32) -> [u16; 4] {
    let Pixels::Rgba16(p) = &image.pixels else {
        panic!("RGBA16")
    };
    let i = (y * image.width + x) as usize * 4;
    [p[i], p[i + 1], p[i + 2], p[i + 3]]
}

// ----------------------------------------------------------------------------------------
// Frames to composite, and what the CPU mirror makes of them
// ----------------------------------------------------------------------------------------

/// Code values a file side reads at a luma and a chroma uv, or `None` where the GPU's
/// filtering would blend two regions of a pattern (such pixels aren't compared).
type Codes<'a> = &'a dyn Fn([f32; 2], [f32; 2]) -> Option<[f32; 3]>;

#[derive(Clone, Copy)]
enum Src<'a> {
    None,
    Solid([f32; 3]),
    File {
        frame: &'a VideoFrame,
        color: &'a ColorSetup,
        grade: &'a GradeSettings,
        rotation: u16,
        aspect: (u32, u32),
        codes: Codes<'a>,
    },
    Title(&'a Arc<TitleImage>),
}

fn file<'a>(
    frame: &'a VideoFrame,
    color: &'a ColorSetup,
    grade: &'a GradeSettings,
    codes: Codes<'a>,
) -> Src<'a> {
    Src::File {
        frame,
        color,
        grade,
        rotation: 0,
        aspect: (1, 1),
        codes,
    }
}

/// A frame: groups bottom first with what each side shows.
struct Case<'a> {
    canvas: (u32, u32),
    matte: [f32; 3],
    finish: Finish,
    groups: Vec<Group>,
    srcs: Vec<[Src<'a>; 2]>,
}

impl<'a> Case<'a> {
    fn new(matte: [f32; 3], finish: Finish) -> Case<'a> {
        Case {
            canvas: (W, H),
            matte,
            finish,
            groups: Vec::new(),
            srcs: Vec::new(),
        }
    }

    fn side(&self, src: &Src<'a>, opacity: f32) -> Side {
        let input = match *src {
            Src::None => Input::Nothing,
            Src::Solid(rgb) => Input::Solid(rgb),
            Src::File {
                frame,
                rotation,
                aspect,
                ..
            } => Input::File {
                fit: place(
                    frame.visible,
                    (frame.width, frame.height),
                    rotation,
                    aspect,
                    self.canvas,
                )
                .fit,
            },
            Src::Title(image) => Input::Title {
                crop: title_view(image).crop,
            },
        };
        Side::new(input, opacity)
    }

    fn push(mut self, mix: Mix, a: (Src<'a>, f32), b: (Src<'a>, f32)) -> Case<'a> {
        let group = Group {
            a: self.side(&a.0, a.1),
            b: self.side(&b.0, b.1),
            mix,
        };
        self.groups.push(group);
        self.srcs.push([a.0, b.0]);
        self
    }

    fn single(self, a: Src<'a>, opacity: f32) -> Case<'a> {
        self.push(Mix::Single, (a, opacity), (Src::None, 0.0))
    }

    fn inputs(&self) -> Vec<[SideInput<'a>; 2]> {
        self.srcs
            .iter()
            .map(|sides| {
                sides.map(|s| match s {
                    Src::None | Src::Solid(_) => SideInput::Nothing,
                    Src::File {
                        frame,
                        color,
                        grade,
                        rotation,
                        aspect,
                        ..
                    } => SideInput::File(FileInput {
                        frame,
                        lease: None,
                        color,
                        grade,
                        rotation,
                        pixel_aspect: aspect,
                    }),
                    Src::Title(image) => SideInput::Title(title_view(image)),
                })
            })
            .collect()
    }

    fn shape(&self) -> Shape {
        fc_render::shape(&self.groups)
    }

    /// A file side's compositing parameters, as the renderer builds them.
    fn source(&self, src: &Src<'a>) -> Option<ShaderParams> {
        let Src::File {
            frame,
            color,
            grade,
            rotation,
            aspect,
            ..
        } = *src
        else {
            return None;
        };
        let setup = PlaneSetup::for_layout(&frame.layout).unwrap();
        let tex = (frame.width, frame.height);
        let uv = place(frame.visible, tex, rotation, aspect, self.canvas).uv;
        Some(source_params(&setup, color, grade, uv, tex).unwrap())
    }

    /// The group's premultiplied color at `pixel`, or `None` where a pattern is ambiguous.
    fn l(
        &self,
        i: usize,
        p: &CompositeParams,
        sources: &[Option<ShaderParams>; 2],
        pixel: (u32, u32),
    ) -> Option<[f32; 4]> {
        let mut c = [[0.0f32; 4]; 2];
        for s in 0..2 {
            c[s] = match (&self.srcs[i][s], p.reads(s)) {
                (Src::File { grade, codes, .. }, true) => {
                    let source = sources[s].as_ref().unwrap();
                    let lut = grade
                        .lut
                        .as_ref()
                        .filter(|l| l.strength > 0.0)
                        .map(|l| &*l.lut);
                    let at = match cpu::source_uv(p, s, source, pixel) {
                        Some((luma, chroma)) => codes(luma, chroma)?,
                        None => [0.0; 3],
                    };
                    cpu::side(
                        p,
                        s,
                        pixel,
                        SideSample::File {
                            source,
                            lut,
                            codes: &|_: [f32; 2], _: [f32; 2]| at,
                        },
                    )
                }
                (Src::Title(image), true) => {
                    cpu::side(p, s, pixel, SideSample::Title(&|x, y| texel(image, x, y)))
                }
                _ => cpu::side(p, s, pixel, SideSample::Params),
            };
        }
        Some(cpu::group(p, c[0], c[1]))
    }

    /// What the target should hold at every pixel (`None`: not compared), before
    /// quantization and without dither.
    fn expected(&self) -> Vec<Option<[f32; 3]>> {
        let params: Vec<CompositeParams> = self
            .groups
            .iter()
            .map(|g| CompositeParams::group(g, self.matte, self.finish).unwrap())
            .collect();
        let sources: Vec<[Option<ShaderParams>; 2]> = self
            .srcs
            .iter()
            .map(|s| [self.source(&s[0]), self.source(&s[1])])
            .collect();
        let finish = CompositeParams::finish_only(self.finish).unwrap();
        let shape = self.shape();
        let (w, h) = self.canvas;
        let mut out = Vec::with_capacity((w * h) as usize);
        for y in 0..h {
            for x in 0..w {
                let pixel = (x, y);
                let signal = match shape {
                    Shape::Single { group } => self
                        .l(group, &params[group], &sources[group], pixel)
                        .map(|l| [l[0], l[1], l[2]]),
                    Shape::Layered => {
                        let mut acc = Some([0.0f32, 0.0, 0.0, 1.0]);
                        for (i, g) in self.groups.iter().enumerate() {
                            if g.contributes() {
                                acc = acc.and_then(|d| {
                                    Some(
                                        cpu::over(self.l(i, &params[i], &sources[i], pixel)?, d)
                                            .map(cpu::half),
                                    )
                                });
                            }
                        }
                        acc.map(|a| [a[0], a[1], a[2]])
                    }
                    other => panic!("the mirror composites only: {other:?}"),
                };
                out.push(signal.map(|s| cpu::finish(&finish, s).map(|v| v.clamp(0.0, 1.0))));
            }
        }
        out
    }
}

/// Renders `c` for export (16-bit readback) and returns its pixels.
fn render16(r: &mut Renderer, c: &Composition<'_>) -> Vec<u16> {
    r.begin_composition_rgba16(c).unwrap();
    let mut out = Vec::new();
    r.finish_rgba16(&mut out).unwrap();
    out
}

/// One binary16 step at `v` (the accumulator's resolution there).
fn half_step(v: f32) -> f32 {
    let e = v.abs().max(f32::powi(2.0, -14)).log2().floor() as i32;
    f32::powi(2.0, e - 10)
}

/// Compares 16-bit pixels with the mirror; `blended` allows one more binary16 step for the
/// accumulator's rounding. Returns the worst error.
fn compare16(got: &[u16], want: &[Option<[f32; 3]>], blended: bool, what: &str) -> f32 {
    let mut worst = (0.0f32, 0usize, 0usize, 0.0f32, 0.0f32);
    let mut excess = 0.0f32;
    let mut compared = 0;
    for (i, w) in want.iter().enumerate() {
        let Some(w) = w else { continue };
        compared += 1;
        assert_eq!(got[i * 4 + 3], 65535, "{what}: alpha at pixel {i}");
        for c in 0..3 {
            let g = f32::from(got[i * 4 + c]) / 65535.0;
            let err = (g - w[c]).abs();
            let tol = 2.0 / 1023.0 + if blended { half_step(w[c]) } else { 0.0 };
            if err > worst.0 {
                worst = (err, i, c, g, w[c]);
            }
            excess = excess.max(err - tol);
        }
    }
    let (err, i, c, g, w) = worst;
    eprintln!(
        "{what}: {compared} pixels, worst error {:.3}/1023 (pixel {i} channel {c}: GPU {g}, CPU {w})",
        err * 1023.0
    );
    assert!(compared * 2 > want.len(), "{what}: too few pixels compared");
    assert!(
        excess <= 0.0,
        "{what}: pixel {} ({}, {}) channel {c}: GPU {g} vs CPU {w}",
        i,
        i as u32 % W,
        i as u32 / W
    );
    err
}

fn always(codes: [u16; 3]) -> impl Fn([f32; 2], [f32; 2]) -> Option<[f32; 3]> {
    move |_, _| Some(codes.map(f32::from))
}

// ----------------------------------------------------------------------------------------
// Pixels
// ----------------------------------------------------------------------------------------

#[test]
fn single_groups_match_the_cpu_mirror() {
    let Some(dev) = device() else { return };
    let mut r = Renderer::new(dev).unwrap();
    let (la, lb) = (lut_a(), lut_b());
    let log = color("apple-log", BitDepth::TEN);
    let rec709_8 = color("rec709", BitDepth::EIGHT);
    let (grade_a, grade_b) = (
        with_lut(&la, 0.8, LutInput::SourceLog),
        with_lut(&lb, 1.0, LutInput::Display),
    );
    let neutral = GradeSettings::default();

    let codes_a = [420u16, 480, 560];
    let a = flat(Layout::P010, (W, H), codes_a);
    let a_codes = always(codes_a);
    // A portrait 4:3-pixel picture shown rotated: its left half (light) becomes the top.
    let (bw, bh) = (24, 32);
    let b = cpu_frame(Layout::Yuv420p, (bw, bh), whole((bw, bh)), |x, _| {
        if x < bw / 2 {
            [180, 110, 150]
        } else {
            [60, 110, 150]
        }
    });
    let b_codes = |luma: [f32; 2], _: [f32; 2]| {
        let x = luma[0] * bw as f32;
        let half = (bw / 2) as f32;
        if x < half - 1.0 {
            Some([180.0, 110.0, 150.0])
        } else if x > half + 1.0 {
            Some([60.0, 110.0, 150.0])
        } else {
            None
        }
    };
    let b_src = Src::File {
        frame: &b,
        color: &rec709_8,
        grade: &grade_b,
        rotation: 90,
        aspect: (4, 3),
        codes: &b_codes,
    };
    let crop = PixelRect {
        x: 9,
        y: 22,
        width: 30,
        height: 9,
    };
    let title = title_image(crop, [0.95, 0.8, 0.3]);
    let a_src = file(&a, &log, &grade_a, &a_codes);
    let a_plain = file(&a, &log, &neutral, &a_codes);

    let cases: Vec<(&str, Case)> = vec![
        (
            "dissolve of two solids",
            Case::new([0.0; 3], Finish::DELIVERY).push(
                Mix::Dissolve {
                    weights: [0.3, 0.7],
                },
                (Src::Solid([0.9, 0.2, 0.1]), 1.0),
                (Src::Solid([0.1, 0.5, 0.8]), 1.0),
            ),
        ),
        (
            "dip at its turn",
            Case::new([0.0; 3], Finish::DELIVERY).push(
                Mix::Dip {
                    weights: [0.0, 0.0],
                    rgb: [1.0, 1.0, 1.0],
                },
                (a_plain, 1.0),
                (Src::None, 0.0),
            ),
        ),
        (
            "dip between a file and a solid",
            Case::new([0.0; 3], Finish::DELIVERY).push(
                Mix::Dip {
                    weights: [0.5, 0.25],
                    rgb: [1.0, 0.9, 0.8],
                },
                (a_src, 1.0),
                (Src::Solid([0.2, 0.3, 0.4]), 0.8),
            ),
        ),
        (
            "translucent file",
            Case::new([0.0; 3], Finish::DELIVERY).single(a_src, 0.6),
        ),
        (
            "dissolve of two graded files in different layouts, one rotated and anamorphic",
            Case::new([0.1, 0.12, 0.14], Finish::DELIVERY).push(
                Mix::Dissolve {
                    weights: [0.4, 0.6],
                },
                (a_src, 1.0),
                (b_src, 1.0),
            ),
        ),
        (
            "title alone",
            Case::new([0.0; 3], Finish::DELIVERY).single(Src::Title(&title), 0.8),
        ),
    ];
    for (what, case) in &cases {
        assert!(
            matches!(case.shape(), Shape::Single { .. }),
            "{what}: {:?}",
            case.shape()
        );
        let inputs = case.inputs();
        let c = Composition {
            groups: &case.groups,
            inputs: &inputs,
            width: W,
            height: H,
            finish: case.finish,
            matte: case.matte,
        };
        let got = render16(&mut r, &c);
        compare16(&got, &case.expected(), false, what);
    }
    // The rotated side shows its left half on top: light above, dark below, inside its fit.
    let fit = place(b.visible, (bw, bh), 90, (4, 3), (W, H)).fit;
    assert_eq!(
        fit,
        PixelRect {
            x: 14,
            y: 0,
            width: 36,
            height: 36
        }
    );
    // Single groups draw straight into the target: no accumulator was ever made.
    assert_eq!(r.resources().accumulator_bytes, 0);
}

#[test]
fn layered_frames_match_the_cpu_mirror_within_a_half_step() {
    let Some(dev) = device() else { return };
    let mut r = Renderer::new(dev).unwrap();
    let log = color("apple-log", BitDepth::TEN);
    let la = lut_a();
    let grade = with_lut(&la, 1.0, LutInput::SourceLog);
    let codes = [500u16, 470, 560];
    let a = flat(Layout::Yuv422p10, (48, 36), codes);
    let a_codes = always(codes);
    let t1 = title_image(
        PixelRect {
            x: 6,
            y: 24,
            width: 40,
            height: 8,
        },
        [0.9, 0.9, 0.9],
    );
    let t2 = title_image(
        PixelRect {
            x: 30,
            y: 4,
            width: 20,
            height: 12,
        },
        [0.2, 0.6, 1.0],
    );
    for (finish, matte) in [
        (Finish::DELIVERY, [0.0; 3]),
        (
            VIEWER,
            fc_render::matte_for([0.06, 0.06, 0.065], VIEWER.output).unwrap(),
        ),
    ] {
        let case = Case::new(matte, finish)
            // A pillarboxed file at the bottom, over the matte.
            .single(file(&a, &log, &grade, &a_codes), 1.0)
            // A translucent red solid.
            .single(Src::Solid([1.0, 0.2, 0.1]), 0.4)
            // A transition from a title to a translucent solid.
            .push(
                Mix::Dissolve {
                    weights: [0.7, 0.3],
                },
                (Src::Title(&t1), 0.9),
                (Src::Solid([0.1, 0.3, 0.9]), 0.5),
            )
            // A title dipping to white.
            .push(
                Mix::Dip {
                    weights: [0.5, 0.0],
                    rgb: [1.0; 3],
                },
                (Src::Title(&t2), 1.0),
                (Src::None, 0.0),
            )
            // A title alone, limited to its crop.
            .single(Src::Title(&t1), 0.6);
        assert_eq!(case.shape(), Shape::Layered);
        let inputs = case.inputs();
        let c = Composition {
            groups: &case.groups,
            inputs: &inputs,
            width: W,
            height: H,
            finish,
            matte,
        };
        if finish == Finish::DELIVERY {
            let got = render16(&mut r, &c);
            compare16(&got, &case.expected(), true, "layered, delivery");
            assert_eq!(r.resources().accumulator_bytes, (W * H * 8) as usize);
        } else {
            let image = r.render_composition_to_image(&c).unwrap();
            compare8(&image.pixels, &case.expected(), "layered, viewer");
        }
    }
}

/// Compares 8-bit dithered pixels with the mirror: within the dither's one step plus
/// rounding, and centered. Returns the mean signed error in steps.
fn compare8(got: &[u8], want: &[Option<[f32; 3]>], what: &str) -> f32 {
    let (mut worst, mut sum, mut n) = (0.0f32, 0.0f32, 0u32);
    for (i, w) in want.iter().enumerate() {
        let Some(w) = w else { continue };
        assert_eq!(got[i * 4 + 3], 255, "{what}: alpha");
        for c in 0..3 {
            let err = f32::from(got[i * 4 + c]) - w[c] * 255.0;
            worst = worst.max(err.abs());
            sum += err;
            n += 1;
        }
    }
    let mean = sum / n as f32;
    eprintln!("{what}: worst error {worst:.2}/255, mean {mean:.3}/255");
    assert!(worst <= 2.0, "{what}: worst error {worst}/255");
    assert!(mean.abs() <= 0.35, "{what}: mean error {mean}/255");
    mean
}

#[test]
fn the_viewer_finish_converts_after_blending_and_dithers_once() {
    let Some(dev) = device() else { return };
    let mut r = Renderer::new(dev).unwrap();
    // Half white over black for an sRGB monitor: the monitor's value of a 0.5 signal, not
    // half of the monitor's white.
    let case = Case::new([0.0; 3], VIEWER).push(
        Mix::Dissolve {
            weights: [0.5, 0.5],
        },
        (Src::Solid([1.0; 3]), 1.0),
        (Src::Solid([0.0; 3]), 1.0),
    );
    let inputs = case.inputs();
    let c = Composition {
        groups: &case.groups,
        inputs: &inputs,
        width: W,
        height: H,
        finish: VIEWER,
        matte: [0.0; 3],
    };
    let image = r.render_composition_to_image(&c).unwrap();
    let want = case.expected();
    compare8(&image.pixels, &want, "half white for an sRGB monitor");
    let shown = want[0].unwrap()[0];
    assert!((shown - 0.5).abs() > 0.02, "{shown}");
    // The dither is there: a flat signal between two codes shows both.
    let mut values: Vec<u8> = image.pixels.iter().step_by(4).copied().collect();
    values.sort_unstable();
    values.dedup();
    assert!(values.len() >= 2, "no dither: {values:?}");
    assert!(values.len() <= 3, "more than one step of noise: {values:?}");
}

// ----------------------------------------------------------------------------------------
// The direct path
// ----------------------------------------------------------------------------------------

/// A shader-readable NV12 texture array, like a decoder's surface pool.
#[derive(Debug)]
struct Surface(ID3D11Texture2D);

// SAFETY: Direct3D 11 resources are free-threaded.
unsafe impl Send for Surface {}
unsafe impl Sync for Surface {}

// SAFETY: `native` is the texture this surface holds a reference to.
unsafe impl GpuSurface for Surface {
    fn api(&self) -> GpuApi {
        GpuApi::D3D11
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn native(&self) -> NativeTexture {
        NativeTexture {
            handle: self.0.as_raw(),
            slice: 0,
        }
    }
}

fn nv12_pool(dev: &D3d11Device) -> Option<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: W,
        Height: H,
        MipLevels: 1,
        ArraySize: 2,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut tex = None;
    // SAFETY: valid descriptor, no initial data.
    match unsafe {
        dev.raw_device()
            .CreateTexture2D(&desc, None, Some(&mut tex))
    } {
        Ok(()) => tex,
        Err(e) => {
            skipped(format_args!(
                "the decoder texture cases: NV12 is not shader-readable here ({e})"
            ));
            None
        }
    }
}

fn gpu_frame(texture: &ID3D11Texture2D) -> VideoFrame {
    VideoFrame {
        stream: 0,
        pts: Time::ZERO,
        duration: None,
        width: W,
        height: H,
        visible: whole((W, H)),
        layout: PixelLayout {
            format: "nv12".into(),
            bit_depth: 8,
            chroma: ChromaSubsampling::Cs420,
            planar: true,
            alpha: false,
        },
        color: ColorTags::UNKNOWN,
        data: FrameData::Gpu(Arc::new(Surface(texture.clone()))),
    }
}

/// The public reference count of a COM object.
fn refs(object: &impl Interface) -> u32 {
    let raw = object.as_raw();
    // SAFETY: `raw` is a live COM object; AddRef and Release are balanced.
    unsafe {
        let vtable = &**(raw as *const *const IUnknown_Vtbl);
        (vtable.AddRef)(raw);
        (vtable.Release)(raw)
    }
}

#[test]
fn one_opaque_file_draws_directly_with_todays_bytes() {
    let Some(dev) = device() else { return };
    let mut r = Renderer::new(dev.clone()).unwrap();
    let log = color("apple-log", BitDepth::TEN);
    let la = lut_a();
    let grade = with_lut(&la, 0.7, LutInput::SourceLog);
    let codes = always([400, 500, 530]);
    let cpu = flat(Layout::P010, (40, 30), [400, 500, 530]);
    let pool = nv12_pool(&dev);
    let gpu = pool.as_ref().map(gpu_frame);
    let nv12 = color("rec709", BitDepth::EIGHT);
    let mut frames = vec![(&cpu, &log)];
    frames.extend(gpu.as_ref().map(|f| (f, &nv12)));
    for (frame, color) in frames {
        for finish in [
            Finish::DELIVERY,
            Finish {
                output: OutputEncoding::Linear,
                dither_bits: None,
            },
        ] {
            // The incoming side of a dissolve that has finished: one file at full weight.
            let case = Case::new([0.0; 3], finish).push(
                Mix::Dissolve {
                    weights: [0.0, 1.0],
                },
                (Src::Solid([1.0, 0.0, 0.0]), 1.0),
                (file(frame, color, &grade, &codes), 1.0),
            );
            assert_eq!(case.shape(), Shape::Direct { group: 0, side: 1 });
            let inputs = case.inputs();
            let c = Composition {
                groups: &case.groups,
                inputs: &inputs,
                width: W,
                height: H,
                finish,
                matte: [0.0; 3],
            };
            let got = render16(&mut r, &c);
            let look = RenderLook {
                color: color.clone(),
                grade: grade.clone(),
                rotation: 0,
                pixel_aspect: (1, 1),
                output: finish.output,
            };
            let mut today = Vec::new();
            r.render_to_rgba16(frame, &look, W, H, &mut today).unwrap();
            assert!(
                got == today,
                "the direct path changed its bytes ({:?})",
                finish.output
            );
        }
    }
    // No intermediate texture, no compositing state.
    assert_eq!(r.resources().accumulator_bytes, 0);

    // The visible origin is honored: a picture inside padding shows none of the padding.
    let padded = cpu_frame(
        Layout::P010,
        (40, 30),
        Rect {
            x: 4,
            y: 2,
            width: 32,
            height: 18,
        },
        |x, y| {
            let inside = (4..36).contains(&x) && (2..20).contains(&y);
            [if inside { 700 } else { 100 }, 512, 512]
        },
    );
    let look = RenderLook {
        color: log.clone(),
        grade: GradeSettings::default(),
        rotation: 0,
        pixel_aspect: (1, 1),
        output: OutputEncoding::Rec709,
    };
    let image = r.render_to_image16(&padded, &look, 32, 18).unwrap();
    let inside = r
        .render_to_image16(
            &flat(Layout::P010, (32, 18), [700, 512, 512]),
            &look,
            32,
            18,
        )
        .unwrap();
    let outside = r
        .render_to_image16(
            &flat(Layout::P010, (32, 18), [100, 512, 512]),
            &look,
            32,
            18,
        )
        .unwrap();
    let differ = |a: &[u16], b: &[u16]| {
        a.iter()
            .zip(b)
            .map(|(x, y)| x.abs_diff(*y))
            .max()
            .unwrap_or(0)
    };
    // Filtering identical texels may round differently by a code or two; the padding's
    // luma would be thousands of codes away.
    assert!(
        differ(&image.pixels, &inside.pixels) <= 2,
        "the padding shows through"
    );
    assert!(differ(&outside.pixels, &inside.pixels) > 1000);
}

/// Hardware decoders put pictures on larger surfaces (1080 lines of 1088, 2160 of 2176) and
/// leave anything in the rest, often zeros, which are a strong green. The filter reaches half a
/// texel over the picture's edge: for chroma already at the picture's own size.
#[test]
fn what_lies_around_the_picture_on_its_surface_never_shows() {
    let Some(dev) = device() else { return };
    let mut r = Renderer::new(dev).unwrap();
    let look = |rotation| RenderLook {
        color: color("apple-log", BitDepth::TEN),
        grade: GradeSettings::default(),
        rotation,
        pixel_aspect: (1, 1),
        output: OutputEncoding::Rec709,
    };
    // A picture of 32x18 with a gradient, alone and on a surface with zeros around it.
    let picture = |x: u32, y: u32| [400 + x as u16 * 4, 480 + y as u16 * 2, 540 - x as u16];
    let origins = [(0, 0), (4, 2)];
    for layout in [Layout::P010, Layout::Yuv420p, Layout::Yuv422p10] {
        let picture = |x: u32, y: u32| match layout {
            Layout::Yuv420p => picture(x, y).map(|c| c / 4),
            _ => picture(x, y),
        };
        let alone = cpu_frame(layout, (32, 18), whole((32, 18)), picture);
        for (left, top) in origins {
            let visible = Rect {
                x: left,
                y: top,
                width: 32,
                height: 18,
            };
            let padded = cpu_frame(layout, (48, 32), visible, |x, y| {
                let inside = (left..left + 32).contains(&x) && (top..top + 18).contains(&y);
                if inside {
                    picture(x - left, y - top)
                } else {
                    [0; 3]
                }
            });
            for rotation in [0, 90, 180, 270] {
                // Smaller, at its own size and larger.
                for (n, d) in [(1, 2), (1, 1), (2, 1), (5, 2)] {
                    let (w, h) = (32 * n / d, 18 * n / d);
                    let (w, h) = if rotation % 180 == 90 { (h, w) } else { (w, h) };
                    let look = look(rotation);
                    let want = r.render_to_image16(&alone, &look, w, h).unwrap().pixels;
                    let got = r.render_to_image16(&padded, &look, w, h).unwrap().pixels;
                    let off = got.iter().zip(&want).map(|(a, b)| a.abs_diff(*b)).max();
                    // A step of 10 bits is 64: the filter's weights round differently.
                    assert!(
                        off <= Some(256),
                        "{layout:?} at {left},{top} turned {rotation} to {w}x{h}: {off:?}"
                    );
                }
            }
        }
    }
}

// ----------------------------------------------------------------------------------------
// Uploads, LUTs and titles
// ----------------------------------------------------------------------------------------

#[test]
fn two_software_sides_upload_into_their_own_rotating_textures() {
    let Some(dev) = device() else { return };
    let mut r = Renderer::new(dev).unwrap();
    let rec = color("rec709", BitDepth::TEN);
    let neutral = GradeSettings::default();
    let pairs = [
        ([300u16, 512, 512], [800u16, 512, 512]),
        ([700, 400, 600], [200, 600, 400]),
        ([500, 512, 512], [600, 512, 512]),
    ];
    let mut made = Vec::new();
    for (i, (ca, cb)) in pairs.into_iter().enumerate() {
        // Same layout and size on both sides: one shared texture would show B twice.
        let (a, b) = (
            flat(Layout::P010, (W, H), ca),
            flat(Layout::P010, (W, H), cb),
        );
        let (ka, kb) = (always(ca), always(cb));
        let case = Case::new([0.0; 3], Finish::DELIVERY).push(
            Mix::Dissolve {
                weights: [0.5, 0.5],
            },
            (file(&a, &rec, &neutral, &ka), 1.0),
            (file(&b, &rec, &neutral, &kb), 1.0),
        );
        let inputs = case.inputs();
        let c = Composition {
            groups: &case.groups,
            inputs: &inputs,
            width: W,
            height: H,
            finish: Finish::DELIVERY,
            matte: [0.0; 3],
        };
        let got = render16(&mut r, &c);
        compare16(&got, &case.expected(), false, &format!("frame {i}"));
        let res = r.resources();
        made.push((res.upload_sets, res.upload_sets_made));
    }
    // Two sets per frame; the next frame writes two others (the last frame's may still be
    // read); the third reuses the first two.
    assert_eq!(made, [(2, 2), (4, 4), (4, 4)]);

    // A picture on both sides of one frame is uploaded once.
    let a = flat(Layout::P010, (W, H), [300, 512, 512]);
    let ka = always([300, 512, 512]);
    let case = Case::new([0.0; 3], Finish::DELIVERY).push(
        Mix::Dissolve {
            weights: [0.5, 0.5],
        },
        (file(&a, &rec, &neutral, &ka), 1.0),
        (file(&a, &rec, &neutral, &ka), 0.5),
    );
    let inputs = case.inputs();
    let c = Composition {
        groups: &case.groups,
        inputs: &inputs,
        width: W,
        height: H,
        finish: Finish::DELIVERY,
        matte: [0.0; 3],
    };
    r.begin_composition_rgba16(&c).unwrap();
    let mut out = Vec::new();
    r.finish_rgba16(&mut out).unwrap();
    compare16(&out, &case.expected(), false, "one picture on both sides");
    assert_eq!(r.resources().upload_sets_made, 4);
}

#[test]
fn a_dissolve_between_two_grades_keeps_both_luts_resident() {
    let Some(dev) = device() else { return };
    let mut r = Renderer::new(dev).unwrap();
    let log = color("apple-log", BitDepth::TEN);
    let (la, lb) = (lut_a(), lut_b());
    let (ga, gb) = (
        with_lut(&la, 1.0, LutInput::SourceLog),
        with_lut(&lb, 0.9, LutInput::Display),
    );
    let (a, b) = (
        flat(Layout::P010, (W, H), [450, 470, 560]),
        flat(Layout::P010, (W, H), [600, 560, 470]),
    );
    let (ka, kb) = (always([450, 470, 560]), always([600, 560, 470]));
    for step in 0..6 {
        let w = step as f32 / 5.0;
        let case = Case::new([0.0; 3], Finish::DELIVERY).push(
            Mix::Dissolve {
                weights: [1.0 - w, w],
            },
            (file(&a, &log, &ga, &ka), 1.0),
            (file(&b, &log, &gb, &kb), 1.0),
        );
        let inputs = case.inputs();
        let c = Composition {
            groups: &case.groups,
            inputs: &inputs,
            width: W,
            height: H,
            finish: Finish::DELIVERY,
            matte: [0.0; 3],
        };
        let got = render16(&mut r, &c);
        if matches!(case.shape(), Shape::Single { .. }) {
            compare16(&got, &case.expected(), false, &format!("dissolve at {w}"));
        }
    }
    let res = r.resources();
    assert_eq!((res.luts, res.lut_uploads), (2, 2), "{res:?}");
    // The outgoing side alone afterwards, on the direct path: still resident.
    let look = RenderLook {
        color: log.clone(),
        grade: ga.clone(),
        rotation: 0,
        pixel_aspect: (1, 1),
        output: OutputEncoding::Rec709,
    };
    r.render_to_image(&a, &look, W, H).unwrap();
    assert_eq!(r.resources().lut_uploads, 2);
}

#[test]
fn titles_upload_once_per_image_and_size() {
    let Some(dev) = device() else { return };
    let mut r = Renderer::new(dev).unwrap();
    let crop = PixelRect {
        x: 10,
        y: 20,
        width: 36,
        height: 10,
    };
    let small = title_image(crop, [1.0, 0.9, 0.8]);
    let draw = |r: &mut Renderer, image: &Arc<TitleImage>, opacity: f32| {
        let case = Case::new([0.0; 3], Finish::DELIVERY)
            .single(Src::Solid([0.2, 0.25, 0.3]), 1.0)
            .single(Src::Title(image), opacity);
        let inputs = case.inputs();
        let c = Composition {
            groups: &case.groups,
            inputs: &inputs,
            width: W,
            height: H,
            finish: Finish::DELIVERY,
            matte: [0.0; 3],
        };
        let got = render16(r, &c);
        compare16(&got, &case.expected(), true, "title over a solid");
    };
    // A fade: the same image at every opacity.
    for step in 1..=5 {
        draw(&mut r, &small, step as f32 / 5.0);
    }
    assert_eq!((r.resources().titles, r.resources().title_uploads), (1, 1));
    // Another size of the target rasterizes another image: one more upload.
    let large = title_image(
        PixelRect {
            x: 4,
            y: 26,
            width: 50,
            height: 8,
        },
        [1.0, 0.9, 0.8],
    );
    draw(&mut r, &large, 1.0);
    draw(&mut r, &large, 0.5);
    assert_eq!((r.resources().titles, r.resources().title_uploads), (2, 2));
    // Once nobody holds the first image, its texture goes.
    drop(small);
    assert_eq!(r.resources().titles, 1);
}

#[test]
fn an_export_picture_without_its_title_is_refused() {
    let Some(dev) = device() else { return };
    let mut r = Renderer::new(dev).unwrap();
    let crop = PixelRect {
        x: 10,
        y: 20,
        width: 36,
        height: 10,
    };
    let image = title_image(crop, [1.0, 0.9, 0.8]);
    let case = Case::new([0.0; 3], Finish::DELIVERY)
        .single(Src::Solid([0.2, 0.25, 0.3]), 1.0)
        .single(Src::Title(&image), 1.0);
    let whole = case.inputs();
    let other = title_image(PixelRect { width: 34, ..crop }, [1.0, 0.9, 0.8]);
    for wrong in [SideInput::Nothing, SideInput::Title(title_view(&other))] {
        let mut inputs = case.inputs();
        inputs[1][0] = wrong;
        let c = Composition {
            groups: &case.groups,
            inputs: &inputs,
            width: W,
            height: H,
            finish: Finish::DELIVERY,
            matte: [0.0; 3],
        };
        let err = r.begin_composition_rgba16(&c).unwrap_err();
        assert!(matches!(err, RenderError::Incomplete(1)), "{err}");
        assert_eq!(r.pictures_in_flight(), 0);
        // The viewer shows what there is.
        r.render_composition_to_image(&c).unwrap();
    }
    let c = Composition {
        groups: &case.groups,
        inputs: &whole,
        width: W,
        height: H,
        finish: Finish::DELIVERY,
        matte: [0.0; 3],
    };
    let got = render16(&mut r, &c);
    compare16(&got, &case.expected(), true, "after the refusals");
}

// ----------------------------------------------------------------------------------------
// Holding and releasing
// ----------------------------------------------------------------------------------------

#[test]
fn export_pictures_hold_their_frames_until_read_or_cancelled() {
    let Some(dev) = device() else { return };
    let mut r = Renderer::new(dev.clone()).unwrap();
    let rec = color("rec709", BitDepth::TEN);
    let nv12 = color("rec709", BitDepth::EIGHT);
    let la = lut_a();
    let grade = with_lut(&la, 1.0, LutInput::Display);
    let neutral = GradeSettings::default();
    let mut pool = FramePool::new(8);
    let texture = nv12_pool(&dev);
    let before = texture.as_ref().map(refs);
    let title = title_image(
        PixelRect {
            x: 2,
            y: 2,
            width: 20,
            height: 6,
        },
        [1.0; 3],
    );
    let codes = |_: [f32; 2], _: [f32; 2]| Some([0.0f32; 3]);
    {
        let a = pool.lease(flat(Layout::P010, (W, H), [300, 512, 512]));
        let b = pool.lease(match &texture {
            Some(t) => gpu_frame(t),
            None => flat(Layout::Yuv420p, (W, H), [80, 128, 128]),
        });
        let b_color = if texture.is_some() { &nv12 } else { &rec };
        let case = Case::new([0.0; 3], Finish::DELIVERY)
            .push(
                Mix::Dissolve {
                    weights: [0.5, 0.5],
                },
                (file(a.frame(), &rec, &grade, &codes), 1.0),
                (file(b.frame(), b_color, &neutral, &codes), 1.0),
            )
            .single(Src::Title(&title), 1.0);
        let mut inputs = case.inputs();
        // The plan's leases, as a frame plan hands them over.
        for (side, lease) in [(0, &a), (1, &b)] {
            if let SideInput::File(f) = &mut inputs[0][side] {
                f.lease = Some(lease);
            }
        }
        let c = Composition {
            groups: &case.groups,
            inputs: &inputs,
            width: W,
            height: H,
            finish: Finish::DELIVERY,
            matte: [0.0; 3],
        };
        // Read, then released.
        r.begin_composition_rgba16(&c).unwrap();
        assert_eq!(r.resources().held_frames, 2);
        let mut out = Vec::new();
        r.finish_rgba16(&mut out).unwrap();
        assert_eq!(r.resources().held_frames, 0);
        // Two pictures in flight, then the job is cancelled.
        r.begin_composition_rgba16(&c).unwrap();
        r.begin_composition_rgba16(&c).unwrap();
        assert!(
            r.begin_composition_rgba16(&c).is_err(),
            "at most two in flight"
        );
        assert_eq!(r.resources().held_frames, 4);
    }
    // The decoder no longer holds them; only the pictures in flight do.
    assert_eq!(pool.leased(), 2);
    r.cancel_in_flight();
    assert_eq!(pool.leased(), 0, "cancelling releases the frames at once");
    let res = r.resources();
    assert_eq!((res.in_flight, res.held_frames), (0, 0));
    assert!(
        res.luts == 1 && res.titles == 1 && res.accumulator_bytes > 0,
        "{res:?}"
    );
    pool.sweep();

    // A closed timeline or a lost device: everything goes.
    r.release_all();
    let res = r.resources();
    assert_eq!(
        Resources {
            upload_sets_made: 0,
            lut_uploads: 0,
            title_uploads: 0,
            ..res
        },
        Resources::default(),
        "{res:?}"
    );
    if let (Some(t), Some(before)) = (&texture, before) {
        // A draw and readback submits the context's work, which lets Direct3D destroy the
        // released views (as `OffscreenSink::show_gap` does with a flush).
        let look = RenderLook {
            color: rec.clone(),
            grade: GradeSettings::default(),
            rotation: 0,
            pixel_aspect: (1, 1),
            output: OutputEncoding::Rec709,
        };
        r.render_to_image(&flat(Layout::P010, (8, 8), [64, 512, 512]), &look, 8, 8)
            .unwrap();
        assert_eq!(refs(t), before, "the decoder's pool is no longer pinned");
    }
}

#[test]
fn a_composite_without_files_lets_decoder_pools_go() {
    let Some(dev) = device() else { return };
    let Some(texture) = nv12_pool(&dev) else {
        return;
    };
    let mut r = Renderer::new(dev).unwrap();
    let look = RenderLook {
        color: color("rec709", BitDepth::EIGHT),
        grade: GradeSettings::default(),
        rotation: 0,
        pixel_aspect: (1, 1),
        output: OutputEncoding::Rec709,
    };
    r.render_to_image(&gpu_frame(&texture), &look, W, H)
        .unwrap();
    assert_eq!(r.cached_decoder_views(), 1);
    // The film ends on a title card and pauses there: no later draw would age the view out.
    let case = Case::new([0.0; 3], Finish::DELIVERY).single(Src::Solid([0.5; 3]), 0.5);
    let inputs = case.inputs();
    r.render_composition_to_image(&Composition {
        groups: &case.groups,
        inputs: &inputs,
        width: W,
        height: H,
        finish: Finish::DELIVERY,
        matte: [0.0; 3],
    })
    .unwrap();
    assert_eq!(r.cached_decoder_views(), 0);
}

#[test]
fn another_devices_texture_is_refused_in_a_composite() {
    let (Some(ours), Some(theirs)) = (device(), device()) else {
        return;
    };
    let Some(texture) = nv12_pool(&theirs) else {
        return;
    };
    let mut r = Renderer::new(ours).unwrap();
    let nv12 = color("rec709", BitDepth::EIGHT);
    let neutral = GradeSettings::default();
    let foreign = gpu_frame(&texture);
    let codes = always([0; 3]);
    let case = Case::new([0.0; 3], Finish::DELIVERY).push(
        Mix::Dissolve {
            weights: [0.5, 0.5],
        },
        (file(&foreign, &nv12, &neutral, &codes), 1.0),
        (Src::Solid([0.5; 3]), 1.0),
    );
    let inputs = case.inputs();
    let c = Composition {
        groups: &case.groups,
        inputs: &inputs,
        width: W,
        height: H,
        finish: Finish::DELIVERY,
        matte: [0.0; 3],
    };
    let err = r.begin_composition_rgba16(&c).unwrap_err();
    assert!(
        err.to_string().contains("another Direct3D 11 device"),
        "{err}"
    );
    let res = r.resources();
    assert_eq!((res.decoder_views, res.in_flight), (0, 0));
}

// ----------------------------------------------------------------------------------------
// A frame plan from fc-playback
// ----------------------------------------------------------------------------------------

#[derive(Debug)]
struct Names(Vec<(MediaId, PathBuf)>);

impl fc_playback::SourceResolver for Names {
    fn preview(
        &self,
        media: MediaId,
        _: fc_power::PreviewCeiling,
    ) -> Option<fc_playback::ResolvedSource> {
        self.original(media)
    }
    fn original(&self, media: MediaId) -> Option<fc_playback::ResolvedSource> {
        let (_, path) = self.0.iter().find(|(m, _)| *m == media)?;
        Some(fc_playback::ResolvedSource {
            path: path.clone(),
            version: None,
            stream: 0,
            rotation: 0,
            color: color("rec709", BitDepth::TEN),
            start: Time::ZERO,
            rounded: None,
            audio_stream: None,
            pixel_aspect: (1, 1),
            is_proxy: false,
        })
    }
    fn unsupported_color(&self, _: MediaId) -> Option<String> {
        None
    }
    fn audio(&self, _: MediaId, _: bool) -> Option<fc_playback::AudioSource> {
        None
    }
}

#[test]
fn a_frame_plan_draws_as_its_composition() {
    use fc_playback::plan::{
        Evaluator, LookTable, Mix as PlanMix, Picture, PictureKey, PictureState, Program, Resolve,
        Sources, TitleId, TitlePrep, bind,
    };
    use fc_timeline::{
        Alignment, Edit, Generator, NewClip, Placement, Project, TrackKind, TransitionKind,
        TransitionSpec,
    };
    let Some(dev) = device() else { return };
    let (w, h) = (256, 144);

    // V1: a.mov then b.mov with an 8-frame dissolve centered on the cut; V2: a lower third.
    let rate = FrameRate::FPS_24;
    let f = |n| rate.time_of_frame(n);
    let mut p = Project::new();
    assert_eq!(p.add_sequence("t", rate), 0);
    let track = |p: &mut Project| {
        p.apply(
            0,
            Edit::AddTrack {
                kind: TrackKind::Video,
                index: None,
            },
        )
        .unwrap()
        .track
        .unwrap()
    };
    let (v1, v2) = (track(&mut p), track(&mut p));
    let mut names = Names(Vec::new());
    let mut media = |p: &mut Project, name: &str| {
        let m = p.add_media(name);
        p.media_mut(m).unwrap().duration = Some(Time::from_secs_int(60));
        names.0.push((m, PathBuf::from(name)));
        m
    };
    let (ma, mb) = (media(&mut p, "a.mov"), media(&mut p, "b.mov"));
    let append = |p: &mut Project, m| {
        p.apply(
            0,
            Edit::Append {
                tracks: vec![v1],
                clip: NewClip::new(m, f(24), f(24)),
            },
        )
        .unwrap()
        .clips[0]
    };
    let outgoing = append(&mut p, ma);
    append(&mut p, mb);
    let spec =
        TransitionSpec::new(TransitionKind::CrossDissolve, f(8)).with_alignment(Alignment::Center);
    p.apply(
        0,
        Edit::AddTransition {
            clip: outgoing,
            transition: spec,
            with_linked: false,
        },
    )
    .unwrap();
    let mut title =
        fc_titles::TitleSpec::new(fc_titles::Template::LowerThird, ["Amina Haddad", "Editor"]);
    title.fade_in = Time::ZERO;
    title.fade_out = Time::ZERO;
    let generator = Generator::title(fc_titles::FORMAT_VERSION, title.to_value());
    p.apply(
        0,
        Edit::PlaceGenerator {
            tracks: vec![v2],
            placement: Placement::Overwrite(f(0)),
            generator,
            duration: f(48),
        },
    )
    .unwrap();
    let program = Program::compile(Arc::new(p.sequence(0).unwrap().clone()), None);

    // Two frames into the dissolve: unequal weights, so swapped sides would show.
    let mut slot = program.slot();
    Evaluator::new(&program).evaluate_into(22, 1, &mut slot);
    let mut sources = Sources::new(Resolve::Original);
    sources.resolve_slot(&mut slot, &names);
    let (codes_a, codes_b) = ([700u16, 440, 600], [250u16, 580, 450]);
    let (frame_a, frame_b) = (
        flat(Layout::P010, (w, h), codes_a),
        flat(Layout::P010, (w, h), codes_b),
    );
    let mut pool = FramePool::new(4);
    for i in 0..slot.requests.len() {
        let req = slot.requests[i];
        let frame = if req.media == ma { &frame_a } else { &frame_b };
        slot.pictures[i] = PictureState::Ready(Picture {
            key: PictureKey {
                source: req.source.unwrap(),
                pts: req.wanted_pts,
                serial: 0,
            },
            actual_pts: req.wanted_pts,
            frame: pool.lease(frame.clone()),
            rotation: 0,
            pixel_aspect: (1, 1),
            decoded: decoded(),
        });
    }
    let mut looks = LookTable::new(&program, None);
    looks.prepare(
        &slot,
        &program,
        &sources,
        &fc_playback::grade::LutCache::default(),
    );
    let prep = TitlePrep::new(
        Arc::new(fc_titles::TitleCache::new(16 << 20)),
        16 << 20,
        || {},
    );
    prep.request_all(&program, w, h);
    prep.wait_idle();
    let titles = prep.bindings(&program, w, h);

    let mut r = Renderer::new(dev).unwrap();
    let plan = bind(&slot, &looks, &titles, r.export_target(w, h));
    assert_eq!(slot.layers.len(), 2, "{:?}", slot.layers);
    let PlanMix::Join { weights, .. } = slot.layers[1].mix else {
        panic!("{:?}", slot.layers[1])
    };
    assert!(
        weights[0] > 0.0 && weights[1] > 0.0 && weights[0] != weights[1],
        "{weights:?}"
    );
    r.prepare_plan(&plan).unwrap();
    assert_eq!(r.resources().title_uploads, 1, "prepared ahead");
    r.begin_plan_rgba16(&plan).unwrap();
    assert_eq!(r.resources().held_frames, 2, "both sides' leases");
    let mut from_plan = Vec::new();
    r.finish_rgba16(&mut from_plan).unwrap();
    assert_eq!(r.resources().title_uploads, 1, "uploaded once");

    // The same frame described by hand: the dissolve at the bottom, A outgoing, then the title.
    let rec = color("rec709", BitDepth::TEN);
    let neutral = GradeSettings::default();
    let view = titles.get(TitleId(0)).expect("the title is rasterized");
    let inputs = vec![
        [
            SideInput::File(plain(&frame_a, &rec, &neutral)),
            SideInput::File(plain(&frame_b, &rec, &neutral)),
        ],
        [SideInput::Title(view), SideInput::Nothing],
    ];
    let mut groups = Vec::new();
    plan.groups_into(&mut groups);
    let c = Composition::new(&groups, &inputs, &plan.target);
    let by_hand = render16(&mut r, &c);
    assert!(
        from_plan == by_hand,
        "the plan drew something else than its composition"
    );

    // Another renderer (the next window, a new device) has its shaders made ahead of its
    // first composite, now that they are compiled.
    let next = Renderer::new(r.device().clone()).unwrap();
    assert!(!next.compositing_ready());
    next.prepare_plan(&plan).unwrap();
    assert!(next.compositing_ready());

    // And that is the dissolve itself where the title doesn't reach.
    let ka = always(codes_a);
    let kb = always(codes_b);
    let mut case = Case::new([0.0; 3], Finish::DELIVERY);
    case.canvas = (w, h);
    let case = case.push(
        Mix::Dissolve { weights },
        (file(&frame_a, &rec, &neutral, &ka), 1.0),
        (file(&frame_b, &rec, &neutral, &kb), 1.0),
    );
    let want = case.expected();
    let corner = |pixels: &[u16]| [0, 1, 2].map(|c| f32::from(pixels[c]) / 65535.0);
    let (got, expect) = (corner(&from_plan), want[0].unwrap());
    for c in 0..3 {
        // Layered (the title is above): through the accumulator.
        assert!(
            (got[c] - expect[c]).abs() <= 2.0 / 1023.0 + half_step(expect[c]),
            "{got:?} vs {expect:?}"
        );
    }
}

fn plain<'a>(
    frame: &'a VideoFrame,
    color: &'a ColorSetup,
    grade: &'a GradeSettings,
) -> FileInput<'a> {
    FileInput {
        frame,
        lease: None,
        color,
        grade,
        rotation: 0,
        pixel_aspect: (1, 1),
    }
}
