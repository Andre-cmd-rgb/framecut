//! Clips for tests, written with this crate's encoders and FFmpeg's muxers: small, moving
//! pictures whose number can be read back, with what the writer never makes itself
//! (B-frames, open groups of pictures, edit lists, missing color tags).

use std::ffi::CStr;
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::ptr;

use fc_core::{FrameRate, Time};
use fc_media::{
    ChromaSubsampling, ColorPrimaries, ColorRange, ColorTags, DecodePreferences, FrameData,
    HardwarePreference, MatrixCoefficients, ProResProfile, RateControl, TransferCharacteristic,
    VideoCodec, VideoEncoding, VideoFrame,
};
use ffmpeg_next::ffi;
use ffmpeg_next::packet::{Mut as _, Ref as _};

use crate::encode::{self, Candidate, CodecCtx, Family, OpenEncoder, Packet};
use crate::frames::OwnedFrame;
use crate::{AVERROR_EAGAIN, av_err};

pub const REC709: ColorTags = ColorTags {
    matrix: MatrixCoefficients::Bt709,
    primaries: ColorPrimaries::Bt709,
    transfer: TransferCharacteristic::Bt709,
    range: ColorRange::Limited,
};

/// A file in the temporary folder, removed when dropped.
pub struct TempFile(pub PathBuf);

impl TempFile {
    pub fn new(name: &str) -> TempFile {
        TempFile(std::env::temp_dir().join(format!("fc-ffmpeg-{}-{name}", std::process::id())))
    }
}

impl std::ops::Deref for TempFile {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// How to make a clip.
#[derive(Debug, Clone)]
pub struct Clip {
    pub encoder: Encoder,
    pub options: Vec<(String, String)>,
    pub frames: i64,
    pub width: u32,
    pub height: u32,
    /// Keyframe distance.
    pub gop: u32,
    pub color: ColorTags,
    /// What the container says instead of `color`, which only the stream carries then.
    pub container_color: Option<ColorTags>,
    /// Timestamps start this many frames before zero, which MP4 and MOV files hide with an
    /// edit list.
    pub hidden: i64,
    /// The first picture is shown for this many frames more, as the first slide of a show is,
    /// and decoded that much earlier, as encoders have it that store pictures out of order.
    pub first_slide: i64,
    /// Pictures shown at the same time as the one before them.
    pub same_time: Vec<i64>,
    /// How many packets reach the file, for one cut without encoding: it ends in the middle
    /// of decoding, not of showing.
    pub packets: usize,
    /// Packets that don't reach the file though later ones do, as if they were lost.
    pub lost: Range<usize>,
    pub container: Container,
    pub fast_start: bool,
    /// A MOV file in pieces, one per group of pictures, each with its own index.
    pub fragmented: bool,
}

/// What the clip is written as: a container with a full index at once, one that finds its
/// index with the first seek, ones without, one that can't seek to before its first packet
/// and one without a header; one with an index behind each part; and just the stream, without
/// any times.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container {
    Mov,
    Matroska,
    MpegTs,
    Avi,
    MpegPs,
    Mxf,
    Raw,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoder {
    H264,
    Hevc,
    ProRes,
}

impl Clip {
    pub fn new(encoder: Encoder) -> Clip {
        Clip {
            encoder,
            options: Vec::new(),
            frames: 48,
            width: 160,
            height: 96,
            gop: 12,
            color: REC709,
            container_color: None,
            hidden: 0,
            first_slide: 0,
            same_time: Vec::new(),
            packets: usize::MAX,
            lost: 0..0,
            container: Container::Mov,
            fast_start: true,
            fragmented: false,
        }
    }

    pub fn option(mut self, key: &str, value: &str) -> Clip {
        self.options.push((key.into(), value.into()));
        self
    }

