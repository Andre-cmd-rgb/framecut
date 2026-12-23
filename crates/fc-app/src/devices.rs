//! The devices playback needs: a graphics device to show video with, and a sound output.
//!
//! Either can be missing (no graphics driver, a remote session, no speakers) or stop working
//! while Framecut runs. An alert then stays on screen that says so, with the reason, what
//! still works and **Try again**; the reason also goes into the log and the diagnostic report.
//! Nothing pretends to play: without a viewer the playhead still moves, for editing, but Play
//! says why it doesn't, and without a sound output the picture plays on a clock of its own.
//!
//! Whoever notices reports it from its own thread, as a [`DeviceReport`]: the viewer's sink
//! when a picture can't be shown and the engine when it finds the graphics device lost, maybe
//! while decoding (both in `playback.rs`), the audio thread when no output opens
//! (`fc_playback::SoundOutput`). A graphics device often comes back within a moment (its
//! driver was updated or reset) and the viewer then repairs itself, so a failing picture is
//! asked for once more before the user is told.

use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use fc_core::Time;
use fc_media::ProviderRegistry;
use fc_playback::{EngineConfig, LateSound, PlaybackHealth, SoundOutput, SourceResolver};
use fc_power::PowerProfile;
use futures::channel::mpsc::UnboundedSender;
use gpui::{App, Context, Task, Window};
use raw_window_handle::HasWindowHandle;

use crate::alerts::AlertKind;
use crate::platform;
use crate::playback::PlaybackHub;
use crate::source_frames::SourceTransport;
use crate::transport::{Slot, StubTransport, Transport, TransportStatus, TransportSubscription};
use crate::viewer::{NoVideo, StubSurface, SurfaceLink, VideoSurface};
use crate::workspace::Workspace;

/// How long a graphics device gets to come back before the picture is asked for again, and
/// how long that picture gets to arrive.
const REPAIR_TIME: Duration = Duration::from_secs(3);
const REDRAW_TIME: Duration = Duration::from_secs(1);

/// A device stopped working or works again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceReport {
    /// The viewer couldn't show a picture (why), or shows them again. Sent when that changes,
    /// not for every picture.
    Video(Result<(), String>),
    /// Every try to open a sound output.
    Sound(SoundOutput),
    /// Not a device of the computer's, but the drive a file is on: it is too slow for the
    /// sound, or no longer (`late_sound.rs`).
    LateSound(LateSound),
}

impl DeviceReport {
    /// Whether this comes from a viewer replaced since: it says that pictures show, while the
    /// viewer in use doesn't (`works`).
    fn is_outdated(&self, works: bool) -> bool {
        !works && *self == DeviceReport::Video(Ok(()))
    }
}

/// What the workspace does about a report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Next {
    Nothing,
    /// Give the viewer a moment to repair itself, then ask for the picture again.
    AwaitRepair,
    /// What the user is told changed.
    Tell,
    /// The user's Try again found no sound output either.
    StillNoSound,
    /// The user's Try again found a sound output.
    SoundIsBack,
}

/// What is known of the devices.
#[derive(Default)]
pub struct Devices {
    /// Why there is no video, once the user is told.
    video: Option<NoVideo>,
    /// Why the last picture couldn't be shown, while that may still pass.
    failing: Option<String>,
    /// `None` until something with sound was played.
    sound: Option<SoundOutput>,
    /// The user pressed Try again for the sound; the answer isn't here yet.
    trying_sound: bool,
    repair: Option<Task<()>>,
}

impl Devices {
    fn hear(&mut self, report: DeviceReport) -> Next {
        match report {
            DeviceReport::Video(Ok(())) => {
                self.failing = None;
                self.repair = None;
                match self.video.take() {
                    Some(_) => Next::Tell,
                    None => Next::Nothing,
                }
            }
            DeviceReport::Video(Err(why)) => {
                let waiting = self.failing.replace(why).is_some();
                if waiting || self.video.is_some() {
                    Next::Nothing
                } else {
                    Next::AwaitRepair
                }
            }
            DeviceReport::LateSound(_) => Next::Nothing,
            DeviceReport::Sound(sound) => {
                let trying = std::mem::take(&mut self.trying_sound);
                let missing = matches!(sound, SoundOutput::Missing(_));
                let changed = self.sound.as_ref() != Some(&sound);
                self.sound = Some(sound);
                match (trying, missing) {
                    (true, true) => Next::StillNoSound,
                    (true, false) => Next::SoundIsBack,
                    (false, _) if changed => Next::Tell,
                    (false, _) => Next::Nothing,
                }
            }
        }
    }

