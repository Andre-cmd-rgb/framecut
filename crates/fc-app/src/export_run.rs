//! Runs one export: the only module that starts `fc-export` jobs.
//!
//! [`start`] takes an export whose turn has come and does the rest on a thread of its own:
//! checks it once more (the disk, the originals and the name may have changed while it
//! waited), starts the job and passes on what it reports, the end included, whatever
//! happened to the job's thread. The workspace keeps the [`Running`] to cancel it, and to
//! wait a moment for it when Framecut has to end.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use fc_core::MediaId;
use fc_export::{
    CancelToken, ExportContext, ExportEvent, ExportFiles, ExportHandle, ExportJob, ExportShare,
    MayReplace, PresetStatus, ProblemKind,
};
use fc_media::ProviderRegistry;
use fc_platform::FileId;
use fc_playback::{AudioSource, ResolvedSource, SourceResolver};
use fc_power::{PowerProfile, PreviewCeiling};

use crate::delivery::cannot_write;
use crate::export_checks::{
    CheckCache, Checked, MediaFacts, Problem, Request, Snapshot, check, is_protected,
};

/// Creating, naming, comparing and removing files the way this platform does it safely.
const PLATFORM_FILES: ExportFiles = ExportFiles {
    create_held: fc_platform::create_held,
    release: fc_platform::release_hold,
    rename: fc_platform::rename_checked,
    same_file: |a, b| Ok(FileId::of_path(a)? == FileId::of_path(b)?),
    remove_unused: fc_platform::remove_unused,
    maker: fc_platform::user_on_machine,
    free_space: fc_platform::free_space,
    largest_file: fc_platform::largest_file,
};

/// Starts a job with the renderer of this platform (`platform.rs`), or of a test.
pub type Launch = fn(ExportJob, ExportContext) -> ExportHandle;

/// The snapshot's project as it is now, if it is still open.
#[derive(Debug, Clone)]
pub struct Current {
    pub resolver: Arc<dyn SourceResolver>,
    pub media: Arc<HashMap<MediaId, MediaFacts>>,
}

/// Files that became part of a project while exports wait and run: none of them is replaced,
/// not even one the user said to replace before it was footage. Clones share the list.
#[derive(Debug, Clone, Default)]
pub struct NewFiles(Arc<Mutex<HashSet<PathBuf>>>);

impl NewFiles {
    fn files(&self) -> MutexGuard<'_, HashSet<PathBuf>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn add(&self, files: &[PathBuf]) {
        self.files().extend(files.iter().cloned());
    }

    fn list(&self) -> Vec<PathBuf> {
        self.files().iter().cloned().collect()
    }
}

/// An export whose turn has come.
#[derive(Debug, Clone)]
pub struct Start {
    pub request: Request,
    /// The files of the project that is open now, whichever it is: never written either.
    pub protected: Arc<[PathBuf]>,
    /// Those a project got since the export was asked for, or gets while it runs.
    pub new_files: NewFiles,
    pub current: Option<Current>,
    pub providers: ProviderRegistry,
    pub profile: PowerProfile,
    /// What it may use while it runs.
    pub share: ExportShare,
    pub launch: Launch,
}

/// What a started export reports. The last one is an `Export` event that ends it.
#[derive(Debug)]
pub enum RunEvent {
    /// The file it writes, decided now that it starts.
    Output(PathBuf),
    Export(ExportEvent),
}

impl RunEvent {
    /// It ended: nothing is reported after this.
    pub fn is_last(&self) -> bool {
        use ExportEvent::{Cancelled, Failed, Finished};
        matches!(self, RunEvent::Export(Finished(_) | Failed(_) | Cancelled))
    }
}

/// Sources that can't be used the way the snapshot has them (offline, or another file took
/// their place) but were relinked since or are back come from the open project; everything else
/// is the snapshot's, colors included.
#[derive(Debug)]
struct Relinked {
    taken: Arc<dyn SourceResolver>,
    now: Arc<dyn SourceResolver>,
    back: HashSet<MediaId>,
}

