//! Pictures of waveforms for the timeline: one-sided, rising from the bottom of a clip, with
//! the clip's gain and fades in them, so what is seen is what is heard.
//!
//! A clip's waveform is cut into tiles that lie on a grid of source time, not of the screen.
//! Scrolling, moving a clip and cutting it show the same tiles elsewhere; only tiles that come
//! into view for the first time are drawn. That happens while the lanes are rebuilt, never when
//! a frame shows them as they were.

use std::collections::HashMap;
use std::sync::Arc;

use fc_core::{ClipId, FrameRate, MediaId, Rational, Time};
use fc_timeline::{Clip, Envelope, Ramp, Track};
use fc_waveform::{Channels, Peak};
use gpui::{
    AnyElement, Bounds, Hsla, Pixels, RenderImage, Rgba, SharedString, Window, div, fill, point,
    prelude::*, px, size,
};

use super::timeline::LABEL_H;
use super::tooltip;
use crate::theme::Theme;
use crate::waveforms::{ReadyWave, Sound};
use crate::workspace::Workspace;

/// Width of a tile in device pixels. Narrow, because many short clips each need their own.
const TILE_W: u32 = 128;
/// Bytes of tiles kept: more than a screen shows, so scrolling back finds them.
const BUDGET: usize = 16 << 20;
/// How far a zoom under way may stretch tiles, or squeeze them, before they say nothing.
const MAX_STRETCH: f64 = 8.0;
/// Coverage of the bar for the loudest sample and, over it, for the average loudness.
const PEAK_ALPHA: f32 = 0.45;
const RMS_ALPHA: f32 = 0.9;
/// Height of the mark on a column that reaches full scale, in logical pixels.
const CLIPPED_H: f32 = 2.0;
/// Narrower clips show nothing of their sound.
const MIN_CLIP: f32 = 24.0;
/// Opacity of the line that stands for sound whose waveform isn't there (yet).
const QUIET_LINE: f32 = 0.55;

/// What of an audio clip its waveform depends on.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ClipSound {
    pub source_in: Time,
    pub speed: Rational,
    pub duration: Time,
    /// Gain as a factor on samples.
    pub gain: f32,
    pub fade_in: Time,
    pub fade_out: Time,
}

impl ClipSound {
    /// As it is heard on `track`: a transition takes the place of the fade at its edge, and
    /// fades end with the clip, as in the mixer.
    pub fn of(clip: &Clip, track: &Track) -> ClipSound {
        let gain = clip.gain();
        let fade = |t: Time, other: bool| match other {
            true => Time::ZERO,
            false => t.max(Time::ZERO).min(clip.duration),
        };
        ClipSound {
            source_in: clip.source_in,
            speed: clip.speed,
            duration: clip.duration,
            gain: gain.linear() as f32,
            fade_in: fade(gain.fade_in, track.transition_to(clip.id).is_some()),
            fade_out: fade(gain.fade_out, track.transition_from(clip.id).is_some()),
        }
    }

    /// Previews a trim: the clip starts `by` later and lasts `duration`.
    pub fn trim(&mut self, by: Time, duration: Time) {
        if let Ok(to) = by
            .checked_scale(self.speed)
            .and_then(|by| self.source_in.checked_add(by))
        {
            self.source_in = to;
        }
        self.duration = duration;
        self.fade_in = self.fade_in.min(duration);
        self.fade_out = self.fade_out.min(duration);
    }

    fn has_fades(&self) -> bool {
        self.fade_in > Time::ZERO || self.fade_out > Time::ZERO
    }

    /// The level over the clip, in time from its start: the curve the mixer uses.
    fn envelope(&self) -> Envelope {
        let ramp = |start, end| (end > start).then_some(Ramp { start, end });
        let falls = self.duration.checked_sub(self.fade_out);
        Envelope {
            gain: self.gain,
            rise: ramp(Time::ZERO, self.fade_in),
            fall: falls.ok().and_then(|start| ramp(start, self.duration)),
        }
    }
}