    /// The viewer had its moment, and still `fails` or not. Whether that is something new to
    /// tell the user.
    fn repair_time_is_over(&mut self, fails: bool) -> bool {
        self.repair = None;
        let Some(why) = self.failing.take().filter(|_| fails) else {
            return false;
        };
        self.video = Some(NoVideo::Failed(why));
        true
    }

    /// The sound output, for the diagnostic report.
    pub fn sound_label(&self) -> String {
        match &self.sound {
            None => "not used yet".to_string(),
            Some(SoundOutput::Works) => "works".to_string(),
            Some(SoundOutput::Missing(why)) => format!("none ({why})"),
        }
    }
}

/// What the alert says while the viewer shows nothing. `ran`: it worked before.
fn no_video_text(problem: &NoVideo, ran: bool) -> String {
    match problem {
        NoVideo::Unsupported => "Video can't play: Framecut can't show video on this system yet. \
                                 You can still edit and save."
            .to_string(),
        NoVideo::Failed(why) if ran => format!(
            "The viewer stopped showing video. Your project is safe, and you can still edit and \
             save. Try again to restart the viewer. ({why})"
        ),
        NoVideo::Failed(why) => format!(
            "Video can't play: Framecut can't use this computer's graphics. You can still edit \
             and save. Update the graphics driver, then try again. ({why})"
        ),
    }
}

fn no_sound_text(why: &str) -> String {
    format!(
        "No sound: Framecut found no working speakers or headphones. Video plays without sound, \
         and exports keep theirs. Connect or turn on a sound output, then try again. ({why})"
    )
}

/// Whether a clock stands in for the missing viewer, to try the interface on a system without
/// a video adapter. Development builds only, and only when asked for; the viewer says so.
pub fn simulated() -> bool {
    cfg!(debug_assertions) && std::env::var_os("FRAMECUT_SIMULATE_PLAYBACK").is_some()
}

/// The surface for `window`'s viewer, on the GPU `power` prefers. One that can't be made shows
/// nothing and says why ([`VideoSurface::problem`]).
pub fn video_surface(window: &Window, power: &PowerProfile) -> Box<dyn VideoSurface> {
    match HasWindowHandle::window_handle(window) {
        Ok(handle) => platform::VIDEO_SURFACE(handle.as_raw(), power),
        Err(e) => Box::new(StubSurface(NoVideo::Failed(format!(
            "no native window: {e}"
        )))),
    }
}

/// Where playback reports to, from any thread. Kept, so that a viewer made later reports to
/// the same place.
#[derive(Debug, Clone)]
pub struct PlaybackEvents {
    pub status: UnboundedSender<(Slot, TransportStatus)>,
    pub health: UnboundedSender<PlaybackHealth>,
    pub devices: UnboundedSender<DeviceReport>,
    /// The viewer shows something else, maybe without a new position.
    pub shown: UnboundedSender<()>,
}

/// The two programs, playing into one surface.
pub struct Playback {
    /// `None` without a surface that shows video: the transports only move the playhead then.
    pub hub: Option<Rc<PlaybackHub>>,
    pub timeline: Rc<dyn Transport>,
    pub source: Rc<SourceTransport>,
    pub subscriptions: Vec<TransportSubscription>,
}

