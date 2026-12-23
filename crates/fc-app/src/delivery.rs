//! The Deliver page's model: what to export and where to, which export presets this machine
//! can write, and the exports themselves.
//!
//! Checking a preset opens its encoders and encodes a test picture (about a second the first
//! time, then cached by the provider), so it runs on a background thread, only when the
//! Deliver page is opened, and again only if the sequence's frame rate changed.
//!
//! What stops an export (`export_checks.rs`) is looked at on a background thread too,
//! whenever something it depends on changed while the page shows, and again when the user
//! presses Export: that press takes a snapshot of the project, and only a snapshot without
//! problems joins the queue (`export_queue.rs`). The queue decides what starts; it is asked
//! when an export is added, when one ends and when the machine is plugged in, and
//! `export_run.rs` runs what it names. Nothing here polls.

use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use fc_core::{FrameRate, MediaId, Time};
use fc_export::{
    ExportEvent, ExportShare, ExportWork, Preset, PresetStatus, available_presets, export_threads,
    suggests_queueing,
};
use fc_media::{ChromaSubsampling, EncodePreferences, ProviderRegistry};
use fc_playback::SourceResolver;
use fc_power::{Claim, PowerProfile};
use fc_timeline::Project;
use futures::StreamExt;
use futures::channel::mpsc;
use gpui::{
    AppContext, Context, Entity, FocusHandle, Focusable, PathPromptOptions, PromptLevel,
    ScrollHandle, Subscription, Task, Window,
};
use serde::{Deserialize, Serialize};

use crate::export_checks::{
    self, CheckCache, Checked, Found, MediaFacts, Problem, Request, Snapshot,
};
use crate::export_queue::{
    Activity, Change, ExportQueue, Job, JobId, JobState, Outcome, RowAction, clock, quit_question,
    size_label,
};
use crate::export_run::{self, Current, NewFiles, RunEvent, Running, Start};
use crate::library::Library;
use crate::media::{Marks, MediaItem, SourceState};
use crate::notice::Notice;
use crate::project_commands::Then;
use crate::ui::focus::show_focused_next;
use crate::ui::text_input::{TextInput, TextInputEvent, TextModel};
use crate::work_shares::export_claim;
use crate::workspace::{Page, Workspace};

/// How often progress repaints: twice a second on the Deliver page, once a second in the
/// status bar of the others.
const PAINT_ON_PAGE: Duration = Duration::from_millis(500);
const PAINT_ELSEWHERE: Duration = Duration::from_secs(1);
/// How long quitting waits for a cancelled export to delete its unfinished file.
const QUIT_WAIT: Duration = Duration::from_secs(10);
/// The same when the system ends Framecut, which allows it a few seconds in all.
const FORCED_QUIT_WAIT: Duration = Duration::from_millis(1500);

/// What is known about the presets on this machine.
#[derive(Debug, Clone, Default)]
pub enum PresetCheck {
    #[default]
    Unchecked,
    Checking(FrameRate),
    Done {
        rate: FrameRate,
        statuses: Vec<PresetStatus>,
    },
}

impl PresetCheck {
    /// The status of `preset` at frame rate `rate`, once checked at that rate.
    pub fn status(&self, preset: Preset, rate: FrameRate) -> Option<&PresetStatus> {
        match self {
            PresetCheck::Done { rate: r, statuses } if *r == rate => {
                statuses.iter().find(|s| s.preset == preset)
            }
            _ => None,
        }
    }

    pub fn is_checking(&self) -> bool {
        matches!(self, PresetCheck::Checking(_))
    }

    /// Whether the presets were checked, or are being checked, at `rate`.
    pub fn covers(&self, rate: FrameRate) -> bool {
        matches!(self, PresetCheck::Checking(r) | PresetCheck::Done { rate: r, .. } if *r == rate)
    }
}

/// `3840 × 2160 · HEVC · MP4` for a preset at `rate`.
pub fn preset_summary(preset: Preset, rate: FrameRate) -> String {
    let spec = preset.writer_spec(rate);
    let v = &spec.video;
    format!(
        "{} \u{00d7} {} \u{00b7} {} \u{00b7} {}",
        v.width,
        v.height,
        v.codec,
        preset.extension().to_uppercase()
    )
}

fn encode_preferences(profile: &PowerProfile) -> EncodePreferences {
    EncodePreferences {
        max_threads: export_threads(profile),
        ..Default::default()
    }
}

/// The index in [`Preset::ALL`] of the first preset this machine can write, or the first of all.
fn first_writable(statuses: &[PresetStatus]) -> usize {
    let writable = |p: &Preset| statuses.iter().any(|s| s.preset == *p && s.is_available());
    Preset::ALL.iter().position(writable).unwrap_or_default()
}

/// Why this machine can't write the preset of `status`, in words for the user. What each
/// encoder said ([`PresetStatus::reason`]) goes to the log and the tooltip.
pub fn cannot_write(status: &PresetStatus, rate: FrameRate) -> String {
    let video = status.preset.writer_spec(rate).video;
    let what = match video.bit_depth {
        8 => video.codec.to_string(),
        bits => format!("{bits}-bit {}", video.codec),
    };
    let tried = &status.probe.tried;
    if tried.is_empty() {
        format!("This version of Framecut has no encoder for {what}.")
    } else if tried.iter().any(|c| c.encoder.hardware) {
        format!(
            "It takes a graphics card that can write {what}, and this computer's can't. A newer \
             driver may help."
        )
    } else {
        format!("None of Framecut's encoders for {what} works on this computer.")
    }
}

pub fn chroma_label(chroma: ChromaSubsampling) -> &'static str {
    match chroma {
        ChromaSubsampling::Cs420 => "4:2:0",
        ChromaSubsampling::Cs422 => "4:2:2",
        ChromaSubsampling::Cs444 => "4:4:4",
        ChromaSubsampling::None => "",
    }
}

/// The Deliver page's last choices, kept between sessions.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExportChoices {
    /// The folder of the last export.
    pub folder: Option<PathBuf>,
    /// [`Preset::id`] of the chosen preset; none until the user chose one.
    pub preset: Option<String>,
    /// The last name typed, and the project (its id) it was for.
    pub name: Option<(String, String)>,
}

/// Which button (or command) asked for an export.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum When {
    /// The main button: at once when plugged in, else when the machine is.
    Best,
    /// At once, on battery too.
    Now,
    PluggedIn,
}

impl When {
    /// Whether the export runs without waiting for power, asked for on battery or not.
    /// Plugged in, no choice is made: an export whose turn comes on battery then waits.
    fn on_battery(self, battery: bool) -> bool {
        battery && self == When::Now
    }
}

