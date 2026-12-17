//! Colors and fonts. Flat neutral panels, thin dividers and one accent color, dark or light to
//! follow the OS.

use gpui::{Font, FontFallbacks, Global, Hsla, WindowAppearance, font, rgb};

#[derive(Debug, Clone)]
pub struct Theme {
    pub dark: bool,
    /// Window background behind panels and between lanes.
    pub app_bg: Hsla,
    /// Panel bodies.
    pub panel: Hsla,
    /// Panel headers, top bar and status bar.
    pub bar: Hsla,
    /// Track lanes and inputs.
    pub sunken: Hsla,
    pub viewer_bg: Hsla,
    pub border: Hsla,
    pub hover: Hsla,
    pub active: Hsla,
    pub text: Hsla,
    pub text_muted: Hsla,
    pub text_dim: Hsla,
    pub accent: Hsla,
    /// Text drawn on the accent color.
    pub on_accent: Hsla,
    /// Translucent accent for selected rows.
    pub accent_soft: Hsla,
    pub clip_video: Hsla,
    pub clip_audio: Hsla,
    pub clip_audio_wave: Hsla,
    pub clip_text: Hsla,
    pub error: Hsla,
    pub track_off: Hsla,
}

impl Global for Theme {}

impl Theme {
    /// The theme for the OS appearance. `FRAMECUT_APPEARANCE=light` or `dark` overrides it.
    pub fn for_appearance(appearance: WindowAppearance) -> Theme {
        match std::env::var("FRAMECUT_APPEARANCE").as_deref() {
            Ok("light") => return Theme::light(),
            Ok("dark") => return Theme::dark(),
            _ => {}
        }
        match appearance {
            WindowAppearance::Dark | WindowAppearance::VibrantDark => Theme::dark(),
            WindowAppearance::Light | WindowAppearance::VibrantLight => Theme::light(),
        }
    }

    pub fn dark() -> Theme {
        let accent: Hsla = rgb(0xffb12d).into();
        Theme {
            dark: true,
            app_bg: rgb(0x111317).into(),
            panel: rgb(0x191b20).into(),
            bar: rgb(0x212329).into(),
            sunken: rgb(0x14161a).into(),
            viewer_bg: rgb(0x0b0c0e).into(),
            border: rgb(0x2c2f36).into(),
            hover: rgb(0x2a2d34).into(),
            active: rgb(0x31343c).into(),
            text: rgb(0xe6e7ea).into(),
            text_muted: rgb(0xa3a7b0).into(),
            text_dim: rgb(0x6e737d).into(),
            accent,
            on_accent: rgb(0x1a1307).into(),
            accent_soft: accent.opacity(0.16),
            clip_video: rgb(0x364f72).into(),
            clip_audio: rgb(0x1e464b).into(),
            clip_audio_wave: rgb(0x6fb59e).into(),
            clip_text: rgb(0xe9edf3).into(),
            error: rgb(0xf0716b).into(),
            track_off: rgb(0x0f1013).opacity(0.55).into(),
        }
    }

    pub fn light() -> Theme {
        let accent: Hsla = rgb(0xe08e00).into();
        Theme {
            dark: false,
            app_bg: rgb(0xdfe1e5).into(),
            panel: rgb(0xf4f5f7).into(),
            bar: rgb(0xe9ebee).into(),
            sunken: rgb(0xe4e6ea).into(),
            viewer_bg: rgb(0x1b1c1f).into(),
            border: rgb(0xcfd2d8).into(),
            hover: rgb(0xdde0e5).into(),
            active: rgb(0xd2d6dc).into(),
            text: rgb(0x1d1f23).into(),
            text_muted: rgb(0x5a5f69).into(),
            text_dim: rgb(0x8a8f99).into(),
            accent,
            on_accent: rgb(0xffffff).into(),
            accent_soft: accent.opacity(0.18),
            clip_video: rgb(0x8fa9cf).into(),
            clip_audio: rgb(0x8cc2b3).into(),
            clip_audio_wave: rgb(0x2f7d67).into(),
            clip_text: rgb(0x14171c).into(),
            error: rgb(0xc62f28).into(),
            track_off: rgb(0xffffff).opacity(0.55).into(),
        }
    }
}

/// Monospace font for timecode, with fallbacks for each platform's stock fonts.
pub fn mono_font() -> Font {
    let mut f = font("Cascadia Mono");
    f.fallbacks = Some(FontFallbacks::from_fonts(vec![
        "Consolas".into(),
        "SF Mono".into(),
        "Menlo".into(),
        "DejaVu Sans Mono".into(),
        "monospace".into(),
    ]));
    f
}
