//! Compositing: groups of layers blended in the display signal, as `composite.wgsl` draws
//! them, and the passes a backend runs for one frame.
//!
//! The caller lists the frame's groups bottom to top after pruning covered layers. [`passes`]
//! picks the cheapest submission ([`Shape`]) and yields its [`Pass`]es in order, each draw
//! with its [`CompositeParams`]. Nothing here allocates.

use crate::{
    ColorSetup, GradeSettings, OutputEncoding, ParamsError, PixelRect, PlaneSetup, ShaderParams,
    UvTransform, build_params,
};

/// `kinds` values in `composite.wgsl`.
pub(crate) const NOTHING: u32 = 0;
pub(crate) const FILE: u32 = 1;
pub(crate) const TITLE: u32 = 2;
pub(crate) const SOLID: u32 = 3;

/// What fills one side of a group.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Input {
    /// Contributes nothing: no picture, or a side pruned for zero weight or opacity.
    Nothing,
    /// A file graded on its own, its [`ShaderParams`] built by [`source_params`] and its
    /// placement by [`crate::place`]: fitted into `fit` on the canvas. The matte fills the
    /// canvas around it, because the timeline counts a file as covering the whole canvas.
    File { fit: PixelRect },
    /// A premultiplied Rec.709 title crop (an RGBA16 `fc_titles::TitleImage` rasterized at the
    /// canvas size), drawn 1:1 at `crop`: its `x`, `y`, `width` and `height`. Transparent
    /// outside the crop; an empty crop contributes nothing.
    Title { crop: PixelRect },
    /// An opaque solid color in the display-encoded Rec.709 signal, 0 to 1 per channel.
    Solid([f32; 3]),
}

/// One side of a group.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Side {
    pub input: Input,
    /// Effective opacity (clip opacity with its fades), 0 to 1. Values outside count as the
    /// nearest end, NaN as 0.
    pub opacity: f32,
}

impl Side {
    pub const NOTHING: Side = Side {
        input: Input::Nothing,
        opacity: 0.0,
    };

    pub fn new(input: Input, opacity: f32) -> Side {
        Side { input, opacity }
    }

    /// At full opacity.
    pub fn opaque(input: Input) -> Side {
        Side::new(input, 1.0)
    }
}

/// How a group's two sides combine, with the timeline's transition weights (0 to 1; values
/// outside count as the nearest end, NaN as 0).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Mix {
    /// One clip: `L = A`. Side B is ignored.
    Single,
    /// `L = wa·A + wb·B`.
    Dissolve { weights: [f32; 2] },
    /// `L = wa·A + wb·B + clamp(1 − wa − wb, 0, 1)·(rgb, 1)`, with `rgb` the dip color in
    /// the display-encoded Rec.709 signal.
    Dip { weights: [f32; 2], rgb: [f32; 3] },
}

/// One layer of the frame: a clip, or both clips of a running transition.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Group {
    pub a: Side,
    pub b: Side,
    pub mix: Mix,
}

/// 0 to 1, NaN as 0.
pub(crate) fn unit(v: f32) -> f32 {
    if v.is_nan() { 0.0 } else { v.clamp(0.0, 1.0) }
}

impl Group {
    pub fn single(a: Side) -> Group {
        Group {
            a,
            b: Side::NOTHING,
            mix: Mix::Single,
        }
    }

    pub fn dissolve(a: Side, b: Side, weights: [f32; 2]) -> Group {
        Group {
            a,
            b,
            mix: Mix::Dissolve { weights },
        }
    }

    pub fn dip(a: Side, b: Side, weights: [f32; 2], rgb: [f32; 3]) -> Group {
        Group {
            a,
            b,
            mix: Mix::Dip { weights, rgb },
        }
    }

    fn side(&self, side: usize) -> &Side {
        if side == 0 { &self.a } else { &self.b }
    }

    /// The factors `[fa, fb, fd]` of `L = fa·A + fb·B + fd·(dip, 1)`, where A and B are the
    /// sides before opacity: weight times opacity for each side (0 for a side that shows
    /// nothing), and the dip color's weight from the weights alone.
    pub fn factors(&self) -> [f32; 3] {
        let (wa, wb, wd) = match self.mix {
            Mix::Single => (1.0, 0.0, 0.0),
            Mix::Dissolve { weights: [a, b] } => (unit(a), unit(b), 0.0),
            Mix::Dip {
                weights: [a, b], ..
            } => {
                let (a, b) = (unit(a), unit(b));
                (a, b, (1.0 - a - b).clamp(0.0, 1.0))
            }
        };
        let f = |side: &Side, w: f32| match side.input {
            Input::Nothing => 0.0,
            Input::Title { crop } if crop.width == 0 || crop.height == 0 => 0.0,
            _ => w * unit(side.opacity),
        };
        [f(&self.a, wa), f(&self.b, wb), wd]
    }

    /// Whether anything of the group reaches the picture.
    pub fn contributes(&self) -> bool {
        self.factors().iter().any(|&f| f != 0.0)
    }

    /// The side that alone makes the group, if it is a file at unit factor.
    fn direct_side(&self) -> Option<usize> {
        let [fa, fb, fd] = self.factors();
        let side = match (fa != 0.0, fb != 0.0, fd != 0.0) {
            (true, false, false) => 0,
            (false, true, false) => 1,
            _ => return None,
        };
        let unit_factor = [fa, fb][side] == 1.0;
        (unit_factor && matches!(self.side(side).input, Input::File { .. })).then_some(side)
    }

    /// For a group of titles alone, the union of their crops: nothing outside it changes.
    fn title_bounds(&self) -> Option<PixelRect> {
        let factors = self.factors();
        if factors[2] != 0.0 {
            return None;
        }
        let mut bounds: Option<PixelRect> = None;
        for (side, factor) in [&self.a, &self.b].into_iter().zip(factors) {
            if factor == 0.0 {
                continue;
            }
            let Input::Title { crop } = side.input else {
                return None;
            };
            bounds = Some(match bounds {
                None => crop,
                Some(b) => union(b, crop),
            });
        }
        bounds
    }
}

fn union(a: PixelRect, b: PixelRect) -> PixelRect {
    let right = |r: PixelRect| i64::from(r.x) + i64::from(r.width);
    let bottom = |r: PixelRect| i64::from(r.y) + i64::from(r.height);
    let (x, y) = (a.x.min(b.x), a.y.min(b.y));
    PixelRect {
        x,
        y,
        width: (right(a).max(right(b)) - i64::from(x)) as u32,
        height: (bottom(a).max(bottom(b)) - i64::from(y)) as u32,
    }
}

/// How the composite is finished for its target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Finish {
    /// [`OutputEncoding::Rec709`] (delivery) or [`OutputEncoding::Rec709OnSrgbDisplay`] (the
    /// viewer). Linear and sRGB output exist only on the direct path.
    pub output: OutputEncoding,
    /// Bit depth of the target for dither, as for [`build_params`]; `None` disables it.
    pub dither_bits: Option<u8>,
}

impl Finish {
    /// Export: Rec.709, no dither.
    pub const DELIVERY: Finish = Finish {
        output: OutputEncoding::Rec709,
        dither_bits: None,
    };

