//! Scripted timelines built from the test media manifest.
//!
//! Besides plain cuts, the scripts build what compositing needs (dissolves and dips between
//! different files and between two parts of one file, titles and a translucent layer over
//! video, 24 fps sources on a 60 fps timeline, transitions whose handles are exactly
//! available), and the bench records which frames need it.
//!
//! Most compositing scripts have a control: the same shots, in-points and audio with hard
//! cuts (see [`control_of`]), so the cost of compositing is the difference between the two.

use std::path::{Path, PathBuf};

use fc_core::{ClipId, FrameRate, MediaId, Rational, Rounding, Time, TrackId};
use fc_timeline::{
    Edit, EditError, Generator, NewClip, Opacity, Placement, Project, TrackKind, TransitionKind,
    TransitionSpec,
};
use serde_json::json;

/// Clip ids from `testdata/manifest.json` with their originals and lengths.
pub struct TestClip {
    pub id: &'static str,
    pub file: &'static str,
    /// Usable seconds (a little under the clip's length).
    pub seconds: f64,
    /// Video frames and average frame rate from the manifest: the media's length, which the
    /// timeline needs to refuse transitions that would play past the end of a file.
    pub frames: i64,
    pub average_rate: (i64, i64),
}

impl TestClip {
    /// Length from the first presentation time: frames over the average rate.
    pub fn duration(&self) -> Time {
        let (num, den) = self.average_rate;
        Time::from_seconds(Rational::new(self.frames * den, num))
    }
}

pub const CLIPS: &[TestClip] = &[
    TestClip {
        id: "C075",
        file: "iphone/A001_06150832_C075.mov",
        seconds: 6.5,
        frames: 166,
        average_rate: (24, 1),
    },
    TestClip {
        id: "C076",
        file: "iphone/A001_06150834_C076.mov",
        seconds: 25.0,
        frames: 612,
        average_rate: (24, 1),
    },
    TestClip {
        id: "C057",
        file: "iphone/A001_06101859_C057.mov",
        seconds: 10.0,
        frames: 616,
        average_rate: (246400, 4107),
    },
    TestClip {
        id: "C053",
        file: "iphone/A001_06101310_C053.mov",
        seconds: 2.8,
        frames: 179,
        average_rate: (35800, 597),
    },
    TestClip {
        id: "C705",
        file: "iphone/A001_08082106_C705.mov",
        seconds: 3.0,
        frames: 76,
        average_rate: (12160, 507),
    },
    TestClip {
        id: "C451",
        file: "iphone/A001_07292119_C451.mov",
        seconds: 3.6,
        frames: 448,
        average_rate: (107520, 4559),
    },
    TestClip {
        id: "C119",
        file: "iphone/A001_07201956_C119.mov",
        seconds: 5.0,
        frames: 124,
        average_rate: (24, 1),
    },
    TestClip {
        id: "C128",
        file: "iphone/A001_07230629_C128.mov",
        seconds: 4.6,
        frames: 114,
        average_rate: (24, 1),
    },
    TestClip {
        id: "C120",
        file: "iphone/A001_07201958_C120.mov",
        seconds: 3.4,
        frames: 86,
        average_rate: (24, 1),
    },
];

/// Every script name, for help and errors.
pub const NAMES: &str = "cuts, single:<clip>, dissolves, dissolve-cuts, same-file, same-file-cuts, \
dips, dips-cuts, titles, titles-cuts, opacity, opacity-cuts, mixed-rate, mixed-rate-cuts, \
handles, handles-cuts, film, film-cuts, scrub";

pub struct Script {
    pub project: Project,
    pub sequence: usize,
    /// Media ids and their original files, for the resolver.
    pub media: Vec<(MediaId, PathBuf)>,
    pub description: String,
}

/// The control run for `script`: the same shots with hard cuts, so the difference is what
/// compositing costs. `None` for scripts that are their own control.
pub fn control_of(script: &str) -> Option<String> {
    match script {
        "dissolves" => Some("dissolve-cuts".into()),
        "same-file" | "dips" | "titles" | "opacity" | "mixed-rate" | "handles" | "film" => {
            Some(format!("{script}-cuts"))
        }
        _ => None,
    }
}

/// Scripts whose frame checks must all pass for the run to pass, whatever the baseline: the
/// release gate's film.
pub fn strict_by_default(script: &str) -> bool {
    matches!(script, "film" | "film-cuts")
}

fn secs(v: f64) -> Time {
    Time::from_seconds(Rational::new((v * 1000.0).round() as i64, 1000))
}

