//! Playback of whole frame plans: layers, transitions, titles and colors, looks that change
//! without decoding, and sinks whose target or device changes.

use std::path::PathBuf;

use fc_core::TrackId;
use fc_render::composite::{CompositeParams, source_params};
use fc_render::cpu::{self, SideSample};
use fc_render::{PlaneSetup, UvTransform};
use fc_timeline::{
    Alignment, ClipLayer, ClipSource, Generator, LayerContent, Opacity, Placement, TrackFlags,
    TransitionKind, TransitionSpec,
};
use fc_titles::{Template, TitleSpec};

use super::paced::paced;
use super::*;

// ----------------------------------------------------------------------------------------
// Timelines
// ----------------------------------------------------------------------------------------

/// A project with one sequence at [`RATE`]; every time is in its frames.
pub(super) struct Tl {
    p: Project,
    v: Vec<TrackId>,
    names: Vec<(MediaId, &'static str)>,
}

impl Tl {
    pub fn new(tracks: usize) -> Tl {
        let mut p = Project::new();
        assert_eq!(p.add_sequence("t", RATE), 0);
        let add = Edit::AddTrack {
            kind: TrackKind::Video,
            index: None,
        };
        let v = (0..tracks)
            .map(|_| p.apply(0, add.clone()).unwrap().track.unwrap())
            .collect();
        let names = Vec::new();
        Tl { p, v, names }
    }

    pub fn edit(&mut self, edit: Edit) -> fc_timeline::Created {
        self.p
            .apply(0, edit.clone())
            .unwrap_or_else(|e| panic!("{edit:?}: {e}"))
    }

    fn media(&mut self, name: &'static str) -> MediaId {
        if let Some(&(m, _)) = self.names.iter().find(|(_, n)| *n == name) {
            return m;
        }
        let m = self.p.add_media(name);
        self.p.media_mut(m).unwrap().duration = Some(Time::from_secs_int(1000));
        self.names.push((m, name));
        m
    }

    /// `frames` frames of `name` from its frame `from`, at frame `at` of track `t`.
    pub fn place(
        &mut self,
        t: usize,
        name: &'static str,
        from: i64,
        at: i64,
        frames: i64,
    ) -> ClipId {
        let media = self.media(name);
        let clip = NewClip::new(media, RATE.time_of_frame(from), RATE.time_of_frame(frames));
        self.edit(Edit::Overwrite {
            tracks: vec![self.v[t]],
            at: RATE.time_of_frame(at),
            clip,
        })
        .clips[0]
    }

    pub fn generator(&mut self, t: usize, generator: Generator, at: i64, frames: i64) -> ClipId {
        self.edit(Edit::PlaceGenerator {
            tracks: vec![self.v[t]],
            placement: Placement::Overwrite(RATE.time_of_frame(at)),
            generator,
            duration: RATE.time_of_frame(frames),
        })
        .clips[0]
    }

    /// From `clip` to the one after it, around the cut.
    fn transition(&mut self, clip: ClipId, kind: TransitionKind, frames: i64) {
        let spec =
            TransitionSpec::new(kind, RATE.time_of_frame(frames)).with_alignment(Alignment::Center);
        self.edit(Edit::AddTransition {
            clip,
            transition: spec,
            with_linked: false,
        });
    }

    fn grade(&mut self, clip: ClipId, exposure: f64) {
        self.edit(Edit::SetOperations {
            clip,
            operations: vec![grade(exposure)],
        });
    }

    /// The first clip of the lowest track.
    pub fn first_clip(&self) -> ClipId {
        let seq = self.p.sequence(0).unwrap();
        let v1 = seq.tracks_of(TrackKind::Video).next().unwrap();
        v1.clips()[0].id
    }

    fn seq(&self) -> Arc<Sequence> {
        Arc::new(self.p.sequence(0).unwrap().clone())
    }

    fn names(&self) -> Arc<dyn SourceResolver> {
        Arc::new(Names(self.names.clone()))
    }

    pub fn set(&self, r: &Rig) {
        self.set_in(&r.engine);
    }

    pub fn set_in(&self, engine: &Engine) {
        engine.set_timeline(self.seq(), self.names());
    }

    /// The layers frame `n` has to be drawn with, from the timeline's own composite query.
    pub fn expected(&self, n: i64) -> Vec<Drawn> {
        let seq = self.p.sequence(0).unwrap();
        let side = |c: &ClipLayer<'_>, weight: f32| {
            let fill = match c.source {
                ClipSource::Media(m) => {
                    let (_, name) = self.names.iter().find(|(id, _)| *id == m).unwrap();
                    let path = Path::new(name);
                    let clip = seq.clip(c.clip).unwrap();
                    let graded = GradeParams::from_operations(&clip.operations);
                    let frame = file_rate(path).frame_at(c.source_time, Rounding::Down);
                    let exposure = graded.map_or(0.0, |g| g.exposure);
                    Fill::File(source_id(path), frame, exposure, false)
                }
                ClipSource::Generator(g) => match g.solid_rgb() {
                    Some(rgb) => Fill::Solid(rgb.map(|v| v as f32)),
                    // Its size and fades are checked apart.
                    None => Fill::Title(0, 0),
                },
            };
            let share = c.opacity * weight;
            if share > 0.0 {
                (fill, share)
            } else {
                (Fill::Nothing, 0.0)
            }
        };
        seq.composite_at_frame(n)
            .layers
            .iter()
            .map(|l| match &l.content {
                LayerContent::Clip(c) => Drawn {
                    sides: vec![side(c, 1.0)],
                    dip: 0.0,
                },
                LayerContent::Transition(t) => {
                    let (a, b) = t.weights();
                    let dip = t.kind.dip_color().map_or(0.0, |_| 1.0 - a - b);
                    Drawn {
                        sides: vec![side(&t.outgoing, a), side(&t.incoming, b)],
                        dip: dip.clamp(0.0, 1.0),
                    }
                }
            })
            .filter(|d| d.dip > 0.0 || d.sides.iter().any(|(_, share)| *share > 0.0))
            .collect()
    }
}

pub(super) fn title(text: &str) -> Generator {
    let mut spec = TitleSpec::new(Template::LowerThird, [text, "Guide"]);
    spec.fade_in = Time::ZERO;
    spec.fade_out = Time::ZERO;
    Generator::title(fc_titles::FORMAT_VERSION, spec.to_value())
}