impl Playback {
    pub fn new(
        surface: &SurfaceLink,
        providers: ProviderRegistry,
        power: PowerProfile,
        resolver: Arc<dyn SourceResolver>,
        events: &PlaybackEvents,
        cx: &App,
    ) -> Playback {
        let hub = surface.sink().map(|sink| {
            // Nothing in the app reads the trace.
            let config = EngineConfig {
                trace: false,
                ..EngineConfig::default()
            };
            PlaybackHub::new(sink, providers, power, resolver, config)
        });
        let program = |slot| -> Rc<dyn Transport> {
            match &hub {
                Some(h) => Rc::new(h.transport(slot)),
                None => Rc::new(StubTransport::new(
                    cx.foreground_executor().clone(),
                    cx.background_executor().clone(),
                    simulated(),
                )),
            }
        };
        let timeline = program(Slot::Timeline);
        let source = Rc::new(SourceTransport::new(program(Slot::Source)));
        if let Some(h) = &hub {
            // Rarely, never per frame: the engine holds a state for seconds before leaving it.
            let tx = events.health.clone();
            h.on_health(move |health| {
                let _ = tx.unbounded_send(health);
            });
            let tx = events.devices.clone();
            h.on_devices(move |report| {
                let _ = tx.unbounded_send(report);
            });
            let tx = events.shown.clone();
            h.on_shown(move || {
                let _ = tx.unbounded_send(());
            });
        }
        let mut subscriptions = Vec::new();
        for (slot, transport) in [
            (Slot::Timeline, &*timeline),
            (Slot::Source, &*source as &dyn Transport),
        ] {
            let tx = events.status.clone();
            subscriptions.push(transport.subscribe(Box::new(move |status| {
                let _ = tx.unbounded_send((slot, status));
            })));
        }
        Playback {
            hub,
            timeline,
            source,
            subscriptions,
        }
    }
}

impl Workspace {
    /// Takes note of what the surface just made can do: tells the user if it can't show video,
    /// and writes the GPU into the session's details.
    pub(crate) fn note_surface(&mut self) {
        self.devices.video = self.surface.problem().filter(|_| !simulated());
        self.devices.failing = None;
        self.devices.repair = None;
        self.note_video();
        self.show_device_alerts(false);
    }

    /// Writes how video is shown, or why not, into the log and the session's details.
    fn note_video(&self) {
        let label = self.video_label();
        if self.devices.video.is_some() {
            log::warn!("no video: {label}");
        }
        if let Some(d) = &self.diag {
            d.set_detail("gpu", &label);
        }
    }

    /// The GPU video shows with, or why it doesn't, for the diagnostic report.
    pub fn video_label(&self) -> String {
        let problem = self
            .devices
            .video
            .clone()
            .or_else(|| self.surface.problem());
        match problem {
            None => self
                .surface
                .adapter_name()
                .unwrap_or_else(|| "unknown".to_string()),
            Some(NoVideo::Unsupported) => "none (no video on this system)".to_string(),
            Some(NoVideo::Failed(why)) => format!("none ({why})"),
        }
    }

    /// Shows, changes or clears the devices' alerts. `ran`: the viewer worked before.
    fn show_device_alerts(&mut self, ran: bool) {
        match &self.devices.video {
            Some(problem) => {
                self.alerts
                    .set(AlertKind::NoVideo, no_video_text(problem, ran));
            }
            None => {
                self.alerts.clear(AlertKind::NoVideo);
            }
        }
        match &self.devices.sound {
            Some(SoundOutput::Missing(why)) => {
                self.alerts.set(AlertKind::NoSound, no_sound_text(why));
            }
            _ => {
                self.alerts.clear(AlertKind::NoSound);
            }
        }
    }

