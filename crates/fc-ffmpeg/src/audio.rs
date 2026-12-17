//! Audio decoding sessions, converted to the engine's mix format.

use std::path::Path;
use std::ptr;
use std::sync::Arc;

use fc_core::{Rational, Rounding, Time, TimeBase};
use fc_media::{AudioBlock, AudioFormat, AudioSession, MediaError};
use ffmpeg_next::ffi;
use ffmpeg_next::format::context::Input;
use ffmpeg_next::packet::Ref as _;

use crate::convert::{self, NOPTS};
use crate::frames::OwnedFrame;
use crate::{ff_err, open_input_for_decoding};

const EAGAIN: i32 = 11;

struct Resampler(*mut ffi::SwrContext);

// SAFETY: owned exclusively by one session.
unsafe impl Send for Resampler {}

impl Drop for Resampler {
    fn drop(&mut self) {
        // SAFETY: we own the context.
        unsafe { ffi::swr_free(&mut self.0) };
    }
}

pub struct FfmpegAudioSession {
    input: Input,
    stream: usize,
    tb: TimeBase,
    decoder: ffmpeg_next::decoder::Audio,
    swr: Option<Resampler>,
    format: AudioFormat,
    packet: ffmpeg_next::Packet,
    draining: bool,
    seek_target: Option<Time>,
}

impl std::fmt::Debug for FfmpegAudioSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FfmpegAudioSession")
            .field("stream", &self.stream)
            .field("format", &self.format)
            .finish()
    }
}

impl FfmpegAudioSession {
    pub fn open(
        path: &Path,
        stream: u32,
        format: AudioFormat,
    ) -> Result<FfmpegAudioSession, MediaError> {
        let input = open_input_for_decoding(path)?;
        let index = stream as usize;
        let st = input
            .stream(index)
            .ok_or_else(|| MediaError::NoSuchStream {
                file: path.into(),
                index: stream,
            })?;
        if st.parameters().medium() != ffmpeg_next::media::Type::Audio {
            return Err(MediaError::Unsupported(format!(
                "stream {stream} is not audio"
            )));
        }
        let tb = convert::time_base(st.time_base().into())
            .ok_or_else(|| MediaError::Unsupported("stream has no time base".into()))?;
        let ctx = ffmpeg_next::codec::context::Context::from_parameters(st.parameters())
            .map_err(|e| ff_err("audio decoder context", e))?;
        let mut ctx = ctx;
        // Without the packet time base, AAC priming samples are skipped but the timestamps
        // are not shifted, so audio would start 160 samples early on the test clips.
        // SAFETY: the context is not open yet.
        unsafe { (*ctx.as_mut_ptr()).pkt_timebase = st.time_base().into() };
        let decoder = ctx
            .decoder()
            .audio()
            .map_err(|e| ff_err("open audio decoder", e))?;
        Ok(FfmpegAudioSession {
            input,
            stream: index,
            tb,
            decoder,
            swr: None,
            format,
            packet: ffmpeg_next::Packet::empty(),
            draining: false,
            seek_target: None,
        })
    }

    fn receive(&mut self) -> Result<Option<OwnedFrame>, MediaError> {
        loop {
            let frame = OwnedFrame::alloc();
            // SAFETY: valid decoder and frame.
            let r = unsafe { ffi::avcodec_receive_frame(self.decoder.as_mut_ptr(), frame.0) };
            if r == 0 {
                return Ok(Some(frame));
            }
            if r == ffi::AVERROR_EOF || (r == -EAGAIN && self.draining) {
                return Ok(None);
            }
            if r != -EAGAIN {
                return Err(ff_err("decode audio", r));
            }
            loop {
                match self.packet.read(&mut self.input) {
                    Ok(()) if self.packet.stream() != self.stream => continue,
                    Ok(()) => {
                        // SAFETY: valid decoder and packet.
                        unsafe {
                            ffi::avcodec_send_packet(
                                self.decoder.as_mut_ptr(),
                                self.packet.as_ptr(),
                            )
                        };
                        break;
                    }
                    Err(ffmpeg_next::Error::Eof) => {
                        // SAFETY: null packet starts draining.
                        unsafe { ffi::avcodec_send_packet(self.decoder.as_mut_ptr(), ptr::null()) };
                        self.draining = true;
                        break;
                    }
                    Err(e) => return Err(ff_err("read audio packet", e)),
                }
            }
        }
    }