/// Titles compare by being there, whatever their size.
pub(super) fn unsized_titles(layers: &[Drawn]) -> Vec<Drawn> {
    let mut layers = layers.to_vec();
    for (fill, _) in layers.iter_mut().flat_map(|l| &mut l.sides) {
        if let Fill::Title(..) = fill {
            *fill = Fill::Title(0, 0);
        }
    }
    layers
}

/// What is on screen at each frame reported: the engine reports a frame right after drawing
/// it, or after finding it on screen already.
type Watched = Arc<Mutex<Vec<(i64, Vec<Drawn>)>>>;

fn watch(r: &Rig) -> Watched {
    let watched = Watched::default();
    let (w, screen) = (watched.clone(), r.screen.clone());
    r.engine.on_position(move |t, _| {
        if let Some((_, layers)) = screen.drawn.lock().unwrap().last() {
            let frame = RATE.frame_at(t, Rounding::Down);
            w.lock().unwrap().push((frame, layers.clone()));
        }
    });
    watched
}

/// The exposures of the topmost file in each picture drawn so far.
fn exposures(r: &Rig) -> Vec<f64> {
    let drawn = r.screen.drawn.lock().unwrap();
    drawn.iter().filter_map(|(_, l)| exposure(l)).collect()
}

fn exposure(layers: &[Drawn]) -> Option<f64> {
    let sides = layers.iter().flat_map(|l| &l.sides);
    sides
        .filter_map(|(fill, _)| match fill {
            Fill::File(_, _, exposure, _) => Some(*exposure),
            _ => None,
        })
        .next()
}

pub(super) fn last_drawn(r: &Rig) -> DrawnFrame {
    r.screen.drawn.lock().unwrap().last().cloned().unwrap()
}

fn draws(r: &Rig) -> usize {
    r.screen.drawn.lock().unwrap().len()
}

pub(super) fn exposed(exposure: f64) -> GradeParams {
    GradeParams {
        exposure,
        ..GradeParams::default()
    }
}

/// Lets anything still going on show itself.
fn settle_down() {
    std::thread::sleep(Duration::from_millis(60));
}

// ----------------------------------------------------------------------------------------
// Pictures
// ----------------------------------------------------------------------------------------

/// Cuts, a dissolve on handles, one within a file, a dip, a title over a cut, a fading solid,
/// a translucent file, a gap and a hidden track.
pub(super) fn everything() -> Tl {
    let mut tl = Tl::new(3);
    let a = tl.place(0, "a.mov", 100, 0, 20);
    let b = tl.place(0, "b.mov", 300, 20, 20);
    tl.transition(a, TransitionKind::CrossDissolve, 8);
    let c = tl.place(0, "a.mov", 500, 40, 20);
    tl.transition(b, TransitionKind::DipToBlack, 8);
    // The same file again, from elsewhere.
    tl.place(0, "a.mov", 900, 60, 20);
    tl.transition(c, TransitionKind::CrossDissolve, 10);
    // A gap at 80, then another clip.
    tl.place(0, "c.mov", 0, 90, 20);
    tl.generator(1, title("Amina"), 10, 20);
    let solid = tl.generator(1, Generator::solid_color([0.2, 0.4, 0.6]), 35, 10);
    let fade = RATE.time_of_frame(4);
    tl.edit(Edit::SetOpacity {
        clip: solid,
        opacity: Opacity::new(0.5).with_fades(fade, fade),
    });
    let over = tl.place(1, "d.mov", 50, 85, 10);
    tl.edit(Edit::SetOpacity {
        clip: over,
        opacity: Opacity::new(0.25),
    });
    tl.place(2, "e.mov", 0, 0, 110);
    let hidden = tl.v[2];
    tl.edit(Edit::SetTrackFlags {
        track: hidden,
        flags: TrackFlags {
            muted: true,
            ..TrackFlags::default()
        },
    });
    tl
}

#[test]
fn stills_show_every_layer_of_the_frame() {
    let tl = everything();
    let r = rig();
    let watched = watch(&r);
    tl.set(&r);
    for n in 0..110 {
        r.engine.seek(RATE.time_of_frame(n));
        let id = r.engine.last_interaction().unwrap().id;
        assert_eq!(shown_request(&r.engine, id).fate, Fate::Shown);
        wait_until("the report", || {
            watched.lock().unwrap().last().is_some_and(|(f, _)| *f == n)
        });
        let drawn = watched.lock().unwrap().last().unwrap().1.clone();
        assert_eq!(unsized_titles(&drawn), tl.expected(n), "frame {n}");
    }
    let titles = r.screen.drawn.lock().unwrap();
    let sizes = titles.iter().flat_map(|(_, l)| l).flat_map(|l| &l.sides);
    assert!(
        sizes
            .clone()
            .any(|(f, _)| matches!(f, Fill::Title(w, _) if *w > 0)),
        "a title with a picture"
    );
}

#[test]
fn playback_shows_every_layer_of_every_frame() {
    let tl = everything();
    let r = paced(Screen::default());
    tl.set(&r);
    shown_first(&r);
    let watched = watch(&r);
    let frames = r.engine.shared.lock().end;
    r.play_through(frames);
    let watched = watched.lock().unwrap();
    for (n, drawn) in watched.iter() {
        assert_eq!(unsized_titles(drawn), tl.expected(*n), "frame {n}");
    }
    let s = r.engine.trace_summary();
    assert_eq!((i64::from(s.frames), s.dropped), (frames - 1, 0), "{s:?}");
    assert_eq!(s.max_layers, 2, "{s:?}");
    // The file dissolving into itself needs a decoder on each side.
    assert_eq!(s.max_runs, 2, "{s:?}");
}

#[test]
fn a_dissolve_within_one_file_uses_two_decoders_without_seeking_back() {
    let mut tl = Tl::new(1);
    let a = tl.place(0, "a.mov", 0, 0, 60);
    tl.place(0, "a.mov", 5000, 60, 60);
    tl.transition(a, TransitionKind::CrossDissolve, 30);
    let r = rig();
    let watched = watch(&r);
    tl.set(&r);
    r.engine.play();
    wait_for_state(&r.engine, PlaybackState::Paused);
    // One seek for the first frame, one to prepare the incoming side.
    assert!(r.counts.seeks.load(Ordering::SeqCst) <= 2);
    assert_eq!(r.counts.opens.load(Ordering::SeqCst), 2);
    for (n, drawn) in watched.lock().unwrap().iter() {
        assert_eq!(*drawn, tl.expected(*n), "frame {n}");
    }
}