/// Which pictures to draw with; see [`crate::waveforms::Waveforms::view`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct WaveView {
    /// Pixels per frame the pictures are drawn at.
    pub zoom: f64,
    /// Pixels per frame of the timeline now, over `zoom`.
    pub stretch: f64,
    /// Whether pictures that aren't there may be drawn now.
    pub draw_new: bool,
}

/// Where a clip's waveform goes, in the lanes' logical pixels.
#[derive(Debug, Clone, Copy)]
pub(crate) struct WaveBox {
    /// The clip's in point, also when that is off screen.
    pub clip_x: f64,
    /// The part of the clip on screen.
    pub left: f32,
    pub right: f32,
    /// Height of the clip below its label.
    pub height: f32,
    pub rate: FrameRate,
    /// Device pixels per logical pixel.
    pub scale: f32,
}

/// Everything a tile's picture depends on.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct TileKey {
    sound: u64,
    /// The tile's place in the row of tiles; tile 0 starts at source time zero.
    index: i64,
    zoom: u64,
    rate: FrameRate,
    speed: Rational,
    gain: u32,
    /// Fades sit at the clip's own place in the source; clips without any share tiles.
    fades: Option<[Time; 4]>,
    rows: u32,
    scale: u32,
    dark: bool,
}

struct Tile {
    /// `None`: there is no sound there.
    image: Option<Arc<RenderImage>>,
    bytes: usize,
    used: u64,
}

/// A clip's sound as the lanes paint it, in their logical pixels.
#[derive(Debug, Clone)]
pub(crate) struct WavePaint {
    tiles: Vec<(Arc<RenderImage>, f32, f32)>,
    /// Stretches of the line in the middle: from, to and opacity.
    lines: Vec<(f32, f32, f32)>,
    /// Height of the pictures: whole device pixels.
    height: f32,
    color: Hsla,
    failure: Option<SharedString>,
}

impl WavePaint {
    /// Why there is no waveform.
    pub fn failure(&self) -> Option<&SharedString> {
        self.failure.as_ref()
    }

    /// Paints into `inner`, the clip inside its border, of lanes that start at `lanes_x`.
    pub fn paint(&self, inner: Bounds<Pixels>, lanes_x: Pixels, window: &mut Window) {
        for (image, left, width) in &self.tiles {
            let b = Bounds::new(
                point(lanes_x + px(*left), inner.bottom() - px(self.height)),
                size(px(*width), px(self.height)),
            );
            let _ = window.paint_image(b, b, px(0.).into(), Arc::clone(image), 0, false);
        }
        let y = inner.top() + px(LABEL_H) + (inner.size.height - px(LABEL_H)) * 0.5 - px(1.);
        for (from, to, opacity) in &self.lines {
            window.paint_quad(fill(
                Bounds::new(point(lanes_x + px(*from), y), size(px(to - from), px(1.))),
                self.color.opacity(*opacity),
            ));
        }
    }
}

/// The pictures drawn so far; the least recently used go first.
#[derive(Default)]
pub(crate) struct TileStore {
    tiles: HashMap<TileKey, Tile>,
    bytes: usize,
    /// Counts rebuilds of the lanes.
    round: u64,
    dropped: Vec<Arc<RenderImage>>,
    peaks: Vec<Option<Peak>>,
    #[cfg(test)]
    drawn: usize,
}

impl TileStore {
    pub fn is_empty(&self) -> bool {
        self.tiles.is_empty()
    }

    /// The lanes are being rebuilt.
    pub fn begin(&mut self) {
        self.round += 1;
    }

    /// Pictures let go since the last call.
    pub fn take_dropped(&mut self) -> Vec<Arc<RenderImage>> {
        std::mem::take(&mut self.dropped)
    }

