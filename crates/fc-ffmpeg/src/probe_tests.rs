//! Field-for-field equality tests comparing the fast header-first probe against full
//! `avformat_find_stream_info`, across all `media/` test footage and a wide set of synthetic
//! containers and stream configurations generated in-process via FFmpeg.

use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::ptr;
use std::time::{Duration, Instant};

use fc_core::Time;
use fc_media::{MediaError, SourceDescription, StreamDescription, StreamKind};
use ffmpeg_next::ffi;

use super::{
    ProbePath, is_photo, probe, probe_full, probe_with_mode, read_before, replay_stream_info,
    sample_microseconds, upright,
};

/// RAII temporary directory removed when the test exits.
struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "fc-ffmpeg-{prefix}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct VideoSpec<'a> {
    encoder: &'a str,
    pix_fmt: ffi::AVPixelFormat,
    width: i32,
    height: i32,
    time_base: ffi::AVRational,
    framerate: ffi::AVRational,
    pts_and_dur: Vec<(i64, i64)>,
    color_bt709: bool,
    rotation_cw: u16,
    sar: Option<(i32, i32)>,
    options: &'a [(&'a str, &'a str)],
}

struct AudioSpec<'a> {
    encoder: &'a str,
    sample_fmt: ffi::AVSampleFormat,
    sample_rate: i32,
    channels: i32,
    frames: usize,
    start_samples: i64,
}

struct SynthFile<'a> {
    filename: &'a str,
    format: &'a str,
    video: Option<VideoSpec<'a>>,
    audio: Option<AudioSpec<'a>>,
}

/// Less common file properties, for the fixtures that need them.
#[derive(Default)]
struct Extras<'a> {
    /// Container tags, as raw bytes (they need not be UTF-8).
    tags: &'a [(&'a str, &'a [u8])],
    /// Write every video packet, then every audio packet, instead of interleaving by time.
    video_first: bool,
    /// Fill 10-bit 4:2:2 pictures with noise, so intra-only encoders make large frames.
    noise: bool,
    /// Chapters (title, start and end in milliseconds), which the MOV muxer writes as a
    /// chapter track.
    chapters: &'a [(&'a str, i64, i64)],
    /// A start timecode for the video stream, which the MOV muxer writes as a timecode track.
    timecode: Option<&'a str>,
}