/// A sink that composites the pixel in the middle on the CPU, as the shader does.
struct Pixel {
    size: (u32, u32),
    pixels: Mutex<Vec<[f32; 3]>>,
    changed: Condvar,
}

/// Flat pictures: the codes of source `id`.
fn codes(id: u32) -> [f32; 3] {
    match id {
        1 => [0.25, 0.45, 0.55],
        _ => [0.7, 0.55, 0.4],
    }
}

impl VideoSink for Pixel {
    fn target(&self, output: OutputEncoding) -> Target {
        Target {
            width: self.size.0,
            height: self.size.1,
            finish: Finish {
                output,
                dither_bits: None,
            },
            matte: [0.0; 3],
            device: 1,
            surface: 1,
        }
    }

    fn show_plan(&self, plan: &FramePlan<'_>) -> Result<SinkPresent, SinkError> {
        let finish = plan.target.finish;
        let mut groups = Vec::new();
        plan.groups_into(&mut groups);
        let pixel = (self.size.0 / 2, self.size.1 / 2);
        let mut color = [0.0, 0.0, 0.0, 1.0];
        // Groups come bottom first, layers top first.
        for (group, layer) in groups.iter().zip(plan.slot.layers.iter().rev()) {
            let params = CompositeParams::group(group, plan.target.matte, finish).unwrap();
            let draw = |i: usize, side: Option<&Side>| {
                let file = side.and_then(|s| Some((s, plan.picture(s)?)));
                let Some((side, picture)) = file.filter(|_| params.reads(i)) else {
                    return cpu::side(&params, i, pixel, SideSample::Params);
                };
                let Input::File { look, .. } = side.input else {
                    unreachable!("only files have pictures")
                };
                let look = plan.appearance(look).unwrap();
                let layout = PixelLayout {
                    format: "yuv420p".into(),
                    ..picture.frame.frame().layout.clone()
                };
                let setup = PlaneSetup::for_layout(&layout).unwrap();
                let uv = UvTransform::new(0, (1.0, 1.0));
                let source = source_params(&setup, &look.color, &look.grade, uv, (1, 1)).unwrap();
                let codes = codes(picture.frame.frame().width);
                let sample = SideSample::File {
                    source: &source,
                    lut: None,
                    codes: &|_: [f32; 2], _: [f32; 2]| codes,
                };
                cpu::side(&params, i, pixel, sample)
            };
            let l = cpu::group(&params, draw(0, Some(&layer.a)), draw(1, layer.b.as_ref()));
            color = cpu::over(l, color);
        }
        let last = CompositeParams::finish_only(finish).unwrap();
        let rgb = cpu::finish(&last, [color[0], color[1], color[2]]);
        self.pixels.lock().unwrap().push(rgb);
        self.changed.notify_all();
        Ok(SinkPresent::default())
    }

    fn show_gap(&self) -> Result<SinkPresent, SinkError> {
        Ok(SinkPresent::default())
    }
}

#[test]
fn composited_pixels_mix_as_the_timeline_says() {
    // a dissolves into b over frames 10..20; below 40..60 b shows through a white solid at a
    // quarter.
    let mut tl = Tl::new(2);
    let a = tl.place(0, "a.mov", 100, 0, 15);
    tl.place(0, "b.mov", 100, 15, 45);
    tl.transition(a, TransitionKind::CrossDissolve, 10);
    let solid = tl.generator(1, Generator::solid_color([1.0, 1.0, 1.0]), 40, 20);
    tl.edit(Edit::SetOpacity {
        clip: solid,
        opacity: Opacity::new(0.25),
    });
    let sink = Arc::new(Pixel {
        size: (64, 1),
        pixels: Mutex::default(),
        changed: Condvar::new(),
    });
    let mut providers = ProviderRegistry::new();
    providers.register(Arc::new(Files {
        counts: Arc::default(),
        frames: 1000,
    }));
    let config = EngineConfig {
        audio: false,
        output: OutputEncoding::Rec709,
        ..EngineConfig::default()
    };
    let engine = Engine::new(sink.clone(), providers, profile(), config);
    engine.set_timeline(tl.seq(), tl.names());
    let pixel = |n: i64| {
        engine.seek(RATE.time_of_frame(n));
        let id = engine.last_interaction().unwrap().id;
        assert_eq!(shown_request(&engine, id).fate, Fate::Shown);
        *sink.pixels.lock().unwrap().last().unwrap()
    };
    let (a, b) = (pixel(0), pixel(30));
    assert!(
        a.iter().zip(b).any(|(a, b)| (a - b).abs() > 0.2),
        "{a:?} {b:?}"
    );
    let near = |got: [f32; 3], want: [f32; 3], what: &str| {
        for (g, w) in got.iter().zip(want) {
            assert!((g - w).abs() < 1e-3, "{what}: {got:?}, not {want:?}");
        }
    };
    for n in 10..20 {
        let w = (n - 10) as f32 / 10.0;
        let want = [0, 1, 2].map(|i| a[i] * (1.0 - w) + b[i] * w);
        near(pixel(n), want, &format!("frame {n}"));
    }
    near(pixel(50), b.map(|v| 0.25 + 0.75 * v), "through the solid");
}

#[test]
fn deleting_the_last_clip_shows_nothing() {
    let mut tl = Tl::new(1);
    let clip = tl.place(0, "a.mov", 0, 0, 60);
    let r = rig();
    tl.set(&r);
    r.screen.wait(|s| s.last() == Some(&Some((1, 0))));
    tl.edit(Edit::Delete {
        clips: vec![clip],
        with_linked: false,
    });
    tl.set(&r);
    r.screen.wait(|s| s.last() == Some(&None));
    wait_until("its frames let go", || {
        r.counts.live.load(Ordering::SeqCst) == 0
    });
    r.engine.play();
    wait_for_state(&r.engine, PlaybackState::Paused);
}

// ----------------------------------------------------------------------------------------
// Pictures held
// ----------------------------------------------------------------------------------------

#[test]
fn a_24_fps_file_is_drawn_once_per_picture() {
    let mut tl = Tl::new(1);
    tl.place(0, "a.film", 0, 0, 120);
    let r = paced(Screen::default());
    tl.set(&r);
    shown_first(&r);
    let watched = watch(&r);
    r.play_through(120);
    let s = r.engine.trace_summary();
    // Two seconds: 48 pictures on 120 frames, the first drawn before it plays.
    assert_eq!(draws(&r), 48, "{s:?}");
    assert_eq!(
        (s.frames, s.dropped, s.reused_frames),
        (119, 0, 72),
        "{s:?}"
    );
    for (n, layers) in watched.lock().unwrap().iter() {
        assert_eq!(*layers, tl.expected(*n), "frame {n}");
    }
    let events = r.engine.trace_events();
    assert!(events.iter().any(|e| e.reused && e.present_ms == 0.0));
    // Each picture is decoded once.
    assert!(r.counts.decoded.load(Ordering::SeqCst) <= 50);
}