    /// What to paint for a clip, drawing the tiles that aren't there yet. `None` for a clip
    /// too narrow to show any.
    pub fn place(
        &mut self,
        sound: &Sound,
        clip: &ClipSound,
        at: &WaveBox,
        view: &WaveView,
        theme: &Theme,
    ) -> Option<WavePaint> {
        if at.right - at.left <= MIN_CLIP {
            return None;
        }
        let rows = (at.height * at.scale).round().max(0.0);
        let mut paint = WavePaint {
            tiles: Vec::new(),
            lines: Vec::new(),
            height: rows / at.scale,
            color: theme.clip_audio_wave,
            failure: None,
        };
        match sound {
            Sound::Failed(why) => {
                paint.line(at.left, at.right, QUIET_LINE);
                paint.failure = Some(why.clone());
            }
            Sound::Line(done) => {
                let split = at.left + (at.right - at.left) * done.clamp(0.0, 1.0) as f32;
                paint.line(at.left, split, 1.0);
                paint.line(split, at.right, QUIET_LINE);
            }
            Sound::Wave(wave) => {
                self.tile(&mut paint, wave, clip, at, view, rows as u32, theme);
            }
        }
        Some(paint)
    }

    #[allow(clippy::too_many_arguments)]
    fn tile(
        &mut self,
        paint: &mut WavePaint,
        wave: &ReadyWave,
        clip: &ClipSound,
        at: &WaveBox,
        view: &WaveView,
        rows: u32,
        theme: &Theme,
    ) {
        let speed = clip.speed.to_f64();
        let usable = 1.0 / MAX_STRETCH..=MAX_STRETCH;
        if rows == 0 || speed <= 0.0 || !usable.contains(&view.stretch) {
            paint.line(at.left, at.right, QUIET_LINE);
            return;
        }
        let device = f64::from(at.scale);
        // Pixels per second of source, as the pictures are drawn and as they show.
        let drawn = view.zoom * at.rate.as_f64() / speed;
        let shown = drawn * view.stretch;
        // Source time zero, on a whole device pixel so that pictures stay sharp.
        let zero_x = at.clip_x - clip.source_in.as_secs_f64() * shown;
        let zero_x = (zero_x * device).round() / device;
        let width = f64::from(TILE_W) / device * view.stretch;
        let first = ((f64::from(at.left) - zero_x) / width).floor() as i64;
        let end = ((f64::from(at.right) - zero_x) / width).ceil() as i64;
        for index in first..end {
            let left = (zero_x + index as f64 * width) as f32;
            let key = TileKey {
                sound: wave.serial,
                index,
                zoom: view.zoom.to_bits(),
                rate: at.rate,
                speed: clip.speed,
                gain: clip.gain.to_bits(),
                fades: clip.has_fades().then_some([
                    clip.source_in,
                    clip.duration,
                    clip.fade_in,
                    clip.fade_out,
                ]),
                rows,
                scale: at.scale.to_bits(),
                dark: theme.dark,
            };
            if view.draw_new && !self.tiles.contains_key(&key) {
                let image = self.draw(wave, clip, index, drawn * device, &key, theme);
                self.insert(key.clone(), image);
            }
            match self.tiles.get_mut(&key) {
                Some(tile) => {
                    tile.used = self.round;
                    if let Some(image) = &tile.image {
                        paint.tiles.push((Arc::clone(image), left, width as f32));
                    }
                }
                // It comes when the zoom has settled or playback is out of danger.
                None => paint.line(
                    left.max(at.left),
                    (left + width as f32).min(at.right),
                    QUIET_LINE,
                ),
            }
        }
    }

    /// Tile `index`, with `columns` device pixels per second of source.
    fn draw(
        &mut self,
        wave: &ReadyWave,
        clip: &ClipSound,
        index: i64,
        columns: f64,
        key: &TileKey,
        theme: &Theme,
    ) -> Option<image::RgbaImage> {
        #[cfg(test)]
        {
            self.drawn += 1;
        }
        // Positions on the screen, not edits: microseconds are far finer than the summary.
        let micros = |seconds: f64| {
            Time::from_seconds(Rational::new((seconds * 1e6).round() as i64, 1_000_000))
        };
        let second = |column: f64| (index as f64 * f64::from(TILE_W) + column) / columns;
        let (from, to) = (micros(second(0.0)), micros(second(f64::from(TILE_W))));
        let (Ok(from), Ok(to)) = (wave.zero.checked_add(from), wave.zero.checked_add(to)) else {
            return None;
        };
        wave.waveform
            .peaks_into(from..to, TILE_W, Channels::All, &mut self.peaks);
        let envelope = clip.envelope();
        let (source_in, speed) = (clip.source_in.as_secs_f64(), clip.speed.to_f64());
        let level = |column: usize| {
            if key.fades.is_none() {
                return clip.gain;
            }
            envelope.gain_at(micros((second(column as f64 + 0.5) - source_in) / speed))
        };
        let mark = (CLIPPED_H * f32::from_bits(key.scale)).round() as u32;
        picture(&self.peaks, level, key.rows, mark, theme)
    }

