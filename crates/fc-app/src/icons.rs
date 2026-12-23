//! The app's icons: small line drawings on a 16-unit grid, embedded in the binary and served to
//! GPUI as assets (`icons/<name>.svg`). GPUI draws an SVG as a mask in the element's text
//! color, so the drawings' own colors don't matter.

use std::borrow::Cow;

use gpui::{AssetSource, SharedString};

/// Every icon the panels draw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    Play,
    Pause,
    GoStart,
    GoEnd,
    StepBack,
    StepForward,
    MarkIn,
    MarkOut,
    Append,
    Split,
    Undo,
    Redo,
    Trash,
    Ripple,
    Magnet,
    Link,
    ZoomIn,
    ZoomOut,
    Fit,
    Lock,
    Eye,
    EyeOff,
    Speaker,
    SpeakerOff,
    Headphones,
    Folder,
    FolderPlus,
    Compare,
    Reset,
    Export,
    Check,
    Plug,
    Battery,
    Monitor,
    Film,
    Search,
    Close,
    Clock,
    Palette,
    Sliders,
    Pointer,
    Trim,
    Transition,
    DipToBlack,
    DipToWhite,
    TitleT,
    SolidColor,
    Plus,
    More,
    FolderOpen,
    Warning,
    Music,
}

impl Icon {
    /// The asset path GPUI loads the icon by. Static, so drawing an icon allocates nothing.
    pub fn path(self) -> SharedString {
        SharedString::new_static(self.asset())
    }

