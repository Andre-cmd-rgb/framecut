//! The export queue: one export runs at a time, the rest wait their turn, or wait for the
//! machine to be plugged in.
//!
//! This is the whole state machine and nothing else: it starts no thread, reads no file and
//! knows no window, so tests drive every state with made-up events. The workspace
//! (`delivery.rs`) asks it which export to start ([`ExportQueue::start_next`]), passes on what
//! the running one reports ([`ExportQueue::apply`]) and what the power source does
//! ([`ExportQueue::power_changed`]).

use std::path::{Path, PathBuf};
use std::time::Duration;

use fc_export::{ExportEvent, ExportProgress, ExportReport, Preset};

/// One export in the queue. Never reused, so a late event can't reach another export.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct JobId(u64);

impl JobId {
    /// For element ids.
    pub fn number(self) -> u64 {
        self.0
    }
}

/// What a finished export's row and notice say about it.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub bytes: u64,
    pub wall: Duration,
    /// Output seconds per second of work.
    pub speed: f64,
    pub warnings: Vec<String>,
    /// The name it was to have, if someone took that while it was exported.
    pub lost_name: Option<String>,
}

impl From<&ExportReport> for Outcome {
    fn from(r: &ExportReport) -> Outcome {
        Outcome {
            bytes: r.bytes,
            wall: r.wall,
            speed: r.speed,
            warnings: r.warnings.clone(),
            lost_name: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum JobState {
    /// Starts when the machine is plugged in.
    WaitingForPower,
    /// Starts when the exports before it are done.
    Queued,
    /// Its checks run and its files are being opened.
    Starting,
    Rendering(ExportProgress),
    /// Every frame is encoded; the file is being finished and checked.
    Finishing,
    /// The file was checked and is at its place.
    Done(Outcome),
    /// Why there is no file. Stays until the user retries or removes the export.
    Failed(String),
    /// Cancelled by the user, but its thread still runs (and cleans up).
    Cancelling,
    Cancelled,
}

impl JobState {
    /// Its thread runs, or is about to.
    pub fn is_active(&self) -> bool {
        matches!(
            self,
            JobState::Starting
                | JobState::Rendering(_)
                | JobState::Finishing
                | JobState::Cancelling
        )
    }

    /// Its turn is still to come.
    pub fn is_pending(&self) -> bool {
        matches!(self, JobState::WaitingForPower | JobState::Queued)
    }

    /// Nothing more happens to it by itself.
    pub fn is_over(&self) -> bool {
        matches!(
            self,
            JobState::Done(_) | JobState::Failed(_) | JobState::Cancelled
        )
    }

    /// The row's buttons, the first one being what `Enter` does.
    pub fn actions(&self) -> &'static [RowAction] {
        use RowAction::*;
        match self {
            JobState::WaitingForPower => &[StartNow, Remove],
            JobState::Queued => &[Remove],
            JobState::Starting | JobState::Rendering(_) | JobState::Finishing => &[Cancel],
            JobState::Done(_) => &[ShowInFolder, Remove],
            JobState::Failed(_) | JobState::Cancelled => &[Retry, Remove],
            JobState::Cancelling => &[],
        }
    }

    /// What `Enter` does on the row, or with `remove` `Del`: Remove, or Cancel while it runs.
    pub fn key_action(&self, remove: bool) -> Option<RowAction> {
        let mut actions = self.actions().iter().copied();
        if remove {
            actions.find(|a| matches!(a, RowAction::Remove | RowAction::Cancel))
        } else {
            actions.next()
        }
    }
}

/// A button of a queue row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RowAction {
    StartNow,
    Cancel,
    ShowInFolder,
    Retry,
    Remove,
}

impl RowAction {
    pub fn label(self) -> &'static str {
        match self {
            RowAction::StartNow => "Start now",
            RowAction::Cancel => "Cancel",
            RowAction::ShowInFolder => "Show in folder",
            RowAction::Retry => "Retry",
            RowAction::Remove => "Remove",
        }
    }
}

/// An export in the queue. `S` is what it takes to run it: the snapshot of the project.
#[derive(Debug, Clone)]
pub struct Job<S> {
    pub id: JobId,
    pub source: S,
    pub preset: Preset,
    /// Where the file goes. A name taken since it was queued moves it to the next free one
    /// when it starts, and one taken while it runs when it is done.
    pub output: PathBuf,
    /// The user chose to export without waiting for power.
    pub on_battery: bool,
    pub state: JobState,
}

impl<S> Job<S> {
    pub fn file_name(&self) -> String {
        self.output.file_name().map_or_else(
            || self.output.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        )
    }
}