#[test]
fn the_same_picture_graded_differently_is_drawn() {
    // The same frames of one file under two clips: held while nothing about them differs.
    let mut tl = Tl::new(1);
    tl.place(0, "a.mov", 100, 0, 1);
    let second = tl.place(0, "a.mov", 100, 1, 1);
    let r = rig();
    tl.set(&r);
    shown_first(&r);
    r.engine.seek(RATE.frame_duration());
    r.screen.wait(|s| s.len() == 2);
    // An edit that changes nothing seen draws nothing.
    let mut same = Tl::new(1);
    same.p = tl.p.clone();
    same.names.clone_from(&tl.names);
    same.place(0, "b.mov", 0, 10, 10);
    same.set(&r);
    settle_down();
    assert_eq!(draws(&r), 2, "the same picture is on screen");
    tl.grade(second, 1.0);
    tl.set(&r);
    r.screen.wait(|s| s.len() == 3);
    assert_eq!(exposures(&r), [0.0, 0.0, 1.0]);
}

// ----------------------------------------------------------------------------------------
// Grades
// ----------------------------------------------------------------------------------------

/// Playing with a full queue, everything decoded so far, and what comes on: a queue's worth and
/// the decoder's lookahead.
fn queued_frames(r: &Rig) -> usize {
    let st = r.engine.shared.lock();
    st.queue.len()
}

#[test]
fn a_grade_drag_reaches_queued_frames_without_decoding_again() {
    let mut tl = Tl::new(1);
    let clip = tl.place(0, "a.mov", 0, 0, 6000);
    let r = rig();
    tl.set(&r);
    r.engine.play();
    r.screen.wait(|s| s.len() >= 10);
    wait_until("a full queue", || queued_frames(&r) >= 15);
    let seeks = r.counts.seeks.load(Ordering::SeqCst);
    for i in 1..=200 {
        r.engine
            .preview_grades(&[(clip, exposed(f64::from(i) / 100.0))]);
        std::thread::sleep(Duration::from_millis(2));
    }
    let n = draws(&r);
    r.screen.wait(|s| s.len() >= n + 5);
    // Commit: one undo step, then the preview ends.
    tl.grade(clip, 2.0);
    tl.set(&r);
    r.engine.end_grade_preview();
    let n = draws(&r);
    r.screen.wait(|s| s.len() >= n + 20);
    // Undo.
    assert!(tl.p.undo());
    tl.set(&r);
    let n = draws(&r);
    r.screen.wait(|s| s.len() >= n + 20);
    r.engine.pause();

    let shown = exposures(&r);
    let first = shown.iter().position(|e| *e > 0.0).unwrap();
    let back = shown.iter().rposition(|e| *e > 0.0).unwrap();
    assert!(
        shown[first..=back].windows(2).all(|w| w[1] >= w[0]),
        "only ever the latest grade: {shown:?}"
    );
    let committed = shown.iter().filter(|e| **e == 2.0).count();
    assert!(committed >= 20, "{shown:?}");
    assert!(shown[back + 1..].iter().all(|e| *e == 0.0));
    assert!(shown.len() > back + 10, "undone: {shown:?}");

    assert_eq!(r.counts.seeks.load(Ordering::SeqCst), seeks, "no seek back");
    let events = r.engine.trace_events();
    assert_eq!(events.iter().filter(|e| e.starts_run).count(), 1);
    // Every frame decoded once: those shown or dropped, the queue and what the decoder holds.
    let last = events.last().unwrap().index as usize;
    let decoded = r.counts.decoded.load(Ordering::SeqCst);
    assert!(decoded <= last + 25, "{decoded} decoded to show {last}");
}

#[test]
fn a_paused_grade_drag_redraws_the_frame_and_decodes_nothing() {
    let mut tl = Tl::new(1);
    let clip = tl.place(0, "a.mov", 0, 0, 600);
    let r = rig();
    tl.set(&r);
    shown_first(&r);
    settle_down();
    let decoded = r.counts.decoded.load(Ordering::SeqCst);
    // A slow draw: moves that come meanwhile are drawn together.
    *r.screen.draw_time.lock().unwrap() = Duration::from_millis(20);
    for i in 1..=100 {
        r.engine
            .preview_grades(&[(clip, exposed(f64::from(i) / 100.0))]);
        std::thread::sleep(Duration::from_micros(500));
    }
    wait_until("the last move", || exposures(&r).last() == Some(&1.0));
    settle_down();
    let moves = draws(&r) - 1;
    assert!((2..=20).contains(&moves), "{moves} draws for 100 moves");
    // The same grade again wakes nothing.
    r.engine.preview_grades(&[(clip, exposed(1.0))]);
    settle_down();
    assert_eq!(draws(&r), moves + 1);
    // Cancelled: the timeline's grade again.
    r.engine.end_grade_preview();
    wait_until("the grade before", || exposures(&r).last() == Some(&0.0));
    // Dragged and committed: never back to the grade before in between.
    let before = draws(&r);
    r.engine.preview_grades(&[(clip, exposed(0.5))]);
    wait_until("the drag", || exposures(&r).last() == Some(&0.5));
    tl.grade(clip, 0.5);
    tl.set(&r);
    r.engine.end_grade_preview();
    settle_down();
    assert_eq!(exposures(&r)[before..], [0.5], "the same picture");
    assert_eq!(r.counts.decoded.load(Ordering::SeqCst), decoded);
}

#[test]
fn bypass_shows_every_clip_ungraded_until_switched_off() {
    let mut tl = Tl::new(1);
    let clip = tl.place(0, "a.mov", 0, 0, 600);
    tl.grade(clip, 1.0);
    let r = rig();
    tl.set(&r);
    shown_first(&r);
    let decoded = r.counts.decoded.load(Ordering::SeqCst);
    r.engine.set_grade_bypass(true);
    r.screen.wait(|s| s.len() == 2);
    // Neither a preview nor an edit shows a grade meanwhile.
    r.engine.preview_grades(&[(clip, exposed(2.0))]);
    r.engine.end_grade_preview();
    tl.grade(clip, 1.5);
    tl.set(&r);
    settle_down();
    assert_eq!(exposures(&r), [1.0, 0.0]);
    r.engine.set_grade_bypass(false);
    r.screen.wait(|s| s.len() == 3);
    assert_eq!(exposures(&r), [1.0, 0.0, 1.5]);
    assert_eq!(r.counts.decoded.load(Ordering::SeqCst), decoded);
}