/// Generates a tiny synthetic media file in-process via FFmpeg muxers and LGPL software
/// encoders. Returns `None` if an encoder or muxer isn't compiled into this FFmpeg build.
fn generate_file(dir: &Path, spec: &SynthFile<'_>, extras: &Extras<'_>) -> Option<PathBuf> {
    let out_path = dir.join(spec.filename);
    let fmt_c = CString::new(spec.format).unwrap();
    let path_c = CString::new(out_path.to_str().unwrap()).unwrap();

    // SAFETY: local FFmpeg muxing session; every allocated resource is freed before returning.
    unsafe {
        let mut oc: *mut ffi::AVFormatContext = ptr::null_mut();
        if ffi::avformat_alloc_output_context2(
            &mut oc,
            ptr::null(),
            fmt_c.as_ptr(),
            path_c.as_ptr(),
        ) < 0
            || oc.is_null()
        {
            return None;
        }
        let global_header = ((*(*oc).oformat).flags & ffi::AVFMT_GLOBALHEADER) != 0;

        let mut v_enc: *mut ffi::AVCodecContext = ptr::null_mut();
        let mut v_st: *mut ffi::AVStream = ptr::null_mut();
        let mut a_enc: *mut ffi::AVCodecContext = ptr::null_mut();
        let mut a_st: *mut ffi::AVStream = ptr::null_mut();

        let cleanup = |oc: *mut ffi::AVFormatContext,
                       v_enc: &mut *mut ffi::AVCodecContext,
                       a_enc: &mut *mut ffi::AVCodecContext| {
            if !(*v_enc).is_null() {
                ffi::avcodec_free_context(v_enc);
            }
            if !(*a_enc).is_null() {
                ffi::avcodec_free_context(a_enc);
            }
            if !oc.is_null() {
                if !(*oc).pb.is_null() {
                    ffi::avio_closep(&mut (*oc).pb);
                }
                ffi::avformat_free_context(oc);
            }
        };

        if let Some(v) = &spec.video {
            let enc_c = CString::new(v.encoder).unwrap();
            let codec = ffi::avcodec_find_encoder_by_name(enc_c.as_ptr());
            if codec.is_null() {
                cleanup(oc, &mut v_enc, &mut a_enc);
                return None;
            }
            v_enc = ffi::avcodec_alloc_context3(codec);
            if v_enc.is_null() {
                cleanup(oc, &mut v_enc, &mut a_enc);
                return None;
            }
            (*v_enc).width = v.width;
            (*v_enc).height = v.height;
            (*v_enc).pix_fmt = v.pix_fmt;
            (*v_enc).time_base = v.time_base;
            (*v_enc).framerate = v.framerate;
            (*v_enc).bit_rate = 400_000;
            (*v_enc).gop_size = 12;
            (*v_enc).max_b_frames = 0;
            (*v_enc).thread_count = 1;
            if v.color_bt709 {
                (*v_enc).color_primaries = ffi::AVColorPrimaries::AVCOL_PRI_BT709;
                (*v_enc).color_trc = ffi::AVColorTransferCharacteristic::AVCOL_TRC_BT709;
                (*v_enc).colorspace = ffi::AVColorSpace::AVCOL_SPC_BT709;
                (*v_enc).color_range = ffi::AVColorRange::AVCOL_RANGE_MPEG;
            }
            if let Some((num, den)) = v.sar {
                (*v_enc).sample_aspect_ratio = ffi::AVRational { num, den };
            }
            if global_header {
                (*v_enc).flags |= ffi::AV_CODEC_FLAG_GLOBAL_HEADER as i32;
            }

            let mut opts: *mut ffi::AVDictionary = ptr::null_mut();
            for &(k, val) in v.options {
                let kc = CString::new(k).unwrap();
                let vc = CString::new(val).unwrap();
                ffi::av_dict_set(&mut opts, kc.as_ptr(), vc.as_ptr(), 0);
            }
            let r = ffi::avcodec_open2(v_enc, codec, &mut opts);
            ffi::av_dict_free(&mut opts);
            if r < 0 {
                cleanup(oc, &mut v_enc, &mut a_enc);
                return None;
            }

            v_st = ffi::avformat_new_stream(oc, ptr::null());
            if v_st.is_null() || ffi::avcodec_parameters_from_context((*v_st).codecpar, v_enc) < 0 {
                cleanup(oc, &mut v_enc, &mut a_enc);
                return None;
            }
            (*v_st).time_base = v.time_base;
            if let Some((num, den)) = v.sar {
                (*v_st).sample_aspect_ratio = ffi::AVRational { num, den };
            }
            if v.rotation_cw != 0 {
                let sd = ffi::av_packet_side_data_new(
                    &mut (*(*v_st).codecpar).coded_side_data,
                    &mut (*(*v_st).codecpar).nb_coded_side_data,
                    ffi::AVPacketSideDataType::AV_PKT_DATA_DISPLAYMATRIX,
                    9 * std::mem::size_of::<i32>(),
                    0,
                );
                if sd.is_null() {
                    cleanup(oc, &mut v_enc, &mut a_enc);
                    return None;
                }
                ffi::av_display_rotation_set((*sd).data as *mut i32, f64::from(v.rotation_cw));
            }
            if let Some(timecode) = extras.timecode {
                // The muxer counts the timecode in frames of the stream's rate.
                let timecode = CString::new(timecode).unwrap();
                ffi::av_dict_set(
                    &mut (*v_st).metadata,
                    c"timecode".as_ptr(),
                    timecode.as_ptr(),
                    0,
                );
                (*v_st).avg_frame_rate = v.framerate;
            }
        }

        if let Some(a) = &spec.audio {
            let enc_c = CString::new(a.encoder).unwrap();
            let codec = ffi::avcodec_find_encoder_by_name(enc_c.as_ptr());
            if codec.is_null() {
                cleanup(oc, &mut v_enc, &mut a_enc);
                return None;
            }
            a_enc = ffi::avcodec_alloc_context3(codec);
            if a_enc.is_null() {
                cleanup(oc, &mut v_enc, &mut a_enc);
                return None;
            }
            (*a_enc).sample_fmt = a.sample_fmt;
            (*a_enc).sample_rate = a.sample_rate;
            (*a_enc).time_base = ffi::AVRational {
                num: 1,
                den: a.sample_rate,
            };
            ffi::av_channel_layout_default(&mut (*a_enc).ch_layout, a.channels);
            (*a_enc).bit_rate = 128_000;
            (*a_enc).thread_count = 1;
            if global_header {
                (*a_enc).flags |= ffi::AV_CODEC_FLAG_GLOBAL_HEADER as i32;
            }
            if ffi::avcodec_open2(a_enc, codec, ptr::null_mut()) < 0 {
                cleanup(oc, &mut v_enc, &mut a_enc);
                return None;
            }
            a_st = ffi::avformat_new_stream(oc, ptr::null());
            if a_st.is_null() || ffi::avcodec_parameters_from_context((*a_st).codecpar, a_enc) < 0 {
                cleanup(oc, &mut v_enc, &mut a_enc);
                return None;
            }
            (*a_st).time_base = (*a_enc).time_base;
        }

        for &(key, value) in extras.tags {
            let key = CString::new(key).unwrap();
            let value = CString::new(value).unwrap();
            ffi::av_dict_set(&mut (*oc).metadata, key.as_ptr(), value.as_ptr(), 0);
        }
        if !extras.chapters.is_empty() {
            // The list and its chapters become the context's, freed with it.
            let list = ffi::av_malloc(extras.chapters.len() * size_of::<*mut ffi::AVChapter>())
                .cast::<*mut ffi::AVChapter>();
            if list.is_null() {
                cleanup(oc, &mut v_enc, &mut a_enc);
                return None;
            }
            (*oc).chapters = list;
            for (i, &(title, start, end)) in extras.chapters.iter().enumerate() {
                let chapter = ffi::av_mallocz(size_of::<ffi::AVChapter>()).cast::<ffi::AVChapter>();
                if chapter.is_null() {
                    cleanup(oc, &mut v_enc, &mut a_enc);
                    return None;
                }
                (*chapter).id = i as i64;
                (*chapter).time_base = ffi::AVRational { num: 1, den: 1000 };
                (*chapter).start = start;
                (*chapter).end = end;
                let title = CString::new(title).unwrap();
                ffi::av_dict_set(
                    &mut (*chapter).metadata,
                    c"title".as_ptr(),
                    title.as_ptr(),
                    0,
                );
                *list.add(i) = chapter;
                (*oc).nb_chapters = (i + 1) as u32;
            }
        }
        if ffi::avio_open(&mut (*oc).pb, path_c.as_ptr(), ffi::AVIO_FLAG_WRITE) < 0 {
            cleanup(oc, &mut v_enc, &mut a_enc);
            return None;
        }
        if ffi::avformat_write_header(oc, ptr::null_mut()) < 0 {
            cleanup(oc, &mut v_enc, &mut a_enc);
            return None;
        }

        let mut pkt = ffi::av_packet_alloc();
        let drain = |enc: *mut ffi::AVCodecContext,
                     st: *mut ffi::AVStream,
                     pkt: *mut ffi::AVPacket|
         -> bool {
            loop {
                let r = ffi::avcodec_receive_packet(enc, pkt);
                if r == crate::AVERROR_EAGAIN || r == ffi::AVERROR_EOF {
                    return true;
                }
                if r < 0 {
                    return false;
                }
                ffi::av_packet_rescale_ts(pkt, (*enc).time_base, (*st).time_base);
                (*pkt).stream_index = (*st).index;
                let w = if extras.video_first {
                    ffi::av_write_frame(oc, pkt)
                } else {
                    ffi::av_interleaved_write_frame(oc, pkt)
                };
                ffi::av_packet_unref(pkt);
                if w < 0 {
                    return false;
                }
            }
        };

        let mut ok = !pkt.is_null();

        if ok && let Some(v) = &spec.video {
            let mut frame = ffi::av_frame_alloc();
            if frame.is_null() {
                ok = false;
            } else {
                (*frame).format = v.pix_fmt as i32;
                (*frame).width = v.width;
                (*frame).height = v.height;
                if v.color_bt709 {
                    (*frame).color_primaries = ffi::AVColorPrimaries::AVCOL_PRI_BT709;
                    (*frame).color_trc = ffi::AVColorTransferCharacteristic::AVCOL_TRC_BT709;
                    (*frame).colorspace = ffi::AVColorSpace::AVCOL_SPC_BT709;
                    (*frame).color_range = ffi::AVColorRange::AVCOL_RANGE_MPEG;
                }
                if ffi::av_frame_get_buffer(frame, 0) < 0 {
                    ok = false;
                } else {
                    let mut noise: Vec<u16> = Vec::new();
                    for &(pts, dur) in &v.pts_and_dur {
                        if ffi::av_frame_make_writable(frame) < 0 {
                            ok = false;
                            break;
                        }
                        // Fill planes with valid deterministic gray data.
                        for plane in 0..3 {
                            if !(*frame).data[plane].is_null() {
                                let lines = if plane == 0
                                    || v.pix_fmt == ffi::AVPixelFormat::AV_PIX_FMT_YUV422P10LE
                                {
                                    v.height as usize
                                } else {
                                    (v.height / 2) as usize
                                };
                                let stride = (*frame).linesize[plane].max(0) as usize;
                                if extras.noise
                                    && v.pix_fmt == ffi::AVPixelFormat::AV_PIX_FMT_YUV422P10LE
                                {
                                    // 10-bit samples from a fixed pseudo-random sequence,
                                    // made once (the frames are intra-only, so they may repeat).
                                    let count = lines * stride / 2;
                                    if noise.len() < count {
                                        let mut x = 0x2545_f491_u32;
                                        noise = (0..count)
                                            .map(|_| {
                                                x ^= x << 13;
                                                x ^= x >> 17;
                                                x ^= x << 5;
                                                (x & 0x3ff) as u16
                                            })
                                            .collect();
                                    }
                                    ptr::copy_nonoverlapping(
                                        noise.as_ptr(),
                                        (*frame).data[plane].cast::<u16>(),
                                        count,
                                    );
                                } else {
                                    ptr::write_bytes((*frame).data[plane], 0x40, lines * stride);
                                }
                            }
                        }
                        (*frame).pts = pts;
                        (*frame).duration = dur;
                        if ffi::avcodec_send_frame(v_enc, frame) < 0 || !drain(v_enc, v_st, pkt) {
                            ok = false;
                            break;
                        }
                    }
                    if ok
                        && (ffi::avcodec_send_frame(v_enc, ptr::null()) < 0
                            || !drain(v_enc, v_st, pkt))
                    {
                        ok = false;
                    }
                }
                ffi::av_frame_free(&mut frame);
            }
        }

        if ok && let Some(a) = &spec.audio {
            let mut frame = ffi::av_frame_alloc();
            if frame.is_null() {
                ok = false;
            } else {
                let nb_samples = if (*a_enc).frame_size > 0 {
                    (*a_enc).frame_size
                } else {
                    1024
                };
                (*frame).format = a.sample_fmt as i32;
                (*frame).sample_rate = a.sample_rate;
                (*frame).nb_samples = nb_samples;
                ffi::av_channel_layout_copy(&mut (*frame).ch_layout, &(*a_enc).ch_layout);
                if ffi::av_frame_get_buffer(frame, 0) < 0 {
                    ok = false;
                } else {
                    let mut pts = a.start_samples;
                    for _ in 0..a.frames {
                        if ffi::av_frame_make_writable(frame) < 0 {
                            ok = false;
                            break;
                        }
                        for p in 0..8 {
                            if !(*frame).data[p].is_null() && (*frame).linesize[0] > 0 {
                                ptr::write_bytes(
                                    (*frame).data[p],
                                    0,
                                    (*frame).linesize[0] as usize,
                                );
                            }
                        }
                        (*frame).pts = pts;
                        pts += i64::from(nb_samples);
                        if ffi::avcodec_send_frame(a_enc, frame) < 0 || !drain(a_enc, a_st, pkt) {
                            ok = false;
                            break;
                        }
                    }
                    if ok
                        && (ffi::avcodec_send_frame(a_enc, ptr::null()) < 0
                            || !drain(a_enc, a_st, pkt))
                    {
                        ok = false;
                    }
                }
                ffi::av_frame_free(&mut frame);
            }
        }

        if !pkt.is_null() {
            ffi::av_packet_free(&mut pkt);
        }
        if ok && ffi::av_write_trailer(oc) < 0 {
            ok = false;
        }
        cleanup(oc, &mut v_enc, &mut a_enc);

        if ok { Some(out_path) } else { None }
    }
}