    /// Whether finishing leaves the signal as it is (Rec.709 without dither). The accumulator
    /// then already holds the finished picture, and an export converter may read it directly.
    pub fn is_identity(&self) -> bool {
        self.output == OutputEncoding::Rec709
            && crate::params::dither_amplitude(self.dither_bits) == 0.0
    }

    fn monitor(&self) -> Result<f32, CompositeError> {
        match self.output {
            OutputEncoding::Rec709 => Ok(0.0),
            OutputEncoding::Rec709OnSrgbDisplay => Ok(1.0),
            other => Err(CompositeError::UnsupportedOutput(other)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompositeError {
    /// Composites finish for Rec.709 delivery or an sRGB monitor only. Linear and sRGB output
    /// remain available for a single file on the direct path.
    UnsupportedOutput(OutputEncoding),
}

impl std::fmt::Display for CompositeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CompositeError::UnsupportedOutput(o) => {
                write!(f, "{o:?} output is not supported for composites")
            }
        }
    }
}

impl std::error::Error for CompositeError {}

/// The compositing shader's uniform block (`Composite` in `composite.wgsl`, binding 11), 128
/// bytes.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CompositeParams {
    pub(crate) kinds: [u32; 4],
    pub(crate) factors: [f32; 4],
    pub(crate) dip: [f32; 4],
    pub(crate) rect_a: [f32; 4],
    pub(crate) rect_b: [f32; 4],
    pub(crate) color_a: [f32; 4],
    pub(crate) color_b: [f32; 4],
    pub(crate) finish: [f32; 4],
}

fn rect(r: PixelRect) -> [f32; 4] {
    let (x, y) = (r.x as f32, r.y as f32);
    [x, y, x + r.width as f32, y + r.height as f32]
}

fn color(rgb: [f32; 3]) -> [f32; 4] {
    [unit(rgb[0]), unit(rgb[1]), unit(rgb[2]), 1.0]
}

impl CompositeParams {
    /// For drawing `group` (`fs_group` or `fs_group_finish`), with `matte` around its files.
    ///
    /// `matte` is in the display-encoded Rec.709 signal: black for export and offscreen
    /// targets, [`matte_for`] of the viewer's background for preview.
    pub fn group(
        group: &Group,
        matte: [f32; 3],
        finish: Finish,
    ) -> Result<CompositeParams, CompositeError> {
        let mut p = CompositeParams::finish_only(finish)?;
        let [fa, fb, fd] = group.factors();
        // Kind, rectangle and color of a side; nothing at all when it doesn't contribute.
        let slot = |side: &Side, factor: f32| match side.input {
            _ if factor == 0.0 => (NOTHING, [0.0; 4], [0.0; 4]),
            Input::Nothing => (NOTHING, [0.0; 4], [0.0; 4]),
            Input::File { fit } => (FILE, rect(fit), color(matte)),
            Input::Title { crop } => (TITLE, rect(crop), [0.0; 4]),
            Input::Solid(rgb) => (SOLID, [0.0; 4], color(rgb)),
        };
        let (kind_a, rect_a, color_a) = slot(&group.a, fa);
        let (kind_b, rect_b, color_b) = slot(&group.b, fb);
        p.kinds = [kind_a, kind_b, NOTHING, NOTHING];
        (p.rect_a, p.rect_b, p.color_a, p.color_b) = (rect_a, rect_b, color_a, color_b);
        p.factors = [fa, fb, fd, 0.0];
        if let Mix::Dip { rgb, .. } = group.mix {
            p.dip = color(rgb);
        }
        Ok(p)
    }

    /// For `fs_finish` alone: no group.
    pub fn finish_only(finish: Finish) -> Result<CompositeParams, CompositeError> {
        Ok(CompositeParams {
            kinds: [NOTHING; 4],
            factors: [0.0; 4],
            dip: [0.0, 0.0, 0.0, 1.0],
            rect_a: [0.0; 4],
            rect_b: [0.0; 4],
            color_a: [0.0; 4],
            color_b: [0.0; 4],
            finish: [
                finish.monitor()?,
                crate::params::dither_amplitude(finish.dither_bits),
                0.0,
                0.0,
            ],
        })
    }

    pub fn as_bytes(&self) -> &[u8] {
        // SAFETY: plain 32-bit fields without padding.
        unsafe {
            std::slice::from_raw_parts(
                (self as *const Self).cast::<u8>(),
                std::mem::size_of::<Self>(),
            )
        }
    }

    /// Whether the draw reads side `side`'s input (0 for A, 1 for B): bind its file's planes,
    /// LUT and params, or its title. Unread slots get dummy views.
    pub fn reads(&self, side: usize) -> bool {
        matches!(self.kinds[side], FILE | TITLE)
    }

    pub(crate) fn rect(&self, side: usize) -> [f32; 4] {
        if side == 0 { self.rect_a } else { self.rect_b }
    }

    pub(crate) fn color(&self, side: usize) -> [f32; 4] {
        if side == 0 {
            self.color_a
        } else {
            self.color_b
        }
    }
}

/// A file's shader parameters for compositing: [`build_params`] for Rec.709 output without
/// dither, so the grade yields the display-encoded Rec.709 signal the groups blend in (the
/// compositing passes limit it to 0–1, which a creative LUT can leave).
pub fn source_params(
    planes: &PlaneSetup,
    color: &ColorSetup,
    grade: &GradeSettings,
    uv: UvTransform,
    chroma_texels: (u32, u32),
) -> Result<ShaderParams, ParamsError> {
    build_params(
        planes,
        color,
        grade,
        OutputEncoding::Rec709,
        uv,
        chroma_texels,
        None,
    )
}

/// The matte, in the Rec.709 signal, that the finish for `output` turns into `background`
/// (the target's own values, such as the viewer's clear color), up to f32 rounding and dither.
pub fn matte_for(background: [f32; 3], output: OutputEncoding) -> Result<[f32; 3], CompositeError> {
    match output {
        OutputEncoding::Rec709 => Ok(background),
        OutputEncoding::Rec709OnSrgbDisplay => Ok(background.map(|v| {
            let light = fc_color::TransferCurve::Srgb.to_linear(f64::from(unit(v)));
            light.powf(1.0 / 2.4) as f32
        })),
        other => Err(CompositeError::UnsupportedOutput(other)),
    }
}

/// How a frame is submitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    /// Nothing contributes: the preview shows its gap, export opaque black.
    Empty,
    /// One file at unit weight and opacity: today's grade draw with the file's own look.
    Direct { group: usize, side: usize },
    /// One group straight into the target.
    Single { group: usize },
    /// Several groups through the accumulator.
    Layered,
}

/// The submission for groups listed bottom to top.
pub fn shape(bottom_up: &[Group]) -> Shape {
    let mut contributing = bottom_up
        .iter()
        .enumerate()
        .filter(|(_, g)| g.contributes());
    match (contributing.next(), contributing.next()) {
        (None, _) => Shape::Empty,
        (Some((group, g)), None) => match g.direct_side() {
            Some(side) => Shape::Direct { group, side },
            None => Shape::Single { group },
        },
        (Some(_), Some(_)) => Shape::Layered,
    }
}

/// Where a pass draws.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassTarget {
    /// The frame's target: swap chain, offscreen or export texture, written through a UNORM
    /// view without sRGB conversion, at the canvas size.
    Output,
    /// The pooled `R16G16B16A16_FLOAT` accumulator at the canvas size.
    Accumulator,
}

