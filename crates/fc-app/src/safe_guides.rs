//! Safe-area guides in the viewer: action safe, title safe, the middle of the picture and the
//! box of the selected title's text, to place it by. They show while such a title is under the
//! playhead of the paused timeline, unless the user turned them off, and only on screen: the
//! viewer's surface draws them over the picture it presents.
//!
//! The rectangles are the title layout's own, for the shape of the area titles are drawn in,
//! so they fit whatever the viewer's size, the files' shape and the display's scaling.

use fc_core::{ClipId, Rational, Time};
use fc_render::{GuideRect, GuideStyle, ViewerGuides};
use fc_timeline::{Generator, Sequence};
use fc_titles::{SafeArea, TitleSpec, layout, safe_rect};
use gpui::{Context, Window};

use crate::theme::Theme;
use crate::titles::{Title, read_title};
use crate::transport::Transport;
use crate::viewer::SurfaceLink;
use crate::workspace::{ViewerMode, Workspace};

/// The title that has guides, and what they look like in this window.
#[derive(Debug, Clone, PartialEq)]
pub struct TitleGuides {
    pub title: TitleSpec,
    /// The color of the box around its text.
    pub accent: [f32; 3],
    /// Physical pixels per logical pixel: how wide lines are.
    pub scale: f32,
}

impl TitleGuides {
    /// The guides on a picture of `width` x `height`.
    pub fn on(&self, width: u32, height: u32) -> ViewerGuides {
        let aspect = width.max(1) as f32 / height.max(1) as f32;
        // The layout counts in heights of the picture.
        let rect = |r: fc_titles::Rect, style| GuideRect {
            x0: r.x0 / aspect,
            y0: r.y0,
            x1: r.x1 / aspect,
            y1: r.y1,
            style,
        };
        let safe = |safe_area, style| {
            let spec = TitleSpec {
                safe_area,
                ..TitleSpec::default()
            };
            rect(safe_rect(&spec, aspect), style)
        };
        let text = layout(&self.title, width, height).text;
        let mut rects = vec![
            safe(SafeArea::ACTION_SAFE, GuideStyle::Outer),
            safe(SafeArea::TITLE_SAFE, GuideStyle::Inner),
        ];
        if !text.is_empty() {
            rects.push(rect(text, GuideStyle::Selected));
        }
        ViewerGuides {
            rects,
            center_cross: true,
            accent: self.accent,
            line: self.scale,
        }
    }
}

/// What the viewer shows and does, as far as guides go by it.
#[derive(Debug, Clone, Copy)]
struct Viewing {
    /// The user wants guides.
    wanted: bool,
    /// The viewer shows the timeline at its playhead: not a source clip, nor a trim's frames.
    at_playhead: bool,
    paused: bool,
}

/// The title that has guides: the first of the selected `clips` that is a title with
/// `playhead` inside it, if the picture there shows it (its track isn't hidden, nothing
/// covers it).
fn guided(seq: &Sequence, clips: &[ClipId], playhead: Time, viewing: Viewing) -> Option<ClipId> {
    if !(viewing.wanted && viewing.at_playhead && viewing.paused) {
        return None;
    }
    // Asked for on every drawn frame, however much is selected: from the few clips under the
    // playhead, not by looking up each selected one.
    let mut inside: Vec<(usize, ClipId)> = seq
        .tracks()
        .filter_map(|t| t.clip_at(playhead))
        .filter(|c| c.generator.as_ref().is_some_and(Generator::is_title))
        .filter_map(|c| Some((clips.iter().position(|id| *id == c.id)?, c.id)))
        .collect();
    inside.sort_unstable();
    inside.into_iter().map(|(_, id)| id).find(|id| {
        let picture = seq.composite_at(playhead);
        let mut drawn = picture.layers.iter().flat_map(|l| l.clips());
        drawn.any(|c| c.clip == *id)
    })
}

/// Plays into `surface`. The guides leave the picture first.
fn play(surface: &SurfaceLink, transport: &dyn Transport, rate: Rational) {
    surface.set_guides(None);
    transport.play(rate);
}

impl Workspace {
    /// Shows the guides the state now calls for, or none. Called once per drawn frame; the
    /// surface hears only of changes.
    pub(crate) fn sync_guides(&self, theme: &Theme) {
        let accent = theme.accent.to_rgb();
        let guides = self.guided_title().map(|title| TitleGuides {
            title,
            accent: [accent.r, accent.g, accent.b],
            scale: self.scale_factor,
        });
        self.surface.set_guides(guides);
    }

    /// The title that has guides now, as typed so far.
    fn guided_title(&self) -> Option<TitleSpec> {
        let viewing = Viewing {
            wanted: self.safe_guides,
            at_playhead: self.effective_viewer() == ViewerMode::Timeline
                && !self.tl.edit.view.is_away(),
            // Asked of the transport: the workspace's own rate follows the first frame shown.
            paused: self.timeline_transport.status().rate.is_zero(),
        };
        let clips = self.selection.clips();
        let clip = guided(self.sequence(), clips, self.playhead, viewing)?;
        match read_title(self.shown_generator(clip)?)? {
            Title::Editable(spec) => Some(*spec),
            Title::Newer | Title::Unreadable => None,
        }
    }

