//! Titles and lower thirds for Framecut.
//!
//! A [`TitleSpec`] describes a title as data a timeline generator clip can store: text lines,
//! a [`Template`] (centered title, lower third, place and date), weights and sizes relative
//! to the frame height, color, alignment, safe-area margins, an optional backing box or soft
//! shadow, and fades. [`layout`] wraps and places the text for a frame's aspect ratio, and
//! [`render`] rasterizes it to premultiplied RGBA in Rec.709 display space, ready for the
//! compositor to blend over the graded picture. [`TitleCache`] keeps rendered images so a
//! static title rasterizes once per output size, and [`TitleSpec::opacity_at`] gives the fade
//! opacity the compositor applies per frame.
//!
//! Text is set in the bundled Inter variable font ([`FONT_FAMILY`], SIL Open Font License),
//! shaped with kerning and contextual forms, never with system fonts. Inter covers Latin,
//! Greek and Cyrillic; runs of Arabic and Tifinagh fall back to bundled Noto Sans fonts (see
//! [`bundled_fonts`] for every font, its license and its size). Scripts no bundled font has
//! (Hebrew, CJK, emoji) show as missing-glyph boxes. Lines follow the Unicode bidirectional
//! and line-breaking algorithms, and a template's default alignment is mirrored for
//! right-to-left text. Rasterization uses exact-area coverage and basic IEEE arithmetic only
//! (no platform math library, which rounds differently per OS), so a title is meant to render
//! to the same pixels on every platform.
//!
//! ```
//! use fc_titles::{PixelFormat, Template, TitleCache, TitleSpec};
//!
//! let title = TitleSpec::new(Template::LowerThird, ["Amina Haddad", "Guide, Essaouira"]);
//! let cache = TitleCache::default();
//! let image = cache.get(&title, 1920, 1080, PixelFormat::Rgba16);
//! assert!(!image.is_empty());
//! // Draw `image` at (image.x, image.y), multiplied by the opacity at the frame's time.
//! let opacity = title.opacity_at(fc_core::Time::from_secs_int(1), fc_core::Time::from_secs_int(4));
//! assert_eq!(opacity, 1.0);
//! ```

mod cache;
mod font;
mod layout;
mod raster;
mod spec;
mod transfer;

pub use cache::TitleCache;
pub use font::{BundledFont, FONT_FAMILY, FONT_LICENSE, FONT_VERSION, bundled_fonts};
pub use layout::{
    LayoutGlyph, LayoutLine, LineDefaults, MAX_TEXT_CHARS, Rect, TitleLayout, layout, safe_rect,
};
pub use raster::{MAX_FRAME_SIDE, PixelFormat, Pixels, TitleImage, render, render_layout};
pub use spec::{
    Align, Backing, Color, FORMAT_VERSION, FadeCurve, SafeArea, Shadow, SpecError, Template,
    TitleLine, TitleSpec,
};