    fn resampler(&mut self, f: &ffi::AVFrame) -> Result<*mut ffi::SwrContext, MediaError> {
        if let Some(r) = &self.swr {
            return Ok(r.0);
        }
        let mut out_layout: ffi::AVChannelLayout = unsafe { std::mem::zeroed() };
        let mut swr = ptr::null_mut();
        // SAFETY: layouts and formats are valid; swr is an out-parameter.
        let r = unsafe {
            ffi::av_channel_layout_default(&mut out_layout, self.format.channels as i32);
            let r = ffi::swr_alloc_set_opts2(
                &mut swr,
                &out_layout,
                ffi::AVSampleFormat::AV_SAMPLE_FMT_FLT,
                self.format.sample_rate as i32,
                &f.ch_layout,
                std::mem::transmute::<i32, ffi::AVSampleFormat>(f.format),
                f.sample_rate,
                0,
                ptr::null_mut(),
            );
            ffi::av_channel_layout_uninit(&mut out_layout);
            if r < 0 { r } else { ffi::swr_init(swr) }
        };
        if r < 0 || swr.is_null() {
            return Err(ff_err("audio resampler", r));
        }
        self.swr = Some(Resampler(swr));
        Ok(swr)
    }

    fn convert(&mut self, frame: &OwnedFrame) -> Result<AudioBlock, MediaError> {
        let f = frame.get();
        let swr = self.resampler(f)?;
        let ch = self.format.channels as usize;
        // SAFETY: valid resampler; the output buffer holds `capacity` frames.
        let capacity = unsafe { ffi::swr_get_out_samples(swr, f.nb_samples) }.max(0) as usize;
        let mut out = vec![0f32; capacity * ch];
        let out_ptr = out.as_mut_ptr() as *mut u8;
        let delay = unsafe { ffi::swr_get_delay(swr, self.format.sample_rate as i64) };
        let n = unsafe {
            ffi::swr_convert(
                swr,
                &out_ptr,
                capacity as i32,
                f.extended_data as *const *const u8,
                f.nb_samples,
            )
        };
        if n < 0 {
            return Err(ff_err("resample", n));
        }
        out.truncate(n as usize * ch);
        let ts = if f.best_effort_timestamp != NOPTS {
            f.best_effort_timestamp
        } else {
            f.pts
        };
        let start = if ts == NOPTS {
            Time::ZERO
        } else {
            Time::from_ticks(ts, self.tb)
        } - Time::from_seconds(Rational::new(delay, self.format.sample_rate as i64));
        Ok(AudioBlock {
            stream: self.stream as u32,
            start,
            format: self.format,
            samples: Arc::from(out),
        })
    }
}

impl AudioSession for FfmpegAudioSession {
    fn format(&self) -> AudioFormat {
        self.format
    }

    fn seek(&mut self, time: Time) -> Result<(), MediaError> {
        let ts = time.to_ticks(self.tb, Rounding::Down);
        // SAFETY: valid format context and stream index.
        let r = unsafe {
            ffi::av_seek_frame(
                self.input.as_mut_ptr(),
                self.stream as i32,
                ts,
                ffi::AVSEEK_FLAG_BACKWARD,
            )
        };
        if r < 0 {
            return Err(ff_err("audio seek", r));
        }
        unsafe { ffi::avcodec_flush_buffers(self.decoder.as_mut_ptr()) };
        self.swr = None;
        self.draining = false;
        self.seek_target = Some(time);
        Ok(())
    }

    fn next_block(&mut self) -> Result<Option<AudioBlock>, MediaError> {
        loop {
            let Some(frame) = self.receive()? else {
                return Ok(None);
            };
            let mut block = self.convert(&frame)?;
            if block.samples.is_empty() {
                continue;
            }
            let Some(target) = self.seek_target else {
                return Ok(Some(block));
            };
            let rate = Rational::from_int(self.format.sample_rate as i64);
            let end =
                block.start + Time::from_seconds(Rational::from_int(block.frames() as i64) / rate);
            if end <= target {
                continue;
            }
            // Trim the samples before the target.
            let skip = ((target - block.start).seconds() * rate).floor().max(0) as usize;
            let ch = self.format.channels as usize;
            if skip > 0 {
                block.samples = Arc::from(&block.samples[skip * ch..]);
                block.start += Time::from_seconds(Rational::from_int(skip as i64) / rate);
            }
            self.seek_target = None;
            return Ok(Some(block));
        }
    }
}