/// When progress is worth a repaint. The exports report four times a second; between repaints
/// nothing is redrawn, and off the Deliver page only when the status bar's words change.
#[derive(Debug, Default)]
struct Paint {
    last: Option<Instant>,
    shown: Option<Activity>,
}

impl Paint {
    fn due(&mut self, now: Instant, on_page: bool, activity: Activity) -> bool {
        let every = if on_page {
            PAINT_ON_PAGE
        } else {
            PAINT_ELSEWHERE
        };
        let early = self.last.is_some_and(|l| now.duration_since(l) < every);
        if early || (!on_page && self.shown == Some(activity)) {
            return false;
        }
        self.painted(now, activity);
        true
    }

    /// Something else asked for a repaint, which shows the progress too.
    fn painted(&mut self, now: Instant, activity: Activity) {
        self.last = Some(now);
        self.shown = Some(activity);
    }
}

/// Everything [`export_checks::check`]'s answer depends on, to look again only when some of
/// it changed. (Files changing on their own are looked at when the user presses Export.)
#[derive(Debug, Clone, PartialEq)]
struct CheckKey {
    file: u64,
    generation: u64,
    seq: usize,
    library: u64,
    range: Range<Time>,
    preset: Preset,
    folder: PathBuf,
    name: String,
    replace: Option<Found>,
    queue: u64,
    window: u64,
}

/// The project's own files, collected once per change to it.
type OwnFiles = ((u64, u64, u64), Arc<[PathBuf]>);

/// The Deliver page's state.
pub struct Deliver {
    /// Index into [`Preset::ALL`].
    preset: usize,
    /// The user chose it, now or in an earlier session. Until then it is the first one this
    /// machine can write, once that is known.
    preset_chosen: bool,
    /// Which presets this machine can export, checked when the page opens.
    pub presets: PresetCheck,
    preset_task: Option<Task<()>>,
    /// "Entire timeline" was chosen although these marks are set. Other marks are chosen
    /// again by themselves.
    entire_for: Option<Marks>,
    /// Where files go: chosen, or the last export's.
    folder: Option<PathBuf>,
    /// The name typed for the project file with this [`ProjectFile::id`].
    ///
    /// [`ProjectFile::id`]: crate::project_file::ProjectFile::id
    typed: Option<(u64, String)>,
    /// The last name typed in an earlier session, and its project.
    last_name: Option<(String, String)>,
    /// The field, once drawn, and what it was last filled with.
    pub name_field: Option<Entity<TextInput>>,
    name_events: Option<Subscription>,
    /// "Replace it instead": the file it was ticked for.
    pub replace: Option<Found>,
    /// What the last check found.
    pub checked: Option<Checked>,
    /// What the page needs an answer for: `checked`'s question, unless a check runs.
    wanted: Option<CheckKey>,
    check_task: Option<Task<()>>,
    cache: Arc<Mutex<CheckCache>>,
    own_files: Option<OwnFiles>,
    /// The press of an export button that is being checked.
    press: Option<Task<()>>,
    pub queue: ExportQueue<Request>,
    /// The files projects got while an export that replaces one waits or runs.
    new_files: NewFiles,
    /// The last [`Workspace::project_files`] added to them.
    followed: Option<Arc<[PathBuf]>>,
    /// Bumped when an export is added, starts, ends or goes.
    queue_rev: u64,
    /// Bumped when files may have changed meanwhile, as when the window becomes active.
    window_rev: u64,
    running: Option<Active>,
    /// What the running export may use of the CPU, whichever it is.
    share: ExportShare,
    paint: Paint,
    /// The last finished file, for the notice's "Show in folder".
    last_done: Option<PathBuf>,
    /// The user said Quit: Framecut ends as soon as the running export stopped.
    quitting: bool,
    /// The providers exports read and write with.
    providers: ProviderRegistry,
    /// The row of the queue that has the keyboard, while `queue_focus` has it.
    pub row: Option<JobId>,
    pub queue_focus: FocusHandle,
    pub preset_focus: FocusHandle,
    /// The page's settings and queue.
    pub scroll: ScrollHandle,
}

/// The export that runs.
struct Active {
    id: JobId,
    running: Running,
    /// What it does on the CPU, once it knows.
    work: Option<ExportWork>,
    /// Passes on what it reports.
    _events: Task<()>,
    /// Keeps the machine from going to sleep meanwhile (the display may).
    _awake: Task<()>,
}

impl Deliver {
    pub fn new(
        choices: &ExportChoices,
        providers: ProviderRegistry,
        cx: &mut Context<Workspace>,
    ) -> Deliver {
        let preset = choices.preset.as_deref().and_then(Preset::from_id);
        // Whatever changes a project's files also redraws.
        cx.observe_self(|this, _| this.exports_follow_files())
            .detach();
        Deliver {
            preset: Preset::ALL
                .iter()
                .position(|p| Some(*p) == preset)
                .unwrap_or_default(),
            preset_chosen: preset.is_some(),
            presets: PresetCheck::default(),
            preset_task: None,
            entire_for: None,
            folder: choices.folder.clone(),
            typed: None,
            last_name: choices.name.clone(),
            name_field: None,
            name_events: None,
            replace: None,
            checked: None,
            wanted: None,
            check_task: None,
            cache: Arc::default(),
            own_files: None,
            press: None,
            queue: ExportQueue::default(),
            new_files: NewFiles::default(),
            followed: None,
            queue_rev: 0,
            window_rev: 0,
            running: None,
            share: ExportShare::default(),
            paint: Paint::default(),
            last_done: None,
            quitting: false,
            providers,
            row: None,
            queue_focus: cx.focus_handle().tab_stop(true),
            preset_focus: cx.focus_handle().tab_stop(true),
            scroll: ScrollHandle::new(),
        }
    }

    /// The CPU a running export needs.
    pub(crate) fn export_claim(&self) -> Option<Claim> {
        self.running.as_ref().map(|a| export_claim(a.work))
    }

    /// What the running export may use from its next frame on.
    pub(crate) fn share_export(&self, threads: u16) {
        if self.running.is_some() {
            self.share.set(threads);
        }
    }

    /// A press of an export button is being checked: a second one would add it twice.
    pub fn is_checking_press(&self) -> bool {
        self.press.is_some()
    }

    /// Another project is open. What the user said about the film on the page was about the one
    /// before: which file it may replace, and to export all of it in spite of the marks. The
    /// queue is every project's, and stays.
    pub(crate) fn project_replaced(&mut self) {
        self.replace = None;
        self.entire_for = None;
        self.checked = None;
        self.wanted = None;
        self.check_task = None;
    }

