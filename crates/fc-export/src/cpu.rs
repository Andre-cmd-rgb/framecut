//! Export pictures drawn on the CPU, by `fc_render`'s mirror of the shaders.
//!
//! The same passes, parameters and arithmetic as a GPU backend, down to the half-float
//! accumulator, so the whole export path runs where there is no GPU: in tests on every
//! system, and in `framecut-export --renderer cpu`. Exactness comes first; it still spreads
//! the rows over threads and reuses the grade of equal pixels.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use fc_color::Lut3d;
use fc_media::{FrameData, GpuDevice, VideoFrame};
use fc_playback::plan::{FramePlan, Input, Side, TitleView};
use fc_render::cpu::{self, SideSample};
use fc_render::{
    CompositeParams, Entry, Group, Pass, PixelRect, PlaneSetup, ShaderParams, Shape, place,
    source_params,
};

use crate::FrameRenderer;

/// Rows a thread draws at a time.
const BAND: usize = 16;

/// Draws export pictures on the CPU. Decoders deliver to CPU memory for it
/// ([`FrameRenderer::device`] is `None`).
#[derive(Debug)]
pub struct CpuFrameRenderer {
    threads: usize,
    /// Finished pictures, oldest first.
    done: VecDeque<Vec<u16>>,
    /// Buffers to draw into again.
    spare: Vec<Vec<u16>>,
    groups: Vec<Group>,
}

impl CpuFrameRenderer {
    /// Draws with up to `threads` threads.
    pub fn new(threads: u16) -> CpuFrameRenderer {
        CpuFrameRenderer {
            threads: usize::from(threads.max(1)),
            done: VecDeque::new(),
            spare: Vec::new(),
            groups: Vec::new(),
        }
    }
}

impl FrameRenderer for CpuFrameRenderer {
    fn device(&self) -> Option<Arc<dyn GpuDevice>> {
        None
    }

    fn begin_plan(&mut self, plan: &FramePlan<'_>) -> Result<(), String> {
        let (width, height) = (plan.target.width as usize, plan.target.height as usize);
        if width == 0 || height == 0 {
            return Err(format!("a {width}x{height} picture"));
        }
        if !plan.target.finish.is_identity() {
            return Err("the CPU renderer draws undithered Rec.709 pictures only".into());
        }
        let mut groups = std::mem::take(&mut self.groups);
        plan.groups_into(&mut groups);
        let mut out = self.spare.pop().unwrap_or_default();
        out.resize(width * height * 4, 0);
        let drawn = Drawing::new(plan, &groups).map(|d| d.draw(&mut out, width, self.threads));
        self.groups = groups;
        match drawn {
            Ok(()) => {
                self.done.push_back(out);
                Ok(())
            }
            Err(e) => {
                self.spare.push(out);
                Err(e)
            }
        }
    }

    fn finish(&mut self, out: &mut Vec<u16>) -> Result<(), String> {
        let done = self.done.pop_front().ok_or("no picture was started")?;
        self.spare.push(std::mem::replace(out, done));
        Ok(())
    }

    fn set_threads(&mut self, threads: u16) {
        self.threads = usize::from(threads.max(1));
    }

    fn describe(&self) -> String {
        match self.threads {
            1 => "CPU, 1 thread".into(),
            n => format!("CPU, {n} threads"),
        }
    }
}

/// One group of a picture with everything its pixels read.
struct GroupInputs<'a> {
    params: CompositeParams,
    /// Pixels outside it don't change.
    scissor: Option<PixelRect>,
    sides: [SideInput<'a>; 2],
}

enum SideInput<'a> {
    /// A solid color or nothing.
    Params,
    File(Box<FileInput<'a>>),
    Title(TitleView<'a>),
}

/// What a plan draws, bottom group first.
struct Drawing<'a> {
    groups: Vec<GroupInputs<'a>>,
    /// Several groups go through the half-float accumulator, as on the GPU.
    layered: bool,
    finish: CompositeParams,
}

