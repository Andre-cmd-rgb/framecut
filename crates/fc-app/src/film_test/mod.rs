//! The release gate through the app's own code, without its window: a card of phone and camera
//! clips is imported, cut into a film with linked sound, dissolves, titles, music and a grade,
//! undone and redone, saved, reopened with its footage moved, relinked and exported with the CPU
//! renderer, whole and a marked part. The exports are decoded again and compared, picture by
//! picture and click by click, with a list of what the film shows that is written down while it
//! is cut.
//!
//! `fc-export`'s `tests/film` checks the drawing itself (sizes, LUTs, opacity, speeds) to a code
//! value with sources made for it; this checks that the right frames get there from real files.
//!
//! The ten-minute film of the gate is made the same way and exported whole twice, on request:
//! `cargo nextest run -p fc-app --run-ignored only ten_minutes`. `write_a_shoot` leaves the
//! footage in `FRAMECUT_SAMPLES`, to try the app with.

mod cut_files;
mod half_copied;
mod reel;
#[path = "../../../fc-export/tests/film/synthetic.rs"]
#[allow(dead_code)]
mod synthetic;

use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use fc_catalog::{ImportEvent, ImportSummary, LostSource, SavedSource};
use fc_core::{FrameRate, MediaId, Rational, Time};
use fc_export::{
    CpuFrameRenderer, ExportEvent, ExportHandle, ExportReport, Preset, REC709_LIMITED,
};
use fc_media::{FrameData, VideoFrame};
use fc_playback::grade::GradeParams;
use fc_power::{MachineInfo, PowerObservation, PowerProfile, UserOverride};
use fc_timeline::{Clip, Edit, Expect, Project, Sequence, TrackKind, TransitionKind};
use fc_titles::{PixelFormat, Pixels, Template, TitleImage, TitleSpec};
use futures::StreamExt;
use futures::channel::mpsc::{UnboundedReceiver, unbounded};

use self::reel::{BAND, BITS, COLUMNS, ROWS, Shot, TONE};
use self::synthetic::{CLICK, CLICK_HZ, Rgb, SOUND, amplitude, prores};
use crate::append::{Place, Streams, placed_part, placement, sequence_rate_for};
use crate::edit_errors::ErrorNames;
use crate::export_checks::{Request, Snapshot};
use crate::export_run::{Launch, NewFiles, RunEvent, Start};
use crate::library::{Arrival, Footage, Library, LibraryEvent, media_item, sync_media_ref};
use crate::media::{Marks, MediaItem};
use crate::resolver::CatalogResolver;
use crate::testing::{TempDir, block_on, registry};

/// The exported pictures: small, so that drawing and encoding them takes milliseconds.
const SIZE: (usize, usize) = (320, 180);
/// Frames of a transition before its cut, and after it.
const HALF: i64 = 12;
/// Frames the sound of a shot starts before its picture where the cut is a J-cut.
const AHEAD: i64 = 6;

/// How a shot follows the one before.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Join {
    Cut,
    Dissolve,
    Dip,
    /// Its sound starts [`AHEAD`] before its picture.
    SoundFirst,
}

/// A shot of the film, as the test asks for it and later looks for it.
#[derive(Debug, Clone)]
struct Take {
    /// Of the film's `shots`.
    shot: usize,
    /// The film's frames it fills.
    at: Range<i64>,
    /// Where in the file it starts.
    source_in: Time,
    join: Join,
    /// Graded to black and white.
    gray: bool,
}

/// What the film is made of and what each of its frames shows.
struct Film {
    shots: Vec<Shot>,
    takes: Vec<Take>,
    rate: FrameRate,
    title: TitleSpec,
    title_at: Vec<Range<i64>>,
}

impl Film {
    /// `count` shots of files `seconds` long: every file, every kind of cut, always another
    /// part of the file.
    fn new(shots: Vec<Shot>, seconds: i64, count: usize) -> Film {
        use Join::{Cut, Dip, Dissolve, SoundFirst};
        let joins = [
            Cut, Cut, Dissolve, SoundFirst, Dissolve, Cut, Dip, Cut, Dissolve,
        ];
        // The footage's own, which the first shot gives the timeline.
        let rate = FrameRate::new(24_000, 1001);
        let mut takes = Vec::new();
        let mut end = 0;
        for k in 0..count {
            let index = k % shots.len();
            let shot = &shots[index];
            let frames = 40 + (k as i64 * 7 % 5) * 8;
            // At least half a second is left at both ends, for transitions.
            let room = (seconds - 1) * 1000 - frames * 1000 / 23;
            let from = Time::from_seconds(Rational::new(500 + k as i64 * 1370 % room, 1000));
            takes.push(Take {
                shot: index,
                at: end..end + frames,
                source_in: shot.start(shot.picture_at(from)),
                join: if k == 0 { Cut } else { joins[k % joins.len()] },
                gray: k % 7 == 1,
            });
            end += frames;
        }
        let title_at = (0..count / 6 + 1)
            .map(|n| 30 + n as i64 * 300)
            .map(|at| at..at + 48)
            .filter(|at| at.end < end)
            .collect();
        let mut title = TitleSpec::new(Template::LowerThird, ["Mira Okafor", "Mountain guide"]);
        title.fade_in = rate.time_of_frame(6);
        title.fade_out = rate.time_of_frame(6);
        Film {
            shots,
            takes,
            rate,
            title,
            title_at,
        }
    }

    fn frames(&self) -> i64 {
        self.takes.last().unwrap().at.end
    }

    fn shot(&self, take: &Take) -> &Shot {
        &self.shots[take.shot]
    }

    /// The picture of `take`'s file at film frame `i`, which may be past its ends in a
    /// transition.
    fn picture(&self, take: &Take, i: i64) -> i64 {
        let into =
            Time::from_seconds(Rational::from_int(i - take.at.start) / self.rate.as_rational());
        self.shot(take).picture_at(take.source_in + into)
    }