    /// The preset the page has chosen.
    pub fn preset(&self) -> Preset {
        Preset::ALL[self.preset.min(Preset::ALL.len() - 1)]
    }

    pub fn choices(&self) -> ExportChoices {
        ExportChoices {
            // JSON holds text only: a folder whose name isn't text is not remembered.
            folder: self.folder.clone().filter(|f| f.to_str().is_some()),
            preset: self.preset_chosen.then(|| self.preset().id().to_string()),
            name: self.last_name.clone(),
        }
    }
}

/// The marked part of a sequence `duration` long, if anything is marked. Never past the end,
/// where there is only black.
pub fn marked_range(marks: Marks, duration: Time) -> Option<Range<Time>> {
    if marks == Marks::default() {
        return None;
    }
    let end = marks.mark_out.unwrap_or(duration).min(duration);
    let start = marks.mark_in.unwrap_or(Time::ZERO).min(end);
    Some(start..end)
}

/// Every file `project` consists of, used by a timeline or not, which no export may write:
/// originals, proxies (`more`), LUTs, the project file and its backup.
fn own_files(project: &Project, more: Vec<PathBuf>, file: Option<&Path>) -> Arc<[PathBuf]> {
    let mut files = crate::project_save::protected_paths(project, more);
    if let Some(path) = file {
        files.push(path.to_path_buf());
        files.push(Project::backup_path(path));
    }
    files.into()
}

/// What the app knows about the sources of `project` now: what the browser (`media`) and the
/// catalog have of them.
pub(crate) fn media_facts(
    project: &Project,
    media: &[MediaItem],
    library: &Library,
) -> HashMap<MediaId, MediaFacts> {
    let states: HashMap<MediaId, &SourceState> = media.iter().map(|m| (m.id, &m.state)).collect();
    let facts = project.media().iter().map(|m| {
        let id = m.id();
        let state = states.get(&id).copied();
        let entry = library.catalog.get(id);
        (id, MediaFacts::of(m, state, entry, library.profiles()))
    });
    facts.collect()
}

fn done_notice(file: &str, outcome: &Outcome) -> String {
    let mut text = format!(
        "Exported {file} ({}) in {}.",
        size_label(outcome.bytes),
        clock(outcome.wall)
    );
    if let Some(name) = &outcome.lost_name {
        text.push_str(&format!(" The name {name} was taken meanwhile."));
    }
    text
}

impl Workspace {
    // ----- Choices ---------------------------------------------------------------------------

    /// Checks the presets against this machine's encoders, unless that is done or running for
    /// the sequence's frame rate.
    pub fn check_export_presets(&mut self, cx: &mut Context<Self>) {
        let rate = self.rate();
        if self.deliver.presets.covers(rate) {
            return;
        }
        self.deliver.presets = PresetCheck::Checking(rate);
        let probe = self.probe_presets(rate, cx);
        self.deliver.preset_task = Some(cx.spawn(async move |this, cx| {
            let statuses = probe.await;
            let _ = this.update(cx, |this, cx| {
                // A newer check for another rate replaces this one.
                if matches!(this.deliver.presets, PresetCheck::Checking(r) if r == rate) {
                    for s in statuses.iter().filter(|s| !s.is_available()) {
                        log::info!("{} can't be exported here: {}", s.preset, s.reason());
                    }
                    if !this.deliver.preset_chosen {
                        this.deliver.preset = first_writable(&statuses);
                    }
                    this.deliver.presets = PresetCheck::Done { rate, statuses };
                    cx.notify();
                }
            });
        }));
    }

    fn probe_presets(&self, rate: FrameRate, cx: &Context<Self>) -> Task<Vec<PresetStatus>> {
        let providers = self.deliver.providers.clone();
        let prefs = encode_preferences(&self.power);
        cx.background_executor()
            .spawn(async move { available_presets(&providers, rate, &prefs) })
    }