/// Builds a timeline named `name`, `length` seconds long where the script allows, from the
/// test media under `media_root`:
/// - `single:<clip>`: one clip, its full usable length;
/// - `cuts`: 3-second segments cycling through every test clip;
/// - `dissolves`: 3-second shots C076 at 1 s, C076 at 13 s, C075 at 1 s and C057 at 2 s,
///   repeated: centered half-second dissolves at the first two joins of each cycle (the first
///   joins two parts of C076), a dip to black at the third, and a lower third across the
///   third join. `dissolve-cuts` is its control: hard cuts, the same title;
/// - `same-file`: shots from five parts of C076 joined by half-second dissolves;
/// - `dips`: dips to black and to white between different files;
/// - `titles`: lower thirds and centered titles over cuts, some across a cut;
/// - `opacity`: a half-opaque file layer with fades over cuts;
/// - `mixed-rate`: 24 fps sources only, joined by dissolves, for a 60 fps (or 59.94)
///   timeline: each source frame is held for two or three timeline frames;
/// - `handles`: dissolves whose handles are exactly available, on both edges; dissolves one
///   frame short on either edge are tried and must be refused (the joins stay cuts);
/// - `film`: the release gate's film: shots of varied length cycling every clip with linked
///   sound, a dissolve at every third join, a dip to black at every seventh and to white at
///   every eleventh, and a lower third every 45 seconds. Run it for 600 seconds;
/// - `scrub`: the `cuts` timeline, for seeking and dragging over (see [`crate::scrub`]).
///
/// A `-cuts` script is the control of the script without it (see [`control_of`]): the same
/// shots and audio with hard cuts and no overlays.
pub fn build(
    name: &str,
    rate: FrameRate,
    length: f64,
    media_root: &Path,
    with_audio: bool,
) -> Result<Script, String> {
    for c in CLIPS {
        let path = media_root.join(c.file);
        if !path.exists() {
            return Err(format!("missing test media {}", path.display()));
        }
    }
    build_unchecked(name, rate, length, media_root, with_audio)
}

/// [`build`] without checking that the files exist, for tests without footage.
pub(crate) fn build_unchecked(
    name: &str,
    rate: FrameRate,
    length: f64,
    media_root: &Path,
    with_audio: bool,
) -> Result<Script, String> {
    let mut b = Builder::new(name, rate, media_root, with_audio)?;
    let (base, plain) = match name {
        "dissolve-cuts" => ("dissolves", true),
        n => match n.strip_suffix("-cuts") {
            Some(base) if control_of(base).as_deref() == Some(n) => (base, true),
            _ => (n, false),
        },
    };
    // `dissolve-cuts` keeps the title (the design's control); other controls drop overlays.
    b.joins = !plain;
    b.overlays = !plain || name == "dissolve-cuts";
    let description = if let Some(id) = base.strip_prefix("single:") {
        let c = clip(id)?;
        let dur = length.min(c.seconds);
        b.shot(id, 0.0, dur)?;
        format!("{id} alone for {dur:.1} s")
    } else {
        let what = match base {
            "cuts" => cuts(&mut b, length)?,
            "dissolves" => dissolves(&mut b, length)?,
            "same-file" => same_file(&mut b, length)?,
            "dips" => dips(&mut b, length)?,
            "titles" => titles(&mut b, length)?,
            "opacity" => opacity(&mut b, length)?,
            "mixed-rate" => mixed_rate(&mut b, length)?,
            "handles" => handles(&mut b, length)?,
            "film" => film(&mut b, length)?,
            "scrub" => format!("scrub over {}", cuts(&mut b, length)?),
            _ => return Err(format!("unknown script {name} (use {NAMES})")),
        };
        if plain {
            format!("{what}; control: hard cuts")
        } else {
            what
        }
    };
    Ok(Script {
        project: b.project,
        sequence: b.seq,
        media: b.media,
        description,
    })
}

/// The scrub timeline over `files` (each with its length) instead of the test media: shots of
/// 11, 4 and 7 seconds in turn, cycling the files, from places spread over each. No sound.
pub fn over_files(
    files: &[(PathBuf, Time)],
    rate: FrameRate,
    length: f64,
) -> Result<Script, String> {
    let mut project = Project::new();
    let seq = project
        .try_add_sequence("scrub", rate)
        .map_err(|e| e.to_string())?;
    let track = project
        .apply(
            seq,
            Edit::AddTrack {
                kind: TrackKind::Video,
                index: None,
            },
        )
        .map_err(|e| e.to_string())?
        .track
        .ok_or("no track")?;
    let mut media = Vec::new();
    for (path, duration) in files {
        let id = project.add_media(path);
        if let Some(m) = project.media_mut(id) {
            m.duration = Some(*duration);
        }
        media.push((id, path.clone()));
    }
    let frames = |t: Time| rate.frame_at(t, Rounding::Down);
    let (mut total, mut n) = (0, 0usize);
    let wanted = frames(secs(length));
    while total < wanted {
        let i = n % files.len();
        let whole = frames(files[i].1);
        let shot = frames(secs([11.0, 4.0, 7.0][n % 3])).min(whole);
        if shot < 1 {
            return Err(format!("{} is too short", files[i].0.display()));
        }
        // 5.3 seconds further into the file each time, back to its start when that is too far.
        let start = (n as i64 * frames(secs(5.3))) % (whole - shot + 1);
        project
            .apply(
                seq,
                Edit::Append {
                    tracks: vec![track],
                    clip: NewClip {
                        media: media[i].0,
                        source_in: rate.time_of_frame(start),
                        duration: rate.time_of_frame(shot),
                        speed: Rational::ONE,
                    },
                },
            )
            .map_err(|e| e.to_string())?;
        total += shot;
        n += 1;
    }
    let names: Vec<_> = files
        .iter()
        .filter_map(|(p, _)| Some(p.file_name()?.to_string_lossy().into_owned()))
        .collect();
    Ok(Script {
        project,
        sequence: seq,
        media,
        description: format!(
            "scrub over {n} shots of {}, {:.1} s",
            names.join(", "),
            rate.time_of_frame(total).as_secs_f64()
        ),
    })
}