    fn insert(&mut self, key: TileKey, image: Option<image::RgbaImage>) {
        // Also counting the entry itself: every zoom leaves some, with or without a picture.
        let bytes = image.as_ref().map_or(0, |i| i.as_raw().len()) + 2 * size_of::<TileKey>();
        let image = image.map(|i| Arc::new(RenderImage::new(vec![image::Frame::new(i)])));
        self.bytes += bytes;
        let used = self.round;
        self.tiles.insert(key, Tile { image, bytes, used });
        self.trim(BUDGET);
    }

    /// Lets go of pictures until the rest take at most `budget` bytes, but of none this
    /// rebuild of the lanes shows.
    fn trim(&mut self, budget: usize) {
        if self.bytes <= budget {
            return;
        }
        let mut old: Vec<(u64, TileKey)> = self
            .tiles
            .iter()
            .filter(|(_, t)| t.used < self.round)
            .map(|(k, t)| (t.used, k.clone()))
            .collect();
        old.sort_unstable_by_key(|(used, _)| *used);
        // Some room below the budget, so that not every new tile sorts them all again.
        for (_, key) in old {
            if self.bytes <= budget - budget / 8 {
                break;
            }
            if let Some(tile) = self.tiles.remove(&key) {
                self.bytes -= tile.bytes;
                self.dropped.extend(tile.image);
            }
        }
    }
}

impl WavePaint {
    fn line(&mut self, from: f32, to: f32, opacity: f32) {
        if to <= from {
            return;
        }
        // Stretches that touch are one.
        match self.lines.last_mut() {
            Some(last) if last.2 == opacity && (last.1 - from).abs() < 0.01 => last.1 = to,
            _ => self.lines.push((from, to, opacity)),
        }
    }
}

impl Workspace {
    /// What to paint for the sound of a clip that starts at `start` and is seen from
    /// `left` to `right`, with `height` below its label.
    pub(crate) fn clip_wave(
        &self,
        media: MediaId,
        clip: &ClipSound,
        start: Time,
        (left, right, height): (f32, f32, f32),
        theme: &Theme,
    ) -> Option<WavePaint> {
        let at = WaveBox {
            clip_x: self.tl.scale.x_of(start),
            left,
            right,
            height,
            rate: self.tl.scale.rate,
            scale: self.scale_factor,
        };
        let waves = &self.waves;
        let sound = waves.show(media);
        let mut tiles = waves.tiles.borrow_mut();
        tiles.place(&sound, clip, &at, &waves.view(), theme)
    }
}

/// Over a clip at `at` in the lanes whose sound can't be shown: says why. It takes no presses.
pub(crate) fn failure_tip(clip: ClipId, at: Bounds<Pixels>, why: SharedString) -> AnyElement {
    div()
        .id(SharedString::from(format!("no-waveform-{clip}")))
        .absolute()
        .left(at.left())
        .top(at.top())
        .w(at.size.width)
        .h(at.size.height)
        .tooltip(tooltip(format!("No waveform: {why}"), None))
        .into_any_element()
}