    /// Chooses the next export preset (on the Deliver page, which it opens).
    pub fn next_export_preset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.page == Page::Deliver {
            self.set_export_preset((self.deliver.preset + 1) % Preset::ALL.len(), cx);
        }
        self.set_page(Page::Deliver, window, cx);
    }

    /// Chooses the preset at `index` of [`Preset::ALL`]; past an end, that end.
    pub fn set_export_preset(&mut self, index: usize, cx: &mut Context<Self>) {
        let index = index.min(Preset::ALL.len() - 1);
        if self.deliver.preset != index || !self.deliver.preset_chosen {
            (self.deliver.preset, self.deliver.preset_chosen) = (index, true);
            self.save_settings();
            cx.notify();
        }
    }

    /// `↑` and `↓` in the preset list.
    pub fn step_export_preset(&mut self, down: bool, cx: &mut Context<Self>) {
        let index = if down {
            self.deliver.preset + 1
        } else {
            self.deliver.preset.saturating_sub(1)
        };
        self.set_export_preset(index, cx);
    }

    /// The range an export takes, and whether it is the marked one.
    pub fn export_range(&self) -> (Range<Time>, bool) {
        let duration = self.sequence().duration();
        match marked_range(self.timeline_marks, duration) {
            Some(range) if self.deliver.entire_for != Some(self.timeline_marks) => (range, true),
            _ => (Time::ZERO..duration, false),
        }
    }

    pub fn set_export_marked(&mut self, marked: bool, cx: &mut Context<Self>) {
        self.deliver.entire_for = (!marked).then_some(self.timeline_marks);
        cx.notify();
    }

    /// Moves the timeline's marks to the frames of its new rate. The choice to export all of
    /// it, made for the marks as they were, still counts.
    pub(crate) fn move_timeline_marks(&mut self, rate: FrameRate) {
        let marks = self.timeline_marks.on_frames(rate);
        if self.deliver.entire_for == Some(self.timeline_marks) {
            self.deliver.entire_for = Some(marks);
        }
        self.timeline_marks = marks;
    }

    /// Where the file goes: the folder chosen or used last, else the project's, else the
    /// user's videos.
    pub fn export_folder(&self) -> PathBuf {
        let project = || Some(self.file.path()?.parent()?.to_path_buf());
        self.deliver
            .folder
            .clone()
            .or_else(project)
            .or_else(dirs::video_dir)
            .or_else(dirs::document_dir)
            .or_else(dirs::home_dir)
            .unwrap_or_else(|| PathBuf::from("."))
    }

    /// The name of the file, without extension: as typed, or the one it gets by itself.
    pub fn export_name(&self) -> String {
        if let Some((file, name)) = &self.deliver.typed
            && *file == self.file.id()
        {
            return name.clone();
        }
        if let Some((project, name)) = &self.deliver.last_name
            && *project == self.project.id().to_string()
        {
            return name.clone();
        }
        export_checks::default_name(self.file.name(), self.sequence().name())
    }

    /// The name's text field, made when it is first drawn and filled again when another
    /// project (or name) is there.
    pub fn export_name_field(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<TextInput> {
        let name = self.export_name();
        if let Some(field) = self.deliver.name_field.clone() {
            field.update(cx, |field, cx| {
                if field.text() != name {
                    field.model.set_text(name);
                    cx.notify();
                }
            });
            return field;
        }
        let field = cx.new(|cx| {
            let model = TextModel::new(name, false).with_filter(export_checks::allowed_in_name);
            TextInput::new(model, window, cx).named("File name")
        });
        let events = cx.subscribe_in(&field, window, |this, field, event, window, cx| {
            match event {
                TextInputEvent::Changed | TextInputEvent::Cancel => {
                    let name = field.read(cx).text().to_string();
                    this.set_export_name(name, cx);
                }
                TextInputEvent::Commit(name) => {
                    this.set_export_name(name.clone(), cx);
                    // `Enter` gives the keyboard back to the timeline; losing focus commits
                    // too, when the keyboard is somewhere else already.
                    if field.read(cx).focus_handle(cx).is_focused(window) {
                        window.focus(&this.editor_focus, cx);
                    }
                }
                TextInputEvent::Step(_) => {}
            }
        });
        self.deliver.name_events = Some(events);
        self.deliver.name_field = Some(field.clone());
        field
    }

    fn set_export_name(&mut self, name: String, cx: &mut Context<Self>) {
        if name != self.export_name() {
            self.deliver.typed = Some((self.file.id(), name));
            self.deliver.replace = None;
            cx.notify();
        }
    }

    /// Asks for the folder exports go to (on the Deliver page, which it opens).
    pub fn choose_export_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_page(Page::Deliver, window, cx);
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Export here".into()),
        });
        cx.spawn(async move |this, cx| {
            let folder = match chosen.await {
                Ok(Ok(Some(paths))) => paths.into_iter().next(),
                Ok(Err(e)) => {
                    let _ = this.update(cx, |this, cx| {
                        this.show_message(format!("Can't choose a folder: {e}"), true, cx);
                    });
                    None
                }
                _ => None,
            };
            if let Some(folder) = folder {
                let _ = this.update(cx, |this, cx| {
                    this.deliver.folder = Some(folder);
                    this.deliver.replace = None;
                    this.save_settings();
                    cx.notify();
                });
            }
        })
        .detach();
    }

    // ----- Checks ----------------------------------------------------------------------------

    /// Every file of the open project (see [`own_files`]).
    fn project_files(&mut self) -> Arc<[PathBuf]> {
        let key = (self.file.id(), self.file.generation(), self.library_rev);
        if let Some((k, files)) = &self.deliver.own_files
            && *k == key
        {
            return Arc::clone(files);
        }
        let catalog = self.library.catalog.entries().flat_map(|e| {
            let proxy = e.proxy.as_ref().map(|p| p.path.clone());
            std::iter::once(e.path().to_path_buf()).chain(proxy)
        });
        let files = own_files(&self.project, catalog.collect(), self.file.path());
        self.deliver.own_files = Some((key, Arc::clone(&files)));
        files
    }

    /// While an export that replaces a file waits or runs, remembers every file a project gets:
    /// it may be that very file. Costs nothing otherwise.
    fn exports_follow_files(&mut self) {
        let replacing = |j: &Job<Request>| !j.state.is_over() && j.source.replace.is_some();
        if !self.deliver.queue.jobs().iter().any(replacing) {
            if self.deliver.followed.take().is_some() {
                self.deliver.new_files = NewFiles::default();
            }
            return;
        }
        let files = self.project_files();
        let followed = self.deliver.followed.as_ref();
        if !followed.is_some_and(|f| Arc::ptr_eq(f, &files)) {
            self.deliver.new_files.add(&files);
            self.deliver.followed = Some(files);
        }
    }

    /// The export the page describes, of the project as it is now.
    fn export_request(&mut self) -> Request {
        let (range, marked) = self.export_range();
        let resolver: Arc<dyn SourceResolver> = self.resolver.clone();
        Request {
            snapshot: Snapshot {
                file: self.file.id(),
                generation: self.file.generation(),
                taken: jiff::Zoned::now().strftime("%H:%M").to_string(),
                sequence: Arc::new(self.sequence().clone()),
                range,
                marked,
                resolver,
                media: Arc::new(media_facts(&self.project, &self.media, &self.library)),
                protected: self.project_files(),
            },
            preset: self.deliver.preset(),
            folder: self.export_folder(),
            name: self.export_name(),
            replace: self.deliver.replace.clone(),
            reserved: self.deliver.queue.reserved(None),
        }
    }

    /// The button beside "clips are offline": the review of what the media browser misses,
    /// which looked at the files when the check found them gone.
    pub fn relink_for_export(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let reading = |m: &MediaItem| m.state == SourceState::Checking;
        if self.media.iter().any(|m| m.state.is_offline()) {
            self.relink_missing(window, cx);
        } else if self.bin.look_task.is_some() || self.media.iter().any(reading) {
            self.show_message("Still looking for the files\u{2026}", false, cx);
        } else {
            self.show_message("The files are there again.", false, cx);
        }
        // Looks at the files again.
        self.look_at_sources(cx);
        self.deliver.window_rev += 1;
        cx.notify();
    }

    fn check_key(&self) -> CheckKey {
        CheckKey {
            file: self.file.id(),
            generation: self.file.generation(),
            seq: self.seq,
            library: self.library_rev,
            range: self.export_range().0,
            preset: self.deliver.preset(),
            folder: self.export_folder(),
            name: self.export_name(),
            replace: self.deliver.replace.clone(),
            queue: self.deliver.queue_rev,
            window: self.deliver.window_rev,
        }
    }

    /// Looks again at what stops an export if something it depends on changed: called when
    /// the page is drawn. One check runs at a time; a change meanwhile is looked at after it.
    pub fn refresh_export_checks(&mut self, cx: &mut Context<Self>) {
        let key = self.check_key();
        if self.deliver.wanted.as_ref() == Some(&key) {
            return;
        }
        self.deliver.wanted = Some(key.clone());
        if self.deliver.check_task.is_some() {
            return;
        }
        let request = self.export_request();
        let cache = Arc::clone(&self.deliver.cache);
        let checking = cx.background_executor().spawn(async move {
            let mut cache = cache.lock().unwrap_or_else(PoisonError::into_inner);
            export_checks::check(&request, &mut cache, false)
        });
        self.deliver.check_task = Some(cx.spawn(async move |this, cx| {
            let checked = checking.await;
            let _ = this.update(cx, |this, cx| {
                this.deliver.check_task = None;
                // The file it was ticked for is gone, changed or not the one with the name.
                if !checked.replaces && this.deliver.replace == key.replace {
                    this.deliver.replace = None;
                }
                if checked.misses_sources() {
                    // The browser says so too, and offers to relink them.
                    this.look_at_sources(cx);
                }
                this.deliver.checked = Some(checked);
                if this.deliver.wanted.as_ref() != Some(&key) {
                    // Asked for something else since: the next drawing starts that.
                    this.deliver.wanted = None;
                }
                cx.notify();
            });
        }));
    }

    /// The window became the active one: the page looks again at the folder and the files.
    pub fn exports_window_activated(&mut self, cx: &mut Context<Self>) {
        if self.page == Page::Deliver {
            self.deliver.window_rev += 1;
            cx.notify();
        }
    }

    // ----- Exporting -------------------------------------------------------------------------

    /// Whether the machine runs on battery, as the export policy sees it.
    pub fn exports_on_battery(&self) -> bool {
        suggests_queueing(&self.power)
    }

    /// "Deliver: export": the main button's action, from any page.
    pub fn export_primary(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.export(When::Best, cx);
    }

    pub fn export_now(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.export(When::Now, cx);
    }

    pub fn export_when_plugged_in(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.export(When::PluggedIn, cx);
    }

    /// Takes a snapshot of the project, checks it and adds the export to the queue, or says
    /// what stops it. While one press is checked, another one is the same one again.
    fn export(&mut self, when: When, cx: &mut Context<Self>) {
        if self.deliver.press.is_some() || self.deliver.quitting {
            return;
        }
        // A title being typed is in the film as it is on the screen.
        self.commit_title_draft(cx);
        let rate = self.rate();
        let mut request = self.export_request();
        let preset = request.preset;
        let unavailable = self.deliver.presets.status(preset, rate);
        if let Some(status) = unavailable.filter(|s| !s.is_available()) {
            let why = cannot_write(status, rate);
            self.show_export_notice(Notice::error(why), cx);
            return;
        }
        // Asked for from another page, before the presets were ever looked at.
        let pick = !self.deliver.preset_chosen && unavailable.is_none();
        let cache = Arc::clone(&self.deliver.cache);
        let on_battery = when.on_battery(self.exports_on_battery());
        let (providers, profile) = (self.deliver.providers.clone(), self.power);
        let asked = self.check_key();
        let checking = cx.background_executor().spawn(async move {
            if pick {
                let prefs = encode_preferences(&profile);
                let found = available_presets(&providers, rate, &prefs);
                request.preset = Preset::ALL[first_writable(&found)];
            }
            let mut checked = {
                let mut cache = cache.lock().unwrap_or_else(PoisonError::into_inner);
                export_checks::check(&request, &mut cache, true)
            };
            if let (true, Some(output)) = (checked.problems.is_empty(), &checked.output) {
                checked.problems = export_run::refusals(
                    &request,
                    output.clone(),
                    checked.replaces,
                    providers,
                    profile,
                );
            }
            (request, checked)
        });
        self.deliver.press = Some(cx.spawn(async move |this, cx| {
            let (request, checked) = checking.await;
            let _ = this.update(cx, |this, cx| {
                this.deliver.press = None;
                match (checked.problems.first(), checked.output.clone()) {
                    (None, Some(output)) => this.add_export(request, output, on_battery, cx),
                    (problem, _) => {
                        let text = problem.unwrap_or(&Problem::Folder).text();
                        this.export_refused(asked, checked, &text, cx);
                    }
                }
            });
        }));
        cx.notify();
    }

    /// The press found a problem: a notice says so, and the page, if it still describes the
    /// export that was `asked` for.
    fn export_refused(
        &mut self,
        asked: CheckKey,
        checked: Checked,
        why: &str,
        cx: &mut Context<Self>,
    ) {
        if checked.misses_sources() {
            self.look_at_sources(cx);
        }
        if self.check_key() == asked {
            self.deliver.checked = Some(checked);
            self.deliver.wanted = Some(asked);
        }
        self.show_export_notice(Notice::error(why.to_string()), cx);
    }

    /// A notice about the queue, with the way there from another page.
    fn show_export_notice(&mut self, notice: Notice, cx: &mut Context<Self>) {
        let notice = if self.page == Page::Deliver {
            notice
        } else {
            notice.with_action("Open Deliver", Workspace::show_deliver_page)
        };
        self.show_notice(notice, cx);
    }

    fn add_export(
        &mut self,
        request: Request,
        output: PathBuf,
        on_battery: bool,
        cx: &mut Context<Self>,
    ) {
        let battery = self.exports_on_battery();
        let deliver = &mut self.deliver;
        deliver.folder = Some(request.folder.clone());
        if deliver
            .typed
            .as_ref()
            .is_some_and(|(file, _)| [self.file.id(), request.snapshot.file] == [*file; 2])
        {
            deliver.last_name = Some((self.project.id().to_string(), request.name.clone()));
        }
        // The next export must not replace this one's file without being told to.
        deliver.replace = None;
        let preset = request.preset;
        deliver
            .queue
            .add(request, preset, output, on_battery, battery);
        self.save_settings();
        self.exports_changed(cx);
        self.start_exports(cx);
        // Off the page, only the status bar would say so.
        if self.page != Page::Deliver
            && let Some(job) = self.deliver.queue.jobs().last()
        {
            let file = job.file_name();
            let text = match job.state {
                JobState::WaitingForPower => format!("{file} exports when you plug in."),
                JobState::Queued => format!("{file} is in the export queue."),
                _ => format!("Exporting {file}."),
            };
            self.show_export_notice(Notice::info(text), cx);
        }
    }

    /// The queue changed: the page's checks (names it takes) and rows are out of date.
    fn exports_changed(&mut self, cx: &mut Context<Self>) {
        self.deliver.queue_rev += 1;
        let activity = self.deliver.queue.activity();
        self.deliver.paint.painted(Instant::now(), activity);
        cx.notify();
    }

    /// Starts the export whose turn it is, if none runs. Returns it.
    fn start_exports(&mut self, cx: &mut Context<Self>) -> Option<JobId> {
        if self.deliver.running.is_some() || self.deliver.quitting {
            return None;
        }
        let id = self.deliver.queue.start_next(self.exports_on_battery())?;
        let mut request = self.deliver.queue.get(id)?.source.clone();
        request.reserved = self.deliver.queue.reserved(Some(id));
        let current = (request.snapshot.file == self.file.id()).then(|| Current {
            resolver: self.resolver.clone(),
            media: Arc::new(media_facts(&self.project, &self.media, &self.library)),
        });
        self.exports_follow_files();
        let start = Start {
            request,
            protected: self.project_files(),
            new_files: self.deliver.new_files.clone(),
            current,
            providers: self.deliver.providers.clone(),
            profile: self.power,
            share: self.deliver.share.clone(),
            launch: crate::platform::LAUNCH_EXPORT,
        };
        let (tx, mut rx) = mpsc::unbounded::<RunEvent>();
        let running = export_run::start(start, move |event| {
            // Nobody listens any more only when Framecut is ending.
            let _ = tx.unbounded_send(event);
        });
        let events = cx.spawn(async move |this, cx| {
            while let Some(event) = rx.next().await {
                // Nothing comes after it, and a retry has the same id: this task must not
                // tell that one that its thread is gone.
                let last = event.is_last();
                let told = this.update(cx, |this, cx| this.export_event(id, event, cx));
                if last || told.is_err() {
                    return;
                }
            }
            let _ = this.update(cx, |this, cx| this.export_silent(id, cx));
        });
        let awake = cx.prevent_idle_sleep("Exporting a video");
        let awake = cx.background_executor().spawn(async move {
            match awake.await {
                // Held until this task is dropped with the export.
                Ok(_guard) => std::future::pending().await,
                Err(e) => log::info!("the machine may go to sleep during the export: {e:#}"),
            }
        });
        self.deliver.running = Some(Active {
            id,
            running,
            work: None,
            _events: events,
            _awake: awake,
        });
        self.share_work();
        self.exports_changed(cx);
        Some(id)
    }

    /// The running export reported something.
    fn export_event(&mut self, id: JobId, event: RunEvent, cx: &mut Context<Self>) {
        let event = match event {
            RunEvent::Export(ExportEvent::Finished(report)) => {
                log::info!(
                    "exported {} ({}, {} frames in {:.1} s)",
                    report.output.display(),
                    report.encoder.name,
                    report.frames,
                    report.wall.as_secs_f64()
                );
                ExportEvent::Finished(report)
            }
            RunEvent::Output(output) => {
                self.deliver.queue.set_output(id, output);
                self.exports_changed(cx);
                return;
            }
            RunEvent::Export(event) => event,
        };
        if let ExportEvent::Started { work, .. } = &event
            && let Some(active) = self.deliver.running.as_mut().filter(|a| a.id == id)
        {
            active.work = Some(*work);
            self.share_work();
        }
        match self.deliver.queue.apply(id, &event) {
            Change::Nothing => {}
            Change::Progress => {
                let activity = self.deliver.queue.activity();
                let on_page = self.page == Page::Deliver;
                if self.deliver.paint.due(Instant::now(), on_page, activity) {
                    cx.notify();
                }
            }
            Change::State => {
                self.exports_changed(cx);
                self.export_ended(id, cx);
            }
        }
    }

    /// The running export's thread is gone. It has said how it ended, unless it broke.
    fn export_silent(&mut self, id: JobId, cx: &mut Context<Self>) {
        if self
            .deliver
            .queue
            .fail(id, "The export stopped unexpectedly.")
            == Change::State
        {
            self.exports_changed(cx);
            self.export_ended(id, cx);
        }
    }

    /// If `id` is over: says so, then starts the next export, or quits if that waited for it.
    fn export_ended(&mut self, id: JobId, cx: &mut Context<Self>) {
        let Some(job) = self.deliver.queue.get(id).filter(|j| j.state.is_over()) else {
            return;
        };
        let file = job.file_name();
        let state = job.state.clone();
        if matches!(state, JobState::Done(_)) {
            self.deliver.last_done = Some(job.output.clone());
        }
        // The event task runs this, so it must not be dropped here: the workspace lets it
        // run out.
        if self.deliver.running.as_ref().is_some_and(|a| a.id == id)
            && let Some(active) = self.deliver.running.take()
        {
            active._events.detach();
            self.share_work();
        }
        match &state {
            JobState::Done(outcome) => {
                let notice = Notice::info(done_notice(&file, outcome))
                    .with_action("Show in folder", Workspace::show_last_export);
                self.show_notice(notice, cx);
            }
            JobState::Failed(why) => {
                log::warn!("exporting {file} failed: {why}");
                self.show_export_notice(Notice::error(format!("Export failed: {why}")), cx);
            }
            _ => {}
        }
        if self.deliver.quitting {
            cx.quit();
            return;
        }
        self.start_exports(cx);
    }

    /// The machine was plugged in or runs on battery now. Called when the power profile
    /// changed; `was` is whether it ran on battery before.
    pub(crate) fn exports_follow_power(&mut self, was: bool, cx: &mut Context<Self>) {
        let battery = self.exports_on_battery();
        if battery == was {
            return;
        }
        let waited: Vec<JobId> = self
            .deliver
            .queue
            .jobs()
            .iter()
            .filter(|j| j.state == JobState::WaitingForPower)
            .map(|j| j.id)
            .collect();
        self.deliver.queue.power_changed(battery);
        if battery {
            return;
        }
        if let Some(id) = self.start_exports(cx)
            && waited.contains(&id)
            && let Some(job) = self.deliver.queue.get(id)
        {
            let text = format!("Plugged in: exporting {}.", job.file_name());
            self.show_message(text, false, cx);
        } else if !waited.is_empty() {
            self.exports_changed(cx);
        }
    }

    /// A button of a row in the queue.
    pub fn export_action(&mut self, id: JobId, action: RowAction, cx: &mut Context<Self>) {
        let battery = self.exports_on_battery();
        let queue = &mut self.deliver.queue;
        let changed = match action {
            RowAction::StartNow => queue.start_now(id),
            RowAction::Retry => queue.retry(id, battery),
            RowAction::Remove => {
                // The keyboard goes to the row that takes its place.
                if self.deliver.row == Some(id) {
                    self.deliver.row = queue.neighbor(id);
                }
                queue.remove(id)
            }
            RowAction::Cancel => {
                let tell = queue.cancel(id);
                if tell && let Some(active) = &self.deliver.running {
                    active.running.cancel();
                }
                tell
            }
            RowAction::ShowInFolder => {
                if let Some(job) = queue.get(id) {
                    let output = job.output.clone();
                    self.show_in_folder(output, cx);
                }
                false
            }
        };
        if changed {
            self.exports_changed(cx);
            self.start_exports(cx);
        }
    }

    /// The row the keyboard is on: the chosen one, else the first.
    pub fn export_row(&self) -> Option<JobId> {
        let jobs = self.deliver.queue.jobs();
        self.deliver
            .row
            .filter(|id| jobs.iter().any(|j| j.id == *id))
            .or_else(|| jobs.first().map(|j| j.id))
    }

    /// Gives the keyboard to the queue's row `id`.
    pub fn focus_export_row(
        &mut self,
        id: Option<JobId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.deliver.row = id;
        window.focus(&self.deliver.queue_focus, cx);
        show_focused_next(window);
        cx.notify();
    }

    /// `↑` and `↓` on the row `id` of the queue.
    pub fn step_export_row(
        &mut self,
        id: JobId,
        down: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let jobs = self.deliver.queue.jobs();
        let at = jobs.iter().position(|j| j.id == id).unwrap_or_default();
        let next = if down {
            (at + 1).min(jobs.len().saturating_sub(1))
        } else {
            at.saturating_sub(1)
        };
        let next = jobs.get(next).map(|j| j.id);
        self.focus_export_row(next, window, cx);
    }

    /// `Enter` on the row `id`: its first button. `Del`: Remove, or Cancel while it runs.
    pub fn export_row_key(
        &mut self,
        id: JobId,
        remove: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(job) = self.deliver.queue.get(id) else {
            return;
        };
        let action = job.state.key_action(remove);
        // From one of its buttons too, which may go with what the key does.
        self.focus_export_row(Some(id), window, cx);
        if let Some(action) = action {
            self.export_action(id, action, cx);
        }
    }

    /// "Clear": takes the exports that are over off the list.
    pub fn clear_exports(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if self.deliver.queue.has_over() {
            self.deliver.queue.clear_over();
            self.exports_changed(cx);
        }
    }

    pub fn cancel_export(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        match self.deliver.queue.active().map(|j| j.id) {
            Some(id) => self.export_action(id, RowAction::Cancel, cx),
            None => self.show_message("No export is running.", false, cx),
        }
    }

    pub fn show_last_export(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        match self.deliver.last_done.clone() {
            Some(path) => self.show_in_folder(path, cx),
            None => self.show_message("Nothing was exported yet.", false, cx),
        }
    }

    /// Shows a file in the system's file manager, or says that it is gone.
    fn show_in_folder(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let looking = {
            let path = path.clone();
            cx.background_executor()
                .spawn(async move { path.is_file() })
        };
        cx.spawn(async move |this, cx| {
            let there = looking.await;
            let _ = this.update(cx, |this, cx| {
                if there {
                    cx.reveal_path(&path);
                } else {
                    let file = crate::export_queue::name_of(&path);
                    this.show_message(format!("{file} isn't there any more."), true, cx);
                }
            });
        })
        .detach();
    }

    // ----- Quitting --------------------------------------------------------------------------

    /// Quits: asks about exports first, then about unsaved changes, then cancels what runs
    /// and waits until its unfinished file is gone.
    pub fn quit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.deliver.quitting {
            return;
        }
        let leave: Then = Box::new(|this, window, cx| {
            this.confirm_discard(window, cx, Box::new(|this, _, cx| this.quit_exports(cx)));
        });
        let checked = self.deliver.is_checking_press();
        let Some(question) = quit_question(&self.deliver.queue, checked) else {
            leave(self, window, cx);
            return;
        };
        let answer = window.prompt(
            PromptLevel::Warning,
            &question.text,
            None,
            &question.answers,
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(1) = answer.await {
                let _ = this.update_in(cx, leave);
            }
        })
        .detach();
    }

    /// Whether the window's close button has to ask, or wait, before it closes.
    pub(crate) fn exports_keep_open(&self) -> bool {
        self.deliver.queue.is_busy() || self.deliver.is_checking_press()
    }

    /// Everything is decided: cancels the running export and quits when it stopped (or
    /// takes too long to).
    fn quit_exports(&mut self, cx: &mut Context<Self>) {
        self.deliver.press = None;
        if self.deliver.queue.stop_all().is_none() {
            cx.quit();
            return;
        }
        self.deliver.quitting = true;
        if let Some(active) = &self.deliver.running {
            active.running.cancel();
        }
        cx.spawn(async move |_, cx| {
            cx.background_executor().timer(QUIT_WAIT).await;
            log::warn!("the cancelled export did not stop in time; quitting");
            cx.update(|cx| cx.quit());
        })
        .detach();
        self.exports_changed(cx);
    }

    /// Framecut ends now, whatever was asked (the system ends the session): stops the running
    /// export and gives it a moment to delete its unfinished file.
    pub(crate) fn stop_exports_at_quit(&mut self) {
        self.deliver.quitting = true;
        if let Some(active) = &self.deliver.running {
            active.running.cancel();
            if !active.running.wait(FORCED_QUIT_WAIT) {
                log::warn!("Framecut ended while an export was stopping");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_media::{EncoderCheck, EncoderInfo, EncoderProbe};

    #[test]
    fn preset_summaries_name_size_codec_and_container() {
        let s = preset_summary(Preset::Master4kHevc10, FrameRate::FPS_24);
        assert_eq!(s, "3840 \u{00d7} 2160 \u{00b7} HEVC \u{00b7} MP4");
        let s = preset_summary(Preset::MasterProRes422Hq, FrameRate::FPS_24);
        assert!(s.ends_with("ProRes 422 HQ \u{00b7} MOV"), "{s}");
        assert_eq!(chroma_label(ChromaSubsampling::Cs422), "4:2:2");
    }

    #[test]
    fn the_first_preset_this_machine_can_write_is_the_first_choice() {
        let status = |preset, works: bool| PresetStatus {
            preset,
            probe: EncoderProbe {
                tried: vec![check(true, works)],
            },
        };
        let at = |works: &[usize]| {
            let all = Preset::ALL.iter().enumerate();
            let statuses: Vec<_> = all.map(|(i, p)| status(*p, works.contains(&i))).collect();
            first_writable(&statuses)
        };
        assert_eq!(at(&[0, 1, 2]), 0);
        assert_eq!(at(&[2, 3]), 2);
        assert_eq!(at(&[]), 0);
        assert_eq!(first_writable(&[]), 0);
    }

    fn check(hardware: bool, works: bool) -> EncoderCheck {
        EncoderCheck {
            encoder: EncoderInfo {
                provider: "test",
                name: "hevc_card".into(),
                hardware,
            },
            result: if works {
                Ok(())
            } else {
                Err("could not open: Unknown error occurred".into())
            },
        }
    }

    #[test]
    fn why_a_preset_cant_be_written_is_said_in_plain_words() {
        let why = |tried: Vec<EncoderCheck>| {
            let status = PresetStatus {
                preset: Preset::Master4kHevc10,
                probe: EncoderProbe { tried },
            };
            cannot_write(&status, FrameRate::FPS_24)
        };
        let none = why(Vec::new());
        assert_eq!(
            none,
            "This version of Framecut has no encoder for 10-bit HEVC."
        );
        // A card would do, whatever a software encoder made of it.
        let cards = why(vec![check(true, false), check(false, false)]);
        assert!(
            cards.contains("graphics card that can write 10-bit HEVC"),
            "{cards}"
        );
        let all = why(vec![check(false, false)]);
        assert!(all.starts_with("None of Framecut's encoders"), "{all}");
        for text in [none, cards, all] {
            assert!(
                !text.contains("hevc_card") && !text.contains("error"),
                "{text}"
            );
        }
    }

    #[test]
    fn a_check_answers_only_for_its_frame_rate() {
        let (a, b) = (FrameRate::FPS_24, FrameRate::FPS_60);
        assert!(!PresetCheck::Unchecked.covers(a));
        assert!(PresetCheck::Checking(a).covers(a));
        assert!(!PresetCheck::Checking(a).covers(b));
        let done = PresetCheck::Done {
            rate: a,
            statuses: Vec::new(),
        };
        assert!(done.covers(a) && !done.covers(b));
        assert!(done.status(Preset::ALL[0], b).is_none());
        assert!(!done.is_checking());
    }

    fn secs(s: i64) -> Time {
        Time::from_secs_int(s)
    }

    fn marks(mark_in: Option<i64>, mark_out: Option<i64>) -> Marks {
        Marks {
            mark_in: mark_in.map(secs),
            mark_out: mark_out.map(secs),
        }
    }

    #[test]
    fn marks_choose_a_range_inside_the_timeline() {
        let range = |i, o| marked_range(marks(i, o), secs(10));
        assert_eq!(range(None, None), None);
        assert_eq!(range(Some(2), Some(5)), Some(secs(2)..secs(5)));
        // One mark alone reaches to the start or the end.
        assert_eq!(range(Some(2), None), Some(secs(2)..secs(10)));
        assert_eq!(range(None, Some(5)), Some(secs(0)..secs(5)));
        // Past the end there is nothing to export: an empty range, which the check names.
        assert_eq!(range(Some(4), Some(99)), Some(secs(4)..secs(10)));
        assert_eq!(range(Some(20), Some(30)), Some(secs(10)..secs(10)));
    }

    #[test]
    fn on_battery_only_export_now_runs_at_once() {
        for when in [When::Best, When::PluggedIn] {
            assert!(!when.on_battery(true), "{when:?}");
        }
        assert!(When::Now.on_battery(true));
        // Pressing Export while plugged in is no decision to drain the battery later.
        for when in [When::Best, When::Now, When::PluggedIn] {
            assert!(!when.on_battery(false), "{when:?}");
        }
    }

    #[test]
    fn progress_repaints_twice_a_second_and_elsewhere_only_for_new_words() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let percent = |p| Activity::Exporting(Some(p));
        // The exports report every 250 ms.
        let mut paint = Paint::default();
        let on_page = |paint: &mut Paint, ms| paint.due(at(ms), true, percent(1));
        assert!(on_page(&mut paint, 0));
        assert!(!on_page(&mut paint, 250));
        assert!(on_page(&mut paint, 500));
        let painted = (0..40).filter(|i| on_page(&mut paint, 1_000 + i * 250));
        assert_eq!(painted.count(), 20, "twice a second for ten seconds");

        let mut paint = Paint::default();
        assert!(paint.due(at(0), false, percent(1)));
        assert!(!paint.due(at(500), false, percent(2)), "too early");
        assert!(!paint.due(at(1_000), false, percent(1)), "the same words");
        assert!(paint.due(at(1_250), false, percent(2)));
        // A state change repainted on its own.
        paint.painted(at(1_500), Activity::Cancelling);
        assert!(!paint.due(at(2_000), false, percent(3)));
    }

    /// A take no timeline uses, a graded clip's LUT, proxies, the project and its backup.
    #[test]
    fn every_file_of_the_project_is_its_own() {
        use fc_timeline::{Edit, NewClip, TrackKind};
        let mut p = Project::new();
        let used = p.add_media("clips/a.mov");
        p.add_media("clips/unused.mov");
        let seq = crate::demo::add_default_sequence(&mut p);
        let video = |p: &Project| {
            p.sequence(seq)
                .unwrap()
                .tracks_of(TrackKind::Video)
                .next()
                .cloned()
                .unwrap()
        };
        let edit = Edit::Append {
            tracks: vec![video(&p).id()],
            clip: NewClip::new(used, Time::ZERO, secs(1)),
        };
        p.apply(seq, edit).unwrap();
        let clip = video(&p).clips()[0].id;
        let grade = fc_playback::grade::GradeParams {
            lut: Some("luts/film.cube".into()),
            ..Default::default()
        };
        p.apply(
            seq,
            Edit::SetOperations {
                clip,
                operations: vec![grade.to_operation(1)],
            },
        )
        .unwrap();
        let film = Path::new("Trip.framecut");
        let files = own_files(&p, vec!["clips/a_proxy.mp4".into()], Some(film));
        for file in [
            "clips/a.mov",
            "clips/unused.mov",
            "clips/a_proxy.mp4",
            "luts/film.cube",
            "Trip.framecut",
            "Trip.framecut.bak",
        ] {
            assert!(files.contains(&PathBuf::from(file)), "{file} in {files:?}");
        }
    }

    #[test]
    fn finished_exports_say_how_big_and_how_long() {
        let outcome = Outcome {
            bytes: 1_300_000_000,
            wall: Duration::from_secs(431),
            speed: 2.0,
            warnings: Vec::new(),
            lost_name: None,
        };
        let text = done_notice("Trip.mp4", &outcome);
        assert_eq!(text, "Exported Trip.mp4 (1.3 GB) in 7:11.");
        let outcome = Outcome {
            lost_name: Some("Trip.mp4".into()),
            ..outcome
        };
        assert_eq!(
            done_notice("Trip (2).mp4", &outcome),
            "Exported Trip (2).mp4 (1.3 GB) in 7:11. The name Trip.mp4 was taken meanwhile."
        );
    }
}