    /// What frame `i` shows: takes with their pictures and how much of each.
    fn shows(&self, i: i64) -> Vec<(&Take, i64, f64)> {
        let k = self.takes.partition_point(|t| t.at.end <= i);
        let layer = |k: usize, weight: f64| {
            let take = &self.takes[k];
            (take, self.picture(take, i), weight)
        };
        // The transition the frame is in, by the take it brings in.
        for next in [k, k + 1] {
            let Some(take) = self.takes.get(next).filter(|t| t.join != Join::SoundFirst) else {
                continue;
            };
            let cut = take.at.start;
            if take.join == Join::Cut || !(cut - HALF..cut + HALF).contains(&i) {
                continue;
            }
            let along = (i - cut + HALF) as f64 / (2 * HALF) as f64;
            return match take.join {
                Join::Dissolve => vec![layer(next - 1, 1.0 - along), layer(next, along)],
                // To black at the cut, and up from it.
                _ if along <= 0.5 => vec![layer(next - 1, 1.0 - along * 2.0)],
                _ => vec![layer(next, along * 2.0 - 1.0)],
            };
        }
        vec![layer(k, 1.0)]
    }

    /// The film's frames each take is heard in.
    fn heard(&self) -> Vec<(&Take, Range<i64>)> {
        let sounds = |k: usize| {
            self.takes
                .get(k)
                .is_some_and(|t| self.shot(t).tone_hz > 0.0)
        };
        let mut out = Vec::new();
        for (k, take) in self.takes.iter().enumerate().filter(|(k, _)| sounds(*k)) {
            // Only two sounds that meet can trade frames.
            let ahead = |k: usize| match self.takes.get(k) {
                Some(t) if t.join == Join::SoundFirst && sounds(k) && sounds(k - 1) => AHEAD,
                _ => 0,
            };
            out.push((take, take.at.start - ahead(k)..take.at.end - ahead(k + 1)));
        }
        out
    }

    /// Frames where one sound fades into another.
    fn fades(&self) -> Vec<Range<i64>> {
        let fading = |t: &&Take| matches!(t.join, Join::Dissolve | Join::Dip);
        let cuts = self.takes.iter().filter(fading).map(|t| t.at.start);
        cuts.map(|c| c - HALF..c + HALF).collect()
    }
}

/// The app without its window: the open project and the catalog of its media.
struct Desk {
    project: Project,
    library: Library,
    events: UnboundedReceiver<LibraryEvent>,
    media: Vec<MediaItem>,
}

fn power() -> PowerProfile {
    let machine = MachineInfo::detect();
    fc_power::decide(&PowerObservation::DESKTOP, UserOverride::Automatic, machine)
}

impl Desk {
    fn new(project: Project) -> Desk {
        let (tx, events) = unbounded();
        Desk {
            project,
            library: Library::new(registry(), &power(), tx, None),
            events,
            media: Vec::new(),
        }
    }

    /// Takes what `job` reports until it ends, as the workspace does.
    fn follow(&mut self, job: u64, adding: bool) -> (ImportSummary, Vec<PathBuf>) {
        let mut footage = Footage::of(&self.project);
        let mut failed = Vec::new();
        loop {
            let event = match block_on(self.events.next()).expect("the import reports its end") {
                LibraryEvent::Import { job: j, event, .. } if j == job => event,
                _ => continue,
            };
            match event {
                ImportEvent::Clip { clip, .. } => {
                    let (project, library) = (&mut self.project, &mut self.library);
                    for arrival in library.add_clip(project, &mut footage, *clip, adding) {
                        match arrival {
                            Arrival::New(id) | Arrival::Known(id) => self.read(id),
                            other => panic!("{other:?}"),
                        }
                    }
                }
                ImportEvent::Verified { original, pairing } => {
                    let id = self.library.catalog.set_verified(*original, *pairing);
                    self.read(id.expect("a clip that was read"));
                }
                ImportEvent::Failed { path, .. } => failed.push(path),
                ImportEvent::Finished(summary) => {
                    self.library.job_finished(job);
                    return (summary, failed);
                }
                ImportEvent::Skipped { path, reason } => panic!("{}: {reason:?}", path.display()),
                ImportEvent::ScanFinished { .. } => {}
            }
        }
    }

    /// `id` was read: the project and the browser follow.
    fn read(&mut self, id: MediaId) {
        let entry = self.library.catalog.get(id).unwrap();
        sync_media_ref(&mut self.project, entry);
        let item = media_item(entry, self.library.profiles());
        self.media.retain(|m| m.id != id);
        self.media.push(item);
    }

    fn sequence(&self) -> &Sequence {
        self.project.sequence(0).unwrap()
    }

    fn apply(&mut self, edit: Edit) {
        self.project.apply(0, edit).unwrap();
    }

    fn item(&self, name: &str) -> &MediaItem {
        let named = |m: &&MediaItem| m.path.file_name().unwrap().to_str() == Some(name);
        self.media
            .iter()
            .find(named)
            .unwrap_or_else(|| panic!("{name} was not imported"))
    }

    /// Appends a part of a file, as pressing E with marks does.
    fn append(&mut self, name: &str, marks: Marks) {
        let item = self.item(name);
        let part = placed_part(item, marks, self.sequence().frame_rate()).unwrap();
        let streams = Streams {
            video: item.has_video,
            audio: item.has_audio,
        };
        for edit in placement(self.sequence(), &[(streams, part)], None, Place::Append).unwrap() {
            self.apply(edit);
        }
    }