/// What an event changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// The event was for an export that is over, or changes nothing.
    Nothing,
    /// Only how far the running export is.
    Progress,
    /// The export went to another state.
    State,
}

/// What the status bar says about exports, on every page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    Idle,
    /// Percent done, once frames render.
    Exporting(Option<u8>),
    Cancelling,
    /// This many exports wait for power, and none runs.
    WaitingForPower(usize),
}

/// The exports of this session, in the order they run.
#[derive(Debug)]
pub struct ExportQueue<S> {
    jobs: Vec<Job<S>>,
    last_id: u64,
}

impl<S> Default for ExportQueue<S> {
    fn default() -> Self {
        ExportQueue {
            jobs: Vec::new(),
            last_id: 0,
        }
    }
}

impl<S> ExportQueue<S> {
    pub fn jobs(&self) -> &[Job<S>] {
        &self.jobs
    }

    pub fn get(&self, id: JobId) -> Option<&Job<S>> {
        self.jobs.iter().find(|j| j.id == id)
    }

    fn get_mut(&mut self, id: JobId) -> Option<&mut Job<S>> {
        self.jobs.iter_mut().find(|j| j.id == id)
    }

    /// The running export, if any.
    pub fn active(&self) -> Option<&Job<S>> {
        self.jobs.iter().find(|j| j.state.is_active())
    }

    /// Exports whose turn is still to come.
    pub fn pending(&self) -> impl Iterator<Item = &Job<S>> {
        self.jobs.iter().filter(|j| j.state.is_pending())
    }

    /// Whether quitting now would lose an export.
    pub fn is_busy(&self) -> bool {
        self.jobs.iter().any(|j| !j.state.is_over())
    }

    /// Files exports of the queue are going to write, except `but`'s: names a new export
    /// must not take, although nothing is there yet.
    pub fn reserved(&self, but: Option<JobId>) -> Vec<PathBuf> {
        self.jobs
            .iter()
            .filter(|j| !j.state.is_over() && Some(j.id) != but)
            .map(|j| j.output.clone())
            .collect()
    }

    /// Adds an export at the end. `on_battery` is the user's choice to run it without
    /// waiting for power; `battery` is what the machine runs on now.
    pub fn add(
        &mut self,
        source: S,
        preset: Preset,
        output: PathBuf,
        on_battery: bool,
        battery: bool,
    ) -> JobId {
        self.last_id += 1;
        let id = JobId(self.last_id);
        self.jobs.push(Job {
            id,
            source,
            preset,
            output,
            on_battery,
            state: waiting_state(on_battery, battery),
        });
        id
    }

    /// The export to start now, which is then [`JobState::Starting`]: the first whose turn it
    /// is, if none runs. On battery, one that doesn't run there waits for power instead, and
    /// the next gets its turn.
    pub fn start_next(&mut self, battery: bool) -> Option<JobId> {
        if self.active().is_some() {
            return None;
        }
        for job in self.jobs.iter_mut().filter(|j| j.state.is_pending()) {
            job.state = waiting_state(job.on_battery, battery);
            if job.state == JobState::Queued {
                job.state = JobState::Starting;
                return Some(job.id);
            }
        }
        None
    }

    /// The machine was plugged in or runs on battery now. Plugged in, exports that waited for
    /// it are in line again (start them with [`ExportQueue::start_next`]). On battery the
    /// running export goes on, and the ones behind it wait for power when their turn comes.
    pub fn power_changed(&mut self, battery: bool) {
        if battery {
            return;
        }
        for job in &mut self.jobs {
            if job.state == JobState::WaitingForPower {
                job.state = JobState::Queued;
            }
        }
    }

    /// "Start now" on an export that waits for power: it runs on battery, next in its turn.
    pub fn start_now(&mut self, id: JobId) -> bool {
        match self.get_mut(id) {
            Some(job) if job.state == JobState::WaitingForPower => {
                job.on_battery = true;
                job.state = JobState::Queued;
                true
            }
            _ => false,
        }
    }

    /// Where the export writes, decided when it started.
    pub fn set_output(&mut self, id: JobId, output: PathBuf) {
        if let Some(job) = self.get_mut(id) {
            job.output = output;
        }
    }