/// A small `.cube` file.
pub(super) fn lut_file(name: &str) -> PathBuf {
    use std::fmt::Write;
    let size = 2;
    let mut text = format!("LUT_3D_SIZE {size}\n");
    let v = |i: i32| f64::from(i) / f64::from(size - 1);
    for b in 0..size {
        for g in 0..size {
            for r in 0..size {
                writeln!(text, "{} {} {}", v(r), v(g), v(b)).unwrap();
            }
        }
    }
    let dir = std::env::temp_dir().join(format!("fc-playback-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, text).unwrap();
    path
}

pub(super) fn has_lut(layers: &[Drawn]) -> Option<(f64, bool)> {
    layers
        .iter()
        .flat_map(|l| &l.sides)
        .find_map(|(f, _)| match f {
            Fill::File(_, _, exposure, lut) => Some((*exposure, *lut)),
            _ => None,
        })
}

#[test]
fn a_grade_whose_lut_is_loading_leaves_the_look_until_it_is_there() {
    let lut = lut_file("live.cube");
    let mut tl = Tl::new(1);
    let clip = tl.place(0, "a.mov", 0, 0, 6000);
    let r = paced(Screen::default());
    let shared = &r.engine.shared;
    tl.set(&r);
    shown_first(&r);
    let graded = GradeParams {
        lut: Some(lut.clone()),
        ..exposed(1.0)
    };
    // Paused, the frame is drawn again once the LUT is there.
    let loading = shared.luts.hold(&lut);
    r.engine.preview_grades(&[(clip, graded.clone())]);
    wait_until("the opener on the LUT", || shared.opener.loads_lut(&lut));
    drop(loading);
    r.screen.wait(|s| s.len() == 2);
    assert_eq!(has_lut(&last_drawn(&r).1), Some((1.0, true)));

    tl.edit(Edit::SetOperations {
        clip,
        operations: vec![graded.to_operation(1)],
    });
    tl.set(&r);
    r.engine.end_grade_preview();
    wait_until("the saved grade", || {
        let st = shared.lock();
        !st.still_pending && !st.drawing
    });

    // Playing, a committed one: frames go on with the look before, then the whole new one.
    let other = lut_file("commit.cube");
    r.engine.play();
    r.step(1..=5);
    let committed = GradeParams {
        lut: Some(other.clone()),
        ..exposed(2.0)
    };
    tl.edit(Edit::SetOperations {
        clip,
        operations: vec![committed.to_operation(1)],
    });
    let loading = shared.luts.hold(&other);
    tl.set(&r);
    // The clip's look in the timeline taken over last.
    let look = || {
        let st = shared.lock();
        let stage = st
            .stage
            .as_ref()
            .filter(|s| s.timeline == st.timeline_gen)?;
        let look = stage.looks.get(stage.program.look_of(clip)?)?;
        Some((look.grade.exposure_stops, look.grade.lut.is_some()))
    };
    wait_until("the edit taken over", || look().is_some());
    r.step(6..=10);
    drop(loading);
    wait_until("the committed look", || look() == Some((2.0, true)));
    r.step(11..=15);
    r.engine.pause();
    let looks: Vec<_> = {
        let drawn = r.screen.drawn.lock().unwrap();
        drawn.iter().filter_map(|(_, l)| has_lut(l)).collect()
    };
    let first = looks.iter().position(|l| *l == (2.0, true)).unwrap();
    assert_eq!(looks[0], (0.0, false));
    assert!(
        looks[1..first].iter().all(|l| *l == (1.0, true))
            && looks[first..].iter().all(|l| *l == (2.0, true)),
        "never a half-applied grade: {looks:?}"
    );
    assert!(first >= 11, "frames went on while it loaded: {looks:?}");
    let events = r.engine.trace_events();
    assert_eq!(events.iter().filter(|e| e.starts_run).count(), 1);
    let _ = std::fs::remove_file(lut);
    let _ = std::fs::remove_file(other);
}

#[test]
fn a_lut_that_comes_back_is_used_from_the_next_seek_or_edit() {
    let mut tl = Tl::new(1);
    let clip = tl.place(0, "a.mov", 0, 0, 6000);
    let r = rig();
    tl.set(&r);
    shown_first(&r);
    let shows = |look| {
        wait_until("the look", || has_lut(&last_drawn(&r).1) == Some(look));
    };
    for (name, exposure, by_seeking) in [("seek.cube", 1.0, true), ("edit.cube", 2.0, false)] {
        let lut = lut_file(name);
        let away = lut.with_extension("away");
        std::fs::rename(&lut, &away).unwrap();
        let graded = GradeParams {
            lut: Some(lut.clone()),
            ..exposed(exposure)
        };
        tl.edit(Edit::SetOperations {
            clip,
            operations: vec![graded.to_operation(1)],
        });
        tl.set(&r);
        shows((exposure, false));
        std::fs::rename(&away, &lut).unwrap();
        if by_seeking {
            r.engine.seek(RATE.time_of_frame(10));
        } else {
            tl.set(&r);
        }
        shows((exposure, true));
        let _ = std::fs::remove_file(lut);
    }
}

#[test]
fn a_lut_replaced_on_disk_shows_when_the_user_is_back() {
    let lut = lut_file("replaced.cube");
    let mut tl = Tl::new(1);
    let clip = tl.place(0, "a.mov", 0, 0, 6000);
    let graded = GradeParams {
        lut: Some(lut.clone()),
        ..exposed(1.0)
    };
    tl.edit(Edit::SetOperations {
        clip,
        operations: vec![graded.to_operation(1)],
    });
    let r = rig();
    tl.set(&r);
    shown_first(&r);
    let decoded = r.counts.decoded.load(Ordering::SeqCst);
    let shared = &r.engine.shared;
    let loaded = || {
        let st = shared.lock();
        let stage = st.stage.as_ref().unwrap();
        let look = stage.looks.get(stage.program.look_of(clip).unwrap());
        Arc::clone(&look.unwrap().grade.lut.as_ref().unwrap().lut)
    };
    // Most of the time nothing changed: nothing is read or drawn again.
    let first = loaded();
    r.engine.look_at_luts();
    wait_until("the look at the file", || !shared.opener.loads_lut(&lut));
    assert!(!shared.lock().redraw && Arc::ptr_eq(&loaded(), &first));

    let mut text = std::fs::read_to_string(&lut).unwrap();
    text.insert_str(0, "TITLE \"new\"\n");
    std::fs::write(&lut, text).unwrap();
    r.engine.look_at_luts();
    r.screen.wait(|s| s.len() == 2);
    assert_eq!(loaded().title(), Some("new"));
    assert_eq!(r.counts.decoded.load(Ordering::SeqCst), decoded);
    let _ = std::fs::remove_file(lut);
}

// ----------------------------------------------------------------------------------------
// Edits while playing
// ----------------------------------------------------------------------------------------

#[test]
fn splitting_ahead_of_the_playhead_keeps_the_queue() {
    let mut tl = Tl::new(1);
    let clip = tl.place(0, "a.mov", 0, 0, 6000);
    let r = rig();
    let watched = watch(&r);
    tl.set(&r);
    r.engine.play();
    r.screen.wait(|s| s.len() >= 20);
    wait_until("a full queue", || queued_frames(&r) >= 15);
    let seeks = r.counts.seeks.load(Ordering::SeqCst);
    let at = RATE.frame_at(r.engine.position(), Rounding::Down) + 8;
    let split = tl.edit(Edit::Split {
        clip,
        at: RATE.time_of_frame(at),
        with_linked: false,
    });
    tl.grade(split.clips[0], 1.0);
    tl.set(&r);
    let n = r.screen.shown().len();
    r.screen.wait(|s| s.len() >= n + 40);
    r.engine.pause();
    assert_eq!(r.counts.seeks.load(Ordering::SeqCst), seeks);
    let events = r.engine.trace_events();
    assert_eq!(events.iter().filter(|e| e.starts_run).count(), 1);
    for (n, layers) in watched.lock().unwrap().iter() {
        let want = if *n < at { 0.0 } else { 1.0 };
        assert_eq!(exposure(layers), Some(want), "frame {n}, split at {at}");
    }
}

#[test]
fn an_edit_that_moves_the_pictures_restarts_at_the_clock() {
    let mut tl = Tl::new(1);
    let clip = tl.place(0, "a.mov", 0, 0, 6000);
    let r = rig();
    let watched = watch(&r);
    tl.set(&r);
    r.engine.play();
    r.screen.wait(|s| s.len() >= 30);
    let at = RATE.frame_at(r.engine.position(), Rounding::Down);
    tl.edit(Edit::Slip {
        clip,
        delta: RATE.time_of_frame(10_000),
        with_linked: false,
    });
    tl.set(&r);
    r.screen.wait(|s| {
        s.last()
            .unwrap()
            .is_some_and(|(_, n)| n >= 10_000 + at + 20)
    });
    r.engine.pause();
    let events = r.engine.trace_events();
    let restarts: Vec<_> = events.iter().filter(|e| e.starts_run).collect();
    assert_eq!(restarts.len(), 2);
    assert!(
        (at..at + 6).contains(&restarts[1].index),
        "restarted at {} with the clock at {at}",
        restarts[1].index
    );
    // Nothing of the old pictures after the first of the new ones.
    let watched = watched.lock().unwrap();
    let frames: Vec<i64> = watched
        .iter()
        .filter_map(|(_, l)| match l[0].sides[0].0 {
            Fill::File(_, n, ..) => Some(n),
            _ => None,
        })
        .collect();
    assert!(frames.windows(2).all(|w| w[1] >= w[0]), "{frames:?}");
}

#[test]
fn pausing_before_a_seek_arrived_shows_its_frame() {
    let mut tl = Tl::new(1);
    tl.place(0, "a.mov", 0, 0, 6000);
    let r = rig_with(Duration::from_millis(10), EngineConfig::default());
    tl.set(&r);
    r.engine.play();
    r.screen.wait(|s| s.len() >= 10);
    r.engine.seek(RATE.time_of_frame(3000));
    r.engine.pause();
    assert_eq!(r.engine.position(), RATE.time_of_frame(3000));
    r.screen.wait(|s| s.last() == Some(&Some((1, 3000))));
    // The same for an edit not taken in yet.
    r.engine.play();
    r.screen.wait(|s| s.last().unwrap().unwrap().1 >= 3010);
    let mut other = Tl::new(1);
    other.place(0, "b.mov", 0, 0, 6000);
    other.set(&r);
    r.engine.pause();
    let at = RATE.frame_at(r.engine.position(), Rounding::Down);
    r.screen.wait(|s| s.last() == Some(&Some((2, at))));
}

#[test]
fn a_title_changed_while_playing_keeps_the_pictures() {
    let mut tl = Tl::new(2);
    tl.place(0, "a.mov", 0, 0, 6000);
    let r = rig();
    let watched = watch(&r);
    tl.set(&r);
    r.engine.play();
    r.screen.wait(|s| s.len() >= 20);
    let seeks = r.counts.seeks.load(Ordering::SeqCst);
    tl.generator(1, title("Amina"), 0, 6000);
    tl.set(&r);
    wait_until("the title", || {
        let drawn = last_drawn(&r).1;
        matches!(drawn[0].sides[0].0, Fill::Title(..))
    });
    let n = draws(&r);
    r.screen.wait(|s| s.len() >= n + 20);
    r.engine.pause();
    assert_eq!(r.counts.seeks.load(Ordering::SeqCst), seeks);
    // Once it is there it stays, and the video under it never stopped being right.
    let watched = watched.lock().unwrap();
    let first = watched.iter().position(|(_, l)| l.len() == 2).unwrap();
    for (n, layers) in &watched[first..] {
        assert_eq!(unsized_titles(layers), tl.expected(*n), "frame {n}");
    }
    let events = r.engine.trace_events();
    assert_eq!(events.iter().filter(|e| e.starts_run).count(), 1);
}

// ----------------------------------------------------------------------------------------
// The sink's target
// ----------------------------------------------------------------------------------------

#[test]
fn a_resized_viewer_gets_the_paused_frame_with_its_titles_at_the_new_size() {
    let mut tl = Tl::new(2);
    tl.place(0, "a.mov", 0, 0, 60);
    tl.generator(1, title("Amina"), 0, 60);
    let r = rig();
    tl.set(&r);
    shown_first(&r);
    let (size, layers) = last_drawn(&r);
    assert_eq!(size, (640, 360));
    let Fill::Title(small, _) = layers[0].sides[0].0 else {
        panic!("{layers:?}")
    };
    let decoded = r.counts.decoded.load(Ordering::SeqCst);
    r.screen.resize(1280, 720);
    r.screen.wait(|s| s.len() == 2);
    let (size, layers) = last_drawn(&r);
    assert_eq!(size, (1280, 720));
    let Fill::Title(large, _) = layers[0].sides[0].0 else {
        panic!("{layers:?}")
    };
    assert!(large > small * 3 / 2, "{small} then {large}");
    // Shown again after being covered: the same size, drawn all the same.
    r.screen.notify();
    r.screen.wait(|s| s.len() == 3);
    settle_down();
    assert_eq!(draws(&r), 3, "once for each change");
    assert_eq!(r.counts.decoded.load(Ordering::SeqCst), decoded);
}

#[test]
fn resizing_while_playing_goes_on_at_the_new_size() {
    let tl = everything();
    let r = rig();
    let watched = watch(&r);
    tl.set(&r);
    r.engine.play();
    for i in 1..20 {
        r.screen.resize(640 + 16 * i, 360 + 9 * i);
        std::thread::sleep(Duration::from_millis(20));
    }
    wait_for_state(&r.engine, PlaybackState::Paused);
    for (n, layers) in watched.lock().unwrap().iter() {
        // While its title is made again for the new size, the picture before stays up.
        let want = tl.expected(*n);
        if unsized_titles(layers) != want {
            let titled = |l: &[Drawn]| l.iter().any(|l| matches!(l.sides[0].0, Fill::Title(..)));
            assert!(titled(&want), "frame {n}: {layers:?}");
        }
    }
    assert_eq!(last_drawn(&r).0, (640 + 16 * 19, 360 + 9 * 19));
}

#[test]
fn what_changed_while_hidden_is_drawn_once_seen() {
    let mut tl = Tl::new(1);
    let clip = tl.place(0, "a.mov", 0, 0, 600);
    let r = rig();
    tl.set(&r);
    shown_first(&r);
    r.engine.set_video_visible(false);
    r.engine.preview_grades(&[(clip, exposed(1.0))]);
    r.screen.resize(320, 180);
    settle_down();
    assert_eq!(draws(&r), 1);
    r.engine.set_video_visible(true);
    r.screen.wait(|s| s.len() == 2);
    settle_down();
    assert_eq!(draws(&r), 2, "once, however much changed");
    let (size, layers) = last_drawn(&r);
    assert_eq!((size, exposure(&layers)), ((320, 180), Some(1.0)));
    // Nothing changed: nothing is drawn.
    r.engine.set_video_visible(false);
    r.engine.set_video_visible(true);
    settle_down();
    assert_eq!(draws(&r), 2);
}

#[test]
fn stepping_down_draws_titles_for_the_smaller_picture() {
    let mut tl = Tl::new(2);
    tl.place(0, "a.mov", 0, 0, 6000);
    tl.generator(1, title("Amina"), 0, 6000);
    let screen = Screen {
        scales: true,
        ..Screen::default()
    };
    let r = rig_on(screen, Duration::ZERO, EngineConfig::default());
    tl.set(&r);
    shown_first(&r);
    r.engine.play();
    // Too slow to draw for a while: frames are dropped again and again.
    *r.screen.draw_time.lock().unwrap() = Duration::from_millis(40);
    wait_long("a smaller picture", Duration::from_secs(20), || {
        last_drawn(&r).0 != (640, 360)
    });
    *r.screen.draw_time.lock().unwrap() = Duration::ZERO;
    let (size, layers) = last_drawn(&r);
    assert_eq!(size, PreviewQuality::Reduced.render_size((640, 360)));
    let Fill::Title(small, _) = layers[0].sides[0].0 else {
        panic!("{layers:?}")
    };
    r.engine.pause();
    wait_until("full size again", || last_drawn(&r).0 == (640, 360));
    let Fill::Title(full, _) = last_drawn(&r).1[0].sides[0].0 else {
        panic!("{:?}", last_drawn(&r))
    };
    assert!(full > small, "{full} after {small}");
    assert!(r.engine.trace_summary().reduced_frames > 0);
}

// ----------------------------------------------------------------------------------------
// Overload
// ----------------------------------------------------------------------------------------

#[test]
fn a_constrained_machine_queues_fewer_frames_and_shows_the_same() {
    let mut tl = Tl::new(2);
    tl.place(0, "a.mov", 0, 0, 6000);
    let over = tl.place(1, "b.mov", 0, 0, 6000);
    tl.edit(Edit::SetOpacity {
        clip: over,
        opacity: Opacity::new(0.5),
    });
    let r = rig();
    let watched = watch(&r);
    tl.set(&r);
    r.engine.play();
    r.screen.wait(|s| s.len() >= 20);
    let ahead = || r.engine.shared.lock().frames_ahead;
    let before = ahead();
    r.engine.set_profile(PowerProfile {
        constrained: true,
        ..profile()
    });
    wait_until("a shorter queue", || ahead() < before);
    let n = draws(&r);
    r.screen.wait(|s| s.len() >= n + 30);
    r.engine.pause();
    let s = r.engine.trace_summary();
    assert_eq!((s.errors, s.max_runs), (0, 2), "{s:?}");
    for (n, layers) in watched.lock().unwrap().iter() {
        assert_eq!(*layers, tl.expected(*n), "frame {n}");
    }
}

/// Four translucent files, one more every second: by the last, the decoders opened first hold
/// more surfaces than their share, and so do the frames waiting to be shown.
fn more_and_more() -> Tl {
    let mut tl = Tl::new(4);
    for (t, name) in ["a.mov", "b.mov", "c.mov", "d.mov"].iter().enumerate() {
        let from = 60 * t as i64;
        let clip = tl.place(t, name, 0, from, 300 - from);
        tl.edit(Edit::SetOpacity {
            clip,
            opacity: Opacity::new(0.5),
        });
    }
    tl
}

#[test]
fn every_layer_that_fits_is_shown_when_one_more_comes() {
    let tl = more_and_more();
    let r = paced(Screen::default());
    tl.set(&r);
    shown_first(&r);
    for n in [30, 90, 150, 210, 211, 20, 200] {
        r.engine.seek(RATE.time_of_frame(n));
        let i = shown_request(&r.engine, last_id(&r.engine));
        assert_eq!((i.fate, i.error), (Fate::Shown, None), "frame {n}");
        assert_eq!(last_drawn(&r).1, tl.expected(n), "frame {n}");
    }
    r.engine.seek(Time::ZERO);
    shown_request(&r.engine, last_id(&r.engine));
    let watched = watch(&r);
    r.play_through(300);
    let watched = watched.lock().unwrap();
    for (n, drawn) in watched.iter() {
        assert_eq!(*drawn, tl.expected(*n), "frame {n}");
    }
    let s = r.engine.trace_summary();
    assert_eq!((s.frames, s.dropped, s.errors), (299, 0, 0), "{s:?}");
    assert_eq!((s.max_runs, s.max_layers), (4, 4), "{s:?}");
}

#[test]
fn more_layers_than_there_are_decoders_for_is_reported() {
    let names = [
        "a.mov", "b.mov", "c.mov", "d.mov", "e.mov", "f.mov", "g.mov", "h.mov",
    ];
    let mut tl = Tl::new(names.len());
    for (t, name) in names.iter().enumerate() {
        let clip = tl.place(t, name, 0, 0, 60);
        tl.edit(Edit::SetOpacity {
            clip,
            opacity: Opacity::new(0.5),
        });
    }
    let r = rig();
    tl.set(&r);
    r.screen.wait(|s| !s.is_empty());
    r.engine.seek(RATE.time_of_frame(5));
    let id = r.engine.last_interaction().unwrap().id;
    let i = shown_request(&r.engine, id);
    let limit = fc_power::composition_limits(&profile(), fc_power::Pressure::None).max_sessions;
    assert!(usize::from(limit) < names.len());
    assert_eq!(i.fate, Fate::Failed);
    let error = i.error.expect("says so");
    assert!(error.contains("layers"), "{error}");
    // The layers there was room for are there, each with its own picture.
    let (_, layers) = last_drawn(&r);
    let files: HashSet<u32> = layers
        .iter()
        .filter_map(|l| match l.sides[0].0 {
            Fill::File(id, 5, ..) => Some(id),
            _ => None,
        })
        .collect();
    assert_eq!(files.len(), usize::from(limit), "{layers:?}");
}

// ----------------------------------------------------------------------------------------
// Devices
// ----------------------------------------------------------------------------------------

type Losses = Arc<Mutex<Vec<Option<String>>>>;

fn losses(r: &Rig) -> Losses {
    let losses = Losses::default();
    let l = losses.clone();
    r.engine
        .on_device_loss(move |e| l.lock().unwrap().push(e.map(str::to_string)));
    losses
}

#[test]
fn a_lost_device_stops_video_until_the_viewer_has_another() {
    let mut tl = Tl::new(1);
    tl.place(0, "a.mov", 0, 0, 6000);
    let r = rig();
    let losses = losses(&r);
    tl.set(&r);
    r.engine.play();
    r.screen.wait(|s| s.len() >= 10);
    r.screen.broken.store(true, Ordering::SeqCst);
    wait_until("the loss", || !losses.lock().unwrap().is_empty());
    assert_eq!(
        r.engine.device_loss().as_deref(),
        Some("the driver stopped")
    );
    // Nothing made for the old device stays, and nothing is decoded for nobody.
    wait_until("no decoders", || {
        r.counts.sessions.load(Ordering::SeqCst) == 0 && r.counts.live.load(Ordering::SeqCst) == 0
    });
    let (decoded, drawn) = (r.counts.decoded.load(Ordering::SeqCst), draws(&r));
    let at = r.engine.position();
    settle_down();
    assert_eq!(r.counts.decoded.load(Ordering::SeqCst), decoded);
    assert_eq!(draws(&r), drawn);
    assert_eq!(r.engine.state(), PlaybackState::Playing, "sound goes on");
    assert!(r.engine.position() > at);

    r.screen.replace_device();
    r.screen.wait(|s| s.len() >= drawn + 10);
    assert_eq!(r.engine.device_loss(), None);
    let told = losses.lock().unwrap().clone();
    assert_eq!(told, [Some("the driver stopped".to_string()), None]);
    let first = r.screen.shown()[drawn].unwrap().1;
    assert!(first > RATE.frame_at(at, Rounding::Down), "at the clock");

    // Paused: the frame on screen is decoded and drawn again on the next one.
    r.engine.pause();
    settle_down();
    let n = draws(&r);
    let still = r.screen.shown()[n - 1];
    r.screen.broken.store(true, Ordering::SeqCst);
    r.screen.notify();
    wait_until("the second loss", || losses.lock().unwrap().len() == 3);
    r.screen.replace_device();
    r.screen.wait(|s| s.len() == n + 1);
    assert_eq!(r.screen.shown()[n], still);
}

#[test]
fn a_device_the_viewer_replaced_itself_is_no_loss() {
    let mut tl = Tl::new(1);
    tl.place(0, "a.mov", 0, 0, 6000);
    let r = rig();
    let losses = losses(&r);
    tl.set(&r);
    r.engine.play();
    r.screen.wait(|s| s.len() >= 10);
    let opens = r.counts.opens.load(Ordering::SeqCst);
    r.screen.replace_device();
    let n = draws(&r);
    r.screen.wait(|s| s.len() >= n + 20);
    r.engine.pause();
    assert!(losses.lock().unwrap().is_empty());
    assert!(
        r.counts.opens.load(Ordering::SeqCst) > opens,
        "decoders for the new device"
    );
    // The new one may start with the frame that was on the old one.
    let shown = r.screen.shown();
    assert!(shown.windows(2).all(|w| w[1].unwrap().1 >= w[0].unwrap().1));
}

#[test]
fn another_sink_takes_over_where_the_old_one_was() {
    let mut tl = Tl::new(1);
    tl.place(0, "a.mov", 0, 0, 6000);
    let r = rig();
    let losses = losses(&r);
    tl.set(&r);
    r.engine.seek(RATE.time_of_frame(30));
    r.screen.wait(|s| s.last() == Some(&Some((1, 30))));
    r.screen.broken.store(true, Ordering::SeqCst);
    r.screen.notify();
    wait_until("the loss", || !losses.lock().unwrap().is_empty());
    let next = Arc::new(Screen {
        device: AtomicU64::new(7),
        ..Screen::default()
    });
    r.engine.set_sink(Arc::new(Sink(next.clone())));
    assert_eq!(next.wait(|s| !s.is_empty()), [Some((1, 30))]);
    assert_eq!(losses.lock().unwrap().last(), Some(&None));
    r.engine.play();
    next.wait(|s| s.len() >= 10);
    // The old one's changes no longer matter.
    let before = r.engine.shared.lock().target_gen;
    r.screen.notify();
    assert_eq!(r.engine.shared.lock().target_gen, before);
}
