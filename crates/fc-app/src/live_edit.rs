//! An uncommitted change shown everywhere it will show once it is made: a level being dragged,
//! a title being typed. The model works out the resulting sequence
//! ([`crate::edit_preview`]); the viewer plays it in place of the project's, and the lanes and
//! the inspector read their clips from it. Nothing is recorded until the change ends as one
//! edit ([`Workspace::finish_live`]).
//!
//! Changes come as fast as the pointer moves; the sequence is worked out and handed to the
//! engine at most once per drawn frame, and while the timeline plays at most ten times a
//! second.

use std::time::{Duration, Instant};

use fc_core::ClipId;
use fc_timeline::{Clip, Created, Edit, Sequence, Track};
use gpui::Context;

use crate::edit_preview;
use crate::transport::Program;
use crate::workspace::Workspace;

/// While playing, the engine takes a new timeline at most this often. The redraws of the
/// moving playhead bring the last one, so nothing has to wake up for it.
const PLAYING_INTERVAL: Duration = Duration::from_millis(100);

/// The change shown now, if any.
#[derive(Debug, Default)]
pub struct LiveEdit {
    edit: Option<Edit>,
    /// The sequence with `edit` applied, worked out with the next frame.
    result: Option<Sequence>,
    /// The engine doesn't show `edit` (or its end) yet.
    pending: bool,
    /// The engine shows a preview, not the project.
    in_viewer: bool,
    sent: Option<Instant>,
    /// Bumped with every change of `result`, for the cached panels.
    rev: u64,
}

impl LiveEdit {
    /// What the cached panels show of it.
    pub fn key(&self) -> (bool, u64) {
        (self.result.is_some(), self.rev)
    }

    /// Whether a change is shown now.
    pub fn is_shown(&self) -> bool {
        self.edit.is_some()
    }

    /// The project's own timeline went to the engine: a change still shown follows again.
    pub fn reloaded(&mut self) {
        self.in_viewer = false;
        self.pending = self.edit.is_some();
    }

    /// Whether a preview may go to the engine now.
    fn due(&self, playing: bool, now: Instant) -> bool {
        self.pending
            && !(playing
                && self
                    .sent
                    .is_some_and(|t| now.saturating_duration_since(t) < PLAYING_INTERVAL))
    }
}

impl Workspace {
    /// Shows `edit` with the next frame, in place of the one shown before. `None`: the change
    /// is back where it started, so the project shows as it is.
    pub fn show_live(&mut self, edit: Option<Edit>, cx: &mut Context<Self>) {
        if self.live.edit == edit {
            return;
        }
        self.live.result =
            edit.as_ref().and_then(
                |e| match edit_preview::preview(&self.project, self.seq, e) {
                    Ok((seq, _)) => Some(seq),
                    // The controls stop at the model's limits; a refusal shows when it is applied.
                    Err(e) => {
                        log::warn!("no preview: {e}");
                        None
                    }
                },
            );
        self.live.edit = edit;
        self.live.pending = true;
        self.live.rev += 1;
        cx.notify();
    }

    /// Ends the change: makes `edit` one undo step, or with `None` puts everything back.
    pub fn finish_live(&mut self, edit: Option<Edit>, cx: &mut Context<Self>) -> Option<Created> {
        self.live.edit = None;
        self.live.result = None;
        self.live.pending = false;
        self.live.rev += 1;
        let created = edit.and_then(|e| self.apply_edit(e, cx));
        // Applying reloaded the timeline; dropping the change, or a refusal, did not.
        if self.live.in_viewer {
            self.reload_timeline_program();
        }
        cx.notify();
        created
    }

    /// Sends the change to the engine. Called once per drawn frame, like the scrub's seek.
    pub(crate) fn flush_live(&mut self) {
        let now = Instant::now();
        if !self.live.due(!self.timeline_rate.is_zero(), now) {
            return;
        }
        self.live.pending = false;
        let Some(seq) = &self.live.result else {
            if self.live.in_viewer {
                self.reload_timeline_program();
            }
            return;
        };
        self.timeline_transport.load(Program::Timeline(seq.clone()));
        self.live.in_viewer = true;
        self.live.sent = Some(now);
    }