fn clip(id: &str) -> Result<&'static TestClip, String> {
    CLIPS
        .iter()
        .find(|c| c.id == id)
        .ok_or_else(|| format!("unknown clip {id}"))
}

/// What a script adds, kept apart from how it is added.
struct Builder {
    project: Project,
    seq: usize,
    rate: FrameRate,
    v1: TrackId,
    a1: TrackId,
    v2: Option<TrackId>,
    with_audio: bool,
    media: Vec<(MediaId, PathBuf)>,
    /// Make transitions (off in controls: the joins stay cuts).
    joins: bool,
    /// Make titles and layers over V1.
    overlays: bool,
    /// Shots appended to V1, in order.
    shots: Vec<ClipId>,
    transitions: u32,
    overlays_made: u32,
}

impl Builder {
    fn new(name: &str, rate: FrameRate, root: &Path, with_audio: bool) -> Result<Builder, String> {
        let mut project = Project::new();
        let seq = project
            .try_add_sequence(name, rate)
            .map_err(|e| e.to_string())?;
        let mut track = |kind| -> Result<TrackId, String> {
            project
                .apply(seq, Edit::AddTrack { kind, index: None })
                .map_err(|e| e.to_string())?
                .track
                .ok_or_else(|| "no track".to_string())
        };
        let v1 = track(TrackKind::Video)?;
        let a1 = track(TrackKind::Audio)?;
        let mut media = Vec::new();
        for c in CLIPS {
            let path = root.join(c.file);
            let id = project.add_media(&path);
            if let Some(m) = project.media_mut(id) {
                m.duration = Some(c.duration());
            }
            media.push((id, path));
        }
        Ok(Builder {
            project,
            seq,
            rate,
            v1,
            a1,
            v2: None,
            with_audio,
            media,
            joins: true,
            overlays: true,
            shots: Vec::new(),
            transitions: 0,
            overlays_made: 0,
        })
    }

    fn media_of(&self, id: &str) -> Result<MediaId, String> {
        let i = CLIPS
            .iter()
            .position(|c| c.id == id)
            .ok_or_else(|| format!("unknown clip {id}"))?;
        Ok(self.media[i].0)
    }

    /// `t` moved down onto the frame grid.
    fn snap(&self, t: Time) -> Time {
        self.rate
            .time_of_frame(self.rate.frame_at(t, Rounding::Down))
    }

    fn end(&self) -> Time {
        self.project
            .sequence(self.seq)
            .map_or(Time::ZERO, |s| s.duration())
    }

    fn apply(&mut self, edit: Edit) -> Result<fc_timeline::Created, EditError> {
        self.project.apply(self.seq, edit)
    }

    /// Appends `dur` seconds (snapped to frames) of `id` from `source_in` to V1, with its
    /// sound linked on A1 unless silent.
    fn shot(&mut self, id: &str, source_in: f64, dur: f64) -> Result<ClipId, String> {
        self.shot_at(id, secs(source_in), self.snap(secs(dur)))
    }

    fn shot_at(&mut self, id: &str, source_in: Time, dur: Time) -> Result<ClipId, String> {
        let media = self.media_of(id)?;
        let tracks = if self.with_audio {
            vec![self.v1, self.a1]
        } else {
            vec![self.v1]
        };
        let made = self
            .apply(Edit::Append {
                tracks,
                clip: NewClip {
                    media,
                    source_in,
                    duration: dur,
                    speed: Rational::ONE,
                },
            })
            .map_err(|e| format!("{id} at {source_in}: {e}"))?;
        let clip = *made.clips.first().ok_or("no clip")?;
        self.shots.push(clip);
        Ok(clip)
    }

    fn spec(&self, kind: TransitionKind, seconds: f64) -> TransitionSpec {
        // Whole frames: a centered transition of an odd number of frames starts half a frame
        // off the grid, which compositing must handle too.
        let d = self
            .rate
            .time_of_frame(self.rate.frame_at(secs(seconds), Rounding::Nearest).max(1));
        TransitionSpec::new(kind, d)
    }

    /// Adds a transition at the out point of `clip` (and its sound) unless this is a
    /// control. Refusals are errors: the script chose in-points with enough handles.
    fn join(&mut self, clip: ClipId, spec: TransitionSpec) -> Result<(), String> {
        if !self.joins {
            return Ok(());
        }
        self.apply(Edit::AddTransition {
            clip,
            transition: spec,
            with_linked: true,
        })
        .map_err(|e| format!("transition after {clip:?}: {e}"))?;
        self.transitions += 1;
        Ok(())
    }

    fn v2(&mut self) -> Result<TrackId, String> {
        if let Some(t) = self.v2 {
            return Ok(t);
        }
        let t = self
            .apply(Edit::AddTrack {
                kind: TrackKind::Video,
                index: None,
            })
            .map_err(|e| e.to_string())?
            .track
            .ok_or("no track")?;
        self.v2 = Some(t);
        Ok(t)
    }