    /// Plays the program in the viewer.
    pub(crate) fn play(&self, transport: &dyn Transport, rate: Rational) {
        play(&self.surface, transport, rate);
    }

    pub fn toggle_safe_guides(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.safe_guides = !self.safe_guides;
        self.save_settings();
        let state = if self.safe_guides { "on" } else { "off" };
        self.show_message(format!("Safe-area guides {state}"), false, cx);
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use fc_core::{FrameRate, TrackId};
    use fc_playback::trace::SeekIntent;
    use fc_timeline::{Edit, Placement, Project, TrackFlags, TrackKind};
    use fc_titles::Template;

    use super::*;
    use crate::titles::title_generator;
    use crate::transport::{Listener, Program, TransportStatus, TransportSubscription};
    use crate::viewer::{PhysicalRect, VideoSurface};

    fn guides(title: TitleSpec) -> TitleGuides {
        TitleGuides {
            title,
            accent: [0.9, 0.6, 0.1],
            scale: 1.5,
        }
    }

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-5
    }

    /// The margins are shares of each side, whatever shape the picture has; the text box is
    /// the one the title is drawn in there.
    #[test]
    fn guides_are_the_title_layouts_own_rectangles() {
        let spec = TitleSpec::new(Template::LowerThird, ["Amina Haddad", "Mountain guide"]);
        for (w, h) in [(1280u32, 720u32), (1000, 1000), (405, 720), (1200, 500)] {
            let g = guides(spec.clone()).on(w, h);
            assert!(g.center_cross);
            assert_eq!((g.accent, g.line), ([0.9, 0.6, 0.1], 1.5));
            let styles: Vec<_> = g.rects.iter().map(|r| r.style).collect();
            assert_eq!(
                styles,
                [GuideStyle::Outer, GuideStyle::Inner, GuideStyle::Selected]
            );
            for (r, margin) in g.rects.iter().zip([0.035, 0.05]) {
                assert!(close(r.x0, margin) && close(r.y0, margin), "{w}x{h}: {r:?}");
                assert!(close(r.x1, 1.0 - margin) && close(r.y1, 1.0 - margin));
            }
            // In pixels: where the renderer draws the text.
            let text = layout(&spec, w, h).text.to_pixels(h);
            let r = g.rects[2];
            assert!((r.x0 * w as f32 - text.x0).abs() < 0.01 && r.y0 * h as f32 == text.y0);
            assert!((r.x1 * w as f32 - text.x1).abs() < 0.01 && r.y1 * h as f32 == text.y1);
            assert!(
                r.x0 >= 0.0499 && r.x1 <= 0.9501,
                "inside its margins: {r:?}"
            );
        }
        // A title that says nothing yet has margins and no box.
        assert_eq!(guides(TitleSpec::default()).on(1280, 720).rects.len(), 2);
        // Before the viewer has a size nothing goes wrong.
        guides(spec).on(0, 0);
    }

    const PAUSED: Viewing = Viewing {
        wanted: true,
        at_playhead: true,
        paused: true,
    };

    struct Film {
        project: Project,
        title: ClipId,
        color: ClipId,
        tracks: [TrackId; 3],
    }

    /// A color from 0 to 10 s on V1, a title from 2 to 4 s on V2, V3 empty.
    fn film() -> Film {
        let mut p = Project::new();
        p.add_sequence("t", FrameRate::FPS_24);
        let mut track = || {
            let kind = TrackKind::Video;
            let add = Edit::AddTrack { kind, index: None };
            p.apply(0, add).unwrap().track.unwrap()
        };
        let tracks = [track(), track(), track()];
        let mut film = Film {
            title: ClipId(0),
            color: ClipId(0),
            project: p,
            tracks,
        };
        film.color = film.place(0, 0, 10, Generator::solid_color([0.1, 0.2, 0.3]));
        let title = title_generator(&TitleSpec::new(Template::CenteredTitle, ["Morocco"]));
        film.title = film.place(1, 2, 2, title);
        film
    }

    impl Film {
        fn place(&mut self, track: usize, at: i64, seconds: i64, generator: Generator) -> ClipId {
            let edit = Edit::PlaceGenerator {
                tracks: vec![self.tracks[track]],
                placement: Placement::Overwrite(Time::from_secs_int(at)),
                generator,
                duration: Time::from_secs_int(seconds),
            };
            self.project.apply(0, edit).unwrap().clips[0]
        }

        fn title_at(&self, selected: &[ClipId], frame: i64) -> Option<ClipId> {
            let at = FrameRate::FPS_24.time_of_frame(frame);
            guided(self.project.sequence(0).unwrap(), selected, at, PAUSED)
        }
    }