impl Relinked {
    fn of(&self, media: MediaId) -> &dyn SourceResolver {
        if self.back.contains(&media) {
            &*self.now
        } else {
            &*self.taken
        }
    }
}

impl SourceResolver for Relinked {
    fn preview(&self, media: MediaId, ceiling: PreviewCeiling) -> Option<ResolvedSource> {
        self.of(media).preview(media, ceiling)
    }

    fn original(&self, media: MediaId) -> Option<ResolvedSource> {
        self.of(media).original(media)
    }

    fn audio(&self, media: MediaId, original: bool) -> Option<AudioSource> {
        self.of(media).audio(media, original)
    }

    fn name(&self, media: MediaId) -> Option<String> {
        self.of(media).name(media)
    }

    fn unsupported_color(&self, media: MediaId) -> Option<String> {
        self.of(media).unsupported_color(media)
    }
}

/// `snapshot` with the sources it couldn't use replaced by the ones the open project has for
/// them by now.
fn with_relinked(snapshot: &mut Snapshot, now: &Current) {
    let mut media = (*snapshot.media).clone();
    let mut back = HashSet::new();
    for (id, facts) in &mut media {
        if !facts.is_usable()
            && let Some(found) = now.media.get(id)
            && found.is_usable()
        {
            *facts = found.clone();
            back.insert(*id);
        }
    }
    if !back.is_empty() {
        snapshot.media = Arc::new(media);
        snapshot.resolver = Arc::new(Relinked {
            taken: Arc::clone(&snapshot.resolver),
            now: Arc::clone(&now.resolver),
            back,
        });
    }
}

#[derive(Default)]
struct Control {
    /// Cancelled, maybe before there was a job to tell.
    cancelled: bool,
    job: Option<CancelToken>,
    /// Its threads ended and its temporary file is gone.
    stopped: bool,
}

#[derive(Default)]
struct Shared {
    control: Mutex<Control>,
    stopped: Condvar,
}

impl Shared {
    fn control(&self) -> MutexGuard<'_, Control> {
        self.control.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// An export that was started.
pub struct Running(Arc<Shared>);

impl std::fmt::Debug for Running {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let stopped = self.0.control().stopped;
        f.debug_struct("Running")
            .field("stopped", &stopped)
            .finish()
    }
}

impl Running {
    /// Stops at the next frame and deletes the unfinished file. Returns at once; the export
    /// reports when it stopped.
    pub fn cancel(&self) {
        let mut control = self.0.control();
        control.cancelled = true;
        if let Some(job) = &control.job {
            job.cancel();
        }
    }

    /// Waits until its threads ended and its unfinished file is gone, `limit` at most.
    /// Returns whether they did. For when Framecut has to end right now.
    pub fn wait(&self, limit: Duration) -> bool {
        let (control, _) = self
            .0
            .stopped
            .wait_timeout_while(self.0.control(), limit, |c| !c.stopped)
            .unwrap_or_else(|e| e.into_inner());
        control.stopped
    }
}

/// Says that the export stopped, however its thread ends.
struct Stopped(Arc<Shared>);

impl Drop for Stopped {
    fn drop(&mut self) {
        self.0.control().stopped = true;
        self.0.stopped.notify_all();
    }
}

/// Starts the export on its own thread, which calls `report` with everything it reports.
pub fn start(start: Start, report: impl Fn(RunEvent) + Send + 'static) -> Running {
    let shared = Arc::new(Shared::default());
    let running = Running(Arc::clone(&shared));
    let report = Arc::new(Mutex::new(report));
    let tell = {
        let report = Arc::clone(&report);
        move |e: RunEvent| (report.lock().unwrap_or_else(|e| e.into_inner()))(e)
    };
    let spawned = std::thread::Builder::new()
        .name("framecut-export-start".into())
        .spawn({
            let shared = Arc::clone(&shared);
            move || {
                let _stopped = Stopped(Arc::clone(&shared));
                let end = run(start, &shared, &tell);
                tell(RunEvent::Export(end));
            }
        });
    if let Err(e) = spawned {
        shared.control().stopped = true;
        let report = report.lock().unwrap_or_else(|e| e.into_inner());
        report(RunEvent::Export(ExportEvent::Failed(format!(
            "the export could not start: {e}"
        ))));
    }
    running
}

