//! Colors and fonts. Flat neutral panels, thin dividers and one accent color, dark or light to
//! follow the OS.

use fc_render::VIEWER_BACKGROUND;
use gpui::{Font, FontFallbacks, Global, Hsla, Rgba, WindowAppearance, font, rgb};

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
    /// Around the picture in the viewer.
    pub viewer_bg: Hsla,
    /// Text on the viewer, which stays dark in both themes like a monitor.
    pub viewer_text: Hsla,
    pub viewer_text_dim: Hsla,
    pub border: Hsla,
    /// Lines inside a panel: between rows and sections, softer than panel dividers.
    pub border_soft: Hsla,
    pub hover: Hsla,
    pub active: Hsla,
    pub text: Hsla,
    pub text_muted: Hsla,
    pub text_dim: Hsla,
    pub accent: Hsla,
    /// The accent for text and thin lines on panels: darker in the light theme so it reads.
    pub accent_text: Hsla,
    /// Text drawn on the accent color.
    pub on_accent: Hsla,
    /// Translucent accent for selected rows.
    pub accent_soft: Hsla,
    pub clip_video: Hsla,
    /// A selected video clip's body.
    pub clip_video_selected: Hsla,
    pub clip_audio: Hsla,
    pub clip_audio_selected: Hsla,
    pub clip_audio_wave: Hsla,
    /// Title and solid-color clips.
    pub clip_title: Hsla,
    pub clip_title_selected: Hsla,
    /// Clips whose file is missing, changed or can't be read.
    pub clip_offline: Hsla,
    pub clip_offline_selected: Hsla,
    pub clip_text: Hsla,
    /// Thin lines drawn over clips: transition chips, fade ramps, badge borders.
    pub overlay_line: Hsla,
    pub error: Hsla,
    /// "Plugged in" and other good news.
    pub ok: Hsla,
    pub track_off: Hsla,
    /// Key caps for shortcuts.
    pub key_bg: Hsla,
}

impl Global for Theme {}

fn viewer_bg() -> Hsla {
    let [r, g, b, a] = VIEWER_BACKGROUND;
    Rgba { r, g, b, a }.into()
}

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
            app_bg: rgb(0x101114).into(),
            panel: rgb(0x18191d).into(),
            bar: rgb(0x1e2024).into(),
            sunken: rgb(0x131417).into(),
            viewer_bg: viewer_bg(),
            viewer_text: rgb(0x8d939d).into(),
            viewer_text_dim: rgb(0x767b85).into(),
            border: rgb(0x2b2d33).into(),
            border_soft: rgb(0x23252a).into(),
            hover: rgb(0x272a30).into(),
            active: rgb(0x30333a).into(),
            text: rgb(0xe4e6ea).into(),
            text_muted: rgb(0xa2a6af).into(),
            text_dim: rgb(0x7a7e88).into(),
            accent,
            accent_text: accent,
            on_accent: rgb(0x1a1307).into(),
            accent_soft: accent.opacity(0.14),
            clip_video: rgb(0x34496a).into(),
            clip_video_selected: rgb(0x44608a).into(),
            clip_audio: rgb(0x1d4245).into(),
            clip_audio_selected: rgb(0x285a5d).into(),
            clip_audio_wave: rgb(0x6fb59e).into(),
            clip_title: rgb(0x4d4468).into(),
            clip_title_selected: rgb(0x655a8a).into(),
            clip_offline: rgb(0x6a3434).into(),
            clip_offline_selected: rgb(0x8a4646).into(),
            clip_text: rgb(0xe9edf3).into(),
            overlay_line: Hsla::from(rgb(0xe9edf3)).opacity(0.45),
            error: rgb(0xf0716b).into(),
            ok: rgb(0x6fb59e).into(),
            track_off: rgb(0x0f1013).opacity(0.55).into(),
            key_bg: rgb(0x26282e).into(),
        }
    }

    pub fn light() -> Theme {
        let accent: Hsla = rgb(0xf0a01e).into();
        Theme {
            dark: false,
            app_bg: rgb(0xdcdee2).into(),
            panel: rgb(0xf6f6f7).into(),
            bar: rgb(0xebecee).into(),
            sunken: rgb(0xe6e7ea).into(),
            viewer_bg: viewer_bg(),
            viewer_text: rgb(0x8d939d).into(),
            viewer_text_dim: rgb(0x7a7f89).into(),
            border: rgb(0xd0d3d8).into(),
            border_soft: rgb(0xe0e2e5).into(),
            hover: rgb(0xe1e3e6).into(),
            active: rgb(0xd6d9dd).into(),
            text: rgb(0x1b1d21).into(),
            text_muted: rgb(0x50555e).into(),
            text_dim: rgb(0x646973).into(),
            accent,
            accent_text: rgb(0x965700).into(),
            on_accent: rgb(0x231600).into(),
            accent_soft: accent.opacity(0.2),
            clip_video: rgb(0x9bb3d6).into(),
            clip_video_selected: rgb(0x7f9fcd).into(),
            clip_audio: rgb(0x96c8ba).into(),
            clip_audio_selected: rgb(0x77b5a4).into(),
            clip_audio_wave: rgb(0x2b6f5c).into(),
            clip_title: rgb(0xb9aed9).into(),
            clip_title_selected: rgb(0x9f91cc).into(),
            clip_offline: rgb(0xe0a5a1).into(),
            clip_offline_selected: rgb(0xd18a85).into(),
            clip_text: rgb(0x111419).into(),
            overlay_line: Hsla::from(rgb(0x111419)).opacity(0.45),
            error: rgb(0xc62f28).into(),
            ok: rgb(0x23845f).into(),
            track_off: rgb(0xffffff).opacity(0.55).into(),
            key_bg: rgb(0xffffff).into(),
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The native surface and the panel around it are the same on an 8-bit screen, whatever
    /// the panel's color goes through on its way there.
    #[test]
    fn no_edge_shows_around_the_viewers_picture() {
        let bits = |c: [f32; 4]| c.map(|v| (v * 255.0).round() as u8);
        for theme in [Theme::dark(), Theme::light()] {
            let Rgba { r, g, b, a } = theme.viewer_bg.into();
            assert_eq!(bits([r, g, b, a]), bits(VIEWER_BACKGROUND));
        }
    }
}