    /// The clip on the first track of `kind` that ends at frame `end`.
    fn clip_ending(&self, kind: TrackKind, end: i64) -> &Clip {
        let seq = self.sequence();
        let end = seq.frame_rate().time_of_frame(end);
        let track = seq.tracks_of(kind).next().unwrap();
        let clip = track.clips().iter().find(|c| c.timeline_end() == end);
        clip.unwrap_or_else(|| panic!("no {kind:?} ends at {end}"))
    }

    /// Cuts `film`, with the music under it.
    fn cut(&mut self, film: &Film, music: &[&str]) {
        let first = self
            .library
            .catalog
            .get(self.item(film.shots[0].name).id)
            .unwrap();
        let rate = crate::workspace::clip_rate(first.video().unwrap()).unwrap();
        assert_eq!(sequence_rate_for(rate), film.rate);
        self.apply(Edit::SetFrameRate { rate: film.rate });
        for take in &film.takes {
            let length = film.rate.time_of_frame(take.at.end - take.at.start);
            let marks = Marks {
                mark_in: Some(take.source_in),
                mark_out: Some(take.source_in + length),
            };
            self.append(film.shot(take).name, marks);
        }
        for name in music {
            self.append(name, Marks::default());
        }
        for (k, take) in film.takes.iter().enumerate() {
            if take.gray {
                let clip = self.clip_ending(TrackKind::Video, take.at.end);
                let gray = GradeParams {
                    saturation: 0.0,
                    ..GradeParams::default()
                };
                let edit = crate::grade::grade_edit(clip, &gray).unwrap();
                self.apply(edit);
            }
            let kind = match take.join {
                Join::Cut => continue,
                Join::SoundFirst => {
                    let heard = |t: &Take| film.shot(t).tone_hz > 0.0;
                    if heard(take) && heard(&film.takes[k - 1]) {
                        let clip = self.clip_ending(TrackKind::Audio, take.at.start).id;
                        self.apply(Edit::Roll {
                            clip,
                            delta: film.rate.time_of_frame(-AHEAD),
                            with_linked: false,
                        });
                    }
                    continue;
                }
                Join::Dissolve => TransitionKind::CrossDissolve,
                Join::Dip => TransitionKind::DipToBlack,
            };
            let clip = self.clip_ending(TrackKind::Video, take.at.start).id;
            let names = ErrorNames {
                project: &self.project,
                seq: 0,
                media: &self.media,
                linked_keys: "",
            };
            let plan = crate::transitions::plan_add(&names, &[clip], &kind, true).unwrap();
            assert_eq!(plan.notice, None, "room for a whole transition");
            self.apply(plan.edit);
        }
        for at in &film.title_at {
            let [start, length] = [at.start, at.end - at.start].map(|n| film.rate.time_of_frame(n));
            let title = crate::titles::title_generator(&film.title);
            let free = crate::titles::Onto::Free;
            let edit = crate::titles::placement(self.sequence(), free, start, title, length);
            self.apply(edit);
        }
    }

    fn save(&self, path: &Path) {
        let protected = crate::project_save::protected_paths(&self.project, []);
        crate::project_commands::write(&self.project, path, Expect::New, protected).unwrap();
    }

    /// Opens the project at `path` and reads its media; returns the files it can't find.
    fn open(path: &Path) -> (Desk, Vec<PathBuf>) {
        let opened = crate::project_commands::read_project(path, false).unwrap();
        let mut desk = Desk::new(opened.loaded.project);
        let files = desk
            .project
            .media()
            .iter()
            .map(|m| m.path.clone())
            .collect();
        let job = desk.library.read_sources(files).unwrap();
        let (_, missing) = desk.follow(job, false);
        (desk, missing)
    }

    /// Relinks everything Framecut finds by itself, as the review proposes it.
    fn relink(&mut self, project: &Path) {
        let lost = |m: &fc_timeline::MediaRef| LostSource {
            media: m.id(),
            path: m.path.clone(),
            identity: SavedSource::from_metadata(&m.metadata).identity,
        };
        let lost: Vec<LostSource> = self.project.media().iter().map(lost).collect();
        let importer = self.library.importer().clone();
        let cancel = AtomicBool::new(false);
        let found = crate::relink::search_likely(&importer, &lost, &[], Some(project), &cancel);
        let mut clips = HashMap::new();
        for (id, option) in found {
            assert!(option.identical, "{option:?}");
            clips.insert(id, importer.relink_clip(&option.path).unwrap());
        }
        assert_eq!(clips.len(), lost.len(), "every file is found");
        let refs = clips
            .iter()
            .map(|(id, clip)| crate::relink::relinked(self.project.media_ref(*id).unwrap(), clip));
        let refs = refs.collect();
        self.project.update_media("Relink media", refs).unwrap();
        for (id, clip) in clips {
            let m = self.project.media_ref(id).unwrap();
            let saved = SavedSource::from_metadata(&m.metadata);
            self.library.place(id, clip, saved);
            self.read(id);
        }
    }

    /// Presses Export, and waits for the end. `part`: the marked frames, if any are.
    fn export(
        &self,
        folder: &Path,
        name: &str,
        preset: Preset,
        part: Option<Range<i64>>,
    ) -> ExportEvent {
        let (catalog, profiles) = (&self.library.catalog, self.library.profiles());
        let sequence = Arc::new(self.sequence().clone());
        let marked = part.is_some();
        let range = match part {
            Some(p) => {
                let rate = sequence.frame_rate();
                rate.time_of_frame(p.start)..rate.time_of_frame(p.end)
            }
            None => Time::ZERO..sequence.duration(),
        };
        let request = Request {
            snapshot: Snapshot {
                file: 1,
                generation: 1,
                taken: "14:32".into(),
                range,
                sequence,
                marked,
                resolver: Arc::new(CatalogResolver::build(catalog, profiles, false)),
                media: Arc::new(crate::delivery::media_facts(
                    &self.project,
                    &self.media,
                    &self.library,
                )),
                protected: crate::project_save::protected_paths(&self.project, []).into(),
            },
            preset,
            folder: folder.to_path_buf(),
            name: name.into(),
            replace: None,
            reserved: Vec::new(),
        };
        let output = folder.join("unused.mov");
        let found = crate::export_run::refusals(&request, output, false, registry(), power());
        assert_eq!(found, []);
        let start = Start {
            request,
            protected: Arc::new([]),
            new_files: NewFiles::default(),
            current: None,
            providers: crate::export_providers(),
            profile: power(),
            share: Default::default(),
            launch: SMALL,
        };
        let (tx, events) = std::sync::mpsc::channel();
        let _running = crate::export_run::start(start, move |e| {
            let _ = tx.send(e);
        });
        let last = events.iter().last().expect("an export reports its end");
        match last {
            RunEvent::Export(end) => end,
            other => panic!("{other:?}"),
        }
    }
}