/// One column per peak, `rows` high, in the BGRA bytes GPUI draws: a pale bar up to the loudest
/// sample and a strong one up to the average loudness, both at `level`. A column that reaches
/// full scale ends in a mark `mark` high. `None` when no column has any sound.
fn picture(
    peaks: &[Option<Peak>],
    level: impl Fn(usize) -> f32,
    rows: u32,
    mark: u32,
    theme: &Theme,
) -> Option<image::RgbaImage> {
    if rows == 0 || peaks.iter().all(Option::is_none) {
        return None;
    }
    let bytes = |color: Hsla, alpha: f32| {
        let c = Rgba::from(color);
        image::Rgba([c.b, c.g, c.r, alpha].map(|v| (v * 255.0).round() as u8))
    };
    let wave = theme.clip_audio_wave;
    let pale = bytes(wave, PEAK_ALPHA);
    let strong = bytes(wave, 1.0 - (1.0 - PEAK_ALPHA) * (1.0 - RMS_ALPHA));
    let clipped = bytes(theme.error, 1.0);
    // Clear, but in the wave's color: stretched pictures blend with it at their edges.
    let mut out = image::RgbaImage::from_pixel(peaks.len() as u32, rows, bytes(wave, 0.0));
    for (x, peak) in peaks.iter().enumerate() {
        let Some(peak) = peak else {
            continue;
        };
        let level = level(x);
        let loudest = peak.abs_max() * level;
        let height = |v: f32| ((v * rows as f32).round() as u32).min(rows);
        // Silence keeps a line along the bottom: there is sound, and it is quiet.
        let (top, body) = (height(loudest).max(1), height(peak.rms * level));
        for up in 0..top {
            let color = if loudest >= 1.0 && up + mark >= rows {
                clipped
            } else if up < body {
                strong
            } else {
                pale
            };
            out.put_pixel(x as u32, rows - 1 - up, color);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use fc_media::{AudioBlock, AudioFormat};
    use fc_timeline::{Edit, NewClip, Project, TransitionKind, TransitionSpec};
    use fc_waveform::WaveformBuilder;

    use super::*;

    fn secs(s: i64) -> Time {
        Time::from_secs_int(s)
    }

    fn peak(max: f32, rms: f32) -> Option<Peak> {
        Some(Peak {
            min: -max / 2.0,
            max,
            rms,
        })
    }

    /// Ten seconds at 48 kHz that start `start` on the stream's clock, `level` loud from the
    /// fifth second on and silent before.
    fn wave(start: Time, level: f32) -> Sound {
        let format = AudioFormat {
            sample_rate: 48_000,
            channels: 1,
        };
        let samples: Vec<f32> = (0..480_000)
            .map(|n| match n {
                240_000.. if n % 2 == 0 => level,
                240_000.. => -level,
                _ => 0.0,
            })
            .collect();
        let mut builder = WaveformBuilder::new(format, 240).unwrap();
        let block = AudioBlock {
            stream: 0,
            start,
            format,
            samples: Arc::from(samples),
        };
        builder.push(&block).unwrap();
        Sound::Wave(ReadyWave {
            waveform: Arc::new(builder.finish().unwrap()),
            serial: 1,
            zero: start,
        })
    }

    fn sound() -> ClipSound {
        ClipSound {
            source_in: Time::ZERO,
            speed: Rational::from_int(1),
            duration: secs(10),
            gain: 1.0,
            fade_in: Time::ZERO,
            fade_out: Time::ZERO,
        }
    }

    /// The whole of [`sound`] at 4 pixels per frame: 96 per second, 960 in all.
    fn at() -> WaveBox {
        WaveBox {
            clip_x: 0.0,
            left: 0.0,
            right: 960.0,
            height: 20.0,
            rate: FrameRate::FPS_24,
            scale: 1.0,
        }
    }

    fn view() -> WaveView {
        WaveView {
            zoom: 4.0,
            stretch: 1.0,
            draw_new: true,
        }
    }

    impl TileStore {
        fn show(&mut self, wave: &Sound, clip: &ClipSound, at: &WaveBox) -> WavePaint {
            self.begin();
            let theme = Theme::dark();
            self.place(wave, clip, at, &view(), &theme).unwrap()
        }
    }

    impl WavePaint {
        /// How high the picture is filled at `x`; `None` where no picture is.
        fn height_at(&self, x: f32) -> Option<u32> {
            let (image, left, width) = self
                .tiles
                .iter()
                .find(|(_, left, width)| (*left..left + width).contains(&x))?;
            let size = image.size(0);
            let (w, h) = (size.width.0 as usize, size.height.0 as usize);
            let column = ((x - left) / width * w as f32) as usize;
            let bytes = image.as_bytes(0).unwrap();
            let filled = |row: usize| bytes[(row * w + column) * 4 + 3] > 0;
            Some((0..h).filter(|r| filled(*r)).count() as u32)
        }
    }

    #[test]
    fn bars_follow_the_samples_and_the_gain() {
        let theme = Theme::dark();
        let peaks = [peak(0.5, 0.25), None, peak(0.0, 0.0), peak(0.9, 0.3)];
        let shot = picture(&peaks, |_| 1.0, 20, 2, &theme).unwrap();
        let column = |image: &image::RgbaImage, x| -> Vec<u8> {
            (0..20).map(|up| image.get_pixel(x, 19 - up).0[3]).collect()
        };
        let pale = (PEAK_ALPHA * 255.0_f32).round() as u8;
        let loud = column(&shot, 0);
        assert!(loud[..5].iter().all(|a| *a > 200), "the average: {loud:?}");
        assert!(loud[5..10].iter().all(|a| *a == pale), "{loud:?}");
        assert!(loud[10..].iter().all(|a| *a == 0));
        assert!(column(&shot, 1).iter().all(|a| *a == 0), "no sound there");
        assert_eq!(column(&shot, 2).iter().filter(|a| **a > 0).count(), 1);
        // Doubled, the last column goes over full scale: it stops at the top, marked.
        let shot = picture(&peaks, |_| 2.0, 20, 2, &theme).unwrap();
        let error = Rgba::from(theme.error);
        let red = [error.b, error.g, error.r, 1.0].map(|v| (v * 255.0).round() as u8);
        let marked = |x| (0..20).filter(|y| shot.get_pixel(x, *y).0 == red).count();
        assert_eq!([marked(0), marked(3)], [2, 2]);
        assert_eq!(shot.get_pixel(3, 0).0, red);
        assert_eq!(marked(2), 0);
        assert!(picture(&[None, None], |_| 1.0, 20, 2, &theme).is_none());
        assert!(picture(&peaks, |_| 1.0, 0, 2, &theme).is_none());
    }

    /// Sound shows under the frame it is heard at, at any speed, zoom, scroll and scale, also
    /// for a stream whose clock doesn't start at zero.
    #[test]
    fn sound_shows_where_it_is_heard() {
        let mut store = TileStore::default();
        for start in [Time::ZERO, secs(3600)] {
            let wave = wave(start, 0.5);
            store = TileStore::default();
            let paint = store.show(&wave, &sound(), &at());
            assert_eq!(paint.height_at(479.0 - 1.0), Some(1), "silent until 5 s");
            assert_eq!(paint.height_at(481.0), Some(10), "half as high as loud");
            assert_eq!(paint.height_at(959.0), Some(10));
            assert!(paint.lines.is_empty());

            // From the third second, twice as fast, scrolled off to the left, on a dense
            // screen: the fifth second is one second (96 px) into the clip.
            let clip = ClipSound {
                source_in: secs(3),
                speed: Rational::from_int(2),
                duration: secs(3),
                ..sound()
            };
            let moved = WaveBox {
                clip_x: -40.0,
                left: 0.0,
                right: 248.0,
                scale: 1.5,
                ..at()
            };
            let paint = store.show(&wave, &clip, &moved);
            assert_eq!(paint.height_at(54.0), Some(1));
            assert_eq!(paint.height_at(58.0), Some(15), "of 30 rows");
            assert_eq!(paint.height, 20.0);
        }
        assert!(store.bytes > 0);
    }

    #[test]
    fn fades_and_gain_shape_the_picture_like_the_mixer() {
        let wave = wave(Time::ZERO, 0.5);
        let clip = ClipSound {
            source_in: secs(5),
            duration: secs(4),
            fade_in: secs(2),
            fade_out: secs(1),
            gain: 2.0,
            ..sound()
        };
        let at = WaveBox {
            right: 384.0,
            height: 40.0,
            ..at()
        };
        let paint = TileStore::default().show(&wave, &clip, &at);
        let height = |second: f32| paint.height_at(second * 96.0).unwrap() as f32;
        // Halfway through a fade: a quarter sine is at 0.707.
        for (second, level) in [(0.0, 0.0), (1.0, 0.707), (2.5, 1.0), (3.5, 0.707)] {
            let want = (level * 40.0_f32).max(1.0);
            assert!(
                (height(second) - want).abs() <= 1.0,
                "{} at {second} s, not {want}",
                height(second)
            );
        }
        assert!(height(3.98) < 3.0);
    }

    #[test]
    fn scrolling_moving_and_cutting_reuse_the_pictures() {
        let wave = wave(Time::ZERO, 0.5);
        let mut store = TileStore::default();
        store.show(&wave, &sound(), &at());
        let whole = store.drawn;
        assert_eq!(whole, 960_usize.div_ceil(TILE_W as usize));
        // Scrolled, moved, and only the end of it: the same sound at the same zoom.
        let scrolled = WaveBox {
            clip_x: -333.3,
            left: 0.0,
            right: 600.0,
            ..at()
        };
        store.show(&wave, &sound(), &scrolled);
        let cut = ClipSound {
            source_in: secs(6),
            duration: secs(2),
            ..sound()
        };
        let there = WaveBox {
            clip_x: 100.0,
            left: 100.0,
            right: 292.0,
            ..at()
        };
        store.show(&wave, &cut, &there);
        assert_eq!(store.drawn, whole, "nothing was drawn again");

        // What changes the picture draws it again.
        let louder = ClipSound {
            gain: 1.5,
            ..sound()
        };
        store.show(&wave, &louder, &at());
        assert_eq!(store.drawn, 2 * whole);
        let taller = WaveBox {
            height: 30.0,
            ..at()
        };
        store.show(&wave, &sound(), &taller);
        assert_eq!(store.drawn, 3 * whole);
        let faded = ClipSound {
            fade_in: secs(1),
            ..sound()
        };
        store.show(&wave, &faded, &at());
        assert_eq!(store.drawn, 4 * whole);
        store.begin();
        let light = Theme::light();
        store.place(&wave, &sound(), &at(), &view(), &light);
        assert_eq!(store.drawn, 5 * whole);
    }

    /// While a zoom is under way the pictures there are stretch; new ones wait.
    #[test]
    fn a_zoom_stretches_what_there_is() {
        let theme = Theme::dark();
        let wave = wave(Time::ZERO, 0.5);
        let mut store = TileStore::default();
        let half = WaveBox {
            right: 480.0,
            ..at()
        };
        store.show(&wave, &sound(), &half);
        let drawn = store.drawn;
        let zoomed = |stretch| WaveView {
            stretch,
            draw_new: false,
            ..view()
        };
        // Half as wide: the first half is there, the rest is only a line.
        let paint = store.place(&wave, &sound(), &half, &zoomed(0.5), &theme);
        let paint = paint.unwrap();
        assert_eq!(store.drawn, drawn);
        assert_eq!(paint.tiles[1].2, TILE_W as f32 / 2.0);
        assert_eq!(paint.height_at(239.0), Some(1));
        assert_eq!(paint.height_at(243.0), Some(10));
        assert_eq!(paint.lines, [(256.0, 480.0, QUIET_LINE)]);
        // Too far for them to say anything; a thousandth of the width asks for no pictures.
        for far in [100.0, 1e-3, 0.0, f64::NAN] {
            let paint = store.place(&wave, &sound(), &half, &zoomed(far), &theme);
            let paint = paint.unwrap();
            assert!(paint.tiles.is_empty());
            assert_eq!(paint.lines, [(0.0, 480.0, QUIET_LINE)]);
        }
    }

    #[test]
    fn old_pictures_go_and_those_on_screen_stay() {
        let wave = wave(Time::ZERO, 0.5);
        let mut store = TileStore::default();
        store.show(&wave, &sound(), &at());
        let first = store.bytes;
        let louder = ClipSound {
            gain: 2.0,
            ..sound()
        };
        store.show(&wave, &louder, &at());
        assert_eq!(store.bytes, 2 * first);
        store.trim(first);
        assert_eq!((store.bytes, store.tiles.len()), (first, 8));
        assert_eq!(store.take_dropped().len(), 8);
        assert!(store.take_dropped().is_empty());
        // Whatever the budget, what is shown is kept.
        store.trim(0);
        assert_eq!(store.bytes, first);
        let drawn = store.drawn;
        store.show(&wave, &louder, &at());
        assert_eq!(store.drawn, drawn);
    }

    #[test]
    fn a_line_stands_for_sound_that_is_not_there_yet() {
        let mut store = TileStore::default();
        let theme = Theme::dark();
        let mut lines = |sound: Sound| {
            let paint = store.place(&sound, &self::sound(), &at(), &view(), &theme);
            let paint = paint.unwrap();
            assert!(paint.tiles.is_empty());
            (paint.lines.clone(), paint.failure().cloned())
        };
        assert_eq!(lines(Sound::Line(0.0)).0, [(0.0, 960.0, QUIET_LINE)]);
        assert_eq!(
            lines(Sound::Line(0.25)).0,
            [(0.0, 240.0, 1.0), (240.0, 960.0, QUIET_LINE)]
        );
        let failed = lines(Sound::Failed("the file is damaged".into()));
        assert_eq!(failed.0, [(0.0, 960.0, QUIET_LINE)]);
        assert_eq!(failed.1.unwrap(), "the file is damaged");

        let narrow = WaveBox {
            right: 24.0,
            ..at()
        };
        let none = store.place(&Sound::Line(0.0), &sound(), &narrow, &view(), &theme);
        assert!(none.is_none());
    }

    /// A clip's sound as the mixer plays it: fades end with the clip and give way to
    /// transitions. A trim's preview keeps the sound in place.
    #[test]
    fn clips_say_what_is_heard() {
        let mut project = Project::new();
        let media = project.add_media("a.wav");
        project.add_sequence("Main", FrameRate::FPS_24);
        let add = Edit::AddTrack {
            kind: fc_timeline::TrackKind::Audio,
            index: None,
        };
        let track = project.apply(0, add).unwrap().track.unwrap();
        let mut append = || {
            let edit = Edit::Append {
                tracks: vec![track],
                clip: NewClip::new(media, secs(2), secs(4)),
            };
            project.apply(0, edit).unwrap().clips[0]
        };
        let (a, b) = (append(), append());
        let gain = fc_timeline::Gain::new(-6.0).with_fades(secs(1), secs(1));
        for clip in [a, b] {
            project.apply(0, Edit::SetGain { clip, gain }).unwrap();
        }
        let of = |project: &Project, id| {
            let seq = project.sequence(0).unwrap();
            ClipSound::of(seq.clip(id).unwrap(), seq.track_of(id).unwrap())
        };
        let before = of(&project, a);
        assert!((before.gain - 0.501).abs() < 1e-3);
        assert_eq!((before.fade_in, before.fade_out), (secs(1), secs(1)));
        let edit = Edit::AddTransition {
            clip: a,
            transition: TransitionSpec::new(TransitionKind::CrossDissolve, secs(1)),
            with_linked: false,
        };
        project.apply(0, edit).unwrap();
        let (a, b) = (of(&project, a), of(&project, b));
        assert_eq!((a.fade_in, a.fade_out), (secs(1), Time::ZERO));
        assert_eq!((b.fade_in, b.fade_out), (Time::ZERO, secs(1)));

        let mut trimmed = ClipSound {
            speed: Rational::from_int(2),
            fade_out: secs(3),
            ..before
        };
        trimmed.trim(secs(1), secs(2));
        assert_eq!(
            trimmed.source_in,
            secs(4),
            "2 s, and one second at double speed"
        );
        assert_eq!((trimmed.duration, trimmed.fade_out), (secs(2), secs(2)));
    }
}