    /// The timeline with the live change, while one is shown.
    pub(crate) fn live_sequence(&self) -> Option<&Sequence> {
        self.live.result.as_ref()
    }

    /// The clip and its track as the live change leaves them, while one is shown.
    pub(crate) fn live_clip(&self, id: ClipId) -> Option<(&Clip, &Track)> {
        let seq = self.live_sequence()?;
        Some((seq.clip(id)?, seq.track_of(id)?))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use fc_core::{FrameRate, MediaId, Time};
    use fc_media::ProviderRegistry;
    use fc_playback::plan::{FramePlan, Input, Target};
    use fc_playback::{
        AudioSource, EngineConfig, ResolvedSource, SinkError, SinkPresent, SourceResolver,
        VideoSink,
    };
    use fc_power::{MachineInfo, PowerObservation, PreviewCeiling, UserOverride, decide};
    use fc_render::{Finish, OutputEncoding};
    use fc_timeline::{Generator, Opacity, Placement, Project, TrackKind, TransitionSpec};
    use fc_titles::{Template, TitleSpec};

    use super::*;
    use crate::playback::PlaybackHub;
    use crate::titles::{placement, title_generator};
    use crate::transport::{Slot, Transport};

    /// What the viewer was last given to draw.
    #[derive(Debug, Clone, Default, PartialEq)]
    struct Drawn {
        /// How much of each clip of the bottom layer.
        shots: Vec<([f32; 3], f32)>,
        /// The title's opacity and its pixels.
        title: Option<(f32, Vec<u16>)>,
    }

    #[derive(Default)]
    struct Screen(Mutex<Drawn>);

    impl VideoSink for Screen {
        fn target(&self, output: OutputEncoding) -> Target {
            Target {
                width: 320,
                height: 180,
                finish: Finish {
                    output,
                    dither_bits: Some(8),
                },
                matte: [0.0; 3],
                device: 0,
                surface: 0,
            }
        }
        fn show_plan(&self, plan: &FramePlan<'_>) -> Result<SinkPresent, SinkError> {
            let mut drawn = Drawn::default();
            for layer in &plan.slot.layers {
                for (side, weight) in layer.sides().zip(layer.mix.weights()) {
                    match side.input {
                        Input::Solid(rgb) => drawn.shots.push((rgb, weight * side.opacity)),
                        Input::Title(id) => {
                            let title = plan.titles.get(id).expect("the title is ready");
                            drawn.title = Some((side.opacity, title.pixels.to_vec()));
                        }
                        _ => {}
                    }
                }
            }
            *self.0.lock().unwrap() = drawn;
            Ok(SinkPresent::default())
        }
        fn show_gap(&self) -> Result<SinkPresent, SinkError> {
            Ok(SinkPresent::default())
        }
    }

    #[derive(Debug)]
    struct NoFiles;
    impl SourceResolver for NoFiles {
        fn preview(&self, _: MediaId, _: PreviewCeiling) -> Option<ResolvedSource> {
            None
        }
        fn original(&self, _: MediaId) -> Option<ResolvedSource> {
            None
        }
        fn unsupported_color(&self, _: MediaId) -> Option<String> {
            None
        }
        fn audio(&self, media: MediaId, original: bool) -> Option<AudioSource> {
            AudioSource::from_pictures(self, media, original)
        }
    }

    /// A title being typed, its opacity being dragged and a transition about to be dropped are
    /// all in the paused picture, as they will be once they are made.
    #[test]
    fn the_viewer_draws_titles_opacity_and_transitions_of_a_live_change() {
        const RED: [f32; 3] = [1.0, 0.0, 0.0];
        const BLUE: [f32; 3] = [0.0, 0.0, 1.0];
        let rate = FrameRate::FPS_24;
        let (cut, second) = (rate.time_of_frame(24), rate.time_of_frame(24));
        let mut project = Project::new();
        let seq = project.add_sequence("t", rate);
        let add = Edit::AddTrack {
            kind: TrackKind::Video,
            index: None,
        };
        let v1 = project.apply(seq, add).unwrap().track.unwrap();
        let shots = [(Time::ZERO, [1.0, 0.0, 0.0]), (cut, [0.0, 0.0, 1.0])].map(|(at, rgb)| {
            let edit = Edit::PlaceGenerator {
                tracks: vec![v1],
                placement: Placement::Overwrite(at),
                generator: Generator::solid_color(rgb),
                duration: second,
            };
            project.apply(seq, edit).unwrap().clips[0]
        });
        let spec = |text: &str| {
            let mut spec = TitleSpec::new(Template::CenteredTitle, [text]);
            (spec.fade_in, spec.fade_out) = (Time::ZERO, Time::ZERO);
            title_generator(&spec)
        };
        let over = project.sequence(seq).unwrap();
        let edit = placement(over, Time::ZERO, spec("Fes"), cut + second);
        let title = project.apply(seq, edit).unwrap().clips[0];

        let screen = Arc::new(Screen::default());
        let hub = PlaybackHub::new(
            screen.clone(),
            ProviderRegistry::new(),
            decide(
                &PowerObservation::DESKTOP,
                UserOverride::Automatic,
                MachineInfo::detect(),
            ),
            Arc::new(NoFiles),
            EngineConfig {
                audio: false,
                ..EngineConfig::default()
            },
        );
        let viewer = hub.transport(Slot::Timeline);
        let shows = |what: &str, right: &dyn Fn(&Drawn) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let drawn = screen.0.lock().unwrap().clone();
                if right(&drawn) {
                    return drawn;
                }
                assert!(Instant::now() < deadline, "{what}: {:?}", drawn.shots);
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        viewer.load(Program::Timeline(project.sequence(seq).unwrap().clone()));
        viewer.activate();
        viewer.seek(cut);
        let before = shows("the project", &|d| d.shots == [(BLUE, 1.0)]);
        let (opacity, fes) = before.title.expect("the title is drawn");
        assert_eq!(opacity, 1.0);

        let live = |edit: Edit| {
            let (seq, _) = edit_preview::preview(&project, seq, &edit).unwrap();
            viewer.load(Program::Timeline(seq));
        };
        live(Edit::SetGenerator {
            clip: title,
            generator: spec("Fes, Morocco"),
        });
        shows("the text typed", &|d| {
            d.title.as_ref().is_some_and(|t| t.1 != fes)
        });
        live(Edit::SetOpacity {
            clip: title,
            opacity: Opacity::new(0.25),
        });
        shows("the opacity dragged", &|d| {
            d.title.as_ref().is_some_and(|t| *t == (0.25, fes.clone()))
        });
        live(Edit::AddTransition {
            clip: shots[0],
            transition: TransitionSpec::cross_dissolve(rate.time_of_frame(12)),
            with_linked: true,
        });
        let mixed = shows("the transition", &|d| d.shots.len() == 2);
        assert_eq!((mixed.shots[0].0, mixed.shots[1].0), (RED, BLUE));
        let sum = mixed.shots[0].1 + mixed.shots[1].1;
        assert!((sum - 1.0).abs() < 1e-6 && mixed.shots.iter().all(|s| s.1 > 0.0));

        // The change was dropped.
        viewer.load(Program::Timeline(project.sequence(seq).unwrap().clone()));
        assert_eq!(
            shows("the project again", &|d| d.shots.len() == 1).title,
            Some((1.0, fes.clone()))
        );
    }

    /// Paused, every frame may show the latest change; while playing, the engine gets at most
    /// ten a second and always the last one.
    #[test]
    fn a_playing_engine_is_not_flooded() {
        let start = Instant::now();
        let mut live = LiveEdit::default();
        assert!(!live.due(false, start), "nothing to show");
        live.pending = true;
        live.sent = Some(start);
        let soon = start + Duration::from_millis(16);
        assert!(live.due(false, soon));
        assert!(!live.due(true, soon));
        assert!(live.due(true, start + PLAYING_INTERVAL));
    }

    #[test]
    fn a_reload_shows_a_running_change_again() {
        let mut live = LiveEdit {
            in_viewer: true,
            ..LiveEdit::default()
        };
        live.reloaded();
        assert!(!live.pending && !live.in_viewer);
        live.edit = Some(Edit::Batch { edits: Vec::new() });
        live.reloaded();
        assert!(live.pending, "the change goes to the engine again");
    }
}