fn cfr_pts(count: usize, step: i64, start: i64) -> Vec<(i64, i64)> {
    (0..count)
        .map(|i| (start + i as i64 * step, step))
        .collect()
}

fn vfr_pts() -> Vec<(i64, i64)> {
    // Mix of 30, 60, 15, 20 fps frame durations in a 1/90000 time base.
    let durs = [
        3000, 1500, 6000, 3000, 4500, 1500, 3000, 6000, 1500, 3000, 4500, 3000,
    ];
    let mut pts = 0i64;
    durs.into_iter()
        .map(|d| {
            let cur = pts;
            pts += d;
            (cur, d)
        })
        .collect()
}

/// What differs between the two descriptions, field by field, or `None`.
fn differences(label: &str, fast: &SourceDescription, full: &SourceDescription) -> Option<String> {
    if fast == full {
        None
    } else {
        let mut msg = format!("{label}: fast probe differs from full find_stream_info\n");
        if fast.container != full.container {
            msg.push_str(&format!(
                "  container: fast={:?} full={:?}\n",
                fast.container, full.container
            ));
        }
        if fast.duration != full.duration {
            msg.push_str(&format!(
                "  duration: fast={:?} full={:?}\n",
                fast.duration, full.duration
            ));
        }
        if fast.tags != full.tags {
            msg.push_str(&format!(
                "  tags: fast={:?} full={:?}\n",
                fast.tags, full.tags
            ));
        }
        if fast.streams.len() != full.streams.len() {
            msg.push_str(&format!(
                "  streams.len: fast={} full={}\n",
                fast.streams.len(),
                full.streams.len()
            ));
        }
        for (a, b) in fast.streams.iter().zip(full.streams.iter()) {
            if a != b {
                msg.push_str(&format!(
                    "  stream {} ({}):\n    fast={a:?}\n    full={b:?}\n",
                    b.index, b.codec
                ));
            }
        }
        Some(msg)
    }
}

fn assert_probes_equal(label: &str, fast: &SourceDescription, full: &SourceDescription) {
    if let Some(msg) = differences(label, fast, full) {
        panic!("{msg}");
    }
}