    /// A title on V2 from `at` for `dur` seconds (both snapped), unless overlays are off.
    fn title(&mut self, at: f64, dur: f64, lower_third: bool, text: &str) -> Result<(), String> {
        if !self.overlays {
            return Ok(());
        }
        let v2 = self.v2()?;
        let params = if lower_third {
            json!({ "version": 1, "template": "lower_third",
                    "lines": [{ "text": text }, { "text": "Framecut bench" }] })
        } else {
            json!({ "version": 1, "template": "centered_title", "lines": [{ "text": text }] })
        };
        let (at, dur) = (self.snap(secs(at)), self.snap(secs(dur)));
        self.apply(Edit::PlaceGenerator {
            tracks: vec![v2],
            placement: Placement::Overwrite(at),
            generator: Generator::title(1, params),
            duration: dur,
        })
        .map_err(|e| format!("title at {at}: {e}"))?;
        self.overlays_made += 1;
        Ok(())
    }

    /// A file clip on V2 at `opacity` with half-second fades, unless overlays are off.
    fn layer(
        &mut self,
        id: &str,
        source_in: f64,
        at: f64,
        dur: f64,
        opacity: f64,
    ) -> Result<(), String> {
        if !self.overlays {
            return Ok(());
        }
        let v2 = self.v2()?;
        let media = self.media_of(id)?;
        let (at, dur) = (self.snap(secs(at)), self.snap(secs(dur)));
        let made = self
            .apply(Edit::Overwrite {
                tracks: vec![v2],
                at,
                clip: NewClip {
                    media,
                    source_in: secs(source_in),
                    duration: dur,
                    speed: Rational::ONE,
                },
            })
            .map_err(|e| format!("layer at {at}: {e}"))?;
        let clip = *made.clips.first().ok_or("no clip")?;
        let fade = self.snap(secs(0.5));
        self.apply(Edit::SetOpacity {
            clip,
            opacity: Opacity::new(opacity).with_fades(fade, fade),
        })
        .map_err(|e| e.to_string())?;
        self.overlays_made += 1;
        Ok(())
    }

    fn total(&self) -> f64 {
        self.end().as_secs_f64()
    }
}

fn cuts(b: &mut Builder, length: f64) -> Result<String, String> {
    let mut total = 0.0;
    let mut n = 0;
    while total + 0.5 < length {
        let c = &CLIPS[n % CLIPS.len()];
        let dur = 3.0f64.min(c.seconds).min(length - total);
        // Start a little into the clip on later passes so cuts land on different frames.
        let start = ((n / CLIPS.len()) as f64 * 0.37) % (c.seconds - dur).max(0.01);
        b.shot(c.id, start, dur)?;
        total += dur;
        n += 1;
    }
    Ok(format!(
        "{n} segments ({} cuts) over {total:.1} s, cycling all test clips",
        n.saturating_sub(1)
    ))
}

/// The design's dissolve fixture: C076 at 1 s, C076 at 13 s, C075 at 1 s, C057 at 2 s.
fn dissolves(b: &mut Builder, length: f64) -> Result<String, String> {
    const SHOTS: [(&str, f64); 4] = [("C076", 1.0), ("C076", 13.0), ("C075", 1.0), ("C057", 2.0)];
    let mut n = 0;
    while b.total() + 3.0 <= length + 1e-9 {
        let (id, at) = SHOTS[n % 4];
        b.shot(id, at, 3.0)?;
        n += 1;
    }
    // Joins after shots 0, 1 and 2 of each cycle; the join after shot 3 stays a cut.
    let dissolve = b.spec(TransitionKind::CrossDissolve, 0.5);
    let dip = b.spec(TransitionKind::DipToBlack, 0.5);
    for i in 0..n.saturating_sub(1) {
        let clip = b.shots[i];
        match i % 4 {
            0 | 1 => b.join(clip, dissolve.clone())?,
            2 => {
                b.join(clip, dip.clone())?;
                // A lower third across this join, from 1 s before it to 1 s after.
                let cut = (i + 1) as f64 * 3.0;
                b.title(cut - 1.0, 2.0, true, "Across a dip")?;
            }
            _ => {}
        }
    }
    Ok(format!(
        "{n} shots over {:.1} s cycling C076@1s, C076@13s, C075@1s, C057@2s; {} transitions \
         (half-second dissolves, one same-file, and dips to black), {} titles",
        b.total(),
        b.transitions,
        b.overlays_made
    ))
}

/// Five parts of C076 in turn, each joined to the next by a dissolve: every join is
/// between two parts of one file, so compositing needs two cursors on it.
fn same_file(b: &mut Builder, length: f64) -> Result<String, String> {
    const STARTS: [f64; 5] = [1.0, 13.0, 5.0, 17.0, 9.0];
    let mut n = 0;
    while b.total() + 3.0 <= length + 1e-9 {
        b.shot("C076", STARTS[n % STARTS.len()], 3.0)?;
        n += 1;
    }
    let spec = b.spec(TransitionKind::CrossDissolve, 0.5);
    for i in 0..n.saturating_sub(1) {
        b.join(b.shots[i], spec.clone())?;
    }
    Ok(format!(
        "{n} shots of C076 (in-points 1, 13, 5, 17 and 9 s) over {:.1} s; {} same-file dissolves",
        b.total(),
        b.transitions
    ))
}