    /// A device stopped working or works again.
    pub(crate) fn device_report(&mut self, report: DeviceReport, cx: &mut Context<Self>) {
        let works = self.hub.as_ref().is_some_and(|h| !h.viewer_fails());
        if report.is_outdated(works) {
            return;
        }
        if let DeviceReport::LateSound(news) = &report {
            return self.late_sound(news, cx);
        }
        let sound = matches!(report, DeviceReport::Sound(_));
        let next = self.devices.hear(report);
        if next == Next::AwaitRepair {
            self.devices.repair = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(REPAIR_TIME).await;
                let _ = this.update(cx, |this, _| {
                    if let Some(h) = &this.hub {
                        h.redraw();
                    }
                });
                cx.background_executor().timer(REDRAW_TIME).await;
                let _ = this.update(cx, |this, cx| {
                    // Asked, not remembered: a report may come from a viewer replaced since.
                    let fails = this.hub.as_ref().is_some_and(|h| h.viewer_fails());
                    if this.devices.repair_time_is_over(fails) {
                        this.tell_of_video(true, cx);
                    }
                });
            }));
            return;
        }
        if next == Next::Nothing {
            return;
        }
        if !sound {
            self.tell_of_video(true, cx);
            return;
        }
        if let Some(d) = &self.diag {
            d.set_detail("sound output", &self.devices.sound_label());
        }
        self.show_device_alerts(true);
        match next {
            Next::StillNoSound => self.show_message("There is still no sound output", true, cx),
            Next::SoundIsBack => {
                if let Some(h) = &self.hub {
                    h.join_sound();
                }
                self.show_message("Sound works again", false, cx);
            }
            _ => cx.notify(),
        }
    }

    fn tell_of_video(&mut self, ran: bool, cx: &mut Context<Self>) {
        self.note_video();
        self.show_device_alerts(ran);
        cx.notify();
    }

    /// Whether Play plays. If not, says so.
    pub(crate) fn can_play(&mut self, cx: &mut Context<Self>) -> bool {
        if self.hub.is_some() || simulated() {
            return true;
        }
        self.show_message("Video can't play on this computer right now", true, cx);
        false
    }

    /// `Playing` or `Paused`, for the viewer without a picture.
    pub(crate) fn playing_label(&self, playing: bool) -> &'static str {
        match (self.hub.is_some(), playing) {
            (true, true) => "Playing",
            (true, false) => "Paused",
            (false, _) if !simulated() => "Video can't play",
            (false, true) => "Simulated playback",
            (false, false) => "Paused (simulated playback)",
        }
    }

    /// Whether another try can make a viewer that shows video.
    pub(crate) fn can_retry_video(&self) -> bool {
        self.surface.problem() != Some(NoVideo::Unsupported)
    }

    /// The alert's Try again, and the way back from any graphics device that is lost for good:
    /// lets go of the viewer, the engine and every decoder on the old device and makes them
    /// anew, with the same programs at the same times.
    pub fn retry_video(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        log::info!("starting the viewer again");
        let times = (self.playhead, self.source_time);
        // The old surface and everything on its device go first: two viewers don't share a
        // window.
        let none = StubSurface(NoVideo::Failed("restarting".to_string()));
        self.connect_playback(SurfaceLink::new(Box::new(none)), cx);
        let surface = SurfaceLink::new(video_surface(window, &self.power));
        self.connect_playback(surface, cx);
        self.set_on_screen(window.visibility().is_visible(), cx);
        self.load_programs(times, cx);
        self.note_surface();
        if self.devices.video.is_some() {
            self.show_message("Video still can't play", true, cx);
        } else {
            self.show_message("Restarted the viewer", false, cx);
        }
    }

    /// The alert's Try again for the sound. The answer arrives as a [`DeviceReport`].
    pub fn retry_sound(&mut self, cx: &mut Context<Self>) {
        if let Some(h) = &self.hub {
            self.devices.trying_sound = true;
            h.try_sound();
            cx.notify();
        }
    }

    /// Plays into `surface` from now on. The programs are loaded afterwards.
    fn connect_playback(&mut self, surface: SurfaceLink, cx: &mut Context<Self>) {
        let playback = Playback::new(
            &surface,
            self.providers.clone(),
            self.power,
            Arc::clone(&self.resolver) as _,
            &self.playback_events,
            cx,
        );
        self.hub = playback.hub;
        // What the audio thread before told; the new one counts anew.
        self.late_sound(&LateSound::Over, cx);
        if let Some(h) = &self.hub {
            h.set_grade_bypass(self.grade.bypass);
        }
        self.timeline_transport = playback.timeline;
        self.source_transport = playback.source;
        self.transport_subscriptions = playback.subscriptions;
        self.surface = surface;
        self.shown = None;
        self.set_health(PlaybackHealth::default(), cx);
    }

    /// Loads both programs into new transports, paused at `times` (timeline, source).
    fn load_programs(&mut self, times: (Time, Time), cx: &mut Context<Self>) {
        self.timeline_rate = fc_core::Rational::ZERO;
        self.source_rate = fc_core::Rational::ZERO;
        self.note_playing();
        self.share_work();
        self.reload_timeline_program();
        self.reload_source_program(cx);
        self.sync_viewer();
        self.seek_timeline(times.0, cx);
        self.seek_source(times.1, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failed(why: &str) -> DeviceReport {
        DeviceReport::Video(Err(why.to_string()))
    }

    #[test]
    fn a_picture_that_fails_for_a_moment_worries_nobody() {
        let mut d = Devices::default();
        assert_eq!(d.hear(failed("reset")), Next::AwaitRepair);
        assert_eq!(
            d.hear(DeviceReport::Video(Ok(()))),
            Next::Nothing,
            "repaired"
        );
        assert!(!d.repair_time_is_over(false));
        assert_eq!(d.video, None);
        // The report of a viewer that was replaced meanwhile.
        assert_eq!(d.hear(failed("reset")), Next::AwaitRepair);
        assert!(!d.repair_time_is_over(false));
        assert_eq!((d.video, d.failing), (None, None));
    }

    #[test]
    fn a_viewer_that_stays_broken_is_told_until_it_works() {
        let mut d = Devices::default();
        assert_eq!(d.hear(failed("reset")), Next::AwaitRepair);
        assert_eq!(d.hear(failed("removed")), Next::Nothing, "one wait at once");
        assert!(d.repair_time_is_over(true));
        assert_eq!(d.video, Some(NoVideo::Failed("removed".to_string())));
        assert_eq!(d.hear(failed("removed")), Next::Nothing, "already told");
        assert_eq!(d.hear(DeviceReport::Video(Ok(()))), Next::Tell);
        assert_eq!(d.video, None);
        // The next time counts anew.
        assert_eq!(d.hear(failed("reset")), Next::AwaitRepair);
    }

    #[test]
    fn only_the_viewer_in_use_says_that_video_works() {
        let shows = DeviceReport::Video(Ok(()));
        assert!(!shows.is_outdated(true));
        assert!(shows.is_outdated(false), "the last word of one replaced");
        assert!(!failed("reset").is_outdated(false));
        assert!(!DeviceReport::Sound(SoundOutput::Works).is_outdated(false));
    }

    #[test]
    fn missing_sound_is_told_once_and_try_again_always_answers() {
        let missing = || DeviceReport::Sound(SoundOutput::Missing("no device".to_string()));
        let works = || DeviceReport::Sound(SoundOutput::Works);
        let mut d = Devices::default();
        assert_eq!(d.sound_label(), "not used yet");
        assert_eq!(d.hear(missing()), Next::Tell);
        assert_eq!(d.sound_label(), "none (no device)");
        assert_eq!(d.hear(missing()), Next::Nothing, "every start tries again");
        d.trying_sound = true;
        assert_eq!(d.hear(missing()), Next::StillNoSound);
        d.trying_sound = true;
        assert_eq!(d.hear(works()), Next::SoundIsBack);
        assert_eq!(d.sound_label(), "works");
        assert_eq!(d.hear(works()), Next::Nothing);
        assert_eq!(d.hear(missing()), Next::Tell, "lost while playing");
        assert_eq!(d.hear(works()), Next::Tell, "found by playing again");
    }

    #[test]
    fn the_alerts_say_what_works_what_to_do_and_why() {
        let why = || NoVideo::Failed("no device: 0x887a0004".to_string());
        let never = no_video_text(&why(), false);
        let stopped = no_video_text(&why(), true);
        for text in [&never, &stopped, &no_sound_text("no device: 0x887a0004")] {
            assert!(text.contains("try again") || text.contains("Try again"));
            assert!(text.ends_with("(no device: 0x887a0004)"));
        }
        for text in [
            &never,
            &stopped,
            &no_video_text(&NoVideo::Unsupported, false),
        ] {
            assert!(text.contains("edit and"), "{text}");
        }
        assert!(!no_video_text(&NoVideo::Unsupported, false).contains("ry again"));
    }
}