    fn candidate(&self) -> Candidate {
        let (name, family) = match self.encoder {
            Encoder::H264 => ("libopenh264", Family::OpenH264),
            Encoder::Hevc => ("libkvazaar", Family::Kvazaar),
            Encoder::ProRes => ("prores_ks", Family::ProResKs),
        };
        Candidate {
            name,
            hardware: false,
            family,
        }
    }

    pub fn encoding(&self) -> VideoEncoding {
        let prores = self.encoder == Encoder::ProRes;
        VideoEncoding {
            codec: match self.encoder {
                Encoder::H264 => VideoCodec::H264,
                Encoder::Hevc => VideoCodec::Hevc,
                Encoder::ProRes => VideoCodec::ProRes(ProResProfile::Standard),
            },
            width: self.width,
            height: self.height,
            frame_rate: FrameRate::FPS_24,
            bit_depth: if prores { 10 } else { 8 },
            chroma: if prores {
                ChromaSubsampling::Cs422
            } else {
                ChromaSubsampling::Cs420
            },
            color: ColorTags {
                // ProRes files can't say which range they use.
                range: if prores {
                    ColorRange::Limited
                } else {
                    self.color.range
                },
                ..self.color.clone()
            },
            rate: if prores {
                RateControl::CodecDefined
            } else {
                RateControl::Vbr {
                    average_bps: 1_000_000,
                    peak_bps: 2_000_000,
                }
            },
            keyframe_interval: self.gop,
        }
    }

    /// Writes the clip. `None` (with a note) when this FFmpeg build lacks the encoder.
    pub fn write(&self, name: &str) -> Option<TempFile> {
        crate::init();
        let (extension, muxer) = match self.container {
            Container::Mov => ("mov", c"mov"),
            Container::Matroska => ("mkv", c"matroska"),
            Container::MpegTs => ("ts", c"mpegts"),
            Container::Avi => ("avi", c"avi"),
            Container::MpegPs => ("mpg", c"mpeg"),
            Container::Mxf => ("mxf", c"mxf"),
            Container::Raw if self.encoder == Encoder::H264 => ("h264", c"h264"),
            Container::Raw => ("hevc", c"hevc"),
        };
        let file = TempFile::new(&format!("{name}.{extension}"));
        // The others have no header for the parameter sets.
        let global = matches!(
            self.container,
            Container::Mov | Container::Matroska | Container::Avi
        );
        let cand = self.candidate();
        let video = self.encoding();
        let OpenEncoder { ctx, pix, .. } =
            match encode::open_encoder(&cand, &video, 1, global, &self.options) {
                Ok(o) => o,
                Err(e) if e.contains("not in this FFmpeg build") => {
                    eprintln!("skipping: {} {e}", cand.name);
                    return None;
                }
                Err(e) => panic!("{}: {e}", cand.name),
            };
        // SAFETY: an open encoder, a muxer of our own and packets moved between them; every
        // result is checked.
        unsafe {
            let c_path = crate::c_path(&file).unwrap();
            let mut oc = ptr::null_mut();
            let r = ffi::avformat_alloc_output_context2(
                &mut oc,
                ptr::null(),
                muxer.as_ptr(),
                c_path.as_ptr(),
            );
            assert!(r >= 0, "{}", av_err(r));
            let st = ffi::avformat_new_stream(oc, ptr::null());
            assert!(ffi::avcodec_parameters_from_context((*st).codecpar, ctx.0) >= 0);
            if let Some(color) = &self.container_color {
                let par = &mut *(*st).codecpar;
                par.color_primaries = encode::primaries(&color.primaries);
                par.color_trc = encode::transfer(&color.transfer);
                par.color_space = encode::matrix(&color.matrix);
                par.color_range = encode::range(color.range);
            }
            (*st).time_base = ffi::AVRational { num: 1, den: 2400 };
            (*st).avg_frame_rate = (*ctx.0).framerate;
            assert!(ffi::avio_open(&mut (*oc).pb, c_path.as_ptr(), ffi::AVIO_FLAG_WRITE) >= 0);
            if self.container == Container::Mov && !self.fragmented {
                // Keep negative timestamps, for the edit list.
                (*oc).avoid_negative_ts = 0;
            }
            let mut opts = encode::Dict::new();
            if self.fragmented {
                opts.set("movflags", "+frag_keyframe");
            } else if self.fast_start && self.container == Container::Mov {
                opts.set("movflags", "+faststart");
            }
            let r = ffi::avformat_write_header(oc, &mut opts.0);
            assert!(r >= 0, "{}", av_err(r));
            let mut done = 0;
            for i in 0..=self.frames {
                let frame = (i < self.frames).then(|| picture(&video, pix, i));
                let r = ffi::avcodec_send_frame(ctx.0, frame.as_ref().map_or(ptr::null(), |f| f.0));
                assert!(r >= 0, "{}", av_err(r));
                self.drain(&ctx, oc, st, &mut done);
            }
            let r = ffi::av_write_trailer(oc);
            assert!(r >= 0, "{}", av_err(r));
            ffi::avio_closep(&mut (*oc).pb);
            ffi::avformat_free_context(oc);
        }
        Some(file)
    }

