//! Plays a clip's audio on the default output device and prints the playback clock against
//! wall time every second, so playback sync can be eyeballed.
//!
//! ```text
//! cargo run -p fc-audio --example play_clip -- <path> [seconds]
//! ```
//!
//! `offset` is how far the audio clock is behind wall time since `play` (startup plus output
//! latency, roughly constant); `drift` is how much that changed over the last second and
//! should stay within a fraction of a millisecond.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use fc_audio::{AudioOutput, OutputOptions, PlaybackClock};
use fc_core::{Time, TimeBase};
use fc_ffmpeg::FfmpegProvider;
use fc_media::{AudioBlock, MediaProvider};

/// Refill when less than this is queued.
const LOW_WATER: Duration = Duration::from_millis(250);

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let path = PathBuf::from(args.next().ok_or("usage: play_clip <path> [seconds]")?);
    let limit = match args.next() {
        Some(s) => Some(Duration::from_secs_f64(s.to_string_lossy().parse()?)),
        None => None,
    };

    let mut out = AudioOutput::open_default(OutputOptions::default())?;
    let format = out.format();
    println!(
        "device: {} at {} Hz, {} channels, {}",
        out.device_name(),
        format.sample_rate,
        format.channels,
        out.device_sample_format()
    );

    let provider = FfmpegProvider::new();
    let description = provider.probe(&path)?;
    let (stream, _) = description.audio().ok_or("the file has no audio stream")?;
    let mut session = provider.open_audio(&path, stream.index, format)?;

    let channels = usize::from(format.channels);
    let frame = TimeBase::new(1, i64::from(format.sample_rate));
    let mut pending: Option<(AudioBlock, usize)> = session.next_block()?.map(|b| (b, 0));
    let start = pending.as_ref().map_or(Time::ZERO, |(b, _)| b.start);
    out.flush_to(start);
    let clock = out.clock();

    let mut played: Option<Instant> = None;
    let mut next_report = Instant::now();
    let mut last_offset_ms: Option<f64> = None;
    let mut ended_at: Option<Instant> = None;
    loop {
        // Top up the queue: push until it is full or the clip ends.
        while let Some((block, done)) = pending.as_mut() {
            let at = block.start + Time::from_ticks(*done as i64, frame);
            *done += out.push(at, &block.samples[*done * channels..])?;
            if *done < block.frames() {
                break;
            }
            pending = session.next_block()?.map(|b| (b, 0));
        }
        if pending.is_none() && ended_at.is_none() {
            out.finish();
            ended_at = Some(Instant::now());
        }

        let wall_start = *played.get_or_insert_with(|| {
            out.play().expect("play");
            next_report = Instant::now() + Duration::from_secs(1);
            Instant::now()
        });

        let now = Instant::now();
        if now >= next_report {
            let wall_ms = (now - wall_start).as_secs_f64() * 1e3;
            let heard = clock.now();
            let offset_ms = (heard - start).as_secs_f64() * 1e3 - wall_ms;
            let drift = last_offset_ms.map_or(String::from("     -"), |l| {
                format!("{:+6.3}", offset_ms - l)
            });
            println!(
                "wall {:7.3} s  clock {}  offset {offset_ms:+8.3} ms  drift {drift} ms  \
                 buffered {:5.1} ms  latency {:?}  underruns {}",
                wall_ms / 1e3,
                heard,
                out.buffered().as_secs_f64() * 1e3,
                out.output_latency().unwrap_or_default(),
                out.underruns().events,
            );
            last_offset_ms = Some(offset_ms);
            next_report += Duration::from_secs(1);
        }

        let done_playing = ended_at.is_some_and(|_| out.buffered() == Time::ZERO)
            && now - ended_at.unwrap_or(now) > Duration::from_millis(100);
        if done_playing || limit.is_some_and(|l| now - wall_start >= l) {
            // Let the device play out what it already has.
            std::thread::sleep(out.output_latency().unwrap_or_default());
            break;
        }

        // Sleep until the queue drops to the low-water mark or the next report is due.
        let queued = Duration::from_secs_f64(out.buffered().as_secs_f64());
        let refill_in = if ended_at.is_some() {
            Duration::from_millis(50)
        } else {
            queued.saturating_sub(LOW_WATER)
        };
        std::thread::sleep(refill_in.min(next_report.saturating_duration_since(now)));
    }
    out.pause()?;
    println!(
        "stopped at {}; underruns {:?}",
        clock.now(),
        out.underruns()
    );
    Ok(())
}
