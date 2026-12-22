//! What a clip shows on the timeline besides its name and the picture at its head: a solid
//! color's swatch, its opacity or gain when it is not the usual one, its sound and its fades. The lanes
//! read it once per change to the project ([`ClipExtras`]) and place it when they are rebuilt
//! ([`ClipDecor`], [`crate::ui::wave_tiles`], [`crate::ui::fades`]).

use fc_core::Time;
use fc_timeline::{Clip, Track, TrackKind};
use gpui::{
    App, Bounds, Hsla, Pixels, SharedString, TextAlign, TextRun, Window, fill, point, px, rgb, size,
};

use crate::levels;
use crate::theme::{Theme, mono_font};
use crate::titles;
use crate::ui::TEXT_TINY;
use crate::ui::fades::ClipFades;
use crate::ui::wave_tiles::ClipSound;

/// Where a clip's name starts.
const LABEL_X: f32 = 6.0;
/// A handle farther right than this lies over the name instead of moving it.
const MAX_LEAD: f32 = 28.0;
/// The swatch's side, and the space from it to the name.
const SWATCH: f32 = 9.0;
const SWATCH_GAP: f32 = 4.0;
/// Clips narrower than this keep their label strip for the name.
const BADGE_MIN_CLIP: f32 = 96.0;
const BADGE_H: f32 = 12.0;
/// Space to its right, where the handle of a fade out shows.
const BADGE_GAP: f32 = 8.0;
/// Average width of a [`TEXT_TINY`] character in the monospace font.
const BADGE_CHAR_W: f32 = 6.1;

/// What of a clip the decorations draw, read from the project.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct ClipExtras {
    /// A solid color's color.
    pub swatch: Option<fc_titles::Color>,
    /// `60%` or `+3.0 dB`: the level, when it is not the usual one.
    pub badge: Option<SharedString>,
    /// An audio clip's sound.
    pub sound: Option<ClipSound>,
    pub fades: Option<ClipFades>,
}

impl ClipExtras {
    /// Of `clip` on its `track`.
    pub fn of(clip: &Clip, track: &Track) -> ClipExtras {
        let kind = track.kind();
        let sounds = kind == TrackKind::Audio && !clip.is_generator();
        ClipExtras {
            swatch: clip.generator.as_ref().and_then(titles::solid_color),
            badge: levels::badge(clip, kind).map(Into::into),
            sound: sounds.then(|| ClipSound::of(clip, track)),
            fades: ClipFades::of(clip, track),
        }
    }

    /// Previews a trim: the clip starts `by` later and lasts `duration`.
    pub fn trim(&mut self, by: Time, duration: Time) {
        if let Some(sound) = &mut self.sound {
            sound.trim(by, duration);
        }
        if let Some(fades) = &mut self.fades {
            fades.trim(duration);
        }
    }
}

/// A title's color as the UI draws it.
pub(crate) fn paint_color(c: fc_titles::Color) -> Hsla {
    rgb(u32::from(c.r) << 16 | u32::from(c.g) << 8 | u32::from(c.b)).into()
}

/// A clip's decorations, placed for one rebuild of the lanes.
#[derive(Debug, Clone)]
pub(crate) struct ClipDecor {
    /// How far everything in the label strip moves right, clear of a fade's handle.
    lead: f32,
    swatch: Option<Hsla>,
    badge: Option<(SharedString, f32)>,
    line: Hsla,
    text: Hsla,
    shade: Hsla,
}

impl ClipDecor {
    /// For a clip drawn `width` pixels wide.
    pub fn new(extras: &ClipExtras, width: f32, theme: &Theme) -> ClipDecor {
        ClipDecor {
            lead: 0.0,
            swatch: extras.swatch.map(paint_color),
            badge: extras
                .badge
                .clone()
                .filter(|_| width >= BADGE_MIN_CLIP)
                .map(|text| {
                    let w = text.chars().count() as f32 * BADGE_CHAR_W + 8.0;
                    (text, w)
                }),
            line: theme.overlay_line,
            text: theme.clip_text,
            shade: theme.sunken.opacity(0.5),
        }
    }

    /// Makes room for the handle of a fade in whose right side is `at` from the clip's left
    /// side, when it is about where the name starts.
    pub fn clear_of(mut self, at: Option<f32>) -> ClipDecor {
        self.lead = at
            .filter(|x| (0.0..=MAX_LEAD).contains(x))
            .map_or(0.0, |x| (x + 3.0 - LABEL_X).max(0.0).round());
        self
    }

    /// How far the name moves right to make room.
    pub fn before_label(&self) -> f32 {
        self.lead
            + if self.swatch.is_some() {
                SWATCH + SWATCH_GAP
            } else {
                0.0
            }
    }

    /// The room taken from the name, on both sides.
    pub fn label_inset(&self) -> f32 {
        self.before_label() + self.badge.as_ref().map_or(0.0, |(_, w)| w + BADGE_GAP)
    }

    /// Paints into `inner`, the clip inside its border.
    pub fn paint(&self, inner: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
        if let Some(color) = self.swatch {
            let b = Bounds::new(
                inner.origin + point(px(LABEL_X + self.lead), px(3.)),
                size(px(SWATCH), px(SWATCH)),
            );
            window.paint_quad(fill(b, color).border_widths(px(1.)).border_color(self.line));
        }
        if let Some((text, w)) = &self.badge {
            let b = Bounds::new(
                point(inner.right() - px(w + BADGE_GAP), inner.top() + px(2.)),
                size(px(*w), px(BADGE_H)),
            );
            window.paint_quad(fill(b, self.shade).corner_radii(px(2.)));
            let run = TextRun {
                len: text.len(),
                font: mono_font(),
                color: self.text,
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            let line = window
                .text_system()
                .shape_line(text.clone(), px(TEXT_TINY), &[run], None);
            let x = b.left() + (b.size.width - line.width) / 2.;
            let _ = line.paint(
                point(x, b.top()),
                px(BADGE_H),
                TextAlign::Left,
                None,
                window,
                cx,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn badges_need_room_and_take_it_from_the_name() {
        let theme = Theme::dark();
        let extras = ClipExtras {
            badge: Some("+3.0 dB".into()),
            ..ClipExtras::default()
        };
        assert_eq!(ClipDecor::new(&extras, 95.0, &theme).label_inset(), 0.0);
        let wide = ClipDecor::new(&extras, 96.0, &theme);
        assert!(wide.label_inset() > 40.0);
        assert_eq!(wide.before_label(), 0.0);
        let color = ClipExtras {
            swatch: Some(fc_titles::Color::WHITE),
            ..ClipExtras::default()
        };
        let color = ClipDecor::new(&color, 30.0, &theme);
        assert_eq!(color.label_inset(), color.before_label());
        // The handle of a short fade moves the name; that of a long one lies over it.
        let before = |at| color.clone().clear_of(at).before_label() - color.before_label();
        assert_eq!([before(None), before(Some(-40.0))], [0.0, 0.0]);
        assert_eq!([before(Some(8.0)), before(Some(18.0))], [5.0, 15.0]);
        assert_eq!(before(Some(60.0)), 0.0);
    }
}