/// Dips to black and to white, one second, between different files.
fn dips(b: &mut Builder, length: f64) -> Result<String, String> {
    const SHOTS: [(&str, f64); 4] = [("C075", 1.0), ("C057", 1.0), ("C119", 1.0), ("C128", 1.0)];
    let mut n = 0;
    while b.total() + 3.0 <= length + 1e-9 {
        let (id, at) = SHOTS[n % SHOTS.len()];
        b.shot(id, at, 3.0)?;
        n += 1;
    }
    let black = b.spec(TransitionKind::DipToBlack, 1.0);
    let white = b.spec(TransitionKind::DipToWhite, 1.0);
    for i in 0..n.saturating_sub(1) {
        let spec = if i % 2 == 0 { &black } else { &white };
        b.join(b.shots[i], spec.clone())?;
    }
    Ok(format!(
        "{n} shots of C075, C057, C119 and C128 over {:.1} s; {} one-second dips to black and white",
        b.total(),
        b.transitions
    ))
}

/// Cuts with titles over them: a lower third across every other cut, a centered title
/// inside a shot otherwise.
fn titles(b: &mut Builder, length: f64) -> Result<String, String> {
    const SHOTS: [(&str, f64); 4] = [("C076", 2.0), ("C057", 1.0), ("C075", 1.0), ("C119", 0.5)];
    let mut n = 0;
    while b.total() + 3.0 <= length + 1e-9 {
        let (id, at) = SHOTS[n % SHOTS.len()];
        b.shot(id, at, 3.0)?;
        n += 1;
    }
    let mut at = 2.0;
    let mut k = 0;
    while at + 2.0 <= b.total() {
        if k % 2 == 0 {
            b.title(at, 2.0, true, "Lower third across a cut")?;
        } else {
            b.title(at + 0.5, 1.5, false, "Centered title")?;
        }
        at += 6.0;
        k += 1;
    }
    Ok(format!(
        "{n} shots over {:.1} s with {} titles on V2",
        b.total(),
        b.overlays_made
    ))
}

/// Cuts with a half-opaque file layer (with fades) over them for 4 s in every 8.
fn opacity(b: &mut Builder, length: f64) -> Result<String, String> {
    const SHOTS: [(&str, f64); 3] = [("C076", 2.0), ("C075", 1.0), ("C119", 0.5)];
    let mut n = 0;
    while b.total() + 3.0 <= length + 1e-9 {
        let (id, at) = SHOTS[n % SHOTS.len()];
        b.shot(id, at, 3.0)?;
        n += 1;
    }
    let mut at = 1.0;
    let mut k = 0;
    while at + 4.0 <= b.total() {
        b.layer("C057", 1.0 + (k % 4) as f64, at, 4.0, 0.5)?;
        at += 8.0;
        k += 1;
    }
    Ok(format!(
        "{n} shots over {:.1} s under {} half-opaque C057 layers with half-second fades",
        b.total(),
        b.overlays_made
    ))
}

/// 24 fps sources only, joined by dissolves, on a 60 fps timeline.
fn mixed_rate(b: &mut Builder, length: f64) -> Result<String, String> {
    let rate = b.rate.as_f64();
    if !(59.0..61.0).contains(&rate) {
        return Err(format!(
            "mixed-rate plays 24 fps sources on a 60 fps timeline; use --fps 60 or 59.94, not {rate}"
        ));
    }
    const SHOTS: [(&str, f64); 4] = [("C075", 1.0), ("C076", 3.0), ("C119", 1.0), ("C128", 1.0)];
    let mut n = 0;
    while b.total() + 3.0 <= length + 1e-9 {
        let (id, at) = SHOTS[n % SHOTS.len()];
        b.shot(id, at, 3.0)?;
        n += 1;
    }
    let spec = b.spec(TransitionKind::CrossDissolve, 0.5);
    for i in 0..n.saturating_sub(1) {
        if i % 2 == 0 {
            b.join(b.shots[i], spec.clone())?;
        }
    }
    Ok(format!(
        "{n} shots of 24 fps C075, C076, C119 and C128 over {:.1} s at {rate:.2} fps; {} dissolves",
        b.total(),
        b.transitions
    ))
}