    /// Takes what the export `id` reports.
    pub fn apply(&mut self, id: JobId, event: &ExportEvent) -> Change {
        let Some(job) = self.get_mut(id) else {
            return Change::Nothing;
        };
        if !job.state.is_active() {
            return Change::Nothing;
        }
        let cancelling = job.state == JobState::Cancelling;
        let next = match event {
            // A cancel that came too late: the file is complete and at its place.
            ExportEvent::Finished(report) => {
                let lost_name = (job.output != report.output).then(|| job.file_name());
                job.output = report.output.clone();
                JobState::Done(Outcome {
                    lost_name,
                    ..report.as_ref().into()
                })
            }
            ExportEvent::Cancelled => JobState::Cancelled,
            ExportEvent::Failed(why) if cancelling => {
                // No file either way, which is what was asked for.
                log::info!("the cancelled export stopped with: {why}");
                JobState::Cancelled
            }
            ExportEvent::Failed(why) => JobState::Failed(why.clone()),
            // On its way to the end: how far it got no longer matters.
            _ if cancelling => return Change::Nothing,
            ExportEvent::Started { frames, .. } => JobState::Rendering(ExportProgress {
                frames_done: 0,
                frames_total: *frames,
                elapsed: Duration::ZERO,
                speed: 0.0,
                remaining: None,
            }),
            ExportEvent::Progress(p) => {
                let was = matches!(job.state, JobState::Rendering(_));
                job.state = JobState::Rendering(*p);
                return if was { Change::Progress } else { Change::State };
            }
            ExportEvent::Validating => JobState::Finishing,
        };
        job.state = next;
        Change::State
    }

    /// The running export can't go on (it never got to report it itself).
    pub fn fail(&mut self, id: JobId, why: impl Into<String>) -> Change {
        self.apply(id, &ExportEvent::Failed(why.into()))
    }

    /// Cancels the running export `id`. True if its thread has to be told; it then reports
    /// when it stopped.
    pub fn cancel(&mut self, id: JobId) -> bool {
        match self.get_mut(id) {
            Some(job) if job.state.is_active() && job.state != JobState::Cancelling => {
                job.state = JobState::Cancelling;
                true
            }
            _ => false,
        }
    }

    /// Puts a failed or cancelled export back at the end of the line, the same snapshot.
    pub fn retry(&mut self, id: JobId, battery: bool) -> bool {
        let Some(i) = self.jobs.iter().position(|j| j.id == id) else {
            return false;
        };
        if !matches!(
            self.jobs[i].state,
            JobState::Failed(_) | JobState::Cancelled
        ) {
            return false;
        }
        let mut job = self.jobs.remove(i);
        job.state = waiting_state(job.on_battery, battery);
        self.jobs.push(job);
        true
    }

    /// Takes the export off the list. The running one has to be cancelled first.
    pub fn remove(&mut self, id: JobId) -> bool {
        let before = self.jobs.len();
        self.jobs.retain(|j| j.id != id || j.state.is_active());
        self.jobs.len() != before
    }

    /// The row next to `id`: the one after it, else the one before.
    pub fn neighbor(&self, id: JobId) -> Option<JobId> {
        let i = self.jobs.iter().position(|j| j.id == id)?;
        let next = self.jobs.get(i + 1);
        let next = next.or_else(|| self.jobs.get(i.checked_sub(1)?));
        next.map(|j| j.id)
    }

    /// Whether [`ExportQueue::clear_over`] would remove anything.
    pub fn has_over(&self) -> bool {
        self.jobs.iter().any(|j| j.state.is_over())
    }

    /// "Clear": removes the exports that are done, failed or cancelled.
    pub fn clear_over(&mut self) {
        self.jobs.retain(|j| !j.state.is_over());
    }

    /// Framecut is quitting: nothing else starts, and the running export is cancelled.
    /// Returns it, if its thread has to be waited for.
    pub fn stop_all(&mut self) -> Option<JobId> {
        self.jobs.retain(|j| !j.state.is_pending());
        let id = self.active()?.id;
        self.cancel(id);
        Some(id)
    }

    pub fn activity(&self) -> Activity {
        match self.active().map(|j| &j.state) {
            Some(JobState::Rendering(p)) => Activity::Exporting(Some(percent(p))),
            Some(JobState::Finishing) => Activity::Exporting(Some(100)),
            Some(JobState::Cancelling) => Activity::Cancelling,
            Some(_) => Activity::Exporting(None),
            None => match self.pending().count() {
                0 => Activity::Idle,
                n => Activity::WaitingForPower(n),
            },
        }
    }
}

fn waiting_state(on_battery: bool, battery: bool) -> JobState {
    if battery && !on_battery {
        JobState::WaitingForPower
    } else {
        JobState::Queued
    }
}

/// Whole percent of the frames done, never 100 before the last one.
pub fn percent(p: &ExportProgress) -> u8 {
    if p.frames_total == 0 {
        return 0;
    }
    let done = u128::from(p.frames_done.min(p.frames_total)) * 100;
    (done / u128::from(p.frames_total)) as u8
}