impl<'a> Drawing<'a> {
    fn new(plan: &FramePlan<'a>, groups: &[Group]) -> Result<Drawing<'a>, String> {
        let target = &plan.target;
        let error = |e: fc_render::CompositeError| e.to_string();
        let passes = fc_render::passes(groups, target.matte, target.finish).map_err(error)?;
        let mut drawing = Drawing {
            groups: Vec::new(),
            layered: passes.shape() == Shape::Layered,
            finish: CompositeParams::finish_only(target.finish).map_err(error)?,
        };
        for pass in passes {
            let (index, scissor, params) = match pass {
                // The accumulator and an empty picture start black, as `draw` does.
                Pass::Clear { .. } => continue,
                // A single opaque file: the group shader gives the grade draw's values.
                Pass::Direct { group, .. } => (
                    group,
                    None,
                    CompositeParams::group(&groups[group], target.matte, target.finish)
                        .map_err(error)?,
                ),
                Pass::Draw(d) => match (d.entry, d.group) {
                    (Entry::Group | Entry::GroupFinish, Some(g)) => (g, d.scissor, d.params),
                    _ => continue,
                },
            };
            // Groups are the plan's layers bottom first, one each.
            let layers = &plan.slot.layers;
            let layer = &layers[layers.len() - 1 - index];
            let side = |i: usize, side: Option<&Side>| match side {
                Some(side) if params.reads(i) => side_input(plan, side),
                _ => Ok(SideInput::Params),
            };
            drawing.groups.push(GroupInputs {
                params,
                scissor,
                sides: [side(0, Some(&layer.a))?, side(1, layer.b.as_ref())?],
            });
        }
        Ok(drawing)
    }

    fn draw(&self, out: &mut [u16], width: usize, threads: usize) {
        let bands = Mutex::new(out.chunks_mut(width * 4 * BAND).enumerate());
        let work = || {
            let mut memos: Vec<[Memo; 2]> = self
                .groups
                .iter()
                .map(|g| g.sides.each_ref().map(Memo::new))
                .collect();
            loop {
                let next = bands.lock().unwrap_or_else(|e| e.into_inner()).next();
                let Some((i, band)) = next else { return };
                for (y, row) in band.chunks_exact_mut(width * 4).enumerate() {
                    self.row(row, (i * BAND + y) as u32, &mut memos);
                }
            }
        };
        std::thread::scope(|s| {
            for _ in 1..threads {
                s.spawn(work);
            }
            work();
        });
    }

    fn row(&self, row: &mut [u16], y: u32, memos: &mut [[Memo; 2]]) {
        for (x, texel) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let pixel = (x as u32, y);
            let mut below = [0.0, 0.0, 0.0, 1.0];
            for (group, memo) in self.groups.iter().zip(memos.iter_mut()) {
                if group.scissor.is_some_and(|r| !contains(&r, pixel)) {
                    continue;
                }
                let l = group.color(pixel, memo);
                below = if self.layered {
                    cpu::over(l, below).map(cpu::half)
                } else {
                    l
                };
            }
            let rgb = cpu::finish(&self.finish, [below[0], below[1], below[2]]);
            for (out, v) in texel.iter_mut().zip(rgb) {
                *out = cpu::texel_code(v);
            }
            texel[3] = u16::MAX;
        }
    }
}

fn contains(r: &PixelRect, (x, y): (u32, u32)) -> bool {
    let inside = |v: u32, from: i32, len: u32| {
        let d = i64::from(v) - i64::from(from);
        d >= 0 && d < i64::from(len)
    };
    inside(x, r.x, r.width) && inside(y, r.y, r.height)
}

impl GroupInputs<'_> {
    fn color(&self, pixel: (u32, u32), memos: &mut [Memo; 2]) -> [f32; 4] {
        let [a, b] = [0, 1].map(|i| match &self.sides[i] {
            SideInput::Params => cpu::side(&self.params, i, pixel, SideSample::Params),
            SideInput::Title(view) => {
                let texel = |x: u32, y: u32| {
                    let at = (y as usize * view.crop.width as usize + x as usize) * 4;
                    [0, 1, 2, 3].map(|c| view.pixels[at + c])
                };
                cpu::side(&self.params, i, pixel, SideSample::Title(&texel))
            }
            SideInput::File(file) => file.color(&self.params, i, pixel, &mut memos[i]),
        });
        cpu::group(&self.params, a, b)
    }
}