/// Output-merger blending of a draw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Blend {
    /// No blending.
    Replace,
    /// Premultiplied over, `D = L + (1 − L.a)·D`: source ONE, destination INV_SRC_ALPHA, op
    /// ADD, for color and alpha alike.
    PremultipliedOver,
}

/// A compositing fragment entry point in [`crate::COMPOSITE_WGSL`]. Every one runs with
/// [`Entry::VERTEX`], three vertices and no vertex buffer, the viewport covering the canvas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Entry {
    /// `fs_group`: a group's premultiplied color, into the accumulator.
    Group,
    /// `fs_group_finish`: a group over black, finished, into the target.
    GroupFinish,
    /// `fs_finish`: the accumulator (binding 14), finished, into the target.
    Finish,
}

impl Entry {
    pub const VERTEX: &'static str = "vs_canvas";

    pub fn fragment(self) -> &'static str {
        match self {
            Entry::Group => "fs_group",
            Entry::GroupFinish => "fs_group_finish",
            Entry::Finish => "fs_finish",
        }
    }
}

/// One compositing draw.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Draw {
    pub entry: Entry,
    pub target: PassTarget,
    pub blend: Blend,
    /// Limit the draw to this rectangle; pixels outside it would not change.
    pub scissor: Option<PixelRect>,
    /// The group (index into the caller's list) whose inputs to bind; `None` for the finish.
    pub group: Option<usize>,
    /// For binding 11.
    pub params: CompositeParams,
}

/// One step of a frame's submission.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Pass {
    /// Clear `target` to `rgba`.
    Clear {
        target: PassTarget,
        rgba: [f32; 4],
    },
    /// Draw side `side` of group `group`, a file, as today: `vs_main` + `fs_main` with the
    /// file's own look (the target's encoding and dither), viewport on its fit, cleared to the
    /// background around it. One draw, no intermediate.
    Direct {
        group: usize,
        side: usize,
    },
    Draw(Draw),
}

const OPAQUE_BLACK: [f32; 4] = [0.0, 0.0, 0.0, 1.0];

/// The passes for groups listed bottom to top, in submission order. See the crate docs.
///
/// Fails for linear or sRGB output unless the frame is a single direct file.
pub fn passes(
    bottom_up: &[Group],
    matte: [f32; 3],
    finish: Finish,
) -> Result<Passes<'_>, CompositeError> {
    let shape = shape(bottom_up);
    if matches!(shape, Shape::Single { .. } | Shape::Layered) {
        finish.monitor()?;
    }
    Ok(Passes {
        groups: bottom_up,
        matte,
        finish,
        shape,
        step: Step::Start,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Start,
    /// Layered: the next group to look at.
    Group(usize),
    Finish,
    Done,
}

/// The iterator [`passes`] returns.
#[derive(Debug, Clone)]
pub struct Passes<'a> {
    groups: &'a [Group],
    matte: [f32; 3],
    finish: Finish,
    shape: Shape,
    step: Step,
}

impl Passes<'_> {
    pub fn shape(&self) -> Shape {
        self.shape
    }

    fn params(&self, group: usize) -> CompositeParams {
        CompositeParams::group(&self.groups[group], self.matte, self.finish)
            .expect("finish checked by passes()")
    }
}