    fn asset(self) -> &'static str {
        match self {
            Icon::Play => "icons/play.svg",
            Icon::Pause => "icons/pause.svg",
            Icon::GoStart => "icons/go-start.svg",
            Icon::GoEnd => "icons/go-end.svg",
            Icon::StepBack => "icons/step-back.svg",
            Icon::StepForward => "icons/step-forward.svg",
            Icon::MarkIn => "icons/mark-in.svg",
            Icon::MarkOut => "icons/mark-out.svg",
            Icon::Append => "icons/append.svg",
            Icon::Split => "icons/split.svg",
            Icon::Undo => "icons/undo.svg",
            Icon::Redo => "icons/redo.svg",
            Icon::Trash => "icons/trash.svg",
            Icon::Ripple => "icons/ripple.svg",
            Icon::Magnet => "icons/magnet.svg",
            Icon::Link => "icons/link.svg",
            Icon::ZoomIn => "icons/zoom-in.svg",
            Icon::ZoomOut => "icons/zoom-out.svg",
            Icon::Fit => "icons/fit.svg",
            Icon::Lock => "icons/lock.svg",
            Icon::Eye => "icons/eye.svg",
            Icon::EyeOff => "icons/eye-off.svg",
            Icon::Speaker => "icons/speaker.svg",
            Icon::SpeakerOff => "icons/speaker-off.svg",
            Icon::Headphones => "icons/headphones.svg",
            Icon::Folder => "icons/folder.svg",
            Icon::FolderPlus => "icons/folder-plus.svg",
            Icon::Compare => "icons/compare.svg",
            Icon::Reset => "icons/reset.svg",
            Icon::Export => "icons/export.svg",
            Icon::Check => "icons/check.svg",
            Icon::Plug => "icons/plug.svg",
            Icon::Battery => "icons/battery.svg",
            Icon::Monitor => "icons/monitor.svg",
            Icon::Film => "icons/film.svg",
            Icon::Search => "icons/search.svg",
            Icon::Close => "icons/close.svg",
            Icon::Clock => "icons/clock.svg",
            Icon::Palette => "icons/palette.svg",
            Icon::Sliders => "icons/sliders.svg",
            Icon::Pointer => "icons/pointer.svg",
            Icon::Trim => "icons/trim.svg",
            Icon::Transition => "icons/transition.svg",
            Icon::DipToBlack => "icons/dip-to-black.svg",
            Icon::DipToWhite => "icons/dip-to-white.svg",
            Icon::TitleT => "icons/title.svg",
            Icon::SolidColor => "icons/solid-color.svg",
            Icon::Plus => "icons/plus.svg",
            Icon::More => "icons/more.svg",
            Icon::FolderOpen => "icons/folder-open.svg",
            Icon::Warning => "icons/warning.svg",
            Icon::Music => "icons/music.svg",
        }
    }

    /// The SVG body: line drawings unless a shape says `fill`.
    fn body(self) -> &'static str {
        match self {
            Icon::Play => r##"<path d="M5 3.2v9.6l7.6-4.8z" fill="#000" stroke-width="1"/>"##,
            Icon::Pause => {
                r##"<rect x="4.25" y="3.5" width="2.5" height="9" rx=".5" fill="#000" stroke="none"/><rect x="9.25" y="3.5" width="2.5" height="9" rx=".5" fill="#000" stroke="none"/>"##
            }
            Icon::GoStart => {
                r##"<path d="M4 3.5v9"/><path d="M12.5 3.8v8.4L6 8z" fill="#000" stroke-width="1"/>"##
            }
            Icon::GoEnd => {
                r##"<path d="M12 3.5v9"/><path d="M3.5 3.8v8.4L10 8z" fill="#000" stroke-width="1"/>"##
            }
            Icon::StepBack => r##"<path d="M10 3.5 5.5 8l4.5 4.5"/>"##,
            Icon::StepForward => r##"<path d="m6 3.5 4.5 4.5L6 12.5"/>"##,
            Icon::MarkIn => r##"<path d="M9.5 3H6v10h3.5"/>"##,
            Icon::MarkOut => r##"<path d="M6.5 3H10v10H6.5"/>"##,
            Icon::Append => {
                r##"<path d="M8 2.5v7"/><path d="m5 6.5 3 3 3-3"/><path d="M2.5 13h11"/>"##
            }
            Icon::Split => {
                r##"<circle cx="4.5" cy="4.5" r="2"/><circle cx="4.5" cy="11.5" r="2"/><path d="M6.2 5.7 13.5 12"/><path d="M6.2 10.3 13.5 4"/>"##
            }
            Icon::Undo => {
                r##"<path d="M3.5 6.5h6.5a3 3 0 0 1 0 6H7"/><path d="M6 4 3.5 6.5 6 9"/>"##
            }
            Icon::Redo => {
                r##"<path d="M12.5 6.5H6a3 3 0 0 0 0 6h3"/><path d="m10 4 2.5 2.5L10 9"/>"##
            }
            Icon::Trash => {
                r##"<path d="M2.5 4.5h11"/><path d="M6.5 4.5V3h3v1.5"/><path d="m4 4.5.7 9h6.6l.7-9"/>"##
            }
            Icon::Ripple => {
                r##"<path d="M2.5 3v10"/><path d="M13.5 3v10"/><path d="M10.5 8H5"/><path d="M7 6 5 8l2 2"/>"##
            }
            Icon::Magnet => {
                r##"<path d="M3.5 2.5v5.5a4.5 4.5 0 0 0 9 0V2.5"/><path d="M6.5 2.5v5.5a1.5 1.5 0 0 0 3 0V2.5"/><path d="M3.5 5h3"/><path d="M9.5 5h3"/>"##
            }
            Icon::Link => {
                r##"<path d="m6.5 9.5 3-3"/><path d="m7.8 4.7.9-.9a2.6 2.6 0 0 1 3.6 3.6l-.9.9"/><path d="m8.2 11.3-.9.9a2.6 2.6 0 0 1-3.6-3.6l.9-.9"/>"##
            }
            Icon::ZoomIn => {
                r##"<circle cx="7" cy="7" r="4.5"/><path d="m10.5 10.5 3 3"/><path d="M5 7h4"/><path d="M7 5v4"/>"##
            }
            Icon::ZoomOut => {
                r##"<circle cx="7" cy="7" r="4.5"/><path d="m10.5 10.5 3 3"/><path d="M5 7h4"/>"##
            }
            Icon::Fit => {
                r##"<path d="M2.5 6V2.5H6"/><path d="M10 2.5h3.5V6"/><path d="M13.5 10v3.5H10"/><path d="M6 13.5H2.5V10"/>"##
            }
            Icon::Lock => {
                r##"<rect x="3.5" y="7" width="9" height="6.5" rx="1"/><path d="M5.5 7V5a2.5 2.5 0 0 1 5 0v2"/>"##
            }
            Icon::Eye => {
                r##"<path d="M1.5 8S4 3.5 8 3.5 14.5 8 14.5 8 12 12.5 8 12.5 1.5 8 1.5 8z"/><circle cx="8" cy="8" r="2"/>"##
            }
            Icon::EyeOff => {
                r##"<path d="M1.5 8S4 3.5 8 3.5 14.5 8 14.5 8 12 12.5 8 12.5 1.5 8 1.5 8z"/><path d="m2.5 13.5 11-11"/>"##
            }
            Icon::Speaker => {
                r##"<path d="M2.5 6h2.5l3.5-3v10L5 10H2.5z"/><path d="M11 5.5a3.5 3.5 0 0 1 0 5"/>"##
            }
            Icon::SpeakerOff => {
                r##"<path d="M2.5 6h2.5l3.5-3v10L5 10H2.5z"/><path d="m11 6 3 3"/><path d="m14 6-3 3"/>"##
            }
            Icon::Headphones => {
                r##"<path d="M2.5 11V8.5a5.5 5.5 0 0 1 11 0V11"/><rect x="2.5" y="9.5" width="3" height="4" rx="1"/><rect x="10.5" y="9.5" width="3" height="4" rx="1"/>"##
            }
            Icon::Folder => r##"<path d="M1.5 4.5v8.5h13V6H8L6.5 4.5z"/>"##,
            Icon::FolderPlus => {
                r##"<path d="M1.5 4.5v8.5h13V6H8L6.5 4.5z"/><path d="M8 8v3.5"/><path d="M6.25 9.75h3.5"/>"##
            }
            Icon::Compare => {
                r##"<rect x="2" y="3" width="12" height="10" rx="1"/><path d="M8 1.5v13"/><path d="M2.8 3.8H8v8.4H2.8z" fill="#000" stroke="none" opacity=".45"/>"##
            }
            Icon::Reset => r##"<path d="M3 8a5 5 0 1 0 1.5-3.6"/><path d="M3 2.5v3h3"/>"##,
            Icon::Export => {
                r##"<path d="M8 10V2.5"/><path d="M5 5.5l3-3 3 3"/><path d="M3 9.5v4h10v-4"/>"##
            }
            Icon::Check => r##"<path d="m3.5 8.5 3 3 6-7"/>"##,
            Icon::Plug => {
                r##"<path d="M6 2.5v3"/><path d="M10 2.5v3"/><path d="M4.5 5.5h7V8a3.5 3.5 0 0 1-7 0z"/><path d="M8 11.5v2.5"/>"##
            }
            Icon::Battery => {
                r##"<rect x="1.5" y="5" width="11.5" height="6" rx="1"/><path d="M14.5 7v2"/><rect x="3" y="6.5" width="5" height="3" fill="#000" stroke="none"/>"##
            }
            Icon::Monitor => {
                r##"<rect x="1.5" y="2.5" width="13" height="8.5" rx="1"/><path d="M5.5 13.5h5"/>"##
            }
            Icon::Film => {
                r##"<rect x="2" y="2.5" width="12" height="11" rx="1"/><path d="M5 2.5v11"/><path d="M11 2.5v11"/><path d="M2 8h3"/><path d="M11 8h3"/>"##
            }
            Icon::Search => r##"<circle cx="7" cy="7" r="4.5"/><path d="m10.5 10.5 3 3"/>"##,
            Icon::Close => r##"<path d="m4 4 8 8"/><path d="m12 4-8 8"/>"##,
            Icon::Clock => r##"<circle cx="8" cy="8" r="6"/><path d="M8 4.5V8l2.5 1.5"/>"##,
            Icon::Palette => {
                r##"<path d="M8 1.5a6.5 6.5 0 0 0 0 13c1 0 1.5-.6 1.5-1.4 0-.8-.6-1.1-.6-1.8 0-.7.6-1.3 1.3-1.3h1.6a2.7 2.7 0 0 0 2.7-2.7C14.5 4.2 11.6 1.5 8 1.5z"/><circle cx="4.8" cy="7.2" r=".9" fill="#000" stroke="none"/><circle cx="7" cy="4.5" r=".9" fill="#000" stroke="none"/><circle cx="10.3" cy="5" r=".9" fill="#000" stroke="none"/>"##
            }
            Icon::Sliders => {
                r##"<path d="M2.5 4.5h11"/><path d="M2.5 11.5h11"/><circle cx="10" cy="4.5" r="1.6" fill="#000"/><circle cx="6" cy="11.5" r="1.6" fill="#000"/>"##
            }
            // An arrow cursor: the Select tool.
            Icon::Pointer => r##"<path d="M4.5 2.5v10.5l2.9-2.8 1.8 4.1 1.7-.8-1.8-4h4z"/>"##,
            // An edit point with arrows both ways: the Trim tool.
            Icon::Trim => {
                r##"<path d="M8 2.5v11"/><path d="M5 5.5 2.5 8 5 10.5"/><path d="M11 5.5 13.5 8 11 10.5"/><path d="M2.5 8h3.5"/><path d="M10 8h3.5"/>"##
            }
            // Two shots crossing: a frame with the dissolve's diagonal.
            Icon::Transition => {
                r##"<rect x="1.5" y="3" width="13" height="10" rx="1"/><path d="M2.5 12 13.5 4"/>"##
            }
            // The lines a dip has on its chip on the timeline: down and up, up and down.
            Icon::DipToBlack => {
                r##"<rect x="1.5" y="3" width="13" height="10" rx="1"/><path d="M2.5 4 8 12l5.5-8"/>"##
            }
            Icon::DipToWhite => {
                r##"<rect x="1.5" y="3" width="13" height="10" rx="1"/><path d="M2.5 12 8 4l5.5 8"/>"##
            }
            Icon::SolidColor => {
                r##"<rect x="2" y="3.5" width="12" height="9" rx="1" fill="#000"/>"##
            }
            Icon::TitleT => r##"<path d="M3.5 3.5h9"/><path d="M8 3.5v9"/><path d="M6 12.5h4"/>"##,
            Icon::Plus => r##"<path d="M8 3v10"/><path d="M3 8h10"/>"##,
            Icon::More => {
                r##"<circle cx="3.5" cy="8" r="1.1" fill="#000" stroke="none"/><circle cx="8" cy="8" r="1.1" fill="#000" stroke="none"/><circle cx="12.5" cy="8" r="1.1" fill="#000" stroke="none"/>"##
            }
            Icon::FolderOpen => {
                r##"<path d="M1.5 12.5v-8h4.5L7.5 6h5v1.5"/><path d="M1.5 12.5 3.5 7.5h11l-2 5z"/>"##
            }
            Icon::Music => {
                r##"<path d="M6 12V4l7-1.5v8"/><circle cx="4.25" cy="12" r="1.75"/><circle cx="11.25" cy="10.5" r="1.75"/>"##
            }
            Icon::Warning => {
                r##"<path d="M8 2.2 14.5 13.5h-13z"/><path d="M8 6.5v3.2"/><circle cx="8" cy="11.6" r=".7" fill="#000" stroke="none"/>"##
            }
        }
    }

    pub const ALL: [Icon; 52] = [
        Icon::Play,
        Icon::Pause,
        Icon::GoStart,
        Icon::GoEnd,
        Icon::StepBack,
        Icon::StepForward,
        Icon::MarkIn,
        Icon::MarkOut,
        Icon::Append,
        Icon::Split,
        Icon::Undo,
        Icon::Redo,
        Icon::Trash,
        Icon::Ripple,
        Icon::Magnet,
        Icon::Link,
        Icon::ZoomIn,
        Icon::ZoomOut,
        Icon::Fit,
        Icon::Lock,
        Icon::Eye,
        Icon::EyeOff,
        Icon::Speaker,
        Icon::SpeakerOff,
        Icon::Headphones,
        Icon::Folder,
        Icon::FolderPlus,
        Icon::Compare,
        Icon::Reset,
        Icon::Export,
        Icon::Check,
        Icon::Plug,
        Icon::Battery,
        Icon::Monitor,
        Icon::Film,
        Icon::Search,
        Icon::Close,
        Icon::Clock,
        Icon::Palette,
        Icon::Sliders,
        Icon::Pointer,
        Icon::Trim,
        Icon::Transition,
        Icon::DipToBlack,
        Icon::DipToWhite,
        Icon::TitleT,
        Icon::SolidColor,
        Icon::Plus,
        Icon::More,
        Icon::FolderOpen,
        Icon::Warning,
        Icon::Music,
    ];

    fn svg(self) -> String {
        format!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 16 16\" fill=\"none\" \
             stroke=\"#000\" stroke-width=\"1.35\" stroke-linecap=\"round\" \
             stroke-linejoin=\"round\">{}</svg>",
            self.body()
        )
    }
}