    /// Moves finished packets into the file, except those that don't belong there. `done` counts
    /// them all.
    unsafe fn drain(
        &self,
        enc: &CodecCtx,
        oc: *mut ffi::AVFormatContext,
        st: *mut ffi::AVStream,
        done: &mut usize,
    ) {
        let pkt = Packet::alloc();
        loop {
            // SAFETY: the caller's open encoder and muxer.
            unsafe {
                let r = ffi::avcodec_receive_packet(enc.0, pkt.0);
                if r == AVERROR_EAGAIN || r == ffi::AVERROR_EOF {
                    return;
                }
                assert!(r >= 0, "{}", av_err(r));
                let index = std::mem::replace(done, *done + 1);
                if index >= self.packets || self.lost.contains(&index) {
                    continue;
                }
                let p = &mut *pkt.0;
                if !self.same_time.is_empty() {
                    // Decoded early enough to be shown a picture sooner.
                    p.dts -= 1;
                    p.pts -= i64::from(self.same_time.contains(&p.pts));
                }
                if self.first_slide > 0 {
                    let after = |t: i64| if t > 0 { t + self.first_slide } else { t };
                    (p.pts, p.dts) = (after(p.pts), after(p.dts));
                    p.dts -= if index == 0 { self.first_slide } else { 0 };
                }
                p.pts -= self.hidden;
                p.dts -= self.hidden;
                p.duration = 1;
                ffi::av_packet_rescale_ts(pkt.0, (*enc.0).time_base, (*st).time_base);
                (*pkt.0).stream_index = 0;
                let r = ffi::av_interleaved_write_frame(oc, pkt.0);
                assert!(r >= 0, "{}", av_err(r));
            }
        }
    }
}

/// Picture `n`: a moving texture, so every packet has some size and predicted pictures need
/// the ones before.
fn picture(video: &VideoEncoding, pix: ffi::AVPixelFormat, n: i64) -> OwnedFrame {
    let frame = OwnedFrame::alloc();
    // SAFETY: a fresh frame, described, given buffers and filled inside them.
    unsafe {
        let f = &mut *frame.0;
        f.width = video.width as i32;
        f.height = video.height as i32;
        f.format = pix as i32;
        f.pts = n;
        f.duration = 1;
        assert!(ffi::av_frame_get_buffer(frame.0, 0) >= 0);
        let wide = video.bit_depth > 8;
        for plane in 0..3 {
            if f.data[plane].is_null() {
                continue;
            }
            // Interleaved chroma (NV12) is as wide as luma; planar 4:2:0 and 4:2:2 half.
            let two = f.data[2].is_null();
            let w = if plane == 0 || two {
                f.width
            } else {
                f.width / 2
            };
            let half = plane > 0 && video.chroma == ChromaSubsampling::Cs420;
            let h = if half { f.height / 2 } else { f.height };
            for y in 0..h as i64 {
                let row = f.data[plane].offset(y as isize * f.linesize[plane] as isize);
                for x in 0..w as i64 {
                    let v = (((x + 3 * n) * 7) ^ ((y + n) * 13)) & 0x7f;
                    let v = v + 64 + (n % 16);
                    if wide {
                        (row as *mut u16).add(x as usize).write((v * 4) as u16);
                    } else {
                        row.add(x as usize).write(v as u8);
                    }
                }
            }
        }
    }
    frame
}

/// One file like `files` (MOV or MPEG-TS) with their pictures, clips of one codec and size,
/// one after another, and the parameter sets of each.
pub fn join(files: &[&Path], name: &str) -> TempFile {
    let ts = files[0].extension().is_some_and(|e| e == "ts");
    let (extension, muxer) = if ts {
        ("ts", c"mpegts")
    } else {
        ("mov", c"mov")
    };
    let out = TempFile::new(&format!("{name}.{extension}"));
    // SAFETY: a muxer of our own, given packets of open inputs; every result is checked.
    unsafe {
        let c_path = crate::c_path(&out).unwrap();
        let mut oc = ptr::null_mut();
        let r = ffi::avformat_alloc_output_context2(
            &mut oc,
            ptr::null(),
            muxer.as_ptr(),
            c_path.as_ptr(),
        );
        assert!(r >= 0, "{}", av_err(r));
        let st = ffi::avformat_new_stream(oc, ptr::null());
        assert!(ffi::avio_open(&mut (*oc).pb, c_path.as_ptr(), ffi::AVIO_FLAG_WRITE) >= 0);
        let (mut from, mut decoded) = (0, None);
        for (i, file) in files.iter().enumerate() {
            let mut input = crate::open_container(file).unwrap();
            let source = *(*input.as_ptr()).streams;
            let par = &*(*source).codecpar;
            if i == 0 {
                assert!(ffi::avcodec_parameters_copy((*st).codecpar, par) >= 0);
                (*(*st).codecpar).codec_tag = 0;
                (*st).time_base = (*source).time_base;
                assert!(ffi::avformat_write_header(oc, ptr::null_mut()) >= 0);
            }
            let mut packet = ffmpeg_next::Packet::empty();
            // Transport streams don't start at zero.
            let start = packets(file, 0).iter().map(|p| p.pts).min().unwrap();
            let start = ffi::av_rescale_q(start, (*source).time_base, (*st).time_base);
            let (mut first, mut end, mut by) = (i > 0, from, None);
            while crate::read_packet(&mut packet, &mut input).is_ok() {
                let p = packet.as_mut_ptr();
                if std::mem::take(&mut first) {
                    let size = par.extradata_size as usize;
                    let data = ffi::av_packet_new_side_data(
                        p,
                        ffi::AVPacketSideDataType::AV_PKT_DATA_NEW_EXTRADATA,
                        size,
                    );
                    assert!(!data.is_null());
                    ptr::copy_nonoverlapping(par.extradata, data, size);
                }
                ffi::av_packet_rescale_ts(p, (*source).time_base, (*st).time_base);
                // Right after the pictures before, unless decoding would start too early.
                let by = *by.get_or_insert_with(|| {
                    let earliest = decoded.map_or(i64::MIN, |t: i64| t + 1 - (*p).dts);
                    earliest.max(from - start)
                });
                (*p).pts += by;
                (*p).dts += by;
                decoded = Some((*p).dts);
                end = end.max((*p).pts + (*p).duration);
                let r = ffi::av_interleaved_write_frame(oc, p);
                assert!(r >= 0, "{}", av_err(r));
            }
            from = end;
        }
        assert!(ffi::av_write_trailer(oc) >= 0);
        ffi::avio_closep(&mut (*oc).pb);
        ffi::avformat_free_context(oc);
    }
    out
}

/// Two seconds of a rising tone at 48 kHz, mono, in a file with nothing else. `None` (with a
/// note) when this FFmpeg build lacks the encoder.
pub fn tone(encoder: &CStr, muxer: &CStr, name: &str) -> Option<TempFile> {
    tone_in(encoder, 0, muxer, name)
}

/// [`tone`] in frames of `length` samples, for encoders that leave the choice, or 0 for theirs.
pub fn tone_in(encoder: &CStr, length: i32, muxer: &CStr, name: &str) -> Option<TempFile> {
    let wave = |t: f64| (t * (300.0 + 200.0 * t) * std::f64::consts::TAU).sin();
    sound_in(encoder, length, muxer, name, wave)
}

/// [`tone_in`] with the level `wave` gives for each time in seconds.
pub fn sound_in(
    encoder: &CStr,
    length: i32,
    muxer: &CStr,
    name: &str,
    wave: impl Fn(f64) -> f64,
) -> Option<TempFile> {
    crate::init();
    let file = TempFile::new(name);
    // SAFETY: an encoder and a muxer of our own, given frames that hold what they say; every
    // result is checked.
    unsafe {
        let codec = ffi::avcodec_find_encoder_by_name(encoder.as_ptr());
        if codec.is_null() {
            eprintln!("skipping: no encoder {encoder:?}");
            return None;
        }
        let enc = CodecCtx(ffi::avcodec_alloc_context3(codec));
        let c = &mut *enc.0;
        // The only kind of samples it takes.
        let float = encoder == c"libvorbis";
        c.sample_fmt = if float {
            ffi::AVSampleFormat::AV_SAMPLE_FMT_FLTP
        } else {
            ffi::AVSampleFormat::AV_SAMPLE_FMT_S16
        };
        c.sample_rate = 48_000;
        c.frame_size = length;
        c.time_base = ffi::AVRational {
            num: 1,
            den: 48_000,
        };
        ffi::av_channel_layout_default(&mut c.ch_layout, 1);
        let r = ffi::avcodec_open2(enc.0, codec, ptr::null_mut());
        assert!(r >= 0, "{}", av_err(r));
        let c_path = crate::c_path(&file).unwrap();
        let mut oc = ptr::null_mut();
        let r = ffi::avformat_alloc_output_context2(
            &mut oc,
            ptr::null(),
            muxer.as_ptr(),
            c_path.as_ptr(),
        );
        assert!(r >= 0, "{}", av_err(r));
        let st = ffi::avformat_new_stream(oc, ptr::null());
        assert!(ffi::avcodec_parameters_from_context((*st).codecpar, enc.0) >= 0);
        (*st).time_base = c.time_base;
        assert!(ffi::avio_open(&mut (*oc).pb, c_path.as_ptr(), ffi::AVIO_FLAG_WRITE) >= 0);
        assert!(ffi::avformat_write_header(oc, ptr::null_mut()) >= 0);
        let len = i64::from(c.frame_size);
        let pkt = Packet::alloc();
        for i in 0..=96_000 / len {
            let frame = OwnedFrame::alloc();
            let f = &mut *frame.0;
            (f.format, f.sample_rate) = (c.sample_fmt as i32, c.sample_rate);
            (f.nb_samples, f.pts) = (c.frame_size, i * len);
            assert!(ffi::av_channel_layout_copy(&mut f.ch_layout, &c.ch_layout) >= 0);
            assert!(ffi::av_frame_get_buffer(frame.0, 0) >= 0);
            for n in 0..len {
                let v = wave((i * len + n) as f64 / 48_000.0) * 12_000.0;
                let n = n as usize;
                if float {
                    (f.data[0] as *mut f32).add(n).write(v as f32 / 32_768.0);
                } else {
                    (f.data[0] as *mut i16).add(n).write(v as i16);
                }
            }
            let last = i == 96_000 / len;
            let input = if last { ptr::null() } else { frame.0 };
            assert!(ffi::avcodec_send_frame(enc.0, input) >= 0);
            while ffi::avcodec_receive_packet(enc.0, pkt.0) >= 0 {
                ffi::av_packet_rescale_ts(pkt.0, c.time_base, (*st).time_base);
                let r = ffi::av_interleaved_write_frame(oc, pkt.0);
                assert!(r >= 0, "{}", av_err(r));
            }
        }
        assert!(ffi::av_write_trailer(oc) >= 0);
        ffi::avio_closep(&mut (*oc).pb);
        ffi::avformat_free_context(oc);
    }
    Some(file)
}

/// A packet as the demuxer returns it.
#[derive(Debug, Clone)]
pub struct Pkt {
    pub pts: i64,
    pub pos: usize,
    pub size: usize,
    pub key: bool,
}

pub fn packets(path: &Path, stream: usize) -> Vec<Pkt> {
    crate::init();
    let mut input = crate::open_container(path).unwrap();
    let mut packet = ffmpeg_next::Packet::empty();
    let mut out = Vec::new();
    while crate::read_packet(&mut packet, &mut input).is_ok() {
        // SAFETY: the packet just read.
        let p = unsafe { &*packet.as_ptr() };
        if p.stream_index as usize == stream {
            out.push(Pkt {
                pts: p.pts,
                pos: p.pos as usize,
                size: p.size as usize,
                key: p.flags & ffmpeg_next::ffi::AV_PKT_FLAG_KEY != 0,
            });
        }
    }
    out
}

/// Moves the boxes of a MOV file's sample table, from `name` on, to `at` bytes after the
/// start of its index, with an empty box before them. The index comes last in the file.
pub fn push_box(path: &Path, name: &[u8; 4], at: usize) {
    edit(path, |b| {
        let find = |b: &[u8], name: &[u8; 4], from: usize| {
            from + b[from..].windows(4).position(|w| w == name).unwrap() - 4
        };
        let mut parents = vec![find(b, b"moov", 0)];
        for name in [b"trak", b"mdia", b"minf", b"stbl"] {
            parents.push(find(b, name, parents[parents.len() - 1]));
        }
        let place = find(b, name, parents[4]);
        let free = parents[0] + at - place;
        for p in parents {
            let size = u32::from_be_bytes(b[p..p + 4].try_into().unwrap());
            b[p..p + 4].copy_from_slice(&(size + free as u32).to_be_bytes());
        }
        let mut empty = vec![0; free];
        empty[..4].copy_from_slice(&(free as u32).to_be_bytes());
        empty[4..8].copy_from_slice(b"free");
        b.splice(place..place, empty);
    });
}

/// The H.264 movie at `from`, not encoded again, whose stream hides this many more pixels at the
/// left, top, right and bottom. `None` (with a note) when this FFmpeg build can't do that.
pub fn cropped(from: &Path, name: &str, [l, t, r, b]: [u32; 4]) -> Option<TempFile> {
    crate::init();
    let file = TempFile::new(name);
    let mut input = crate::open_container(from).unwrap();
    // SAFETY: a filter and a muxer of our own, given the parameters and packets of an open
    // input; every result is checked.
    unsafe {
        let filter = ffi::av_bsf_get_by_name(c"h264_metadata".as_ptr());
        if filter.is_null() {
            eprintln!("skipping: no h264_metadata filter");
            return None;
        }
        let ok = |r: i32| assert!(r >= 0, "{}", av_err(r));
        let mut bsf = ptr::null_mut();
        ok(ffi::av_bsf_alloc(filter, &mut bsf));
        let st = input.stream(0).unwrap();
        let params = st.parameters();
        ok(ffi::avcodec_parameters_copy((*bsf).par_in, params.as_ptr()));
        (*bsf).time_base_in = st.time_base().into();
        for (key, n) in [
            (c"crop_left", l),
            (c"crop_top", t),
            (c"crop_right", r),
            (c"crop_bottom", b),
        ] {
            ok(ffi::av_opt_set_int(
                (*bsf).priv_data,
                key.as_ptr(),
                n.into(),
                0,
            ));
        }
        ok(ffi::av_bsf_init(bsf));
        let path = crate::c_path(&file).unwrap();
        let mut oc = ptr::null_mut();
        ok(ffi::avformat_alloc_output_context2(
            &mut oc,
            ptr::null(),
            c"mov".as_ptr(),
            path.as_ptr(),
        ));
        let out = ffi::avformat_new_stream(oc, ptr::null());
        ok(ffi::avcodec_parameters_copy(
            (*out).codecpar,
            (*bsf).par_out,
        ));
        ((*(*out).codecpar).width, (*(*out).codecpar).height) = (
            (*(*bsf).par_in).width - (l + r) as i32,
            (*(*bsf).par_in).height - (t + b) as i32,
        );
        (*out).time_base = (*bsf).time_base_in;
        ok(ffi::avio_open(
            &mut (*oc).pb,
            path.as_ptr(),
            ffi::AVIO_FLAG_WRITE,
        ));
        ok(ffi::avformat_write_header(oc, ptr::null_mut()));
        let mut packet = ffmpeg_next::Packet::empty();
        while crate::read_packet(&mut packet, &mut input).is_ok() {
            if packet.stream() != 0 {
                continue;
            }
            ok(ffi::av_bsf_send_packet(bsf, packet.as_mut_ptr()));
            ok(ffi::av_bsf_receive_packet(bsf, packet.as_mut_ptr()));
            ffi::av_packet_rescale_ts(packet.as_mut_ptr(), (*bsf).time_base_in, (*out).time_base);
            ok(ffi::av_interleaved_write_frame(oc, packet.as_mut_ptr()));
        }
        ok(ffi::av_write_trailer(oc));
        ffi::avio_closep(&mut (*oc).pb);
        ffi::avformat_free_context(oc);
        ffi::av_bsf_free(&mut bsf);
    }
    Some(file)
}

/// Changes a file's bytes.
pub fn edit(path: &Path, f: impl FnOnce(&mut Vec<u8>)) {
    let mut bytes = std::fs::read(path).unwrap();
    f(&mut bytes);
    std::fs::write(path, bytes).unwrap();
}

/// Software decoding with `threads` threads.
pub fn software(threads: u16) -> DecodePreferences {
    DecodePreferences {
        hardware: HardwarePreference::Avoid,
        keep_on_gpu: false,
        max_threads: threads,
        ..Default::default()
    }
}

/// The time of picture `n` in clips without hidden frames.
pub fn at(n: i64) -> Time {
    FrameRate::FPS_24.time_of_frame(n)
}

/// Time, color and a hash of the visible samples.
pub type Seen = (Time, ColorTags, u64);

pub fn seen(f: &VideoFrame) -> Seen {
    let FrameData::Cpu(planes) = &f.data else {
        panic!("not a software frame");
    };
    let bytes = if f.layout.bit_depth > 8 { 2 } else { 1 };
    let mut hash = DefaultHasher::new();
    for i in 0..planes.plane_count() {
        let half = i > 0 && f.layout.chroma != ChromaSubsampling::Cs444;
        let w = f.width as usize * bytes / if half { 2 } else { 1 };
        let mut rows = 0;
        for row in planes.plane(i).chunks_exact(planes.stride(i).max(1)) {
            row[..w].hash(&mut hash);
            rows += 1;
        }
        assert!(rows > 0, "plane {i} is empty");
    }
    (f.pts, f.color.clone(), hash.finish())
}