/// The platform's CPU export, of small pictures.
const SMALL: Launch = |mut job, context| {
    let rate = job.sequence.frame_rate();
    job.format = Some(prores(SIZE.0 as u32, SIZE.1 as u32, rate, REC709_LIMITED));
    ExportHandle::spawn(job, context, || Ok(CpuFrameRenderer::new(4)))
};

// ----- Looking at an export ------------------------------------------------------------------

/// Reads a decoded 10-bit 4:2:2 BT.709 picture as display RGB.
fn rgb(frame: &VideoFrame) -> impl Fn(usize, usize) -> Rgb + '_ {
    let FrameData::Cpu(planes) = &frame.data else {
        panic!("decoded in software")
    };
    assert_eq!((frame.width as usize, frame.height as usize), SIZE);
    assert_eq!(frame.layout.bit_depth, 10);
    let read = |plane: usize, x: usize, y: usize| {
        let row = &planes.plane(plane)[y * planes.stride(plane)..];
        f64::from(u16::from_le_bytes([row[2 * x], row[2 * x + 1]]))
    };
    move |x, y| {
        let l = (read(0, x, y) - 64.0) / 876.0;
        let cb = (read(1, x / 2, y) - 512.0) / 896.0;
        let cr = (read(2, x / 2, y) - 512.0) / 896.0;
        [
            l + 1.5748 * cr,
            l - 0.187_324 * cb - 0.468_124 * cr,
            l + 1.8556 * cb,
        ]
    }
}

/// Where a point of the output is in an upright picture fitted into it.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Spot {
    /// Beside the picture.
    Outside,
    /// In this block of the code.
    Block(usize),
    Band,
    Flash,
}

/// The [`Spot`] of a point, or nothing near an edge, where compression mixes what meets there.
fn spot(size: (usize, usize), x: f64, y: f64) -> Option<Spot> {
    const EDGE: f64 = 2.5;
    let height = SIZE.1 as f64;
    let width = height * size.0 as f64 / size.1 as f64;
    let left = (SIZE.0 as f64 - width) / 2.0;
    if x < left - 2.0 * EDGE || x > left + width + 2.0 * EDGE {
        return Some(Spot::Outside);
    }
    let x = x - left;
    let clear = |at: f64, from: f64, to: f64| at > from + EDGE && at < to - EDGE;
    let band = [BAND.0 * height, BAND.1 * height];
    if y < band[0] {
        let block = (width / COLUMNS as f64, band[0] / ROWS as f64);
        let (col, row) = ((x / block.0).floor(), (y / block.1).floor());
        let inside = clear(x, col * block.0, (col + 1.0) * block.0)
            && clear(y, row * block.1, (row + 1.0) * block.1)
            && clear(x, 0.0, width);
        return inside.then_some(Spot::Block(row as usize * COLUMNS + col as usize));
    }
    let spot = if y < band[1] { Spot::Band } else { Spot::Flash };
    let inside = clear(x, 0.0, width)
        && (clear(y, band[0], band[1]) || clear(y, band[1], height + 2.0 * EDGE));
    inside.then_some(spot)
}

/// Checks every picture of an export of `film`.
struct Look<'a> {
    film: &'a Film,
    title: TitleImage,
    /// Each file's [`Spot`]s of the points looked at.
    spots: Vec<Vec<Option<Spot>>>,
    points: Vec<(usize, usize)>,
    /// Where the title's letters are, with how white each point is.
    letters: Vec<((usize, usize), f64)>,
    /// The largest error of a dissolve's weight, and of a color.
    worst: (f64, f64),
}

impl<'a> Look<'a> {
    fn new(film: &'a Film) -> Look<'a> {
        let rows = (2..SIZE.1).step_by(4);
        let points: Vec<_> = rows
            .flat_map(|y| (2..SIZE.0).step_by(4).map(move |x| (x, y)))
            .collect();
        let of = |shot: &Shot| {
            let spot = |(x, y): &(usize, usize)| spot(shot.size, *x as f64 + 0.5, *y as f64 + 0.5);
            points.iter().map(spot).collect()
        };
        let [w, h] = [SIZE.0, SIZE.1].map(|v| v as u32);
        let title = fc_titles::render(&film.title, w, h, PixelFormat::Rgba16);
        let Pixels::Rgba16(pixels) = &title.pixels else {
            unreachable!("the format asked for")
        };
        let (left, top, across) = (title.x as usize, title.y as usize, title.width as usize);
        let white = pixels
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| f64::from(p[1]) / 65535.0);
        let letters: Vec<_> = white
            .enumerate()
            .map(|(n, white)| ((left + n % across, top + n / across), white))
            .filter(|(_, white)| *white > 0.7)
            .collect();
        assert!(letters.len() > 50, "a title large enough to see");
        Look {
            title,
            letters,
            spots: film.shots.iter().map(of).collect(),
            film,
            points,
            worst: (0.0, 0.0),
        }
    }