/// Colors graded from a file before, by code values: pictures repeat them, and grading is most
/// of the work. One slot per hash, so a lookup is a comparison.
#[derive(Debug, Clone)]
struct Memo(Vec<([f32; 3], [f32; 4])>);

impl Memo {
    const SLOTS: usize = 4096;

    fn new(side: &SideInput<'_>) -> Memo {
        // No code value is NaN (they are read from integers), so an empty slot never matches.
        Memo(match side {
            SideInput::File(_) => vec![([f32::NAN; 3], [0.0; 4]); Memo::SLOTS],
            SideInput::Params | SideInput::Title(_) => Vec::new(),
        })
    }

    fn slot(&mut self, codes: [f32; 3]) -> &mut ([f32; 3], [f32; 4]) {
        let hash = codes.iter().fold(0u32, |h, c| {
            (h.rotate_left(11) ^ c.to_bits()).wrapping_mul(0x9e37_79b1)
        });
        &mut self.0[hash as usize >> (32 - Memo::SLOTS.ilog2())]
    }
}

fn side_input<'a>(plan: &FramePlan<'a>, side: &Side) -> Result<SideInput<'a>, String> {
    match side.input {
        Input::File { picture, look, .. } => {
            let picture = plan
                .slot
                .picture(picture)
                .ok_or_else(|| format!("{} has no picture", side.clip))?;
            let look = plan
                .looks
                .get(look)
                .ok_or_else(|| format!("{} has no look", side.clip))?;
            let frame = picture.frame.frame();
            let setup = PlaneSetup::for_layout(&frame.layout)
                .ok_or_else(|| format!("{} pictures can't be drawn", frame.layout.format))?;
            let texture = (frame.width, frame.height);
            let uv = place(
                frame.visible,
                texture,
                picture.rotation,
                picture.pixel_aspect,
                (plan.target.width, plan.target.height),
            )
            .uv;
            let chroma = setup.plane_size(1, frame.width, frame.height);
            let params = source_params(&setup, &look.color, &look.grade, uv, chroma)
                .map_err(|e| e.to_string())?;
            let lut = look.grade.lut.as_ref().filter(|l| l.strength > 0.0);
            Ok(SideInput::File(Box::new(FileInput {
                params,
                lut: lut.map(|l| &*l.lut),
                planes: planes(frame, &setup)?,
                semi_planar: setup.planes == 2,
            })))
        }
        Input::Title(title) => plan
            .titles
            .get(title)
            .map(SideInput::Title)
            .ok_or_else(|| format!("{} has no title image", side.clip)),
        Input::Solid(_) | Input::Inactive => Ok(SideInput::Params),
    }
}

/// A decoded picture with its grade.
struct FileInput<'a> {
    params: ShaderParams,
    lut: Option<&'a Lut3d>,
    /// Y, then Cb and Cr, or the two of them interleaved.
    planes: Vec<Plane<'a>>,
    semi_planar: bool,
}

impl FileInput<'_> {
    fn codes(&self, luma: [f32; 2], chroma: [f32; 2]) -> [f32; 3] {
        let y = self.planes[0].sample(luma, 0);
        if self.semi_planar {
            let c = &self.planes[1];
            [y, c.sample(chroma, 0), c.sample(chroma, 1)]
        } else {
            let (cb, cr) = (&self.planes[1], &self.planes[2]);
            [y, cb.sample(chroma, 0), cr.sample(chroma, 0)]
        }
    }

    /// `cpu::side` for a file, through `memo`.
    fn color(
        &self,
        params: &CompositeParams,
        side: usize,
        pixel: (u32, u32),
        memo: &mut Memo,
    ) -> [f32; 4] {
        let source = &self.params;
        let at = cpu::source_uv(params, side, source, pixel);
        let codes = at.map_or([0.0; 3], |(luma, chroma)| self.codes(luma, chroma));
        if at.is_some() {
            let (known, color) = memo.slot(codes);
            if *known == codes {
                return *color;
            }
        }
        let sample = SideSample::File {
            source,
            lut: self.lut,
            codes: &|_, _| codes,
        };
        let color = cpu::side(params, side, pixel, sample);
        if at.is_some() {
            *memo.slot(codes) = (codes, color);
        }
        color
    }
}