/// Pairs of shots joined by half-second dissolves whose handles are exactly what the
/// transition plays: the outgoing shot ends half the transition before the end of its file
/// and the incoming one starts half of it after the start of its file. Then the same joins one
/// frame short on either edge, which must be refused; they stay cuts.
fn handles(b: &mut Builder, length: f64) -> Result<String, String> {
    // Outgoing shots end at the media end minus the handle; incoming ones start at the
    // handle. Long enough clips with 24 fps and 23.976 fps sources.
    const PAIRS: [(&str, &str); 3] = [("C075", "C076"), ("C119", "C057"), ("C128", "C705")];
    let spec = b.spec(TransitionKind::CrossDissolve, 0.5);
    let half = spec.duration.scale(Rational::new(1, 2));
    let frame = b.rate.frame_duration();
    let shot = b.snap(secs(2.5));
    let (mut exact, mut refused) = (0u32, 0u32);
    let mut k = 0;
    // Each round adds three pairs: exact, one frame short at the out point, one short at
    // the in point.
    while b.total() + 6.0 * shot.as_secs_f64() <= length + 1e-9 {
        let (from, to) = PAIRS[k % PAIRS.len()];
        let (out_media, _) = (clip(from)?.duration(), clip(to)?.duration());
        // Exact on both edges.
        let a = b.shot_at(from, out_media - shot - half, shot)?;
        b.shot_at(to, half, shot)?;
        b.join(a, spec.clone())?;
        exact += u32::from(b.joins);
        // One frame short after the outgoing shot's out point.
        let a = b.shot_at(from, out_media - shot - half + frame, shot)?;
        b.shot_at(to, half, shot)?;
        refused += expect_refused(b, a, &spec)?;
        // One frame short before the incoming shot's in point.
        let a = b.shot_at(from, out_media - shot - half, shot)?;
        b.shot_at(to, half - frame, shot)?;
        refused += expect_refused(b, a, &spec)?;
        k += 1;
    }
    Ok(format!(
        "{} shots over {:.1} s; {exact} dissolves with exactly available handles, \
         {refused} one frame short refused (left as cuts)",
        b.shots.len(),
        b.total()
    ))
}

/// Tries a transition that lacks one frame of handle: it must be refused for lack of
/// handles. Returns 1 when it was (0 in controls, which make no transitions).
fn expect_refused(b: &mut Builder, clip: ClipId, spec: &TransitionSpec) -> Result<u32, String> {
    if !b.joins {
        return Ok(0);
    }
    match b.apply(Edit::AddTransition {
        clip,
        transition: spec.clone(),
        with_linked: true,
    }) {
        Err(EditError::NotEnoughHandles { .. }) => Ok(1),
        Err(e) => Err(format!("a transition one frame short was refused for {e}")),
        Ok(_) => Err("a transition one frame short of its handles was accepted".into()),
    }
}