#[test]
fn fast_probe_matches_full_on_synthetic_files() {
    crate::init();
    let dir = TempDir::new("probe-eq");

    let tb24 = ffi::AVRational { num: 1, den: 24000 };
    let fps24 = ffi::AVRational { num: 24, den: 1 };
    let tb30 = ffi::AVRational { num: 1, den: 30000 };
    let fps30 = ffi::AVRational { num: 30, den: 1 };
    let tb90k = ffi::AVRational { num: 1, den: 90000 };

    let aac = |start_samples| AudioSpec {
        encoder: "aac",
        sample_fmt: ffi::AVSampleFormat::AV_SAMPLE_FMT_FLTP,
        sample_rate: 48_000,
        channels: 2,
        frames: 16,
        start_samples,
    };

    let cases: Vec<SynthFile<'_>> = vec![
        SynthFile {
            filename: "h264_aac.mp4",
            format: "mp4",
            video: Some(VideoSpec {
                encoder: "libopenh264",
                pix_fmt: ffi::AVPixelFormat::AV_PIX_FMT_YUV420P,
                width: 320,
                height: 192,
                time_base: tb24,
                framerate: fps24,
                pts_and_dur: cfr_pts(12, 1000, 0),
                color_bt709: true,
                rotation_cw: 0,
                sar: None,
                options: &[("rc_mode", "bitrate")],
            }),
            audio: Some(aac(0)),
        },
        SynthFile {
            filename: "h264_no_color.mp4",
            format: "mp4",
            video: Some(VideoSpec {
                encoder: "libopenh264",
                pix_fmt: ffi::AVPixelFormat::AV_PIX_FMT_YUV420P,
                width: 320,
                height: 192,
                time_base: tb30,
                framerate: fps30,
                pts_and_dur: cfr_pts(12, 1000, 0),
                color_bt709: false,
                rotation_cw: 0,
                sar: None,
                options: &[("rc_mode", "bitrate")],
            }),
            audio: None,
        },
        SynthFile {
            filename: "prores_pcm.mov",
            format: "mov",
            video: Some(VideoSpec {
                encoder: "prores_ks",
                pix_fmt: ffi::AVPixelFormat::AV_PIX_FMT_YUV422P10LE,
                width: 320,
                height: 192,
                time_base: tb24,
                framerate: fps24,
                pts_and_dur: cfr_pts(8, 1000, 0),
                color_bt709: true,
                rotation_cw: 0,
                sar: None,
                options: &[("profile", "hq"), ("vendor", "apl0")],
            }),
            audio: Some(AudioSpec {
                encoder: "pcm_s16le",
                sample_fmt: ffi::AVSampleFormat::AV_SAMPLE_FMT_S16,
                sample_rate: 48_000,
                channels: 2,
                frames: 16,
                start_samples: 0,
            }),
        },
        SynthFile {
            filename: "hevc_8bit_aac.mp4",
            format: "mp4",
            video: Some(VideoSpec {
                encoder: "libkvazaar",
                pix_fmt: ffi::AVPixelFormat::AV_PIX_FMT_YUV420P,
                width: 320,
                height: 192,
                time_base: tb24,
                framerate: fps24,
                pts_and_dur: cfr_pts(12, 1000, 0),
                color_bt709: true,
                rotation_cw: 0,
                sar: None,
                options: &[],
            }),
            audio: Some(aac(0)),
        },
        SynthFile {
            filename: "vp8_opus.webm",
            format: "webm",
            video: Some(VideoSpec {
                encoder: "libvpx",
                pix_fmt: ffi::AVPixelFormat::AV_PIX_FMT_YUV420P,
                width: 320,
                height: 192,
                time_base: tb24,
                framerate: fps24,
                pts_and_dur: cfr_pts(12, 1000, 0),
                color_bt709: true,
                rotation_cw: 0,
                sar: None,
                options: &[],
            }),
            audio: Some(AudioSpec {
                encoder: "libopus",
                sample_fmt: ffi::AVSampleFormat::AV_SAMPLE_FMT_S16,
                sample_rate: 48_000,
                channels: 2,
                frames: 16,
                start_samples: 0,
            }),
        },
        SynthFile {
            filename: "h264_aac.mkv",
            format: "matroska",
            video: Some(VideoSpec {
                encoder: "libopenh264",
                pix_fmt: ffi::AVPixelFormat::AV_PIX_FMT_YUV420P,
                width: 320,
                height: 192,
                time_base: tb24,
                framerate: fps24,
                pts_and_dur: cfr_pts(12, 1000, 0),
                color_bt709: true,
                rotation_cw: 0,
                sar: None,
                options: &[("rc_mode", "bitrate")],
            }),
            audio: Some(aac(0)),
        },
        SynthFile {
            filename: "audio_only.m4a",
            format: "mp4",
            video: None,
            audio: Some(aac(0)),
        },
        SynthFile {
            filename: "audio_only.wav",
            format: "wav",
            video: None,
            audio: Some(AudioSpec {
                encoder: "pcm_s16le",
                sample_fmt: ffi::AVSampleFormat::AV_SAMPLE_FMT_S16,
                sample_rate: 48_000,
                channels: 2,
                frames: 16,
                start_samples: 0,
            }),
        },
        SynthFile {
            filename: "audio_only.flac",
            format: "flac",
            video: None,
            audio: Some(AudioSpec {
                encoder: "flac",
                sample_fmt: ffi::AVSampleFormat::AV_SAMPLE_FMT_S16,
                sample_rate: 48_000,
                channels: 2,
                frames: 16,
                start_samples: 0,
            }),
        },
        SynthFile {
            filename: "rotated_90.mp4",
            format: "mp4",
            video: Some(VideoSpec {
                encoder: "libopenh264",
                pix_fmt: ffi::AVPixelFormat::AV_PIX_FMT_YUV420P,
                width: 320,
                height: 192,
                time_base: tb24,
                framerate: fps24,
                pts_and_dur: cfr_pts(10, 1000, 0),
                color_bt709: true,
                rotation_cw: 90,
                sar: None,
                options: &[("rc_mode", "bitrate")],
            }),
            audio: None,
        },
        SynthFile {
            filename: "rotated_270.mov",
            format: "mov",
            video: Some(VideoSpec {
                encoder: "prores_ks",
                pix_fmt: ffi::AVPixelFormat::AV_PIX_FMT_YUV422P10LE,
                width: 320,
                height: 192,
                time_base: tb24,
                framerate: fps24,
                pts_and_dur: cfr_pts(8, 1000, 0),
                color_bt709: true,
                rotation_cw: 270,
                sar: None,
                options: &[("profile", "hq"), ("vendor", "apl0")],
            }),
            audio: None,
        },
        SynthFile {
            filename: "edit_list_offset.mov",
            format: "mov",
            video: Some(VideoSpec {
                encoder: "libopenh264",
                pix_fmt: ffi::AVPixelFormat::AV_PIX_FMT_YUV420P,
                width: 320,
                height: 192,
                time_base: tb24,
                framerate: fps24,
                // Non-zero start PTS forces an `elst` edit list in MOV.
                pts_and_dur: cfr_pts(12, 1000, 2000),
                color_bt709: true,
                rotation_cw: 0,
                sar: None,
                options: &[("rc_mode", "bitrate")],
            }),
            audio: Some(aac(1600)),
        },
        SynthFile {
            filename: "edit_list_trim.mov",
            format: "mov",
            video: Some(VideoSpec {
                encoder: "libopenh264",
                pix_fmt: ffi::AVPixelFormat::AV_PIX_FMT_YUV420P,
                width: 320,
                height: 192,
                time_base: tb24,
                framerate: fps24,
                // Negative initial PTS creates a trimming `elst` edit list.
                pts_and_dur: cfr_pts(12, 1000, -2000),
                color_bt709: true,
                rotation_cw: 0,
                sar: None,
                options: &[("rc_mode", "bitrate")],
            }),
            audio: None,
        },
        SynthFile {
            filename: "vfr.mp4",
            format: "mp4",
            video: Some(VideoSpec {
                encoder: "libopenh264",
                pix_fmt: ffi::AVPixelFormat::AV_PIX_FMT_YUV420P,
                width: 320,
                height: 192,
                time_base: tb90k,
                framerate: fps30,
                pts_and_dur: vfr_pts(),
                color_bt709: true,
                rotation_cw: 0,
                sar: None,
                options: &[("rc_mode", "bitrate")],
            }),
            audio: None,
        },
        SynthFile {
            filename: "vfr.mov",
            format: "mov",
            video: Some(VideoSpec {
                encoder: "libopenh264",
                pix_fmt: ffi::AVPixelFormat::AV_PIX_FMT_YUV420P,
                width: 320,
                height: 192,
                time_base: tb90k,
                framerate: fps30,
                pts_and_dur: vfr_pts(),
                color_bt709: true,
                rotation_cw: 0,
                sar: None,
                options: &[("rc_mode", "bitrate")],
            }),
            audio: None,
        },
        SynthFile {
            filename: "anamorphic_sar.mp4",
            format: "mp4",
            video: Some(VideoSpec {
                encoder: "libopenh264",
                pix_fmt: ffi::AVPixelFormat::AV_PIX_FMT_YUV420P,
                width: 320,
                height: 192,
                time_base: tb24,
                framerate: fps24,
                pts_and_dur: cfr_pts(10, 1000, 0),
                color_bt709: true,
                rotation_cw: 0,
                sar: Some((4, 3)),
                options: &[("rc_mode", "bitrate")],
            }),
            audio: None,
        },
    ];

    let mut tested = 0usize;
    let mut failures = Vec::new();
    for case in &cases {
        let Some(path) = generate_file(dir.path(), case, &Extras::default()) else {
            eprintln!(
                "skipping synthetic {}: encoder/muxer unavailable",
                case.filename
            );
            continue;
        };
        tested += 1;

        let t_full = Instant::now();
        let full = probe_full(&path, "test".into()).expect("full probe");
        let dt_full = t_full.elapsed();

        let t_fast = Instant::now();
        let (fast, mode) = probe_with_mode(&path, "test".into()).expect("fast probe");
        let dt_fast = t_fast.elapsed();

        eprintln!(
            "synthetic {:24} full={:5.2}ms | fast={:5.2}ms | mode={mode:?}",
            case.filename,
            dt_full.as_secs_f64() * 1e3,
            dt_fast.as_secs_f64() * 1e3,
        );

        failures.extend(differences(case.filename, &fast, &full));

        // Sanity-check key properties of special fixtures so we know they actually tested them.
        match case.filename {
            "rotated_90.mp4" => {
                let (_, v) = fast.video().expect("video");
                assert_eq!(v.rotation, 90);
            }
            "rotated_270.mov" => {
                let (_, v) = fast.video().expect("video");
                assert_eq!(v.rotation, 270);
            }
            "edit_list_offset.mov" => {
                let (vs, _) = fast.video().expect("video");
                assert!(vs.start.is_some_and(|t| t > Time::ZERO), "{vs:?}");
            }
            "anamorphic_sar.mp4" => {
                let (_, v) = fast.video().expect("video");
                assert_eq!(v.sample_aspect_ratio, Some((4, 3)));
            }
            "audio_only.m4a" | "audio_only.wav" | "audio_only.flac" => {
                assert!(fast.video().is_none());
                assert!(fast.audio().is_some());
            }
            _ => {}
        }

        // Standard CFR MOV/MP4/M4A containers must take the fast path.
        if matches!(
            case.filename,
            "h264_aac.mp4"
                | "h264_no_color.mp4"
                | "prores_pcm.mov"
                | "hevc_8bit_aac.mp4"
                | "audio_only.m4a"
                | "rotated_90.mp4"
                | "rotated_270.mov"
                | "anamorphic_sar.mp4"
        ) && mode != ProbePath::Fast
        {
            failures.push(format!(
                "{}: expected the fast path, got {mode:?}",
                case.filename
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert!(
        tested >= 12,
        "expected at least 12 synthetic fixtures, got {tested}"
    );
}

/// Whose word counts for the shape of the pixels: the container's, also where only its sizes
/// tell, then the codec's. Turned pictures keep the shape they are stored with.
#[test]
fn the_container_says_the_shape_of_pixels_before_the_codec() {
    let dir = TempDir::new("pixel-shape");
    let case = SynthFile {
        filename: "shape.mov",
        format: "mov",
        video: Some(VideoSpec {
            encoder: "libopenh264",
            pix_fmt: ffi::AVPixelFormat::AV_PIX_FMT_YUV420P,
            width: 320,
            height: 192,
            time_base: ffi::AVRational { num: 1, den: 24000 },
            framerate: ffi::AVRational { num: 24, den: 1 },
            pts_and_dur: cfr_pts(4, 1000, 0),
            color_bt709: true,
            rotation_cw: 90,
            sar: Some((4, 3)),
            options: &[("rc_mode", "bitrate")],
        }),
        audio: None,
    };
    let Some(path) = generate_file(dir.path(), &case, &Extras::default()) else {
        eprintln!("skipping: no H.264 encoder");
        return;
    };
    let written = std::fs::read(&path).unwrap();
    let find = |tag: &[u8]| written.windows(4).position(|w| w == tag).unwrap();
    let (pasp, tkhd) = (find(b"pasp"), find(b"tkhd"));
    assert_eq!(written[pasp + 4..][..8], [0, 0, 0, 4, 0, 0, 0, 3]);
    // Width and height of the track, in 16.16 bits, end its header.
    let height = tkhd + 4 + 80;
    assert_eq!(written[height..][..2], 192u16.to_be_bytes());
    let shape = |change: &dyn Fn(&mut Vec<u8>)| {
        let mut file = written.clone();
        change(&mut file);
        std::fs::write(&path, file).unwrap();
        let full = probe_full(&path, "test".into()).unwrap();
        let (fast, _) = probe_with_mode(&path, "test".into()).unwrap();
        assert_probes_equal("shape.mov", &fast, &full);
        let (_, v) = fast.video().unwrap();
        assert_eq!((v.width, v.height, v.rotation), (320, 192, 90));
        v.sample_aspect_ratio
    };
    assert_eq!(shape(&|_| ()), Some((4, 3)));
    assert_eq!(
        shape(&|f| (f[pasp + 7], f[pasp + 11]) = (2, 1)),
        Some((2, 1))
    );
    // Without it, the size the track is shown at counts if it isn't the stored one: some cameras
    // store 1088 rows for a picture of 1080.
    let track_of = |f: &mut Vec<u8>, w: u16, h: u16| {
        f[pasp..pasp + 4].copy_from_slice(b"free");
        f[height - 4..height + 4].copy_from_slice(&[w.to_be_bytes(), [0; 2]].concat().repeat(2));
        f[height..height + 2].copy_from_slice(&h.to_be_bytes());
    };
    assert_eq!(shape(&|f| track_of(f, 320, 184)), Some((24, 23)));
    assert_eq!(
        shape(&|f| track_of(f, 320, 192)),
        Some((4, 3)),
        "the codec's"
    );
}

#[test]
fn fast_probe_matches_full_on_test_media() {
    crate::init();
    // The run-time value first: a prebuilt test archive (scripts/run-tests.sh) gets this
    // checkout's path there, while env! holds the build machine's.
    let crate_dir = std::env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")));
    let media = crate_dir.join("../../media/iphone");
    if !media.exists() {
        eprintln!("skipping: {} not present", media.display());
        return;
    }

    let mut files: Vec<PathBuf> = std::fs::read_dir(&media)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .collect();
    if let Ok(rd) = std::fs::read_dir(media.join("Proxy")) {
        let mut proxies: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file())
            .collect();
        proxies.sort();
        files.sort();
        files.extend(proxies);
    } else {
        files.sort();
    }

    let mut orig_full = Duration::ZERO;
    let mut orig_fast = Duration::ZERO;
    let mut orig_n = 0u32;
    let mut proxy_full = Duration::ZERO;
    let mut proxy_fast = Duration::ZERO;
    let mut proxy_n = 0u32;
    let mut failures = Vec::new();

    for path in &files {
        let is_proxy = path.parent().is_some_and(|p| p.ends_with("Proxy"));
        let label = if is_proxy {
            format!("Proxy/{}", path.file_name().unwrap().to_string_lossy())
        } else {
            path.file_name().unwrap().to_string_lossy().into_owned()
        };

        let t_full = Instant::now();
        let full = probe_full(path, "test".into()).expect("full probe");
        let dt_full = t_full.elapsed();

        let t_fast = Instant::now();
        let (fast, mode) = probe_with_mode(path, "test".into()).expect("fast probe");
        let dt_fast = t_fast.elapsed();

        if is_proxy {
            proxy_full += dt_full;
            proxy_fast += dt_fast;
            proxy_n += 1;
        } else {
            orig_full += dt_full;
            orig_fast += dt_fast;
            orig_n += 1;
        }

        eprintln!(
            "media     {:32} full={:6.2}ms | fast={:5.2}ms | mode={mode:?}",
            label,
            dt_full.as_secs_f64() * 1e3,
            dt_fast.as_secs_f64() * 1e3,
        );

        // Every file is checked before failing, so one run shows every difference.
        failures.extend(differences(&label, &fast, &full));
        if mode != ProbePath::Fast {
            failures.push(format!("{label}: expected the fast path, got {mode:?}"));
        }
        if probe(path, "test".into()).ok().as_ref() != Some(&full) {
            failures.push(format!("{label}: public probe differs"));
        }
    }

    if orig_n > 0 {
        eprintln!(
            "ORIGINALS ({orig_n}): full avg={:.2}ms (total {:.2}ms) | fast avg={:.2}ms (total {:.2}ms) | {:.1}x faster",
            orig_full.as_secs_f64() * 1e3 / f64::from(orig_n),
            orig_full.as_secs_f64() * 1e3,
            orig_fast.as_secs_f64() * 1e3 / f64::from(orig_n),
            orig_fast.as_secs_f64() * 1e3,
            orig_full.as_secs_f64() / orig_fast.as_secs_f64().max(1e-9),
        );
    }
    if proxy_n > 0 {
        eprintln!(
            "PROXIES   ({proxy_n}): full avg={:.2}ms (total {:.2}ms) | fast avg={:.2}ms (total {:.2}ms) | {:.1}x faster",
            proxy_full.as_secs_f64() * 1e3 / f64::from(proxy_n),
            proxy_full.as_secs_f64() * 1e3,
            proxy_fast.as_secs_f64() * 1e3 / f64::from(proxy_n),
            proxy_fast.as_secs_f64() * 1e3,
            proxy_full.as_secs_f64() / proxy_fast.as_secs_f64().max(1e-9),
        );
    }
    eprintln!("{} files compared field by field", files.len());
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn missing_file_returns_not_found() {
    crate::init();
    let err = probe(Path::new("definitely/missing/file.mov"), "test".into()).unwrap_err();
    assert!(matches!(err, MediaError::NotFound(_)), "{err}");
}

fn aac_audio(start_samples: i64) -> AudioSpec<'static> {
    AudioSpec {
        encoder: "aac",
        sample_fmt: ffi::AVSampleFormat::AV_SAMPLE_FMT_FLTP,
        sample_rate: 48_000,
        channels: 2,
        frames: 16,
        start_samples,
    }
}

/// ProRes 422 at 24 fps from FFmpeg's fixed-quantizer encoder (fast on noise, where
/// `prores_ks` searches long), meant to be filled with noise ([`Extras::noise`]) so every frame
/// is large.
fn prores_noise(width: i32, height: i32, frames: usize) -> VideoSpec<'static> {
    VideoSpec {
        encoder: "prores_aw",
        pix_fmt: ffi::AVPixelFormat::AV_PIX_FMT_YUV422P10LE,
        width,
        height,
        time_base: ffi::AVRational { num: 1, den: 24000 },
        framerate: ffi::AVRational { num: 24, den: 1 },
        pts_and_dur: cfr_pts(frames, 1000, 0),
        color_bt709: true,
        rotation_cw: 0,
        sar: None,
        options: &[("vendor", "apl0")],
    }
}

fn audio_stream(desc: &SourceDescription) -> &StreamDescription {
    desc.streams
        .iter()
        .find(|s| matches!(s.kind, StreamKind::Audio(_)))
        .expect("audio stream")
}

/// As on clips C057 and C120: over 5 MB of video comes before the first audio packet, so
/// `avformat_find_stream_info` stops before it and never decodes it (the AAC profile stays
/// unknown). The replay must see that without reading the video.
#[test]
fn fast_probe_matches_full_when_audio_lies_past_the_probe_window() {
    crate::init();
    let dir = TempDir::new("probe-window");
    let spec = SynthFile {
        filename: "prores_then_aac.mov",
        format: "mov",
        // A third of a second of 720p frames (megabytes each), then the audio.
        video: Some(prores_noise(1280, 720, 8)),
        audio: Some(aac_audio(17_280)),
    };
    let extras = Extras {
        noise: true,
        ..Extras::default()
    };
    // FFmpeg's own encoders and muxers: always built in.
    let path = generate_file(dir.path(), &spec, &extras).expect("fixture written");
    let full = probe_full(&path, "test".into()).expect("full probe");
    let (fast, mode) = probe_with_mode(&path, "test".into()).expect("fast probe");
    let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    eprintln!("{} ({size} bytes): mode={mode:?}", spec.filename);
    assert_eq!(
        audio_stream(&full).profile,
        None,
        "fixture: the reference probe should stop before the audio ({size} bytes)"
    );
    assert_probes_equal(spec.filename, &fast, &full);
    assert_eq!(mode, ProbePath::Fast);
}

/// Every video packet first, then the audio: the demuxer turns to the audio once the video is
/// a second ahead of it, before 5 MB, although in file order the audio lies past 5 MB. A
/// decision the file order doesn't confirm falls back.
#[test]
fn fast_probe_matches_full_when_tracks_are_not_interleaved() {
    crate::init();
    let dir = TempDir::new("probe-order");
    let spec = SynthFile {
        filename: "video_then_audio.mov",
        format: "mov",
        // Eight seconds of small frames (tens of kB each: under 5 MB in the first second, over
        // it in all), then the audio from the start.
        video: Some(prores_noise(256, 144, 192)),
        audio: Some(aac_audio(0)),
    };
    let extras = Extras {
        noise: true,
        video_first: true,
        ..Extras::default()
    };
    // FFmpeg's own encoders and muxers: always built in.
    let path = generate_file(dir.path(), &spec, &extras).expect("fixture written");
    let full = probe_full(&path, "test".into()).expect("full probe");
    let (fast, mode) = probe_with_mode(&path, "test".into()).expect("fast probe");
    let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    eprintln!("{} ({size} bytes): mode={mode:?}", spec.filename);
    assert!(
        audio_stream(&full).profile.is_some(),
        "fixture: the reference probe should reach the audio ({size} bytes)"
    );
    assert_probes_equal(spec.filename, &fast, &full);
    assert_eq!(mode, ProbePath::Fallback("probe read order uncertain"));
}

/// Tags are bytes from the file: invalid UTF-8 is replaced, never trusted.
#[test]
fn metadata_that_is_not_utf8_is_read_lossily() {
    crate::init();
    let dir = TempDir::new("probe-tags");
    let spec = SynthFile {
        filename: "tags.m4a",
        format: "mp4",
        video: None,
        audio: Some(aac_audio(0)),
    };
    let extras = Extras {
        tags: &[("title", &b"A\xff\xfeB"[..]), ("comment", &b"fine"[..])],
        ..Extras::default()
    };
    // FFmpeg's own encoder and muxer: always built in.
    let path = generate_file(dir.path(), &spec, &extras).expect("fixture written");
    let full = probe_full(&path, "test".into()).expect("full probe");
    let (fast, mode) = probe_with_mode(&path, "test".into()).expect("fast probe");
    assert_probes_equal(spec.filename, &fast, &full);
    assert_eq!(mode, ProbePath::Fast);
    assert_eq!(
        full.tags.get("title").map(String::as_str),
        Some("A\u{fffd}\u{fffd}B")
    );
    assert_eq!(full.tags.get("comment").map(String::as_str), Some("fine"));
}

/// A chapter track is a stream the demuxer discards: it passes over the track's samples
/// without reading them, where the replay would count them. Such files go to the reference.
#[test]
fn fast_probe_falls_back_for_a_chapter_track() {
    crate::init();
    let dir = TempDir::new("probe-chapters");
    let spec = SynthFile {
        filename: "chapters.mov",
        format: "mov",
        video: None,
        audio: Some(aac_audio(0)),
    };
    let extras = Extras {
        chapters: &[("Opening", 0, 150), ("Ending", 150, 300)],
        ..Extras::default()
    };
    // FFmpeg's own encoder and muxer: always built in.
    let path = generate_file(dir.path(), &spec, &extras).expect("fixture written");
    let full = probe_full(&path, "test".into()).expect("full probe");
    let (fast, mode) = probe_with_mode(&path, "test".into()).expect("fast probe");
    assert!(
        full.streams
            .iter()
            .any(|s| matches!(s.kind, StreamKind::Data)),
        "fixture: the chapters should be a data stream: {:?}",
        full.streams
    );
    assert_probes_equal(spec.filename, &fast, &full);
    assert_eq!(mode, ProbePath::Fallback("stream discarded by the demuxer"));
}

/// A timecode track is a data stream of one sample, which `avformat_find_stream_info` reads
/// and counts like any other but never waits for.
#[test]
fn fast_probe_matches_full_with_a_timecode_track() {
    crate::init();
    let dir = TempDir::new("probe-timecode");
    let spec = SynthFile {
        filename: "timecode.mov",
        format: "mov",
        video: Some(prores_noise(320, 192, 8)),
        audio: Some(aac_audio(0)),
    };
    let extras = Extras {
        timecode: Some("01:00:00:00"),
        ..Extras::default()
    };
    // FFmpeg's own encoders and muxer: always built in.
    let path = generate_file(dir.path(), &spec, &extras).expect("fixture written");
    let full = probe_full(&path, "test".into()).expect("full probe");
    let (fast, mode) = probe_with_mode(&path, "test".into()).expect("fast probe");
    eprintln!("{}: mode={mode:?}", spec.filename);
    assert!(
        full.streams
            .iter()
            .any(|s| s.codec_tag.as_deref() == Some("tmcd")),
        "fixture: there should be a timecode track: {:?}",
        full.streams
    );
    assert_probes_equal(spec.filename, &fast, &full);
    assert_eq!(mode, ProbePath::Fast);
}

/// Turned pictures are turned back whether or not a phone mirrored them too, and nobody ends
/// up on their head.
#[test]
fn mirrored_pictures_stay_upright() {
    const ONE: i32 = 1 << 16;
    let matrix = |a, b, c, d| [a * ONE, b * ONE, 0, c * ONE, d * ONE, 0, 0, 0, 1 << 30];
    // Where the stored picture's right and bottom go on the screen, whose y points down.
    let turns = [
        (matrix(1, 0, 0, 1), 0),
        (matrix(0, 1, -1, 0), 90),
        (matrix(-1, 0, 0, -1), 180),
        (matrix(0, -1, 1, 0), 270),
    ];
    for (m, turn) in turns {
        // SAFETY: nine values, as it reads.
        let ffmpeg = unsafe { ffi::av_display_rotation_get(m.as_ptr()) };
        assert_eq!((-ffmpeg).rem_euclid(360.0) as u16, turn);
        assert_eq!(upright(m), turn);
        // The same with left and right of the screen swapped.
        let mirrored = [-m[0], m[1], 0, -m[3], m[4], 0, 0, 0, 1 << 30];
        assert_eq!(upright(mirrored), turn, "{turn} mirrored");
    }
    assert_eq!(upright([0; 9]), 0, "no picture at all");

    // A recording held sideways and mirrored, as the file has it.
    let dir = TempDir::new("probe-mirrored");
    let spec = SynthFile {
        filename: "mirrored.mov",
        format: "mov",
        video: Some(prores_noise(320, 192, 4)),
        audio: None,
    };
    let Some(path) = generate_file(dir.path(), &spec, &Extras::default()) else {
        eprintln!("skipping: no ProRes encoder");
        return;
    };
    crate::testutil::edit(&path, |b| {
        let track = b.windows(4).position(|w| w == b"tkhd").unwrap() + 4;
        // After the times, the length and what else version 0 has.
        assert_eq!(b[track], 0);
        let first = track + 40;
        assert_eq!(b[first..first + 4], ONE.to_be_bytes());
        b[first..first + 4].copy_from_slice(&(-ONE).to_be_bytes());
    });
    let both = [
        probe(&path, "test".into()).unwrap(),
        probe_full(&path, "test".into()).unwrap(),
    ];
    for found in both {
        assert_eq!(found.video().unwrap().1.rotation, 0);
    }
}

/// A photo is one by its format, not by having one picture.
#[test]
fn formats_for_one_picture_are_photos() {
    for (container, brand, photo) in [
        ("jpeg_pipe", None, true),
        ("jpeg_mpf", None, true),
        ("webp_pipe", None, true),
        ("image2", None, true),
        // An iPhone's photo; the same phone's recording; a burst, which moves.
        ("mov,mp4,m4a,3gp,3g2,mj2", Some("heic"), true),
        ("mov,mp4,m4a,3gp,3g2,mj2", Some("qt  "), false),
        ("mov,mp4,m4a,3gp,3g2,mj2", Some("msf1"), false),
        ("gif", None, false),
        ("mjpeg", None, false),
        ("yuv4mpegpipe", None, false),
    ] {
        assert_eq!(is_photo(container, brand), photo, "{container} {brand:?}");
    }

    let dir = TempDir::new("probe-photos");
    let is = |path: &Path| probe(path, "test".into()).unwrap().photo;
    let gray = dir.path().join("gray.pgm");
    std::fs::write(&gray, [&b"P5 16 16 255\n"[..], &[90; 256]].concat()).unwrap();
    assert!(is(&gray));
    let spec = SynthFile {
        filename: "frame.mov",
        format: "mov",
        video: Some(prores_noise(320, 192, 1)),
        audio: None,
    };
    let Some(path) = generate_file(dir.path(), &spec, &Extras::default()) else {
        eprintln!("skipping: no ProRes encoder");
        return;
    };
    assert!(!is(&path), "one frame of film");
    crate::testutil::edit(&path, |b| {
        assert_eq!(b[4..12], *b"ftypqt  ");
        b[8..12].copy_from_slice(b"avif");
    });
    assert!(is(&path));
}

/// Groups that only say one track refers to another (timed metadata describing a video
/// track) change nothing the replay does; any other group is a layout it doesn't model.
#[test]
fn stream_groups_other_than_track_references_fall_back() {
    use ffi::AVStreamGroupParamsType as G;
    crate::init();
    let dir = TempDir::new("probe-groups");
    let spec = SynthFile {
        filename: "groups.m4a",
        format: "mp4",
        video: None,
        audio: Some(aac_audio(0)),
    };
    // FFmpeg's own encoder and muxer: always built in.
    let path = generate_file(dir.path(), &spec, &Extras::default()).expect("fixture written");
    for (kind, expected) in [
        (G::AV_STREAM_GROUP_PARAMS_TREF, Ok(())),
        (
            G::AV_STREAM_GROUP_PARAMS_TILE_GRID,
            Err("stream group not replayed"),
        ),
    ] {
        let mut input = crate::open_container(&path).expect("open");
        // SAFETY: an open input context, used on this thread; the (empty) group belongs to
        // the context and is freed with it.
        let replayed = unsafe {
            let ic = input.as_mut_ptr();
            let group = ffi::avformat_stream_group_create(ic, kind, ptr::null_mut());
            assert!(!group.is_null(), "group {kind:?} not created");
            replay_stream_info(ic)
        };
        assert_eq!(replayed, expected, "group {kind:?}");
    }
}

/// The demuxer's choice of the next sample, and the sample times it compares.
#[test]
fn replayed_read_order_follows_the_demuxer() {
    const SECOND: i64 = 1_000_000;
    // The first candidate is always taken.
    assert!(read_before(None, 500, 0));
    // Within a second of the best one so far (inclusive): the earlier position, whatever
    // the times.
    assert!(read_before(Some((500, 0)), 100, SECOND));
    assert!(read_before(Some((500, SECOND)), 100, 0));
    assert!(!read_before(Some((100, SECOND)), 500, 0));
    assert!(!read_before(Some((500, 0)), 500, 0));
    // More than a second apart: the earlier time, wherever it lies in the file.
    assert!(read_before(Some((100, SECOND + 1)), 500, 0));
    assert!(!read_before(Some((500, 0)), 100, SECOND + 1));
    assert!(read_before(Some((100, 0)), 500, -SECOND - 1));

    assert_eq!(sample_microseconds(48_000, 48_000), Ok(SECOND));
    assert_eq!(sample_microseconds(-24_000, 48_000), Ok(-SECOND / 2));
    // Times that don't fit in microseconds (a damaged index) aren't replayed.
    assert_eq!(
        sample_microseconds(i64::MAX, 1),
        Err("sample time not representable")
    );
    assert_eq!(
        sample_microseconds(i64::MIN + 1, 1),
        Err("sample time not representable")
    );
}

/// Compares both paths on every file of the folder named by `FRAMECUT_PROBE_FILES`, for
/// checking footage outside the test set. Skipped when the variable isn't set.
#[test]
fn fast_probe_matches_full_on_extra_files() {
    crate::init();
    let Some(dir) = std::env::var_os("FRAMECUT_PROBE_FILES").map(PathBuf::from) else {
        eprintln!("skipping: FRAMECUT_PROBE_FILES not set");
        return;
    };
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .expect("read FRAMECUT_PROBE_FILES")
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .collect();
    files.sort();

    let mut compared = 0usize;
    let mut failures = Vec::new();
    for path in &files {
        let label = path.file_name().unwrap().to_string_lossy().into_owned();
        let full = match probe_full(path, "test".into()) {
            Ok(full) => full,
            // Not media, or damaged: the public probe must refuse it too.
            Err(e) => {
                if probe(path, "test".into()).is_ok() {
                    failures.push(format!(
                        "{label}: probed, but the reference refuses it ({e})"
                    ));
                } else {
                    eprintln!("extra     {label:44} refused by both ({e})");
                }
                continue;
            }
        };
        let (fast, mode) = probe_with_mode(path, "test".into()).expect("fast probe");
        eprintln!("extra     {label:44} mode={mode:?}");
        failures.extend(differences(&label, &fast, &full));
        compared += 1;
    }
    eprintln!("{compared} extra files compared field by field");
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