impl Iterator for Passes<'_> {
    type Item = Pass;

    fn next(&mut self) -> Option<Pass> {
        loop {
            let (pass, next) = match (self.step, self.shape) {
                (Step::Done, _) => return None,
                (Step::Start, Shape::Empty) => (
                    Some(Pass::Clear {
                        target: PassTarget::Output,
                        rgba: OPAQUE_BLACK,
                    }),
                    Step::Done,
                ),
                (Step::Start, Shape::Direct { group, side }) => {
                    (Some(Pass::Direct { group, side }), Step::Done)
                }
                (Step::Start, Shape::Single { group }) => (
                    Some(Pass::Draw(Draw {
                        entry: Entry::GroupFinish,
                        target: PassTarget::Output,
                        blend: Blend::Replace,
                        scissor: None,
                        group: Some(group),
                        params: self.params(group),
                    })),
                    Step::Done,
                ),
                (Step::Start, Shape::Layered) => (
                    Some(Pass::Clear {
                        target: PassTarget::Accumulator,
                        rgba: OPAQUE_BLACK,
                    }),
                    Step::Group(0),
                ),
                (Step::Group(i), _) if i >= self.groups.len() => (None, Step::Finish),
                (Step::Group(i), _) => {
                    let g = &self.groups[i];
                    let pass = g.contributes().then(|| {
                        Pass::Draw(Draw {
                            entry: Entry::Group,
                            target: PassTarget::Accumulator,
                            blend: Blend::PremultipliedOver,
                            scissor: g.title_bounds(),
                            group: Some(i),
                            params: self.params(i),
                        })
                    });
                    (pass, Step::Group(i + 1))
                }
                (Step::Finish, _) => (
                    Some(Pass::Draw(Draw {
                        entry: Entry::Finish,
                        target: PassTarget::Output,
                        blend: Blend::Replace,
                        scissor: None,
                        group: None,
                        params: CompositeParams::finish_only(self.finish)
                            .expect("finish checked by passes()"),
                    })),
                    Step::Done,
                ),
            };
            self.step = next;
            if pass.is_some() {
                return pass;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use fc_color::{BitDepth, Look, Lut3d, ProfileRegistry, Range, YuvMatrix};

    use super::*;
    use crate::cpu::{self, SideSample};
    use crate::params::idx;
    use crate::{LutInput, LutSetup};

    const VIEWER: Finish = Finish {
        output: OutputEncoding::Rec709OnSrgbDisplay,
        dither_bits: Some(8),
    };

    /// `Composite` in composite.wgsl.
    const FIELDS: [(&str, &str); 8] = [
        ("kinds", "vec4<u32>"),
        ("factors", "vec4<f32>"),
        ("dip", "vec4<f32>"),
        ("rect_a", "vec4<f32>"),
        ("rect_b", "vec4<f32>"),
        ("color_a", "vec4<f32>"),
        ("color_b", "vec4<f32>"),
        ("finish", "vec4<f32>"),
    ];

    #[test]
    fn layout_matches_shader_struct() {
        let wgsl = crate::COMPOSITE_WGSL;
        let start = wgsl.find("struct Composite {").unwrap();
        let end = start + wgsl[start..].find("};").unwrap();
        let fields: Vec<(&str, &str)> = wgsl[start..end]
            .lines()
            .skip(1)
            .filter_map(|line| {
                let (name, ty) = line.split_once(':')?;
                Some((name.trim(), ty.split(',').next()?.trim()))
            })
            .collect();
        assert_eq!(fields, FIELDS);
        let offsets = [
            std::mem::offset_of!(CompositeParams, kinds),
            std::mem::offset_of!(CompositeParams, factors),
            std::mem::offset_of!(CompositeParams, dip),
            std::mem::offset_of!(CompositeParams, rect_a),
            std::mem::offset_of!(CompositeParams, rect_b),
            std::mem::offset_of!(CompositeParams, color_a),
            std::mem::offset_of!(CompositeParams, color_b),
            std::mem::offset_of!(CompositeParams, finish),
        ];
        assert_eq!(offsets, std::array::from_fn(|i| i * 16));
        assert_eq!(std::mem::size_of::<CompositeParams>(), 128);
        let module = naga::front::wgsl::parse_str(wgsl).unwrap();
        let uniform = module
            .global_variables
            .iter()
            .find(|(_, var)| var.name.as_deref() == Some("comp"))
            .unwrap()
            .1;
        let naga::TypeInner::Struct { members, span } = &module.types[uniform.ty].inner else {
            panic!("expected a uniform struct");
        };
        assert_eq!(*span as usize, std::mem::size_of::<CompositeParams>());
        let naga_offsets: Vec<usize> = members.iter().map(|m| m.offset as usize).collect();
        assert_eq!(naga_offsets, offsets);
        let p = CompositeParams::finish_only(VIEWER).unwrap();
        assert_eq!(p.as_bytes().len(), 128);
        assert_eq!(
            &p.as_bytes()[112..120],
            [1.0f32, 1.0 / 255.0].map(f32::to_le_bytes).concat()
        );
    }

    /// `(binding, name, kind)` of every resource in group 0, by binding.
    fn bindings(source: &str) -> Vec<(u32, String, &'static str)> {
        let module = naga::front::wgsl::parse_str(source).unwrap();
        let mut v: Vec<_> = module
            .global_variables
            .iter()
            .filter_map(|(_, var)| {
                let binding = var.binding?;
                assert_eq!(binding.group, 0);
                let kind = match module.types[var.ty].inner {
                    naga::TypeInner::Image {
                        dim: naga::ImageDimension::D2,
                        arrayed: true,
                        ..
                    } => "planes",
                    naga::TypeInner::Image {
                        dim: naga::ImageDimension::D3,
                        ..
                    } => "lut",
                    naga::TypeInner::Image {
                        dim: naga::ImageDimension::D2,
                        arrayed: false,
                        ..
                    } => "texture_2d",
                    naga::TypeInner::Sampler { .. } => "sampler",
                    _ if var.space == naga::AddressSpace::Uniform => "uniform",
                    _ => "other",
                };
                Some((binding.binding, var.name.clone().unwrap(), kind))
            })
            .collect();
        v.sort();
        v
    }

    #[test]
    fn bindings_follow_the_design() {
        let owned = |list: &[(u32, &str, &'static str)]| -> Vec<(u32, String, &'static str)> {
            list.iter().map(|&(b, n, k)| (b, n.to_owned(), k)).collect()
        };
        // The direct draw binds exactly what it did before compositing existed.
        let grade = [
            (0, "p", "uniform"),
            (1, "plane_y", "planes"),
            (2, "plane_u", "planes"),
            (3, "plane_v", "planes"),
            (4, "lut", "lut"),
            (5, "samp", "sampler"),
        ];
        assert_eq!(bindings(crate::GRADE_WGSL), owned(&grade));
        let mut composite = grade.to_vec();
        composite.extend([
            (6, "pb", "uniform"),
            (7, "plane_yb", "planes"),
            (8, "plane_ub", "planes"),
            (9, "plane_vb", "planes"),
            (10, "lut_b", "lut"),
            (11, "comp", "uniform"),
            (12, "title_a", "texture_2d"),
            (13, "title_b", "texture_2d"),
            (14, "accum", "texture_2d"),
        ]);
        assert_eq!(bindings(crate::COMPOSITE_WGSL), owned(&composite));
        // Side B's uniform is the same Params as side A's.
        let module = naga::front::wgsl::parse_str(crate::COMPOSITE_WGSL).unwrap();
        let ty = |name: &str| {
            module
                .global_variables
                .iter()
                .find(|(_, v)| v.name.as_deref() == Some(name))
                .unwrap()
                .1
                .ty
        };
        assert_eq!(ty("p"), ty("pb"));
        // The direct path's sampling is today's: implicit level in fs_main.
        let fs_main = &crate::GRADE_WGSL[crate::GRADE_WGSL.find("fn fs_main").unwrap()..];
        assert_eq!(fs_main.matches("textureSample(").count(), 4);
        assert!(fs_main.contains("grade_codes(p, lut, vec3<f32>(y, cb, cr))"));
    }

    fn color(id: &str) -> ColorSetup {
        ColorSetup::from_profile(
            ProfileRegistry::with_builtins().get(id).unwrap(),
            Some(YuvMatrix::Bt2020Ncl),
            Some(Range::Limited),
            BitDepth::TEN,
        )
    }

    fn planes() -> PlaneSetup {
        PlaneSetup::for_layout(&fc_media::PixelLayout {
            format: "p010le".into(),
            bit_depth: 10,
            chroma: fc_media::ChromaSubsampling::Cs420,
            planar: true,
            alpha: false,
        })
        .unwrap()
    }

    fn codes_grid() -> Vec<[f32; 3]> {
        let mut v = Vec::new();
        for y in [64.0, 120.0, 300.0, 492.0, 700.0, 940.0, 1000.0] {
            for cb in [400.0, 512.0, 640.0] {
                for cr in [380.0, 512.0, 700.0] {
                    v.push([y, cb, cr]);
                }
            }
        }
        v
    }

    fn rgb(l: [f32; 4]) -> [f32; 3] {
        [l[0], l[1], l[2]]
    }

    /// A LUT whose output leaves 0–1 at both ends, as creative LUTs may: display white
    /// becomes (1.4, 1.3, 0.75) and black (−0.2, 0, −0.25).
    fn wide_lut() -> Arc<Lut3d> {
        Arc::new(Lut3d::from_fn(9, |[r, g, b]| [1.6 * r - 0.2, 1.3 * g, b - 0.25]).unwrap())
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

    #[test]
    fn one_opaque_file_through_the_compositing_passes_equals_the_direct_draw_bit_for_bit() {
        let lut = Arc::new(Lut3d::from_fn(9, |[r, g, b]| [g, b * b, r]).unwrap());
        let grades = [
            GradeSettings::default(),
            GradeSettings {
                exposure_stops: 0.6,
                temperature: -0.3,
                tint: 0.2,
                look: Look {
                    contrast: 1.25,
                    pivot: 0.18,
                    saturation: 0.7,
                },
                ..Default::default()
            },
            with_lut(&lut, 0.6, LutInput::Display),
            with_lut(&lut, 1.0, LutInput::SourceLog),
            with_lut(&wide_lut(), 1.0, LutInput::Display),
        ];
        // Whether a grade's signal left 0–1 somewhere: only the last one's must.
        let mut left_range = [false; 5];
        let finishes = [
            Finish::DELIVERY,
            VIEWER,
            Finish {
                output: OutputEncoding::Rec709OnSrgbDisplay,
                dither_bits: None,
            },
            Finish {
                output: OutputEncoding::Rec709,
                dither_bits: Some(10),
            },
        ];
        // A rotated picture in a padded surface, pillarboxed on a 64x36 canvas.
        let fit = PixelRect {
            x: 22,
            y: 0,
            width: 20,
            height: 36,
        };
        let uv = UvTransform::new(90, (1.0, 1080.0 / 1088.0));
        let groups = [Group::single(Side::opaque(Input::File { fit }))];
        for id in ["apple-log", "rec709"] {
            let color = color(id);
            for (gi, grade) in grades.iter().enumerate() {
                let lut = grade.lut.as_ref().map(|l| &*l.lut);
                let source = source_params(&planes(), &color, grade, uv, (960, 544)).unwrap();
                for finish in finishes {
                    let direct = build_params(
                        &planes(),
                        &color,
                        grade,
                        finish.output,
                        uv,
                        (960, 544),
                        finish.dither_bits,
                    )
                    .unwrap();
                    // Submitted as the direct draw...
                    let submitted: Vec<Pass> = passes(&groups, [0.0; 3], finish).unwrap().collect();
                    assert_eq!(submitted, [Pass::Direct { group: 0, side: 0 }]);
                    // ...and identical through the compositing shader, dither included.
                    let p = CompositeParams::group(&groups[0], [0.0; 3], finish).unwrap();
                    assert_eq!(
                        p.finish[1].to_bits(),
                        direct.0[idx::LAYOUT][3].to_bits(),
                        "dither amplitude"
                    );
                    for codes in codes_grid() {
                        let sample = SideSample::File {
                            source: &source,
                            lut,
                            codes: &|_: [f32; 2], _: [f32; 2]| codes,
                        };
                        let l = cpu::group(&p, cpu::side(&p, 0, (30, 18), sample), [0.0; 4]);
                        assert_eq!(l[3], 1.0);
                        // The direct draw as its UNORM target keeps it: 0 to 1.
                        let want = cpu::shade(&direct, codes, lut).map(|v| v.clamp(0.0, 1.0));
                        assert_eq!(
                            cpu::finish(&p, rgb(l)).map(f32::to_bits),
                            want.map(f32::to_bits),
                            "{id} grade {gi} {finish:?} {codes:?}"
                        );
                        left_range[gi] |= cpu::grade(&source, codes, lut)
                            .iter()
                            .any(|v| !(0.0..=1.0).contains(v));
                    }
                }
            }
            assert!(left_range[4], "the wide LUT stayed within 0-1 for {id}");
            // Every pixel of the fit reads where vs_main's uv puts it; the rest is matte.
            let source = source_params(&planes(), &color, &grades[0], uv, (960, 544)).unwrap();
            let p = CompositeParams::group(&groups[0], [0.25; 3], VIEWER).unwrap();
            for y in 0..36 {
                for x in 0..64 {
                    let got = cpu::source_uv(&p, 0, &source, (x, y));
                    let inside = (22..42).contains(&x);
                    assert_eq!(got.is_some(), inside, "{x} {y}");
                    if let Some((luma, chroma)) = got {
                        let q = ((x as f32 + 0.5 - 22.0) / 20.0, (y as f32 + 0.5) / 36.0);
                        let (u, v) = uv.apply(q);
                        assert_eq!(luma, [u, v]);
                        assert_eq!(chroma, [u + 0.25 / 960.0, v]);
                    } else {
                        let sample = SideSample::File {
                            source: &source,
                            lut: None,
                            codes: &|_: [f32; 2], _: [f32; 2]| unreachable!("matte"),
                        };
                        assert_eq!(cpu::side(&p, 0, (x, y), sample), [0.25, 0.25, 0.25, 1.0]);
                    }
                }
            }
        }
    }

    /// `L` of a group of solids, as fs_group computes it.
    fn solid_l(group: Group) -> [f32; 4] {
        let p = CompositeParams::group(&group, [0.0; 3], Finish::DELIVERY).unwrap();
        let side = |s| cpu::side(&p, s, (0, 0), SideSample::Params);
        cpu::group(&p, side(0), side(1))
    }

    fn assert_close(a: [f32; 4], b: [f64; 4], tol: f64, ctx: &str) {
        for i in 0..4 {
            assert!(
                (f64::from(a[i]) - b[i]).abs() <= tol,
                "{ctx}: {a:?} vs {b:?}"
            );
        }
    }

    #[test]
    fn endpoints_are_exact() {
        let (ca, cb, dip) = ([0.8, 0.3, 0.1], [0.1, 0.6, 0.9], [0.2, 0.4, 1.0]);
        let a = Side::opaque(Input::Solid(ca));
        let b = Side::opaque(Input::Solid(cb));
        let (la, lb, ld) = (
            [ca[0], ca[1], ca[2], 1.0],
            [cb[0], cb[1], cb[2], 1.0],
            [dip[0], dip[1], dip[2], 1.0],
        );
        // A dissolve starts on A and ends on B.
        assert_eq!(solid_l(Group::dissolve(a, b, [1.0, 0.0])), la);
        assert_eq!(solid_l(Group::dissolve(a, b, [0.0, 1.0])), lb);
        // A dip starts on A, is the pure color at the turn and ends on B.
        assert_eq!(solid_l(Group::dip(a, b, [1.0, 0.0], dip)), la);
        assert_eq!(solid_l(Group::dip(a, b, [0.0, 0.0], dip)), ld);
        assert_eq!(solid_l(Group::dip(a, b, [0.0, 1.0], dip)), lb);
        // Between: the design's four-frame dip at offset 3, weights (0, ½).
        let half_way: [f64; 4] =
            std::array::from_fn(|i| 0.5 * f64::from(lb[i]) + 0.5 * f64::from(ld[i]));
        assert_close(
            solid_l(Group::dip(a, b, [0.0, 0.5], dip)),
            half_way,
            1e-7,
            "dip",
        );
        assert_eq!(solid_l(Group::dip(a, b, [0.0, 0.5], dip))[3], 1.0);

        // Opacity: zero contributes nothing, one is the side itself.
        assert!(!Group::single(Side::new(Input::Solid(ca), 0.0)).contributes());
        assert_eq!(solid_l(Group::single(a)), la);
        // Single ignores side B.
        let mut single = Group::single(a);
        single.b = b;
        assert_eq!(single.factors(), [1.0, 0.0, 0.0]);
        // Out-of-range and NaN values count as the nearest end and zero.
        assert_eq!(
            Group::dissolve(a, b, [1.5, -0.5]).factors(),
            [1.0, 0.0, 0.0]
        );
        assert_eq!(
            Group::dip(a, b, [f32::NAN, 0.25], dip).factors(),
            [0.0, 0.25, 0.75]
        );
        assert_eq!(
            Group::single(Side::new(Input::Solid(ca), f32::NAN)).factors(),
            [0.0; 3]
        );
        assert_eq!(
            Group::single(Side::new(Input::Solid(ca), 7.0)).factors(),
            [1.0, 0.0, 0.0]
        );
        let nan = solid_l(Group::single(Side::opaque(Input::Solid([
            f32::NAN,
            2.0,
            -1.0,
        ]))));
        assert_eq!(nan, [0.0, 1.0, 0.0, 1.0]);

        // Black and white reach the end codes of the target in both encodings.
        for finish in [Finish::DELIVERY, VIEWER] {
            let p = CompositeParams::finish_only(finish).unwrap();
            for (v, code) in [(0.0, 0.0), (1.0, 255.0)] {
                for out in cpu::finish(&p, [v; 3]) {
                    assert_eq!((out * 255.0).round(), code, "{finish:?} {v}");
                }
            }
        }
        // The matte shows the viewer's own background after the finish.
        let background = [0.06, 0.06, 0.065];
        for output in [OutputEncoding::Rec709, OutputEncoding::Rec709OnSrgbDisplay] {
            let matte = matte_for(background, output).unwrap();
            let p = CompositeParams::finish_only(Finish {
                output,
                dither_bits: Some(8),
            })
            .unwrap();
            let shown = cpu::finish(&p, matte);
            for i in 0..3 {
                assert!(
                    (shown[i] - background[i]).abs() < 1e-6,
                    "{output:?} {shown:?}"
                );
            }
        }
        assert_eq!(
            matte_for(background, OutputEncoding::Linear),
            Err(CompositeError::UnsupportedOutput(OutputEncoding::Linear))
        );
    }

    #[test]
    fn translucent_layers_blend_premultiplied_over() {
        let black_canvas = [0.0, 0.0, 0.0, 1.0];
        let white = Side::opaque(Input::Solid([1.0; 3]));
        let black = Side::opaque(Input::Solid([0.0; 3]));
        // A dissolve is one group: halfway between two opaque pictures is opaque.
        let dissolve = solid_l(Group::dissolve(white, black, [0.5, 0.5]));
        assert_eq!(dissolve, [0.5, 0.5, 0.5, 1.0]);
        assert_eq!(cpu::over(dissolve, black_canvas), dissolve);
        // As two layers, the lower side would be attenuated twice: a quarter, not a half.
        let half_white = solid_l(Group::single(Side::new(white.input, 0.5)));
        let half_black = solid_l(Group::single(Side::new(black.input, 0.5)));
        let twice = cpu::over(half_black, cpu::over(half_white, black_canvas));
        assert_eq!(twice, [0.25, 0.25, 0.25, 1.0]);

        // A graded file at the bottom, a red solid at 40% above it, then a title.
        let color = color("apple-log");
        let fit = PixelRect {
            x: 0,
            y: 0,
            width: 16,
            height: 9,
        };
        let source = source_params(
            &planes(),
            &color,
            &GradeSettings::default(),
            UvTransform::new(0, (1.0, 1.0)),
            (8, 5),
        )
        .unwrap();
        let file = Group::single(Side::opaque(Input::File { fit }));
        let pf = CompositeParams::group(&file, [0.0; 3], VIEWER).unwrap();
        let sample = SideSample::File {
            source: &source,
            lut: None,
            codes: &|_: [f32; 2], _: [f32; 2]| [500.0, 470.0, 560.0],
        };
        let f = cpu::group(&pf, cpu::side(&pf, 0, (3, 2), sample), [0.0; 4]);
        assert_eq!(f[3], 1.0);
        let red = solid_l(Group::single(Side::new(Input::Solid([1.0, 0.0, 0.0]), 0.4)));
        assert_eq!(red, [0.4, 0.0, 0.0, 0.4]);
        let d = cpu::over(red, cpu::over(f, black_canvas));
        let want = [
            0.4 + 0.6 * f64::from(f[0]),
            0.6 * f64::from(f[1]),
            0.6 * f64::from(f[2]),
            1.0,
        ];
        assert_close(d, want, 1e-6, "red over file");

        // A title texel 40% covered (premultiplied) at half opacity covers a fifth.
        let crop = PixelRect {
            x: 2,
            y: 1,
            width: 3,
            height: 2,
        };
        let title = Group::single(Side::new(Input::Title { crop }, 0.5));
        let pt = CompositeParams::group(&title, [0.0; 3], VIEWER).unwrap();
        let texel = |_: u32, _: u32| [26214u16; 4];
        let t = |pixel| {
            cpu::group(
                &pt,
                cpu::side(&pt, 0, pixel, SideSample::Title(&texel)),
                [0.0; 4],
            )
        };
        let c = 0.5 * 26214.0 / 65535.0;
        assert_close(t((3, 2)), [c; 4], 1e-6, "title inside");
        // Outside the crop the title leaves the picture exactly as it was.
        assert_eq!(t((0, 0)), [0.0; 4]);
        assert_eq!(cpu::over(t((0, 0)), d), d);
        let over_title = cpu::over(t((3, 2)), d);
        let want: [f64; 4] = std::array::from_fn(|i| c + (1.0 - c) * f64::from(d[i]));
        assert_close(over_title, want, 1e-6, "title over");

        // Through the RGBA16 float accumulator: alpha stays exactly one, colors within one
        // 10-bit step of the f32 result.
        let mut acc = black_canvas;
        let mut exact = black_canvas;
        for l in [f, red, t((3, 2))] {
            acc = cpu::over(l, acc).map(cpu::half);
            exact = cpu::over(l, exact);
            assert_eq!(acc[3], 1.0);
        }
        for i in 0..3 {
            assert!(
                (acc[i] - exact[i]).abs() <= 1.0 / 1023.0,
                "{acc:?} vs {exact:?}"
            );
        }
        // Order matters: the title under the red solid is a different picture.
        let swapped = cpu::over(red, cpu::over(t((3, 2)), cpu::over(f, black_canvas)));
        assert_ne!(swapped, over_title);
    }

    #[test]
    fn a_lut_leaving_the_signal_range_blends_as_the_picture_its_clip_shows() {
        let lut = wide_lut();
        let fit = PixelRect {
            x: 0,
            y: 0,
            width: 16,
            height: 9,
        };
        let source = source_params(
            &planes(),
            &color("rec709"),
            &with_lut(&lut, 1.0, LutInput::Display),
            UvTransform::new(0, (1.0, 1.0)),
            (8, 5),
        )
        .unwrap();
        let file = Input::File { fit };
        let grey = Side::opaque(Input::Solid([0.2; 3]));
        // Display white and black: what the LUT makes of them, and what a UNORM target (the
        // clip on its own, drawn directly) keeps of that.
        for (codes, graded, shown) in [
            ([940.0, 512.0, 512.0], [1.4, 1.3, 0.75], [1.0, 1.0, 0.75]),
            ([64.0, 512.0, 512.0], [-0.2, 0.0, -0.25], [0.0, 0.0, 0.0]),
        ] {
            // The grade itself, the direct draw's arithmetic, is not limited.
            let direct = cpu::grade(&source, codes, Some(&lut));
            for i in 0..3 {
                assert!((direct[i] - graded[i]).abs() < 1e-3, "{direct:?}");
            }
            let sample = SideSample::File {
                source: &source,
                lut: Some(&lut),
                codes: &|_: [f32; 2], _: [f32; 2]| codes,
            };
            // Half way through a dissolve to grey: half of each picture as shown. Unlimited,
            // white would give (0.8, 0.75, ...) and black would take light from the grey.
            let g = Group::dissolve(Side::opaque(file), grey, [0.5, 0.5]);
            let p = CompositeParams::group(&g, [0.0; 3], Finish::DELIVERY).unwrap();
            let l = cpu::group(
                &p,
                cpu::side(&p, 0, (3, 2), sample),
                cpu::side(&p, 1, (3, 2), SideSample::Params),
            );
            let want = [
                0.5 * shown[0] + 0.1,
                0.5 * shown[1] + 0.1,
                0.5 * shown[2] + 0.1,
                1.0,
            ];
            assert_close(l, want, 1e-3, "dissolve");
            // Translucent, the file stays premultiplied (no color above its alpha), so the
            // accumulator stays within 0–1 whatever lies under it.
            let g = Group::single(Side::new(file, 0.5));
            let p = CompositeParams::group(&g, [0.0; 3], Finish::DELIVERY).unwrap();
            let l = cpu::group(&p, cpu::side(&p, 0, (3, 2), sample), [0.0; 4]);
            assert_eq!(l[3], 0.5);
            assert!(l.iter().all(|v| (0.0..=0.5).contains(v)), "{l:?}");
            for under in [[0.0, 0.0, 0.0, 1.0], [1.0; 4]] {
                let d = cpu::over(l, under);
                assert!(d.iter().all(|v| (0.0..=1.0).contains(v)), "{d:?}");
            }
        }
        // The shader limits the same value, for every file side, and only in the
        // compositing passes: fs_main keeps its arithmetic.
        let composite = &crate::COMPOSITE_WGSL[crate::GRADE_WGSL.len()..];
        assert_eq!(composite.matches("grade_codes(").count(), 1);
        assert!(composite.contains(
            "return clamp(grade_codes(src, lt, vec3<f32>(y, cb, cr)), vec3<f32>(0.0), vec3<f32>(1.0));"
        ));
        assert_eq!(composite.matches("grade_source(").count(), 2);
        assert!(
            crate::GRADE_WGSL.contains("let signal = grade_codes(p, lut, vec3<f32>(y, cb, cr));")
        );
    }

    #[test]
    fn the_blend_is_linear_in_the_signal_and_the_finish_follows_it() {
        // Half white over black for an sRGB monitor: the monitor's value for a 0.5 signal,
        // not half of the monitor's white.
        let white = Side::opaque(Input::Solid([1.0; 3]));
        let black = Side::opaque(Input::Solid([0.0; 3]));
        let g = Group::dissolve(white, black, [0.5, 0.5]);
        let p = CompositeParams::group(&g, [0.0; 3], VIEWER).unwrap();
        let side = |s| cpu::side(&p, s, (0, 0), SideSample::Params);
        let shown = cpu::finish(&p, rgb(cpu::group(&p, side(0), side(1))));
        let want = fc_color::pipeline::rec709_to_srgb_display([0.5; 3]);
        for i in 0..3 {
            assert!((f64::from(shown[i]) - want[i]).abs() < 2e-4, "{shown:?}");
            assert!((shown[i] - 0.5).abs() > 0.02, "{shown:?}");
        }
        // Pictures dissolve with the timeline's linear weights, not the equal-power curve
        // of sound: a picture dissolving into itself does not change, and half way between
        // white and black is half (0.707 at equal power).
        let a = Side::opaque(Input::Solid([0.8, 0.3, 0.1]));
        let same = [0.8f32, 0.3, 0.1, 1.0].map(f64::from);
        for w in [0.0f32, 0.25, 1.0 / 3.0, 0.5, 0.75, 1.0] {
            let l = solid_l(Group::dissolve(a, a, [1.0 - w, w]));
            assert_close(l, same, 2e-7, "a picture into itself");
        }
        assert_eq!(
            solid_l(Group::dissolve(white, black, [0.5, 0.5])),
            [0.5, 0.5, 0.5, 1.0]
        );
    }

    #[test]
    fn the_accumulator_carries_eight_layers_within_two_10_bit_steps() {
        // Every blend rounds once to binary16: by at most half a step, 2^-12 below one, a
        // quarter of a 10-bit step. Eight contributing layers therefore stay within the two
        // steps the pixel tests allow, and alpha stays exactly one.
        let mut seed = 0x2545_f491u32;
        let mut next = || {
            // xorshift32, as a fraction in 0..1.
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            (seed >> 8) as f32 / 16_777_216.0
        };
        let mut worst = 0.0f64;
        for _ in 0..4000 {
            let mut acc = [0.0f32, 0.0, 0.0, 1.0];
            let mut exact = [0.0f64, 0.0, 0.0, 1.0];
            for _ in 0..8 {
                // A premultiplied layer: its coverage, then colors up to it.
                let a = next();
                let l = [next() * a, next() * a, next() * a, a];
                acc = cpu::over(l, acc).map(cpu::half);
                exact =
                    std::array::from_fn(|i| f64::from(l[i]) + (1.0 - f64::from(l[3])) * exact[i]);
                assert_eq!(acc[3], 1.0);
            }
            for i in 0..3 {
                worst = worst.max((f64::from(acc[i]) - exact[i]).abs());
            }
        }
        assert!(worst <= 2.0 / 1023.0, "{worst}");
        // The rounding is real: coarser than a 16-bit target, which the direct draw fills.
        assert!(worst > 1.0 / 65535.0, "{worst}");
    }

    #[test]
    fn titles_are_read_one_to_one_inside_their_crop() {
        let crop = PixelRect {
            x: 5,
            y: 3,
            width: 4,
            height: 2,
        };
        let p = CompositeParams::group(
            &Group::dissolve(
                Side::NOTHING,
                Side::opaque(Input::Title { crop }),
                [0.5, 0.5],
            ),
            [0.0; 3],
            VIEWER,
        )
        .unwrap();
        assert!(!p.reads(0) && p.reads(1));
        let texel = |x: u32, y: u32| [x as u16 * 1000, y as u16 * 1000, 7, 65535];
        for y in 0..8 {
            for x in 0..12 {
                let inside = (5..9).contains(&x) && (3..5).contains(&y);
                let got = cpu::title_texel(&p, 1, (x, y));
                let want = if inside { Some((x - 5, y - 3)) } else { None };
                assert_eq!(got, want, "{x} {y}");
                let side = cpu::side(&p, 1, (x, y), SideSample::Title(&texel));
                let want = match got {
                    Some((tx, ty)) => texel(tx, ty).map(|v| f32::from(v) / 65535.0),
                    None => [0.0; 4],
                };
                assert_eq!(side, want);
            }
        }
        // An empty title draws nothing.
        let empty = Input::Title {
            crop: PixelRect { width: 0, ..crop },
        };
        assert!(!Group::single(Side::opaque(empty)).contributes());
    }

    #[test]
    fn passes_pick_the_cheapest_submission() {
        let fit = PixelRect {
            x: 0,
            y: 0,
            width: 64,
            height: 36,
        };
        let crop = PixelRect {
            x: 10,
            y: 20,
            width: 30,
            height: 5,
        };
        let crop2 = PixelRect {
            x: 4,
            y: 22,
            width: 8,
            height: 10,
        };
        let file = Side::opaque(Input::File { fit });
        let title = Side::opaque(Input::Title { crop });
        let solid = Side::opaque(Input::Solid([0.5; 3]));
        let matte = [0.1; 3];
        let collect =
            |groups: &[Group]| -> Vec<Pass> { passes(groups, matte, VIEWER).unwrap().collect() };
        let clear = |target| Pass::Clear {
            target,
            rgba: [0.0, 0.0, 0.0, 1.0],
        };

        // Nothing contributes.
        assert_eq!(collect(&[]), [clear(PassTarget::Output)]);
        let hidden = [
            Group::single(Side::NOTHING),
            Group::dissolve(Side::NOTHING, Side::new(file.input, 0.0), [0.5, 0.5]),
        ];
        assert_eq!(shape(&hidden), Shape::Empty);
        assert_eq!(collect(&hidden), [clear(PassTarget::Output)]);

        // One file at unit weight and opacity: the direct draw, whichever side it is on.
        assert_eq!(
            collect(&[Group::single(file)]),
            [Pass::Direct { group: 0, side: 0 }]
        );
        let incoming = [hidden[0], Group::dissolve(Side::NOTHING, file, [0.0, 1.0])];
        assert_eq!(collect(&incoming), [Pass::Direct { group: 1, side: 1 }]);

        // Any other single group goes straight to the target, the pure dip color included.
        for g in [
            Group::single(Side::new(file.input, 0.5)),
            Group::single(title),
            Group::single(solid),
            Group::dissolve(file, file, [0.5, 0.5]),
            Group::dip(Side::NOTHING, Side::NOTHING, [0.0, 0.0], [1.0; 3]),
        ] {
            assert_eq!(
                collect(&[g]),
                [Pass::Draw(Draw {
                    entry: Entry::GroupFinish,
                    target: PassTarget::Output,
                    blend: Blend::Replace,
                    scissor: None,
                    group: Some(0),
                    params: CompositeParams::group(&g, matte, VIEWER).unwrap(),
                })],
                "{g:?}"
            );
        }

        // Several groups: clear the accumulator, draw each contributing group bottom to top
        // (titles alone limited to their crops), finish.
        let two_titles = Group::dissolve(
            title,
            Side::opaque(Input::Title { crop: crop2 }),
            [0.5, 0.5],
        );
        let groups = [
            Group::single(file),
            Group::single(Side::NOTHING),
            Group::single(title),
            two_titles,
            Group::dip(title, Side::NOTHING, [0.5, 0.0], [0.0; 3]),
        ];
        assert_eq!(shape(&groups), Shape::Layered);
        let accumulate = |group: usize, scissor| {
            Pass::Draw(Draw {
                entry: Entry::Group,
                target: PassTarget::Accumulator,
                blend: Blend::PremultipliedOver,
                scissor,
                group: Some(group),
                params: CompositeParams::group(&groups[group], matte, VIEWER).unwrap(),
            })
        };
        assert_eq!(
            collect(&groups),
            [
                clear(PassTarget::Accumulator),
                accumulate(0, None),
                accumulate(2, Some(crop)),
                accumulate(
                    3,
                    Some(PixelRect {
                        x: 4,
                        y: 20,
                        width: 36,
                        height: 12
                    })
                ),
                accumulate(4, None),
                Pass::Draw(Draw {
                    entry: Entry::Finish,
                    target: PassTarget::Output,
                    blend: Blend::Replace,
                    scissor: None,
                    group: None,
                    params: CompositeParams::finish_only(VIEWER).unwrap(),
                }),
            ]
        );
        assert_eq!(
            [Entry::Group, Entry::GroupFinish, Entry::Finish].map(Entry::fragment),
            ["fs_group", "fs_group_finish", "fs_finish"]
        );

        // Linear and sRGB output exist on the direct path only.
        for output in [OutputEncoding::Linear, OutputEncoding::Srgb] {
            let finish = Finish {
                output,
                dither_bits: None,
            };
            assert!(passes(&[Group::single(file)], matte, finish).is_ok());
            assert!(passes(&[], matte, finish).is_ok());
            for groups in [&[Group::single(title)][..], &groups[..]] {
                assert_eq!(
                    passes(groups, matte, finish).unwrap_err(),
                    CompositeError::UnsupportedOutput(output)
                );
            }
        }
        // Delivery leaves the accumulator as it is.
        assert!(Finish::DELIVERY.is_identity());
        assert!(!VIEWER.is_identity());
        assert!(
            !Finish {
                output: OutputEncoding::Rec709,
                dither_bits: Some(10)
            }
            .is_identity()
        );
    }

    #[test]
    fn group_params_hold_what_the_shader_reads() {
        let fit = PixelRect {
            x: 3,
            y: -2,
            width: 10,
            height: 12,
        };
        let g = Group::dip(
            Side::new(Input::File { fit }, 0.5),
            Side::opaque(Input::Solid([0.2, 0.3, 0.4])),
            [0.5, 0.25],
            [1.0, 0.9, 0.8],
        );
        let p = CompositeParams::group(&g, [0.05; 3], VIEWER).unwrap();
        assert_eq!(p.kinds, [FILE, SOLID, 0, 0]);
        assert_eq!(p.factors, [0.25, 0.25, 0.25, 0.0]);
        assert_eq!(p.dip, [1.0, 0.9, 0.8, 1.0]);
        assert_eq!(p.rect_a, [3.0, -2.0, 13.0, 10.0]);
        assert_eq!(p.color_a, [0.05, 0.05, 0.05, 1.0]);
        assert_eq!(p.color_b, [0.2, 0.3, 0.4, 1.0]);
        assert_eq!(p.finish, [1.0, 1.0 / 255.0, 0.0, 0.0]);
        assert!(p.reads(0) && !p.reads(1));
        // A side with nothing to show is not read, whatever its input.
        let hidden = Group::dissolve(
            Side::new(Input::File { fit }, 0.0),
            Side::NOTHING,
            [1.0, 0.0],
        );
        let p = CompositeParams::group(&hidden, [0.0; 3], VIEWER).unwrap();
        assert_eq!(p.kinds, [NOTHING; 4]);
        assert!(!p.reads(0));
        assert!(!p.reads(1));
    }

    #[test]
    fn dither_noise_is_triangular_within_one_step() {
        let (mut sum, mut inner, n) = (0.0f64, 0u32, 256 * 256);
        for y in 0..256 {
            for x in 0..256 {
                let v = cpu::dither_noise(x as f32 + 0.5, y as f32 + 0.5);
                assert!((-1.0..=1.0).contains(&v), "{v}");
                sum += f64::from(v);
                inner += u32::from(v.abs() < 0.5);
            }
        }
        assert!(
            (sum / f64::from(n)).abs() < 0.02,
            "mean {}",
            sum / f64::from(n)
        );
        // A triangular distribution on (−1, 1) has three quarters within ±½.
        let share = f64::from(inner) / f64::from(n);
        assert!((share - 0.75).abs() < 0.03, "{share}");
        // Scaled by one step of the target, as the direct draw does.
        for bits in [None, Some(0), Some(8), Some(10), Some(16), Some(17)] {
            let p = CompositeParams::finish_only(Finish {
                output: OutputEncoding::Rec709,
                dither_bits: bits,
            })
            .unwrap();
            assert_eq!(p.finish[1], crate::params::dither_amplitude(bits));
        }
    }

    #[test]
    fn half_rounds_like_binary16() {
        let p = f32::powi;
        for v in [
            0.0,
            1.0,
            0.5,
            -3.0,
            2048.0,
            65504.0,
            p(2.0, -14),
            p(2.0, -24),
        ] {
            assert_eq!(cpu::half(v), v);
        }
        // Ties go to the even neighbor.
        assert_eq!(cpu::half(1.0 + p(2.0, -11)), 1.0);
        assert_eq!(cpu::half(1.0 + 3.0 * p(2.0, -11)), 1.0 + p(2.0, -9));
        assert_eq!(cpu::half(3.0 * p(2.0, -25)), p(2.0, -23));
        assert_eq!(cpu::half(0.1), 1638.0 / 16384.0);
        assert_eq!(cpu::half(p(2.0, -26)), 0.0);
        assert_eq!(cpu::half(65519.0), 65504.0);
        assert_eq!(cpu::half(65520.0), f32::INFINITY);
        assert_eq!(cpu::half(-65520.0), f32::NEG_INFINITY);
    }
}