/// `0:41`, `12:05`, `1:02:03`, rounded to the second.
pub fn clock(d: Duration) -> String {
    let secs = d.as_secs() + u64::from(d.subsec_millis() >= 500);
    if secs >= 3600 {
        format!("{}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60)
    } else {
        format!("{}:{:02}", secs / 60, secs % 60)
    }
}

/// `1.2 GB`, `345 MB`, `12 KB`, in units of 1000 as disks are sold.
pub fn size_label(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= 1e12 {
        format!("{:.1} TB", b / 1e12)
    } else if b >= 999.5e6 {
        format!("{:.1} GB", b / 1e9)
    } else if b >= 9.95e6 {
        format!("{:.0} MB", b / 1e6)
    } else if b >= 999.5e3 {
        format!("{:.1} MB", b / 1e6)
    } else {
        format!("{} KB", bytes.div_ceil(1000))
    }
}

/// A row's second line. `before` is the running export's file, for one that waits for it;
/// `as_of` says when the snapshot was taken, if the timeline changed since.
pub fn detail(
    preset: Preset,
    state: &JobState,
    before: Option<&str>,
    as_of: Option<&str>,
) -> String {
    let mut text = match state {
        JobState::WaitingForPower => "Starts when you plug in".to_string(),
        JobState::Queued => match before {
            Some(file) => format!("Waiting for {file} to finish"),
            None => "Next to start".to_string(),
        },
        JobState::Starting => "Starting\u{2026}".to_string(),
        JobState::Rendering(p) => {
            let mut s = format!("{} \u{b7} {}%", preset.label(), percent(p));
            if let Some(left) = p.remaining {
                s.push_str(&format!(
                    " \u{b7} {:.1}\u{d7} \u{b7} about {} left",
                    p.speed,
                    clock(left)
                ));
            }
            s
        }
        JobState::Finishing => "Checking the file\u{2026}".to_string(),
        JobState::Done(o) => format!(
            "{} \u{b7} took {} \u{b7} {:.1}\u{d7}",
            size_label(o.bytes),
            clock(o.wall),
            o.speed
        ),
        JobState::Failed(why) => why.clone(),
        JobState::Cancelling => "Cancelling\u{2026}".to_string(),
        JobState::Cancelled => "Cancelled".to_string(),
    };
    if state.is_pending()
        && let Some(time) = as_of
    {
        text.push_str(&format!(" \u{b7} timeline as of {time}"));
    }
    text
}

/// The status bar's words for `activity`; nothing while no export runs or waits.
pub fn activity_text(activity: Activity) -> Option<String> {
    Some(match activity {
        Activity::Idle => return None,
        Activity::Exporting(None) => "Exporting\u{2026}".to_string(),
        Activity::Exporting(Some(p)) => format!("Exporting {p}%"),
        Activity::Cancelling => "Cancelling the export\u{2026}".to_string(),
        Activity::WaitingForPower(1) => "1 export waiting for power".to_string(),
        Activity::WaitingForPower(n) => format!("{n} exports waiting for power"),
    })
}

/// What quitting now would lose, as a question with its two answers (stay first); nothing to
/// ask when no export runs or waits, nor is `checked` before it joins them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuitQuestion {
    pub text: String,
    pub answers: [&'static str; 2],
}

pub fn quit_question<S>(queue: &ExportQueue<S>, checked: bool) -> Option<QuitQuestion> {
    let waiting = queue.pending().count();
    let running = queue.active().is_some();
    let (text, stay) = match (running, waiting) {
        (false, 0) if checked => (
            "An export is about to start. Quit without it?".to_string(),
            "Keep exporting",
        ),
        (false, 0) => return None,
        (true, 0) => (
            "An export is running. Quit and cancel it?".to_string(),
            "Keep exporting",
        ),
        (true, 1) => (
            "An export is running and 1 more is waiting. Quit and cancel them?".to_string(),
            "Keep exporting",
        ),
        (true, n) => (
            format!("An export is running and {n} more are waiting. Quit and cancel them?"),
            "Keep exporting",
        ),
        (false, 1) => (
            "1 export is waiting for power and won't run if you quit.".to_string(),
            "Stay",
        ),
        (false, n) => (
            format!("{n} exports are waiting for power and won't run if you quit."),
            "Stay",
        ),
    };
    Some(QuitQuestion {
        text,
        answers: [stay, "Quit"],
    })
}

/// The file name of `path`, for messages.
pub fn name_of(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_core::Time;
    use fc_export::{ExportThreads, REC709_LIMITED, StageTimes};
    use fc_media::EncoderInfo;

    const PRESET: Preset = Preset::Master4kHevc10;
    const PLUGGED: bool = false;
    const BATTERY: bool = true;

    fn queue(names: &[&str], battery: bool) -> (ExportQueue<()>, Vec<JobId>) {
        let mut q = ExportQueue::default();
        let ids = names
            .iter()
            .map(|n| q.add((), PRESET, PathBuf::from(n), false, battery))
            .collect();
        (q, ids)
    }

    fn encoder() -> EncoderInfo {
        EncoderInfo {
            provider: "fake",
            name: "fake".into(),
            hardware: false,
        }
    }

    fn started(frames: u64) -> ExportEvent {
        ExportEvent::Started {
            frames,
            encoder: encoder(),
            pixel_format: "p010le".into(),
        }
    }

    fn progress(done: u64, total: u64, secs: u64, speed: f64) -> ExportEvent {
        ExportEvent::Progress(ExportProgress {
            frames_done: done,
            frames_total: total,
            elapsed: Duration::from_secs(secs),
            speed,
            remaining: Some(Duration::from_millis(secs * 1000 * (total - done) / done)),
        })
    }

    fn finished(warnings: &[&str]) -> ExportEvent {
        finished_as("film.mp4", warnings)
    }

    fn finished_as(output: &str, warnings: &[&str]) -> ExportEvent {
        ExportEvent::Finished(Box::new(ExportReport {
            output: output.into(),
            preset: PRESET,
            frames: 240,
            duration: Time::from_secs_int(10),
            encoder: encoder(),
            pixel_format: "p010le".into(),
            decode: Vec::new(),
            renderer: "fake".into(),
            threads: ExportThreads {
                decode: 1,
                encode: 1,
            },
            encoder_options: Vec::new(),
            warnings: warnings.iter().map(|w| w.to_string()).collect(),
            bytes: 1_234_000_000,
            wall: Duration::from_secs(96),
            speed: 1.4,
            steady_speed: None,
            times: StageTimes::default(),
            validation: validation(),
        }))
    }

    fn validation() -> fc_export::Validation {
        fc_export::Validation {
            codec: "hevc".into(),
            profile: None,
            width: 3840,
            height: 2160,
            bit_depth: 10,
            chroma: fc_media::ChromaSubsampling::Cs420,
            color: REC709_LIMITED,
            frames: 240,
            duration: Time::from_secs_int(10),
            audio: None,
        }
    }

    fn state(q: &ExportQueue<()>, id: JobId) -> &JobState {
        &q.get(id).unwrap().state
    }

    fn text(q: &ExportQueue<()>, id: JobId) -> String {
        let job = q.get(id).unwrap();
        let before = q.active().map(Job::file_name);
        detail(job.preset, &job.state, before.as_deref(), None)
    }

    /// One export from the queue to its file: every state it goes through, what its row says
    /// and which buttons it has.
    #[test]
    fn a_job_goes_through_every_state() {
        let (mut q, ids) = queue(&["Trip.mp4"], PLUGGED);
        let id = ids[0];
        assert_eq!(*state(&q, id), JobState::Queued);
        assert_eq!(state(&q, id).actions(), [RowAction::Remove]);
        assert_eq!(q.activity(), Activity::WaitingForPower(1));

        assert_eq!(q.start_next(PLUGGED), Some(id));
        assert_eq!(*state(&q, id), JobState::Starting);
        assert_eq!(text(&q, id), "Starting\u{2026}");
        assert_eq!(state(&q, id).actions(), [RowAction::Cancel]);
        assert_eq!(q.activity(), Activity::Exporting(None));
        assert_eq!(q.start_next(PLUGGED), None, "one at a time");

        assert_eq!(q.apply(id, &started(240)), Change::State);
        assert_eq!(text(&q, id), "4K HEVC 10-bit master \u{b7} 0%");
        assert_eq!(q.apply(id, &progress(150, 240, 68, 1.4)), Change::Progress);
        assert_eq!(
            text(&q, id),
            "4K HEVC 10-bit master \u{b7} 62% \u{b7} 1.4\u{d7} \u{b7} about 0:41 left"
        );
        assert_eq!(state(&q, id).actions(), [RowAction::Cancel]);
        assert_eq!(q.activity(), Activity::Exporting(Some(62)));
        assert_eq!(
            activity_text(q.activity()).as_deref(),
            Some("Exporting 62%")
        );

        assert_eq!(q.apply(id, &ExportEvent::Validating), Change::State);
        assert_eq!(text(&q, id), "Checking the file\u{2026}");
        assert_eq!(state(&q, id).actions(), [RowAction::Cancel]);
        assert!(q.is_busy());

        assert_eq!(q.apply(id, &finished(&[])), Change::State);
        assert_eq!(text(&q, id), "1.2 GB \u{b7} took 1:36 \u{b7} 1.4\u{d7}");
        assert_eq!(
            state(&q, id).actions(),
            [RowAction::ShowInFolder, RowAction::Remove]
        );
        assert!(!q.is_busy());
        assert_eq!(activity_text(q.activity()), None);
        // Whatever comes after the end changes nothing.
        assert_eq!(
            q.apply(id, &ExportEvent::Failed("late".into())),
            Change::Nothing
        );
        assert!(matches!(state(&q, id), JobState::Done(o) if o.warnings.is_empty()));
    }

    /// Another program took the name during the export: the row shows the file there is.
    #[test]
    fn a_finished_job_names_the_file_it_became() {
        let (mut q, ids) = queue(&["Trip.mp4", "b.mp4"], PLUGGED);
        q.start_next(PLUGGED);
        q.apply(
            ids[0],
            &finished_as("Trip (2).mp4", &["the name was taken"]),
        );
        let job = q.get(ids[0]).unwrap();
        assert_eq!(job.file_name(), "Trip (2).mp4");
        assert!(matches!(&job.state, JobState::Done(o)
            if o.lost_name.as_deref() == Some("Trip.mp4")));
        q.start_next(PLUGGED);
        q.apply(ids[1], &finished_as("b.mp4", &[]));
        assert!(matches!(state(&q, ids[1]), JobState::Done(o) if o.lost_name.is_none()));
    }

    #[test]
    fn jobs_run_in_order_one_after_another() {
        let (mut q, ids) = queue(&["a.mp4", "b.mp4", "c.mp4"], PLUGGED);
        assert_eq!(q.start_next(PLUGGED), Some(ids[0]));
        assert_eq!(text(&q, ids[1]), "Waiting for a.mp4 to finish");
        assert_eq!(text(&q, ids[2]), "Waiting for a.mp4 to finish");
        q.apply(ids[0], &finished(&["an option was ignored"]));
        assert!(matches!(state(&q, ids[0]), JobState::Done(o) if o.warnings.len() == 1));
        assert_eq!(q.start_next(PLUGGED), Some(ids[1]));
        // A failure doesn't hold up the ones behind it.
        q.apply(ids[1], &ExportEvent::Failed("disk full".into()));
        assert_eq!(q.start_next(PLUGGED), Some(ids[2]));
        // Names of exports still to be written stay taken; finished ones don't.
        assert_eq!(q.reserved(None), [PathBuf::from("c.mp4")]);
        assert!(q.reserved(Some(ids[2])).is_empty());
    }

    #[test]
    fn a_failed_job_keeps_its_reason_until_retried() {
        let (mut q, ids) = queue(&["a.mp4", "b.mp4"], PLUGGED);
        q.start_next(PLUGGED);
        q.apply(ids[0], &started(10));
        q.apply(ids[0], &ExportEvent::Failed("the disk is full".into()));
        assert_eq!(text(&q, ids[0]), "the disk is full");
        assert_eq!(
            state(&q, ids[0]).actions(),
            [RowAction::Retry, RowAction::Remove]
        );
        assert_eq!(q.start_next(PLUGGED), Some(ids[1]));
        assert_eq!(text(&q, ids[0]), "the disk is full", "still there");

        // Retried, it goes behind the others.
        assert!(q.retry(ids[0], PLUGGED));
        assert_eq!(*state(&q, ids[0]), JobState::Queued);
        assert_eq!(q.jobs().last().unwrap().id, ids[0]);
        assert!(!q.retry(ids[0], PLUGGED), "already in line");
        assert!(!q.retry(ids[1], PLUGGED), "it runs");
        q.apply(ids[1], &finished(&[]));
        assert_eq!(q.start_next(PLUGGED), Some(ids[0]));
    }

    #[test]
    fn cancelling_waits_for_the_thread_to_stop() {
        let (mut q, ids) = queue(&["a.mp4", "b.mp4"], PLUGGED);
        q.start_next(PLUGGED);
        q.apply(ids[0], &started(10));
        assert!(q.cancel(ids[0]));
        assert!(!q.cancel(ids[0]), "told once");
        assert_eq!(text(&q, ids[0]), "Cancelling\u{2026}");
        assert!(state(&q, ids[0]).actions().is_empty());
        assert_eq!(q.activity(), Activity::Cancelling);
        // Events already on their way change nothing, and nothing else starts yet.
        assert_eq!(q.apply(ids[0], &progress(5, 10, 1, 1.0)), Change::Nothing);
        assert_eq!(q.apply(ids[0], &ExportEvent::Validating), Change::Nothing);
        assert_eq!(q.start_next(PLUGGED), None);
        assert!(!q.remove(ids[0]), "its thread still runs");
        assert_eq!(q.apply(ids[0], &ExportEvent::Cancelled), Change::State);
        assert_eq!(text(&q, ids[0]), "Cancelled");
        assert_eq!(
            state(&q, ids[0]).actions(),
            [RowAction::Retry, RowAction::Remove]
        );
        assert_eq!(q.start_next(PLUGGED), Some(ids[1]));

        // A cancel that comes after the file was published: the file is there, so it's done.
        q.cancel(ids[1]);
        q.apply(ids[1], &finished(&[]));
        assert!(matches!(state(&q, ids[1]), JobState::Done(_)));
        // One that fails on its way out was still cancelled.
        assert!(q.retry(ids[0], PLUGGED));
        q.start_next(PLUGGED);
        q.cancel(ids[0]);
        q.fail(ids[0], "the encoder stopped");
        assert_eq!(*state(&q, ids[0]), JobState::Cancelled);
        assert!(!q.cancel(ids[0]) && !q.cancel(JobId(99)));
    }

    #[test]
    fn on_battery_jobs_wait_for_power_and_start_in_order() {
        let (mut q, ids) = queue(&["a.mp4", "b.mp4", "c.mp4"], BATTERY);
        assert!(
            q.jobs()
                .iter()
                .all(|j| j.state == JobState::WaitingForPower)
        );
        assert_eq!(q.start_next(BATTERY), None);
        assert_eq!(text(&q, ids[0]), "Starts when you plug in");
        assert_eq!(
            state(&q, ids[0]).actions(),
            [RowAction::StartNow, RowAction::Remove]
        );
        assert_eq!(
            activity_text(q.activity()).as_deref(),
            Some("3 exports waiting for power")
        );

        // Plugged in: all in line, the first starts.
        q.power_changed(PLUGGED);
        assert_eq!(q.start_next(PLUGGED), Some(ids[0]));
        assert_eq!(text(&q, ids[1]), "Waiting for a.mp4 to finish");
        // Unplugged meanwhile: the running one goes on; the next waits when its turn comes.
        q.power_changed(BATTERY);
        assert_eq!(*state(&q, ids[0]), JobState::Starting);
        assert_eq!(*state(&q, ids[1]), JobState::Queued);
        q.apply(ids[0], &finished(&[]));
        assert_eq!(q.start_next(BATTERY), None);
        assert_eq!(*state(&q, ids[1]), JobState::WaitingForPower);
        assert_eq!(*state(&q, ids[2]), JobState::WaitingForPower);
        q.power_changed(PLUGGED);
        assert_eq!(q.start_next(PLUGGED), Some(ids[1]));
    }

    #[test]
    fn export_now_on_battery_passes_the_ones_that_wait() {
        let (mut q, ids) = queue(&["a.mp4", "b.mp4"], BATTERY);
        let now = q.add((), PRESET, "now.mp4".into(), true, BATTERY);
        assert_eq!(*state(&q, now), JobState::Queued);
        assert_eq!(q.start_next(BATTERY), Some(now));
        assert_eq!(*state(&q, ids[0]), JobState::WaitingForPower);
        // "Start now" on a waiting one: it runs after the current one, still on battery.
        assert!(q.start_now(ids[1]));
        assert!(!q.start_now(ids[1]) && !q.start_now(now));
        assert_eq!(text(&q, ids[1]), "Waiting for now.mp4 to finish");
        q.apply(now, &ExportEvent::Failed("no".into()));
        assert_eq!(q.start_next(BATTERY), Some(ids[1]));
        // A retry on battery keeps the choice made on the button.
        q.apply(ids[1], &ExportEvent::Failed("no".into()));
        assert!(q.retry(ids[1], BATTERY));
        assert_eq!(*state(&q, ids[1]), JobState::Queued);
        q.start_now(ids[0]);
        q.start_next(BATTERY);
        q.remove(ids[0]);
        let (mut q, ids) = queue(&["a.mp4"], PLUGGED);
        q.start_next(PLUGGED);
        q.apply(ids[0], &ExportEvent::Failed("no".into()));
        assert!(q.retry(ids[0], BATTERY));
        assert_eq!(*state(&q, ids[0]), JobState::WaitingForPower);
    }

    #[test]
    fn removing_and_clearing() {
        let (mut q, ids) = queue(&["a.mp4", "b.mp4", "c.mp4", "d.mp4"], PLUGGED);
        assert!(!q.has_over());
        q.start_next(PLUGGED);
        q.apply(ids[0], &finished(&[]));
        q.start_next(PLUGGED);
        q.apply(ids[1], &ExportEvent::Failed("no".into()));
        q.start_next(PLUGGED);
        assert!(q.has_over());
        q.clear_over();
        assert_eq!(
            q.jobs().iter().map(|j| j.id).collect::<Vec<_>>(),
            [ids[2], ids[3]]
        );
        assert!(!q.remove(ids[2]), "running: cancel it first");
        assert!(q.remove(ids[3]));
        assert!(!q.remove(ids[3]));
        // An event of a removed export goes nowhere.
        assert_eq!(q.apply(ids[3], &started(1)), Change::Nothing);
    }

    #[test]
    fn quitting_asks_about_what_would_be_lost() {
        let ask = |q: &ExportQueue<()>| quit_question(q, false).map(|a| (a.text, a.answers[0]));
        let (mut q, ids) = queue(&[], PLUGGED);
        assert!(ids.is_empty() && ask(&q).is_none());
        // Export was pressed, and the timeline is still being checked.
        assert_eq!(
            quit_question(&q, true).unwrap().text,
            "An export is about to start. Quit without it?"
        );
        let first = q.add((), PRESET, "a.mp4".into(), false, BATTERY);
        assert_eq!(
            ask(&q).unwrap(),
            (
                "1 export is waiting for power and won't run if you quit.".to_string(),
                "Stay"
            )
        );
        q.power_changed(PLUGGED);
        q.start_next(PLUGGED);
        assert_eq!(
            ask(&q).unwrap(),
            (
                "An export is running. Quit and cancel it?".to_string(),
                "Keep exporting"
            )
        );
        q.add((), PRESET, "b.mp4".into(), false, PLUGGED);
        q.add((), PRESET, "c.mp4".into(), false, PLUGGED);
        assert!(ask(&q).unwrap().0.contains("2 more are waiting"));

        // Quitting: what waits is gone, the running one is told to stop, and once it did
        // nothing is left to start or to ask about.
        assert_eq!(q.stop_all(), Some(first));
        assert_eq!(*state(&q, first), JobState::Cancelling);
        assert_eq!(q.jobs().len(), 1);
        assert_eq!(q.stop_all(), Some(first), "still stopping");
        q.apply(first, &ExportEvent::Cancelled);
        assert_eq!(q.start_next(PLUGGED), None);
        assert_eq!(q.stop_all(), None);
        assert!(ask(&q).is_none());
    }

    #[test]
    fn labels() {
        assert_eq!(clock(Duration::from_millis(41_400)), "0:41");
        assert_eq!(clock(Duration::from_millis(59_600)), "1:00");
        assert_eq!(clock(Duration::from_secs(3723)), "1:02:03");
        assert_eq!(size_label(1_234_000_000), "1.2 GB");
        assert_eq!(size_label(345_400_000), "345 MB");
        assert_eq!(size_label(4_420_000), "4.4 MB");
        assert_eq!(size_label(999_700_000), "1.0 GB");
        assert_eq!(size_label(999_600), "1.0 MB");
        assert_eq!(size_label(12_300), "13 KB");
        assert_eq!(size_label(2_500_000_000_000), "2.5 TB");
        let p = |done, total| {
            percent(&ExportProgress {
                frames_done: done,
                frames_total: total,
                elapsed: Duration::ZERO,
                speed: 0.0,
                remaining: None,
            })
        };
        assert_eq!((p(0, 0), p(999, 1000), p(1000, 1000)), (0, 99, 100));
        // The snapshot's age shows only while the export waits.
        assert_eq!(
            detail(PRESET, &JobState::WaitingForPower, None, Some("14:32")),
            "Starts when you plug in \u{b7} timeline as of 14:32"
        );
        assert_eq!(
            detail(PRESET, &JobState::Finishing, None, Some("14:32")),
            "Checking the file\u{2026}"
        );
    }

    #[test]
    fn a_removed_row_leaves_the_keyboard_on_its_neighbor() {
        let (q, ids) = queue(&["a", "b", "c"], PLUGGED);
        assert_eq!(q.neighbor(ids[0]), Some(ids[1]));
        assert_eq!(q.neighbor(ids[1]), Some(ids[2]));
        assert_eq!(q.neighbor(ids[2]), Some(ids[1]));
        let (q, ids) = queue(&["a"], PLUGGED);
        assert_eq!(q.neighbor(ids[0]), None);
    }
}