/// `request` for `fc-export`, writing `output`. `new_files`: see [`Start`].
fn job(
    request: &Request,
    output: PathBuf,
    replaces: bool,
    new_files: NewFiles,
    providers: ProviderRegistry,
    profile: PowerProfile,
    share: ExportShare,
) -> (ExportJob, ExportContext) {
    let snapshot = &request.snapshot;
    let mut job = ExportJob::new(
        Arc::clone(&snapshot.sequence),
        snapshot.range.clone(),
        request.preset,
        output,
    );
    // The film may take hours: whoever takes the name meanwhile keeps it, and the film goes
    // next to it.
    job.or_next_name = true;
    job.overwrite = replaces;
    job.may_replace = request.replace.clone().map(|found| {
        MayReplace::new(move |path: &Path| {
            found.is_at(path) && !is_protected(path, &new_files.list())
        })
    });
    job.protected = snapshot.protected.to_vec();
    let context = ExportContext {
        providers,
        resolver: Arc::clone(&snapshot.resolver),
        files: PLATFORM_FILES,
        profile,
        excluded_encoders: Vec::new(),
        share,
        threads: None,
    };
    (job, context)
}

/// What else would stop `request` when [`check`] found nothing: `fc-export` goes through the
/// whole range the way the export will and finds clips longer than their file, effects this
/// version can't apply, or that no encoder works. It opens every original the range uses, so
/// this is for a press of the button, off the UI thread.
pub fn refusals(
    request: &Request,
    output: PathBuf,
    replaces: bool,
    providers: ProviderRegistry,
    profile: PowerProfile,
) -> Vec<Problem> {
    let new = NewFiles::default();
    let share = ExportShare::default();
    let (job, context) = job(request, output, replaces, new, providers, profile, share);
    match fc_export::preflight(&job, &context, &CancelToken::new()) {
        Ok(found) => {
            let text = |p: &fc_export::Problem| {
                let encoder =
                    (p.kind == ProblemKind::Encoder).then(|| no_encoder(request, &context));
                Problem::Refused(encoder.flatten().unwrap_or_else(|| p.to_string()))
            };
            found.problems.iter().map(text).collect()
        }
        // Only a cancel ends it early, and nobody has this token.
        Err(e) => vec![Problem::Refused(e.to_string())],
    }
}

/// Why no encoder of this machine writes what `request` asks for, for the user. What each
/// encoder said goes to the log.
fn no_encoder(request: &Request, context: &ExportContext) -> Option<String> {
    let (preset, rate) = (request.preset, request.snapshot.sequence.frame_rate());
    let video = preset.writer_spec(rate).video;
    let prefs = context.encode_preferences();
    let status = PresetStatus {
        preset,
        probe: context.providers.probe_encoder(&video, &prefs),
    };
    if status.is_available() {
        return None;
    }
    log::warn!("{preset} can't be exported here: {}", status.reason());
    Some(cannot_write(&status, rate))
}