/// The release gate's film: shots of varied length cycling every clip with linked sound,
/// dissolves, dips and lower thirds.
fn film(b: &mut Builder, length: f64) -> Result<String, String> {
    const LENGTHS: [f64; 7] = [3.0, 2.0, 4.5, 2.5, 3.5, 1.5, 4.0];
    // Transitions take at most half a second (plus rounding to whole frames) from each side,
    // so in-points start at 0.6 s and shots end 0.6 s before the usable end.
    let mut n = 0;
    while b.total() + 1.0 < length {
        let c = &CLIPS[n % CLIPS.len()];
        let room = c.seconds - 1.2;
        let dur = LENGTHS[n % LENGTHS.len()].min(room).min(length - b.total());
        if dur < 1.0 {
            break;
        }
        // Later passes start further in, so cuts land on other frames.
        let start = 0.6 + ((n / CLIPS.len()) as f64 * 0.37) % (room - dur).max(0.01);
        b.shot(c.id, start, dur)?;
        n += 1;
    }
    let dissolve = b.spec(TransitionKind::CrossDissolve, 0.5);
    let black = b.spec(TransitionKind::DipToBlack, 1.0);
    let white = b.spec(TransitionKind::DipToWhite, 0.5);
    for i in 0..n.saturating_sub(1) {
        let j = i + 1;
        let spec = if j % 7 == 0 {
            &black
        } else if j % 11 == 0 {
            &white
        } else if j % 3 == 0 {
            &dissolve
        } else {
            continue;
        };
        b.join(b.shots[i], spec.clone())?;
    }
    let mut at = 20.0;
    while at + 4.0 <= b.total() {
        b.title(at, 4.0, true, "Film lower third")?;
        at += 45.0;
    }
    Ok(format!(
        "film: {n} shots over {:.1} s cycling all test clips{}; {} transitions, {} lower thirds",
        b.total(),
        if b.with_audio {
            " with linked sound"
        } else {
            ""
        },
        b.transitions,
        b.overlays_made
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_timeline::{ClipSource, LayerContent};

    fn make(name: &str, rate: FrameRate, length: f64) -> Script {
        build_unchecked(name, rate, length, Path::new("media"), true)
            .unwrap_or_else(|e| panic!("{name}: {e}"))
    }

    fn rates() -> [FrameRate; 3] {
        [
            FrameRate::FPS_24,
            FrameRate::FPS_60,
            FrameRate::new(24000, 1001),
        ]
    }

    #[test]
    fn every_script_builds_at_every_rate() {
        for name in NAMES.split(", ") {
            let name = name.replace("<clip>", "C076");
            for rate in rates() {
                let mixed = name.starts_with("mixed-rate");
                if mixed && rate.as_f64() < 59.0 {
                    assert!(build_unchecked(&name, rate, 30.0, Path::new("m"), true).is_err());
                    continue;
                }
                let s = make(&name, rate, 60.0);
                let seq = s.project.sequence(s.sequence).unwrap();
                assert!(seq.duration().as_secs_f64() > 5.0, "{name}");
                assert!(!s.description.is_empty());
            }
        }
    }

    fn transitions(s: &Script) -> usize {
        let seq = s.project.sequence(s.sequence).unwrap();
        seq.tracks_of(TrackKind::Video)
            .map(|t| t.transitions().len())
            .sum()
    }

    fn overlays(s: &Script) -> usize {
        let seq = s.project.sequence(s.sequence).unwrap();
        seq.tracks_of(TrackKind::Video)
            .skip(1)
            .map(|t| t.clips().len())
            .sum()
    }

    #[test]
    fn controls_keep_the_shots_and_drop_the_compositing() {
        for (script, title_kept) in [
            ("dissolves", true),
            ("same-file", false),
            ("dips", false),
            ("titles", false),
            ("opacity", false),
            ("handles", false),
            ("film", false),
        ] {
            let control = control_of(script).unwrap();
            let rate = FrameRate::FPS_24;
            let (a, c) = (make(script, rate, 90.0), make(&control, rate, 90.0));
            let shots = |s: &Script| -> Vec<(MediaId, Time, Time, Time)> {
                let seq = s.project.sequence(s.sequence).unwrap();
                seq.tracks_of(TrackKind::Video)
                    .next()
                    .unwrap()
                    .clips()
                    .iter()
                    .map(|c| (c.media, c.timeline_start, c.duration, c.source_in))
                    .collect()
            };
            assert_eq!(shots(&a), shots(&c), "{script}: same shots and in-points");
            assert_eq!(transitions(&c), 0, "{control}");
            assert!(transitions(&a) > 0 || overlays(&a) > 0, "{script}");
            assert_eq!(overlays(&c) > 0, title_kept, "{control}");
        }
        let a = make("mixed-rate", FrameRate::FPS_60, 30.0);
        let c = make("mixed-rate-cuts", FrameRate::FPS_60, 30.0);
        assert!(transitions(&a) > 0 && transitions(&c) == 0);
        assert_eq!(control_of("cuts"), None);
    }

    /// The `handles` script's exact joins use every frame of handle on both edges, and the
    /// joins one frame short on either edge were refused (the build fails otherwise).
    #[test]
    fn handles_are_exactly_available() {
        for rate in rates() {
            let s = make("handles", rate, 60.0);
            let seq = s.project.sequence(s.sequence).unwrap();
            let v1 = seq.tracks_of(TrackKind::Video).next().unwrap();
            assert!(s.description.contains("refused"));
            assert!(!v1.transitions().is_empty());
            // One exact transition per three pairs; the others stayed cuts.
            assert_eq!(v1.transitions().len() * 6, v1.clips().len(), "{rate}");
            for tr in v1.transitions() {
                let (before, after) = tr.around_cut();
                let from = seq.clip(tr.from).unwrap();
                let to = seq.clip(tr.to).unwrap();
                let media = |id| s.project.media_ref(id).unwrap().duration.unwrap();
                assert_eq!(
                    from.source_out() + after,
                    media(from.media),
                    "out handle exact"
                );
                assert_eq!(to.source_in - before, Time::ZERO, "in handle exact");
            }
            // And its sound crossfades with the same exact handles.
            let a1 = seq.tracks_of(TrackKind::Audio).next().unwrap();
            assert_eq!(a1.transitions().len(), v1.transitions().len());
        }
    }

    /// Exact handles are accepted; one frame less on either edge is refused, on both the
    /// outgoing clip (needs the media length) and the incoming one.
    #[test]
    fn one_frame_short_is_refused_on_either_edge() {
        let rate = FrameRate::FPS_24;
        let mut b = Builder::new("t", rate, Path::new("m"), false).unwrap();
        let spec = b.spec(TransitionKind::CrossDissolve, 0.5);
        let half = spec.duration.scale(Rational::new(1, 2));
        let frame = rate.frame_duration();
        let shot = b.snap(secs(2.0));
        let end = clip("C075").unwrap().duration();
        for (out_short, in_short, ok) in [
            (Time::ZERO, Time::ZERO, true),
            (frame, Time::ZERO, false),
            (Time::ZERO, frame, false),
        ] {
            let a = b
                .shot_at("C075", end - shot - half + out_short, shot)
                .unwrap();
            b.shot_at("C076", half - in_short, shot).unwrap();
            let r = b.apply(Edit::AddTransition {
                clip: a,
                transition: spec.clone(),
                with_linked: false,
            });
            match (ok, r) {
                (true, Ok(_)) => {}
                (
                    false,
                    Err(EditError::NotEnoughHandles {
                        needed, available, ..
                    }),
                ) => {
                    assert_eq!(needed - available, frame);
                }
                (_, r) => panic!("out short {out_short}, in short {in_short}: {r:?}"),
            }
        }
    }

    /// In `dissolves`, the first join of each cycle is between two parts of C076: halfway
    /// through, both sides are the same file at source times 12 s apart.
    #[test]
    fn same_file_joins_show_two_parts_of_one_file() {
        for rate in rates() {
            for name in ["dissolves", "same-file"] {
                let s = make(name, rate, 30.0);
                let seq = s.project.sequence(s.sequence).unwrap();
                let v1 = seq.tracks_of(TrackKind::Video).next().unwrap();
                let tr = &v1.transitions()[0];
                let span = seq.transition_span(tr.id).unwrap();
                let mid = rate.frame_at(
                    span.start + (span.end - span.start).scale(Rational::new(1, 2)),
                    Rounding::Down,
                );
                let c = seq.composite_at_frame(mid);
                let LayerContent::Transition(t) = &c.layers[0].content else {
                    panic!("{name}: no transition at frame {mid}");
                };
                let (ClipSource::Media(a), ClipSource::Media(b)) =
                    (t.outgoing.source, t.incoming.source)
                else {
                    panic!("generators");
                };
                assert_eq!(a, b, "{name}: same file on both sides");
                let apart = (t.outgoing.source_time - t.incoming.source_time)
                    .as_secs_f64()
                    .abs();
                assert!(apart > 3.0, "{name}: different parts ({apart} s apart)");
                let (wa, wb) = t.weights();
                assert!(wa > 0.0 && wb > 0.0, "{name}: both sides visible");
            }
        }
    }

    #[test]
    fn dissolve_fixture_matches_the_design() {
        let s = make("dissolves", FrameRate::FPS_24, 90.0);
        let seq = s.project.sequence(s.sequence).unwrap();
        let v1 = seq.tracks_of(TrackKind::Video).next().unwrap();
        assert_eq!(v1.clips().len(), 30);
        // 29 joins: per cycle of four, dissolve, dissolve, dip, cut; join 28 starts a cycle.
        assert_eq!(v1.transitions().len(), 3 * 7 + 1);
        let dips = v1
            .transitions()
            .iter()
            .filter(|t| t.kind == TransitionKind::DipToBlack)
            .count();
        assert_eq!(dips, 7);
        assert_eq!(overlays(&s), 7);
        assert_eq!(seq.duration(), Time::from_secs_int(90));
    }

    #[test]
    fn mixed_rate_holds_24_fps_frames_at_60() {
        let s = make("mixed-rate", FrameRate::FPS_60, 12.0);
        let seq = s.project.sequence(s.sequence).unwrap();
        // Two or three timeline frames show the same 24 fps source frame.
        let frames: Vec<i64> = (0..60)
            .map(|i| {
                let l = seq.at_frame(i).video[0];
                (l.source_time.as_secs_f64() * 24.0 + 1e-9).floor() as i64
            })
            .collect();
        let mut runs = Vec::new();
        let mut n = 1;
        for w in frames.windows(2) {
            if w[0] == w[1] {
                n += 1;
            } else {
                runs.push(n);
                n = 1;
            }
        }
        assert!(runs.iter().skip(1).all(|&r| r == 2 || r == 3), "{runs:?}");
    }

    #[test]
    fn own_files_make_a_timeline_of_shots_inside_them() {
        let files = [
            (PathBuf::from("a.mp4"), Time::from_secs_int(24)),
            (PathBuf::from("b.mp4"), Time::from_secs_int(3)),
        ];
        let s = over_files(&files, FrameRate::FPS_30, 60.0).unwrap();
        let seq = s.project.sequence(s.sequence).unwrap();
        assert!(seq.duration() >= Time::from_secs_int(60));
        let clips = seq.tracks().next().unwrap().clips();
        for (n, c) in clips.iter().enumerate() {
            assert_eq!(c.source(), fc_timeline::ClipSource::Media(s.media[n % 2].0));
            assert!(c.source_in >= Time::ZERO && c.source_out() <= files[n % 2].1);
        }
        assert!(clips.len() >= 6, "{}", s.description);
        let empty = [(PathBuf::from("c.mp4"), Time::ZERO)];
        assert!(over_files(&empty, FrameRate::FPS_30, 60.0).is_err());
    }

    #[test]
    fn film_has_every_ingredient_for_ten_minutes() {
        let s = make("film", FrameRate::FPS_24, 600.0);
        let seq = s.project.sequence(s.sequence).unwrap();
        let d = seq.duration().as_secs_f64();
        assert!((599.0..=600.0).contains(&d), "{d}");
        let v1 = seq.tracks_of(TrackKind::Video).next().unwrap();
        let kinds = |k: TransitionKind| v1.transitions().iter().filter(|t| t.kind == k).count();
        assert!(kinds(TransitionKind::CrossDissolve) > 20);
        assert!(kinds(TransitionKind::DipToBlack) > 5);
        assert!(kinds(TransitionKind::DipToWhite) > 2);
        assert!(overlays(&s) >= 13);
        let a1 = seq.tracks_of(TrackKind::Audio).next().unwrap();
        assert_eq!(a1.clips().len(), v1.clips().len(), "linked sound");
        assert_eq!(a1.transitions().len(), v1.transitions().len(), "crossfades");
        // Deterministic: the same build twice gives the same timeline.
        let again = make("film", FrameRate::FPS_24, 600.0);
        assert_eq!(s.description, again.description);
        assert_eq!(
            again.project.sequence(again.sequence).unwrap().duration(),
            seq.duration()
        );
    }
}