    #[test]
    fn a_selected_title_has_guides_while_the_playhead_is_inside_it() {
        let mut film = film();
        let (title, color) = (film.title, film.color);
        let inside = |film: &Film, frame| film.title_at(&[title], frame) == Some(title);
        assert!(!inside(&film, 47) && inside(&film, 48));
        assert!(inside(&film, 95) && !inside(&film, 96));
        assert_eq!(film.title_at(&[], 60), None, "nothing selected");
        assert_eq!(film.title_at(&[color], 60), None, "no title");
        assert_eq!(film.title_at(&[color, title], 60), Some(title));

        // Something opaque over it, then its track hidden: the picture doesn't show it.
        let over = film.place(2, 3, 1, Generator::solid_color([0.0; 3]));
        assert!(inside(&film, 71) && !inside(&film, 72));
        let delete = Edit::Delete {
            clips: vec![over],
            with_linked: false,
        };
        film.project.apply(0, delete).unwrap();
        assert!(inside(&film, 72));
        let hide = Edit::SetTrackFlags {
            track: film.tracks[1],
            flags: TrackFlags {
                muted: true,
                ..TrackFlags::default()
            },
        };
        film.project.apply(0, hide).unwrap();
        assert!(!inside(&film, 72));
    }

    /// Of two titles in one picture the one selected first has the guides, whichever track it
    /// is on, and one that ended there has none.
    #[test]
    fn the_title_selected_first_has_the_guides() {
        let mut film = film();
        let spec = TitleSpec::new(Template::LowerThird, ["Amina Haddad"]);
        let above = film.place(2, 3, 3, title_generator(&spec));
        let title = film.title;
        assert_eq!(film.title_at(&[title, above], 72), Some(title));
        assert_eq!(film.title_at(&[above, title], 72), Some(above));
        assert_eq!(film.title_at(&[title, above], 96), Some(above));
        assert_eq!(film.title_at(&[above, title], 60), Some(title));
    }

    #[test]
    fn guides_show_only_paused_at_the_playhead_and_if_wanted() {
        let film = film();
        let shown = |viewing| {
            let at = Time::from_secs_int(3);
            guided(
                film.project.sequence(0).unwrap(),
                &[film.title],
                at,
                viewing,
            )
            .is_some()
        };
        assert!(shown(PAUSED));
        assert!(!shown(Viewing {
            paused: false,
            ..PAUSED
        }));
        assert!(!shown(Viewing {
            wanted: false,
            ..PAUSED
        }));
        assert!(!shown(Viewing {
            at_playhead: false,
            ..PAUSED
        }));
    }

    /// The order of what a surface and a transport are asked.
    type Asked = Rc<RefCell<Vec<String>>>;

    struct Surface(Asked);

    impl VideoSurface for Surface {
        fn set_bounds(&self, _: i32, _: i32, _: u32, _: u32) {}
        fn set_visible(&self, _: bool) {}
        fn set_guides(&self, guides: Option<ViewerGuides>) {
            let what = guides.map_or("no guides", |_| "guides");
            self.0.borrow_mut().push(what.into());
        }
    }

    struct Player(Asked);

    impl Transport for Player {
        fn play(&self, rate: Rational) {
            self.0.borrow_mut().push(format!("play {rate}"));
        }
        fn load(&self, _: Program) {}
        fn unload(&self) {}
        fn pause(&self) {}
        fn seek(&self, _: Time) {}
        fn scrub(&self, _: Time, _: SeekIntent) {}
        fn show_pair(&self, _: Time, _: Time) -> bool {
            false
        }
        fn frame_at(&self, time: Time) -> Time {
            time
        }
        fn status(&self) -> TransportStatus {
            TransportStatus {
                time: Time::ZERO,
                rate: Rational::ZERO,
            }
        }
        fn subscribe(&self, _: Listener) -> TransportSubscription {
            TransportSubscription::new(|| {})
        }
        fn supports_rate(&self, _: Rational) -> bool {
            true
        }
        fn activate(&self) {}
    }

    /// Not only once the first frame that plays was reported and the window drawn again.
    #[test]
    fn guides_leave_before_playback_starts() {
        let asked = Asked::default();
        let surface = SurfaceLink::new(Box::new(Surface(Rc::clone(&asked))));
        surface.set_bounds(PhysicalRect {
            x: 0,
            y: 0,
            width: 640,
            height: 360,
        });
        let title = TitleSpec::new(Template::CenteredTitle, ["Morocco"]);
        surface.set_guides(Some(guides(title)));
        let player = Player(Rc::clone(&asked));
        play(&surface, &player, Rational::ONE);
        play(&surface, &player, Rational::from_int(2));
        assert_eq!(asked.take(), ["guides", "no guides", "play 1", "play 2"]);
    }
}