/// One plane of a CPU frame, read as the shader samples it: linear filtering, clamped to the
/// edges.
struct Plane<'a> {
    data: &'a [u8],
    stride: usize,
    size: (usize, usize),
    /// Interleaved values per texel.
    channels: usize,
    /// Two little-endian bytes per value instead of one.
    wide: bool,
    /// Stored value to code value.
    scale: f32,
}

impl Plane<'_> {
    fn texel(&self, x: usize, y: usize, channel: usize) -> f32 {
        let i = x * self.channels + channel;
        let row = &self.data[y * self.stride..];
        if self.wide {
            f32::from(u16::from_le_bytes([row[2 * i], row[2 * i + 1]]))
        } else {
            f32::from(row[i])
        }
    }

    fn sample(&self, uv: [f32; 2], channel: usize) -> f32 {
        let axis = |v: f32, n: usize| {
            let t = v * n as f32 - 0.5;
            let from = t.floor();
            let clamped = |i: f32| i.clamp(0.0, (n - 1) as f32) as usize;
            (clamped(from), clamped(from + 1.0), t - from)
        };
        let (x0, x1, fx) = axis(uv[0], self.size.0);
        let (y0, y1, fy) = axis(uv[1], self.size.1);
        let row = |y: usize| {
            let (a, b) = (self.texel(x0, y, channel), self.texel(x1, y, channel));
            a + (b - a) * fx
        };
        let (a, b) = (row(y0), row(y1));
        (a + (b - a) * fy) * self.scale
    }
}