    /// Whether the title may draw at a point.
    fn is_titled(&self, (x, y): (usize, usize)) -> bool {
        let within =
            |v: usize, from: u32, size: u32| (from as usize..(from + size) as usize).contains(&v);
        within(x, self.title.x, self.title.width) && within(y, self.title.y, self.title.height)
    }

    /// Checks the picture `frame`, which is number `n` of the export and shows film frame `i`.
    fn check(&mut self, n: i64, i: i64, frame: &VideoFrame) {
        let film = self.film;
        let near = Time::from_seconds(Rational::new(1, 1000));
        let at = film.rate.time_of_frame(n);
        assert!(
            frame.pts - at < near && at - frame.pts < near,
            "frame {i} is at {}",
            frame.pts
        );
        let get = rgb(frame);
        let layers = film.shows(i);
        let titled = film.title_at.iter().find(|r| r.contains(&i));

        // Which pictures: by the blocks, if one is alone.
        if let [(take, n, weight)] = layers[..]
            && weight == 1.0
        {
            let mut sums = [(0.0, 0.0); BITS];
            for (p, spot) in self.points.iter().zip(&self.spots[take.shot]) {
                if let Some(Spot::Block(b)) = spot {
                    sums[*b].0 += get(p.0, p.1)[1];
                    sums[*b].1 += 1.0;
                }
            }
            let code = sums
                .iter()
                .fold(0usize, |c, (sum, n)| c << 1 | usize::from(sum / n > 0.5));
            let (id, picture) = (code >> 16 & 63, code & 0xffff);
            let shot = film.shot(take);
            assert_eq!(code >> 22, 0b10, "frame {i} shows no source");
            assert_eq!(
                (id, picture as i64),
                (shot.id, n),
                "frame {i} shows {}",
                shot.name
            );
        }

        // The colors, and how much of each layer explains them best (by least squares).
        let mut sums = [0.0; 5];
        for (p, point) in self.points.iter().enumerate() {
            if titled.is_some() && self.is_titled(*point) {
                continue;
            }
            let mut want = [0.0; 3];
            let mut clear = true;
            let mut parts = [[0.0; 3]; 2];
            for (l, (take, n, weight)) in layers.iter().enumerate() {
                let shot = film.shot(take);
                let shown = match self.spots[take.shot][p] {
                    None => {
                        clear = false;
                        break;
                    }
                    Some(Spot::Outside) => [0.0; 3],
                    Some(Spot::Block(b)) => [f64::from(u8::from(shot.bit(*n, b))); 3],
                    Some(Spot::Band) if take.gray => {
                        // Only that it is gray: how light is the grade's own test's concern.
                        let c = get(point.0, point.1);
                        let spread = (c[0] - c[1]).abs().max((c[2] - c[1]).abs());
                        let neutral = layers.len() > 1 || spread < 0.03;
                        assert!(neutral, "frame {i} is not graded: {c:.3?}");
                        clear = false;
                        break;
                    }
                    Some(Spot::Band) => shot.color,
                    Some(Spot::Flash) => shot.at(*n, 0.5, 0.9),
                };
                parts[l] = shown;
                want = [0, 1, 2].map(|c| want[c] + shown[c] * weight);
            }
            if !clear {
                continue;
            }
            let got = get(point.0, point.1);
            let off = (0..3).map(|c| (got[c] - want[c]).abs()).fold(0.0, f64::max);
            assert!(
                off < 0.1,
                "frame {i} at {point:?}: {got:.3?} for {want:.3?}"
            );
            self.worst.1 = self.worst.1.max(off);
            for (c, got) in got.into_iter().enumerate() {
                let (a, b) = (parts[0][c], parts[1][c]);
                for (sum, v) in sums.iter_mut().zip([a * a, a * b, b * b, a * got, b * got]) {
                    *sum += v;
                }
            }
        }
        if let [(_, _, a), (_, _, b)] = layers[..] {
            let [aa, ab, bb, ag, bg] = sums;
            let det = aa * bb - ab * ab;
            let got = [(bb * ag - ab * bg) / det, (aa * bg - ab * ag) / det];
            for (got, want) in got.into_iter().zip([a, b]) {
                let off = (got - want).abs();
                // Less than half a frame of a transition.
                assert!(off < 0.5 / 24.0, "frame {i}: {got} of a layer, for {want}");
                self.worst.0 = self.worst.0.max(off);
            }
        }
        // The title is there while it isn't fading.
        if let Some(r) = titled
            && (r.start + 6..r.end - 6).contains(&i)
        {
            let sum: f64 = self.letters.iter().map(|((x, y), _)| get(*x, *y)[1]).sum();
            let want: f64 = self.letters.iter().map(|(_, white)| white).sum();
            assert!(
                sum > want * 0.85,
                "frame {i}: no title ({sum:.1} of {want:.1})"
            );
        }
    }
}

/// Checks the pictures of the export at `path` of the frames `part` of `film`.
fn check_pictures(film: &Film, part: Range<i64>, path: &Path) {
    let mut look = Look::new(film);
    let mut frames = 0;
    for frame in synthetic::decoded(path) {
        look.check(frames, part.start + frames, &frame);
        frames += 1;
    }
    assert_eq!(frames, part.end - part.start);
    let (weight, color) = look.worst;
    eprintln!("{frames} pictures; largest errors: weight {weight:.4}, color {color:.3}");
}