/// Serves the icons to GPUI.
pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> gpui::Result<Option<Cow<'static, [u8]>>> {
        Ok(Icon::ALL
            .iter()
            .find(|i| i.asset() == path)
            .map(|i| Cow::Owned(i.svg().into_bytes())))
    }

    fn list(&self, path: &str) -> gpui::Result<Vec<SharedString>> {
        Ok(Icon::ALL
            .iter()
            .map(|i| i.path())
            .filter(|p| p.starts_with(path))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_icon_is_listed_once_and_parses() {
        let mut names: Vec<&str> = Icon::ALL.iter().map(|i| i.asset()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), Icon::ALL.len());
        assert!(
            names
                .iter()
                .all(|n| n.starts_with("icons/") && n.ends_with(".svg"))
        );
        for icon in Icon::ALL {
            let bytes = Assets.load(&icon.path()).unwrap().unwrap();
            let text = std::str::from_utf8(&bytes).unwrap();
            assert!(
                text.starts_with("<svg") && text.ends_with("</svg>"),
                "{icon:?}"
            );
            // Balanced quotes: a typo in a body would break the whole document.
            assert_eq!(text.matches('"').count() % 2, 0, "{icon:?}");
        }
        assert!(Assets.load("icons/nope.svg").unwrap().is_none());
    }
}