/// The planes of a frame in CPU memory, checked to hold every texel `setup` reads.
fn planes<'a>(frame: &'a VideoFrame, setup: &PlaneSetup) -> Result<Vec<Plane<'a>>, String> {
    let FrameData::Cpu(data) = &frame.data else {
        return Err("a picture in GPU memory reached the CPU renderer".into());
    };
    (0..usize::from(setup.planes))
        .map(|i| {
            let (w, h) = setup.plane_size(i, frame.width, frame.height);
            let (w, h) = (w as usize, h as usize);
            let bytes = setup.formats[i].bytes_per_texel() as usize;
            let wide = setup.bit_depth > 8;
            let channels = bytes / if wide { 2 } else { 1 };
            let (plane, stride) = (data.plane(i), data.stride(i));
            let row = w.checked_mul(bytes).filter(|row| w > 0 && *row <= stride);
            // The last row needs no padding.
            let needed =
                row.and_then(|row| stride.checked_mul(h.checked_sub(1)?)?.checked_add(row));
            if needed.is_none_or(|n| plane.len() < n) {
                return Err(format!("plane {i} is smaller than its {w}x{h} picture"));
            }
            Ok(Plane {
                data: plane,
                stride,
                size: (w, h),
                channels,
                wide,
                scale: setup.code_scale / if wide { 65535.0 } else { 255.0 },
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use fc_core::Time;
    use fc_media::{ChromaSubsampling, CpuPlanes, PixelLayout, Rect};

    use super::*;

    #[derive(Debug)]
    struct Planes(Vec<(Vec<u8>, usize)>);

    impl CpuPlanes for Planes {
        fn plane_count(&self) -> usize {
            self.0.len()
        }
        fn plane(&self, index: usize) -> &[u8] {
            self.0.get(index).map_or(&[], |p| &p.0)
        }
        fn stride(&self, index: usize) -> usize {
            self.0.get(index).map_or(0, |p| p.1)
        }
    }

    /// A 4:2:0 picture.
    fn frame(size: (u32, u32), format: &str, data: Vec<(Vec<u8>, usize)>) -> VideoFrame {
        VideoFrame {
            stream: 0,
            pts: Time::ZERO,
            duration: None,
            width: size.0,
            height: size.1,
            visible: Rect {
                x: 0,
                y: 0,
                width: size.0,
                height: size.1,
            },
            layout: PixelLayout {
                format: format.into(),
                bit_depth: if format == "nv12" { 8 } else { 10 },
                chroma: ChromaSubsampling::Cs420,
                planar: true,
                alpha: false,
            },
            color: crate::REC709_LIMITED,
            data: FrameData::Cpu(Arc::new(Planes(data))),
        }
    }

    fn setup(frame: &VideoFrame) -> PlaneSetup {
        PlaneSetup::for_layout(&frame.layout).unwrap()
    }

    #[test]
    fn planes_are_read_between_texels_and_held_at_the_edges() {
        // Rows of three bytes in memory, two in the picture; Cb and Cr interleaved.
        let luma = vec![10, 20, 99, 30, 60];
        let f = frame((2, 2), "nv12", vec![(luma, 3), (vec![100, 200], 2)]);
        let planes = planes(&f, &setup(&f)).unwrap();
        let at = |u, v| planes[0].sample([u, v], 0).round();
        assert_eq!([at(0.25, 0.25), at(0.75, 0.75)], [10.0, 60.0], "centers");
        assert_eq!([at(0.5, 0.25), at(0.5, 0.5)], [15.0, 30.0], "between");
        assert_eq!([at(0.0, 0.0), at(1.0, 1.0)], [10.0, 60.0], "edges");
        let c = |channel| planes[1].sample([0.9, 0.1], channel).round();
        assert_eq!([c(0), c(1)], [100.0, 200.0]);
    }

    #[test]
    fn ten_bit_planes_give_ten_bit_codes() {
        let wide = |values: &[u16], shift: u32| {
            let bytes = values.iter().flat_map(|v| (v << shift).to_le_bytes());
            bytes.collect::<Vec<u8>>()
        };
        // Codes in the low bits, and in the high ones with Cb and Cr interleaved.
        let planar = frame(
            (2, 2),
            "yuv420p10le",
            vec![
                (wide(&[940; 4], 0), 4),
                (wide(&[512], 0), 2),
                (wide(&[64], 0), 2),
            ],
        );
        let p010 = frame(
            (2, 2),
            "p010le",
            vec![(wide(&[940; 4], 6), 4), (wide(&[512, 64], 6), 4)],
        );
        for f in [planar, p010] {
            let planes = planes(&f, &setup(&f)).unwrap();
            let cr = |uv| match &planes[..] {
                [_, _, cr] => cr.sample(uv, 0),
                [_, pair] => pair.sample(uv, 1),
                _ => panic!("{} planes", planes.len()),
            };
            let uv = [0.5; 2];
            let got = [planes[0].sample(uv, 0), planes[1].sample(uv, 0), cr(uv)];
            for (got, want) in got.iter().zip([940.0, 512.0, 64.0]) {
                assert!((got - want).abs() < 0.01, "{got} for {want}");
            }
        }
    }

    #[test]
    fn planes_smaller_than_their_picture_are_refused() {
        let ok = || (vec![0; 4], 2);
        for (data, plane) in [
            // One byte short, rows shorter than the picture, no chroma.
            (vec![(vec![0; 3], 2), (vec![0; 2], 2)], 0),
            (vec![(vec![0; 4], 1), (vec![0; 2], 2)], 0),
            (vec![ok()], 1),
        ] {
            let f = frame((2, 2), "nv12", data);
            let e = planes(&f, &setup(&f)).err().unwrap();
            assert!(e.contains(&format!("plane {plane} is smaller")), "{e}");
        }
    }

    #[test]
    fn pictures_come_only_after_they_were_started() {
        let mut r = CpuFrameRenderer::new(0);
        assert_eq!(r.describe(), "CPU, 1 thread");
        assert!(r.finish(&mut Vec::new()).is_err());
    }
}