/// Checks and runs the export; returns how it ended.
fn run(start: Start, shared: &Shared, tell: &dyn Fn(RunEvent)) -> ExportEvent {
    let Start {
        mut request,
        protected,
        new_files,
        current,
        providers,
        profile,
        share,
        launch,
    } = start;
    let mut files: Vec<PathBuf> = request.snapshot.protected.to_vec();
    files.extend(protected.iter().cloned());
    files.extend(new_files.list());
    files.sort();
    files.dedup();
    request.snapshot.protected = files.into();
    if let Some(now) = &current {
        with_relinked(&mut request.snapshot, now);
    }

    let checked = check(&request, &mut CheckCache::default(), true);
    let (output, replaces) = match checked {
        Checked {
            output: Some(output),
            replaces,
            ref problems,
            ..
        } if problems.is_empty() => (output, replaces),
        Checked { problems, .. } => {
            let texts: Vec<String> = problems.iter().map(Problem::text).collect();
            log::warn!("the export did not start: {}", texts.join(" "));
            let first = problems.first().unwrap_or(&Problem::Folder);
            return ExportEvent::Failed(first.text());
        }
    };
    tell(RunEvent::Output(output.clone()));

    let (job, context) = job(
        &request, output, replaces, new_files, providers, profile, share,
    );
    if let Some(why) = no_encoder(&request, &context) {
        if shared.control().cancelled {
            return ExportEvent::Cancelled;
        }
        return ExportEvent::Failed(why);
    }
    let handle = {
        // Held while the job starts, so a cancel comes either before it or reaches it.
        let mut control = shared.control();
        if control.cancelled {
            return ExportEvent::Cancelled;
        }
        let handle = launch(job, context);
        control.job = Some(handle.cancel_token());
        handle
    };
    let mut end = None;
    for event in handle.events().iter() {
        match event {
            ExportEvent::Finished(_) | ExportEvent::Failed(_) | ExportEvent::Cancelled => {
                end = Some(event);
            }
            event => tell(RunEvent::Export(event)),
        }
    }
    // The end is passed on only once the job's thread is gone too.
    let result = handle.wait();
    end.unwrap_or_else(|| {
        log::error!(
            "the export's thread ended without a word: {:?}",
            result.err()
        );
        ExportEvent::Failed("The export stopped unexpectedly.".into())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::export_checks::{Found, Known};
    use crate::testing::{TempDir, registry};
    use fc_core::{FrameRate, Time};
    use fc_export::{FrameRenderer, PARTIAL_MARKER, Preset};
    use fc_power::{MachineInfo, PowerObservation, UserOverride, decide};
    use fc_timeline::Project;
    use std::path::Path;
    use std::sync::mpsc::{Receiver, channel};

    /// Frames without a clip are black and never reach the renderer: an empty timeline is
    /// enough to run a whole export, encoder, checks and publishing included.
    const LAUNCH: Launch = |job, context| ExportHandle::spawn(job, context, || Ok(Black));
    /// Draws nothing, as nothing has to be drawn.
    struct Black;

    impl FrameRenderer for Black {
        fn device(&self) -> Option<Arc<dyn fc_media::GpuDevice>> {
            None
        }
        fn begin_plan(&mut self, _: &fc_playback::plan::FramePlan<'_>) -> Result<(), String> {
            Err("nothing should be drawn".into())
        }
        fn finish(&mut self, _: &mut Vec<u16>) -> Result<(), String> {
            Err("nothing was drawn".into())
        }
        fn describe(&self) -> String {
            "black".into()
        }
    }

    const NEVER: Launch = |_, _| panic!("nothing should start");

    fn request(folder: &Path, frames: i64) -> Request {
        let mut project = Project::new();
        project.add_sequence("Cut", FrameRate::FPS_24);
        Request {
            snapshot: Snapshot {
                file: 1,
                generation: 1,
                taken: "14:32".into(),
                sequence: Arc::new(project.sequence(0).unwrap().clone()),
                range: Time::ZERO..FrameRate::FPS_24.time_of_frame(frames),
                marked: true,
                resolver: Arc::new(crate::resolver::CatalogResolver::default()),
                media: Arc::default(),
                protected: Arc::new([]),
            },
            preset: Preset::MasterProRes422Hq,
            folder: folder.to_path_buf(),
            name: "Trip".into(),
            replace: None,
            reserved: Vec::new(),
        }
    }

    fn profile() -> PowerProfile {
        let machine = MachineInfo::detect();
        decide(&PowerObservation::DESKTOP, UserOverride::Automatic, machine)
    }

    fn begin(request: Request, launch: Launch) -> (Running, Receiver<RunEvent>) {
        let (tx, rx) = channel();
        let start_ = Start {
            request,
            protected: Arc::new([]),
            new_files: NewFiles::default(),
            current: None,
            providers: registry(),
            profile: profile(),
            share: ExportShare::default(),
            launch,
        };
        let running = start(start_, move |e| {
            let _ = tx.send(e);
        });
        (running, rx)
    }

    /// Everything reported until the thread is gone: the output, how many events came before
    /// the end, and the end.
    fn finish(events: &Receiver<RunEvent>) -> (Option<PathBuf>, usize, ExportEvent) {
        let (mut output, mut n) = (None, 0);
        let mut end = None;
        for e in events {
            assert!(end.is_none(), "nothing comes after the end");
            match e {
                RunEvent::Output(path) => output = Some(path),
                RunEvent::Export(
                    e
                    @ (ExportEvent::Finished(_) | ExportEvent::Failed(_) | ExportEvent::Cancelled),
                ) => end = Some(e),
                RunEvent::Export(_) => n += 1,
            }
        }
        (output, n, end.expect("the end is always reported"))
    }

    /// What "Replace it instead" would be about.
    fn there(request: &Request) -> Option<Found> {
        check(request, &mut CheckCache::default(), true).there
    }

    fn files(folder: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(folder)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn an_export_writes_its_file_and_a_second_one_goes_next_to_it() {
        let dir = TempDir::new("run-export");
        for name in ["Trip.mov", "Trip (2).mov"] {
            let (running, events) = begin(request(dir.path(), 1), LAUNCH);
            let (output, before, end) = finish(&events);
            assert_eq!(output, Some(dir.path().join(name)));
            assert!(before >= 2, "started and checked the file");
            let ExportEvent::Finished(report) = end else {
                panic!("{end:?}");
            };
            assert_eq!(report.output, dir.path().join(name));
            assert_eq!(report.validation.frames, 1);
            assert!(running.wait(Duration::from_secs(10)));
        }
        // Replacing on purpose.
        let mut again = request(dir.path(), 2);
        again.replace = there(&again);
        let (_, events) = begin(again, LAUNCH);
        assert!(matches!(finish(&events).2, ExportEvent::Finished(r) if r.frames == 2));
        assert_eq!(files(dir.path()), ["Trip (2).mov", "Trip.mov"]);
    }

    /// The user said to replace a film, then took that film into a project while the export ran.
    /// It is footage now: the export goes next to it.
    #[test]
    fn a_file_that_became_footage_meanwhile_is_not_replaced() {
        let dir = TempDir::new("run-new-files");
        let film = dir.path().join("Trip.mov");
        std::fs::write(&film, b"the last cut").unwrap();
        let mut again = request(dir.path(), 3);
        again.replace = there(&again);
        assert!(again.replace.is_some());
        let new_files = NewFiles::default();
        let (tx, events) = channel();
        let start_ = Start {
            request: again,
            protected: Arc::new([]),
            new_files: new_files.clone(),
            current: None,
            providers: registry(),
            profile: profile(),
            share: ExportShare::default(),
            launch: LAUNCH,
        };
        let _running = start(start_, move |e| {
            if matches!(e, RunEvent::Export(ExportEvent::Started { .. })) {
                new_files.add(std::slice::from_ref(&film));
            }
            let _ = tx.send(e);
        });
        let (output, _, end) = finish(&events);
        assert_eq!(output, Some(dir.path().join("Trip.mov")), "as asked for");
        let ExportEvent::Finished(report) = end else {
            panic!("{end:?}");
        };
        assert_eq!(report.output, dir.path().join("Trip (2).mov"));
        assert_eq!(
            std::fs::read(dir.path().join("Trip.mov")).unwrap(),
            b"the last cut"
        );
        assert_eq!(files(dir.path()), ["Trip (2).mov", "Trip.mov"]);
    }

    /// Another program saved over the film the user said to replace while the export ran.
    #[test]
    fn a_file_that_changed_meanwhile_is_not_replaced() {
        let dir = TempDir::new("run-changed");
        let film = dir.path().join("Trip.mov");
        std::fs::write(&film, b"the last cut").unwrap();
        let mut again = request(dir.path(), 3);
        again.replace = there(&again);
        let (tx, events) = channel();
        let start_ = Start {
            request: again,
            protected: Arc::new([]),
            new_files: NewFiles::default(),
            current: None,
            providers: registry(),
            profile: profile(),
            share: ExportShare::default(),
            launch: LAUNCH,
        };
        let changed = film.clone();
        let _running = start(start_, move |e| {
            if matches!(e, RunEvent::Export(ExportEvent::Started { .. })) {
                std::fs::write(&changed, b"somebody else's film").unwrap();
            }
            let _ = tx.send(e);
        });
        let ExportEvent::Finished(report) = finish(&events).2 else {
            panic!("the export is not lost");
        };
        assert_eq!(report.output, dir.path().join("Trip (2).mov"));
        assert_eq!(std::fs::read(&film).unwrap(), b"somebody else's film");
    }

    /// Music on a picture track: only going through the timeline finds that it shows nothing.
    #[test]
    fn a_press_says_what_the_whole_range_would_fail_on() {
        use fc_color::ProfileRegistry;
        use fc_timeline::{Edit, NewClip, TrackKind};
        let dir = TempDir::new("run-refusals");
        let mut request = request(dir.path(), 2);
        let output = dir.path().join("Trip.mov");
        let ask = |request: &Request| {
            let found = refusals(request, output.clone(), false, registry(), profile());
            found.iter().map(Problem::text).collect::<Vec<_>>()
        };
        assert_eq!(ask(&request), [""; 0]);
        assert_eq!(files(dir.path()), [""; 0], "it only looks");

        let music = dir.path().join("theme.wav");
        crate::testing::write_silence(&music, 1);
        let mut project = Project::new();
        let media = project.add_media(&music);
        let seq = crate::demo::add_default_sequence(&mut project);
        let sequence = |p: &Project| p.sequence(seq).unwrap().clone();
        let track = sequence(&project)
            .tracks_of(TrackKind::Video)
            .next()
            .unwrap()
            .id();
        let clip = NewClip::new(media, Time::ZERO, Time::from_secs_int(1));
        let tracks = vec![track];
        project.apply(seq, Edit::Append { tracks, clip }).unwrap();
        let mut resolver =
            fc_playback::ProbeResolver::new(registry(), ProfileRegistry::with_builtins());
        resolver.insert(media, &music);
        request.snapshot.sequence = Arc::new(sequence(&project));
        request.snapshot.resolver = Arc::new(resolver);
        let found = ask(&request);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].contains("theme.wav") && found[0].ends_with('.'),
            "{found:?}"
        );
    }

    /// Neither the press nor a row of the queue shows what encoders say.
    #[test]
    fn a_machine_without_an_encoder_is_told_so_in_plain_words() {
        let dir = TempDir::new("run-no-encoder");
        let request = request(dir.path(), 1);
        let rate = FrameRate::FPS_24;
        let probe = ProviderRegistry::new()
            .probe_encoder(&request.preset.writer_spec(rate).video, &Default::default());
        let preset = request.preset;
        let plain = cannot_write(&PresetStatus { preset, probe }, rate);
        let output = dir.path().join("Trip.mov");
        let found = refusals(&request, output, false, ProviderRegistry::new(), profile());
        assert_eq!(found, [Problem::Refused(plain.clone())]);

        let (tx, rx) = channel();
        let start_ = Start {
            request,
            protected: Arc::new([]),
            new_files: NewFiles::default(),
            current: None,
            providers: ProviderRegistry::new(),
            profile: profile(),
            share: ExportShare::default(),
            launch: NEVER,
        };
        let _running = start(start_, move |e| {
            let _ = tx.send(e);
        });
        assert!(matches!(finish(&rx).2, ExportEvent::Failed(why) if why == plain));
        assert_eq!(files(dir.path()), [""; 0]);
    }

    #[test]
    fn a_cancelled_export_leaves_nothing() {
        let dir = TempDir::new("run-cancel");
        // Long enough to be cancelled well before its end.
        let (running, events) = begin(request(dir.path(), 240), LAUNCH);
        for e in &events {
            if matches!(e, RunEvent::Export(ExportEvent::Progress(_))) {
                break;
            }
        }
        assert!(files(dir.path())[0].contains(PARTIAL_MARKER), "it writes");
        assert!(!running.wait(Duration::ZERO));
        running.cancel();
        assert!(running.wait(Duration::from_secs(30)));
        // What Framecut relies on when it has to end: stopped means nothing is left.
        assert_eq!(files(dir.path()), [""; 0]);
        assert!(matches!(finish(&events).2, ExportEvent::Cancelled));
    }

    #[test]
    fn cancelling_before_the_job_runs_starts_nothing() {
        let dir = TempDir::new("run-early-cancel");
        let shared = Shared::default();
        shared.control().cancelled = true;
        let start = Start {
            request: request(dir.path(), 1),
            protected: Arc::new([]),
            new_files: NewFiles::default(),
            current: None,
            providers: ProviderRegistry::new(),
            profile: profile(),
            share: ExportShare::default(),
            launch: NEVER,
        };
        assert!(matches!(
            run(start, &shared, &|_| {}),
            ExportEvent::Cancelled
        ));
        assert_eq!(files(dir.path()), [""; 0]);
    }

    #[test]
    fn what_changed_while_it_waited_fails_it_with_a_reason() {
        let dir = TempDir::new("run-gone");
        let gone = request(&dir.path().join("usb"), 1);
        let (_, events) = begin(gone, NEVER);
        let (output, _, end) = finish(&events);
        assert_eq!(output, None);
        assert!(
            matches!(&end, ExportEvent::Failed(why) if *why == Problem::Folder.text()),
            "{end:?}"
        );
        // A file of the project that is open now, though not of the snapshot's.
        let film = dir.path().join("Trip.mov");
        std::fs::write(&film, b"footage").unwrap();
        let mut over = request(dir.path(), 1);
        over.replace = there(&over);
        let start = Start {
            request: over,
            protected: [film.clone()].into(),
            new_files: NewFiles::default(),
            current: None,
            providers: ProviderRegistry::new(),
            profile: profile(),
            share: ExportShare::default(),
            launch: NEVER,
        };
        let end = run(start, &Shared::default(), &|_| {});
        assert!(matches!(&end, ExportEvent::Failed(why) if *why == Problem::Source.text()));
        assert_eq!(std::fs::read(&film).unwrap(), b"footage");
    }

    #[test]
    fn a_thread_that_breaks_still_ends_the_export() {
        const BREAKS: Launch = |job, context| {
            ExportHandle::spawn(job, context, || -> Result<Black, _> {
                panic!("a driver bug")
            })
        };
        let dir = TempDir::new("run-panic");
        let (running, events) = begin(request(dir.path(), 1), BREAKS);
        let end = finish(&events).2;
        assert!(
            matches!(&end, ExportEvent::Failed(why) if why.contains("unexpectedly")),
            "{end:?}"
        );
        assert!(running.wait(Duration::from_secs(10)));
        assert_eq!(files(dir.path()), [""; 0]);
    }

    /// Says where an answer comes from.
    #[derive(Debug)]
    struct Named(&'static str);

    impl SourceResolver for Named {
        fn preview(&self, media: MediaId, _: PreviewCeiling) -> Option<ResolvedSource> {
            self.original(media)
        }
        fn original(&self, _: MediaId) -> Option<ResolvedSource> {
            let profiles = crate::testing::profiles();
            let color = fc_render::ColorSetup::from_profile(
                profiles.get("rec709")?,
                Some(fc_color::YuvMatrix::Bt709),
                Some(fc_color::Range::Limited),
                fc_color::BitDepth::new(8)?,
            );
            Some(ResolvedSource {
                path: self.0.into(),
                version: None,
                stream: 0,
                rotation: 0,
                color,
                start: Time::ZERO,
                rounded: None,
                audio_stream: None,
                pixel_aspect: (1, 1),
                is_proxy: false,
            })
        }
        fn unsupported_color(&self, _: MediaId) -> Option<String> {
            Some(self.0.into())
        }
        fn audio(&self, media: MediaId, original: bool) -> Option<AudioSource> {
            AudioSource::from_pictures(self, media, original)
        }
    }

    /// A clip that was offline when the export was queued and was relinked since exports; one
    /// that was there keeps what the snapshot has.
    #[test]
    fn relinked_sources_come_from_the_open_project() {
        let dir = TempDir::new("run-relinked");
        let (there, moved) = (dir.path().join("a.mov"), dir.path().join("b.mov"));
        for file in [&there, &moved] {
            std::fs::write(file, b"footage").unwrap();
        }
        let facts = |path: &Path, gate| MediaFacts {
            name: "clip".into(),
            path: path.to_path_buf(),
            read: None,
            known: Known::Colors {
                gate,
                why: String::new(),
            },
        };
        use fc_catalog::ExportGate::{Allow, Warn};
        let (a, b, c) = (MediaId(1), MediaId(2), MediaId(3));
        let gone = dir.path().join("old").join("b.mov");
        let mut snapshot = request(dir.path(), 1).snapshot;
        snapshot.media = Arc::new(HashMap::from([
            (a, facts(&there, Allow)),
            (b, facts(&gone, Allow)),
            (c, facts(&gone, Allow)),
        ]));
        snapshot.resolver = Arc::new(Named("snapshot"));
        let now = Current {
            resolver: Arc::new(Named("open project")),
            media: Arc::new(HashMap::from([
                (a, facts(&moved, Warn)),
                (b, facts(&moved, Warn)),
                (c, facts(&gone, Warn)),
            ])),
        };
        with_relinked(&mut snapshot, &now);
        assert_eq!(snapshot.media[&a].path, there);
        assert_eq!(snapshot.media[&b].path, moved);
        assert_eq!(
            snapshot.media[&c].path, gone,
            "still offline: the check says so"
        );
        for (id, from) in [(a, "snapshot"), (b, "open project"), (c, "snapshot")] {
            let resolver = &snapshot.resolver;
            assert_eq!(resolver.name(id).as_deref(), Some(from), "{id:?}");
            assert_eq!(resolver.unsupported_color(id).as_deref(), Some(from));
            assert_eq!(resolver.original(id).unwrap().path, Path::new(from));
        }
    }

    /// Another file is where a waiting export's source was; the project was relinked to the
    /// source's new place meanwhile.
    #[test]
    fn a_replaced_source_comes_from_where_it_was_relinked_to() {
        let dir = TempDir::new("run-replaced");
        let (old, new) = (dir.path().join("a.mov"), dir.path().join("moved.mov"));
        let sample = crate::testing::SampleClip {
            frames: 2,
            ..Default::default()
        };
        crate::testing::write_clip(&old, &sample);
        let id = MediaId(1);
        let facts = |path: &Path| {
            let mut project = fc_timeline::Project::new();
            let id = project.add_media(path);
            let clip = crate::testing::importer().relink_clip(path).unwrap();
            let mut catalog = fc_catalog::Catalog::new();
            catalog.insert(id, clip).unwrap();
            let media = project.media_ref(id).unwrap();
            let profiles = crate::testing::profiles();
            MediaFacts::of(media, None, catalog.get(id), &profiles)
        };
        let mut snapshot = request(dir.path(), 1).snapshot;
        snapshot.media = Arc::new(HashMap::from([(id, facts(&old))]));
        snapshot.resolver = Arc::new(Named("snapshot"));
        std::fs::rename(&old, &new).unwrap();
        let other = crate::testing::SampleClip {
            frames: 5,
            ..sample
        };
        crate::testing::write_clip(&old, &other);
        let now = Current {
            resolver: Arc::new(Named("open project")),
            media: Arc::new(HashMap::from([(id, facts(&new))])),
        };
        with_relinked(&mut snapshot, &now);
        assert_eq!(snapshot.media[&id].path, new);
        let original = snapshot.resolver.original(id).unwrap();
        assert_eq!(original.path, Path::new("open project"));
    }
}