fn check_sound(film: &Film, path: &Path, music: &[(f64, i64)]) {
    let sound = synthetic::sound(path);
    let time = |i: i64| film.rate.time_of_frame(i).as_secs_f64();
    let end = time(film.frames());
    let length = sound.len() as f64 / f64::from(SOUND.sample_rate);
    assert!(
        (length - end).abs() < 0.03,
        "{length} s of sound for {end} s"
    );
    let fades: Vec<_> = film
        .fades()
        .iter()
        .map(|r| (time(r.start), time(r.end)))
        .collect();
    let steady = |from: f64, to: f64| !fades.iter().any(|(a, b)| from < *b && to > *a);
    // Whole waves of every tone fit in a tenth of a second.
    let tone = |hz: f64, at: f64| {
        let from = (at * f64::from(SOUND.sample_rate)) as usize;
        amplitude(&sound[from..from + 4800], hz)
    };

    // Each shot's own tone, and nobody else's.
    for (take, r) in film.heard() {
        let shot = film.shot(take);
        for i in [r.start, (r.start + r.end) / 2, r.end - 3] {
            let at = time(i) + 0.002;
            if at + 0.1 > time(r.end) || !steady(at, at + 0.1) {
                continue;
            }
            let level = tone(shot.tone_hz, at);
            assert!(
                (level - TONE).abs() < 0.01,
                "{} at {at:.3} s: {level}",
                shot.name
            );
            for other in film
                .shots
                .iter()
                .filter(|s| s.id != shot.id && s.tone_hz > 0.0)
            {
                let level = tone(other.tone_hz, at);
                assert!(level < 0.01, "{} sounds at {at:.3} s: {level}", other.name);
            }
        }
    }
    let mut from = 0.0;
    for (hz, seconds) in music {
        let to = (from + *seconds as f64).min(end);
        for at in [from + 0.1, (from + to) / 2.0, to - 0.2] {
            let level = tone(*hz, at);
            assert!((level - 0.1).abs() < 0.01, "music at {at:.3} s: {level}");
        }
        from = to;
    }

    // The clicks: heard exactly while the flash of the picture shows, whatever the file's rate.
    let mut want: Vec<(f64, f64)> = Vec::new();
    for (take, r) in film.heard() {
        let start = film.rate.time_of_frame(take.at.start);
        for (on, off) in film.shot(take).flash_times() {
            let on = (start + on - take.source_in)
                .as_secs_f64()
                .max(time(r.start));
            let off = (start + off - take.source_in)
                .as_secs_f64()
                .min(time(r.end));
            match want.last_mut() {
                Some(last) if on < off && on - last.1 < 0.01 => last.1 = off,
                _ if on < off => want.push((on, off)),
                _ => {}
            }
        }
    }
    let (window, step) = (240, 48);
    let mut got: Vec<(f64, f64)> = Vec::new();
    for s in (0..sound.len() - window).step_by(step) {
        if amplitude(&sound[s..s + window], CLICK_HZ) < CLICK / 2.0 {
            continue;
        }
        // Half the window is inside the click by then.
        let at = (s + window / 2) as f64 / f64::from(SOUND.sample_rate);
        match got.last_mut() {
            Some(last) if at - last.1 < 0.01 => last.1 = at,
            _ => got.push((at, at)),
        }
    }
    // One a cut left only a sliver of is too short to measure, but still no click of its own.
    let outside = |(a, b): &(f64, f64)| steady(a - 0.05, b + 0.05);
    let clear = |w: &&(f64, f64)| w.1 - w.0 > 0.015 && outside(w);
    let meets = |w: &(f64, f64), g: &(f64, f64)| g.0 < w.1 + 0.006 && g.1 > w.0 - 0.006;
    let (mut wrong, mut worst, mut heard) = (Vec::new(), 0.0f64, 0);
    for w in want.iter().filter(clear) {
        let clicks: Vec<_> = got.iter().filter(|g| meets(w, g)).collect();
        let off = match clicks[..] {
            [g] => (w.0 - g.0).abs().max((w.1 - g.1).abs()),
            _ => f64::INFINITY,
        };
        if off < 0.006 {
            (worst, heard) = (worst.max(off), heard + 1);
        } else {
            wrong.push(format!("{clicks:.4?} for the flash at {w:.4?}"));
        }
    }
    for g in got.iter().filter(|g| outside(g)) {
        if !want.iter().any(|w| meets(w, g)) {
            wrong.push(format!("a click at {g:.4?} without a flash"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    assert!(heard * 3 > film.takes.len(), "enough to tell: {heard}");
    eprintln!("{heard} clicks, off by {:.1} ms at most", worst * 1000.0);
}

/// Every file below `dir` with its content.
fn contents(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(contents(&path));
        } else {
            out.push((path.clone(), std::fs::read(&path).unwrap()));
        }
    }
    out.sort();
    out
}

/// Files and folders below `dir` that something here still has open. Windows refuses to rename
/// a folder with one, so a test that does fails there by chance; Linux lists them.
fn still_open(dir: &Path) -> Vec<PathBuf> {
    let Ok(open) = std::fs::read_dir("/proc/self/fd") else {
        return Vec::new();
    };
    open.filter_map(|fd| std::fs::read_link(fd.ok()?.path()).ok())
        .filter(|path| path.starts_with(dir))
        .collect()
}

fn finished(end: ExportEvent) -> ExportReport {
    match end {
        ExportEvent::Finished(report) => *report,
        other => panic!("{other:?}"),
    }
}

/// Imports a card with `seconds` in every file, makes a film of `count` shots from it, and
/// checks its exports with `preset`, [`SMALL`]: all of it `times` over, then a marked part.
fn make_a_film(dir: &Path, seconds: i64, count: usize, preset: Preset, times: usize) {
    let started = Instant::now();
    let step = |what: &str| eprintln!("{:6.1?} {what}", started.elapsed());
    let film = Film::new(reel::shots(seconds), seconds, count);
    let length = film.rate.time_of_frame(film.frames()).seconds();
    let card = dir.join("Card 1 – été 🎬");
    std::fs::create_dir_all(&card).unwrap();
    reel::write_all(&film.shots, &card);
    // Two songs that cover the film together, one as a WAV at a CD's rate, one as AAC.
    let first = (length / Rational::from_int(2)).floor();
    let second = length.floor() - first;
    synthetic::wav(&card.join("Theme.wav"), 44_100, first as u32, 250.0);
    reel::aac_music(&card.join("Song.m4a"), second, 330.0);
    let originals = contents(&card);
    step("footage");

    let mut desk = Desk::new(crate::demo::empty());
    let job = desk.library.import(vec![card.clone()]);
    let (summary, failed) = desk.follow(job, true);
    assert_eq!(failed, [""; 0].map(PathBuf::from));
    assert_eq!((summary.clips, summary.verified), (film.shots.len() + 2, 2));
    step("import");

    let empty = desk.sequence().clone();
    desk.cut(&film, &["Theme.wav", "Song.m4a"]);
    assert_eq!(desk.sequence().frames(), film.frames());
    let cut = desk.sequence().clone();
    let mut steps = 0;
    while desk.project.undo() {
        steps += 1;
    }
    assert!(steps > film.takes.len());
    assert_eq!(*desk.sequence(), empty, "undone to the start");
    while desk.project.redo() {}
    assert_eq!(*desk.sequence(), cut, "and all back");
    let project = dir.join("Film.framecut");
    desk.save(&project);
    drop(desk);
    step("cut and saved");

    // The card is copied into another folder; the project opens without its media.
    let moved = dir.join("Projekte").join("Card 1 – été 🎬");
    std::fs::create_dir_all(moved.parent().unwrap()).unwrap();
    // An import has closed its files when it says it is finished, so nothing holds the card.
    assert_eq!(still_open(dir), [""; 0].map(PathBuf::from));
    std::fs::rename(&card, &moved).unwrap();
    let project = {
        let to = dir.join("Projekte").join("Film.framecut");
        std::fs::rename(project, &to).unwrap();
        to
    };
    let (mut desk, missing) = Desk::open(&project);
    assert_eq!(*desk.sequence(), cut, "saved and read as it was");
    assert_eq!(missing.len(), film.shots.len() + 2);
    desk.relink(&project);
    assert_eq!(*desk.sequence(), cut, "relinking edits nothing");
    step("reopened and relinked");

    // All of it, and a marked part, each under the next free name: from inside one transition
    // over a few cuts.
    let all = 0..film.frames();
    let part = film.takes[2].at.start - HALF / 2..film.takes[5].at.start + 5;
    let exports = std::iter::repeat_n(None, times).chain([Some(part)]);
    for (i, marks) in exports.enumerate() {
        let report = finished(desk.export(dir, "Film", preset, marks.clone()));
        let name = match i {
            0 => "Film".to_string(),
            i => format!("Film ({})", i + 1),
        };
        assert_eq!(report.output.with_extension(""), dir.join(name));
        let part = marks.clone().unwrap_or(all.clone());
        assert_eq!(report.frames, (part.end - part.start) as u64);
        let proxy = report.decode.iter().find(|d| d.contains("Proxy"));
        assert_eq!(proxy, None);
        step("exported");
        assert_eq!(still_open(dir), [""; 0].map(PathBuf::from), "all closed");
        check_pictures(&film, part, &report.output);
        if marks.is_none() {
            check_sound(&film, &report.output, &[(250.0, first), (330.0, second)]);
        }
        step("checked");
    }
    let now = contents(&moved);
    assert_eq!(now.len(), originals.len());
    for ((path, now), (_, before)) in now.iter().zip(&originals) {
        assert!(now == before, "{} is unchanged", path.display());
    }
}

#[test]
fn a_film_from_a_mixed_card_exports_as_it_was_cut() {
    let dir = TempDir::new("film");
    make_a_film(dir.path(), 7, 12, Preset::MasterProRes422Hq, 1);
}

/// The checks are only worth something if a film that is wrong fails them: here a right one is
/// held against lists with one mistake each.
#[test]
fn the_checks_notice_every_kind_of_mistake() {
    let dir = TempDir::new("film-checks");
    let card = dir.path().join("Card");
    std::fs::create_dir_all(&card).unwrap();
    let seconds = 5;
    let mut shots = reel::shots(seconds);
    shots.truncate(4);
    let film = || Film::new(shots.clone(), seconds, 4);
    let right = film();
    reel::write_all(&right.shots, &card);
    let mut desk = Desk::new(crate::demo::empty());
    let job = desk.library.import(vec![card]);
    desk.follow(job, true);
    desk.cut(&right, &[]);
    let preset = Preset::MasterProRes422Hq;
    let path = finished(desk.export(dir.path(), "Film", preset, None)).output;
    let pictures = |film: &Film| check_pictures(film, 0..film.frames(), &path);
    let sound = |film: &Film| check_sound(film, &path, &[]);
    pictures(&right);
    sound(&right);

    let complaint = |check: &dyn Fn(&Film), change: &dyn Fn(&mut Film)| {
        let mut wrong = film();
        change(&mut wrong);
        let run = std::panic::AssertUnwindSafe(|| check(&wrong));
        match std::panic::catch_unwind(run) {
            Ok(()) => "nothing".to_string(),
            Err(e) => *e.downcast::<String>().expect("a message"),
        }
    };
    let expect = |what: &str, found: String, words: &str| {
        assert!(found.contains(words), "{what}: {found}");
    };
    let one = right.rate.time_of_frame(1);
    assert_eq!(right.takes[2].join, Join::Dissolve);
    assert_eq!(right.takes[3].join, Join::SoundFirst);
    for k in 0..4 {
        let late = |f: &mut Film| f.takes[k].source_in += one;
        // Inside a dissolve the mixed colors are off, elsewhere the picture is another one.
        expect("the next picture", complaint(&pictures, &late), "frame ");
        expect("sound a frame off", complaint(&sound, &late), "flash");
    }
    let swapped = |f: &mut Film| {
        let shot = f.takes[0].shot;
        f.takes[0].shot = std::mem::replace(&mut f.takes[1].shot, shot);
    };
    expect("swapped clips", complaint(&pictures, &swapped), " shows ");
    expect("swapped sound", complaint(&sound, &swapped), ".MOV at ");
    let cut = |f: &mut Film| f.takes[2].join = Join::Cut;
    expect("no dissolve", complaint(&pictures, &cut), "frame ");
    let dip = |f: &mut Film| f.takes[2].join = Join::Dip;
    expect("another transition", complaint(&pictures, &dip), "frame ");
    let together = |f: &mut Film| f.takes[3].join = Join::Cut;
    expect(
        "sound with its picture",
        complaint(&sound, &together),
        "at ",
    );
    assert!(right.takes[1].gray && !right.takes[0].gray);
    let color = |f: &mut Film| f.takes[1].gray = false;
    expect("a grade", complaint(&pictures, &color), " at (");
    let gray = |f: &mut Film| f.takes[0].gray = true;
    expect("no grade", complaint(&pictures, &gray), "not graded");
    let untitled = |f: &mut Film| f.title_at.clear();
    expect("a title", complaint(&pictures, &untitled), " at (");
    let later = |f: &mut Film| f.title_at[0] = 90..138;
    expect("no title yet", complaint(&pictures, &later), "frame ");
    let titled = |f: &mut Film| f.title_at.push(90..138);
    expect("no second title", complaint(&pictures, &titled), "no title");
}

/// Files as a bad card, a full disk or an interrupted copy leave them: what can be used is
/// imported and says what is missing, what can't is listed, and nothing stands in for what was
/// lost.
#[test]
fn a_card_with_broken_files_imports_what_is_left_of_it() {
    let dir = TempDir::new("broken");
    let card = dir.path().join("Card");
    std::fs::create_dir_all(&card).unwrap();
    let mut whole = reel::shots(4).swap_remove(6);
    whole.index_first = true;
    let long_name = format!("{}.mov", "Größe 🎬 ".repeat(14));
    whole.write(&card.join(&long_name));
    let path = card.join("half.mov");
    reel::half_copied(&card.join(&long_name), &path, 0.6);
    let mut camera = whole.clone();
    camera.index_first = false;
    let recorded = dir.path().join("recorded.mov");
    camera.write(&recorded);
    reel::half_copied(&recorded, &card.join("no index.mov"), 0.6);
    std::fs::write(card.join("empty.mov"), b"").unwrap();
    std::fs::write(
        card.join("page.mov"),
        b"<!doctype html><p>Sign in to download",
    )
    .unwrap();

    let mut desk = Desk::new(crate::demo::empty());
    let job = desk.library.import(vec![card.clone()]);
    let (summary, mut failed) = desk.follow(job, true);
    failed.sort();
    let broken = ["empty.mov", "no index.mov", "page.mov"].map(|n| card.join(n));
    assert_eq!((summary.clips, failed), (2, broken.to_vec()));

    assert_eq!(desk.item(&long_name).duration, Some(whole.end()));
    assert_eq!(desk.item(&long_name).incomplete, None);
    let half = desk.item("half.mov");
    let left = half.duration.unwrap();
    assert!(
        left > Time::from_secs_int(1) && left < Time::from_secs_int(3),
        "{left}"
    );
    let incomplete = half.incomplete.expect("the browser says it is incomplete");
    assert_eq!(
        (incomplete.until, incomplete.whole),
        (left, Some(whole.end()))
    );
    assert!(!incomplete.only_sound);

    // All that is left goes into a film, which exports; the rest can't even be reached.
    desk.apply(Edit::SetFrameRate {
        rate: FrameRate::FPS_24,
    });
    desk.append("half.mov", Marks::default());
    let frames = desk.sequence().frames();
    assert_eq!(
        frames,
        FrameRate::FPS_24.frame_at(left, fc_core::Rounding::Down)
    );
    let clip = desk.clip_ending(TrackKind::Video, frames).id;
    let longer = Edit::Trim {
        clip,
        edge: fc_timeline::Edge::Out,
        delta: Time::from_secs_int(1),
        with_linked: true,
    };
    assert!(desk.project.apply(0, longer).is_err());
    let report = finished(desk.export(dir.path(), "Left", Preset::MasterProRes422Hq, None));
    assert_eq!(report.frames, frames as u64);
    let film = Film {
        takes: vec![Take {
            shot: 0,
            at: 0..frames,
            source_in: Time::ZERO,
            join: Join::Cut,
            gray: false,
        }],
        shots: vec![whole],
        rate: FrameRate::FPS_24,
        title: TitleSpec::new(Template::LowerThird, ["Unused title", "Never shown"]),
        title_at: Vec::new(),
    };
    check_pictures(&film, 0..frames, &report.output);
}

/// The release gate's film. Takes minutes: run it before a release.
#[test]
#[ignore = "makes a film of ten minutes, exports and checks it twice"]
fn a_film_of_ten_minutes_exports_as_it_was_cut() {
    let dir = TempDir::new("ten-minutes");
    // Whether it fits on the disk is judged by the preset's size, not by [`SMALL`]'s.
    make_a_film(dir.path(), 40, 258, Preset::Share1080pH264, 2);
}

/// Leaves the card in the folder `FRAMECUT_SAMPLES`, to look at the app with it.
#[test]
#[ignore = "writes footage to the folder in FRAMECUT_SAMPLES"]
fn write_a_shoot() {
    let Some(dir) = std::env::var_os("FRAMECUT_SAMPLES").map(PathBuf::from) else {
        eprintln!("skipping: FRAMECUT_SAMPLES names no folder");
        return;
    };
    reel::write_all(&reel::shots(12), &dir);
    synthetic::wav(&dir.join("Theme.wav"), 44_100, 60, 250.0);
    reel::aac_music(&dir.join("Song.m4a"), 60, 330.0);
}
