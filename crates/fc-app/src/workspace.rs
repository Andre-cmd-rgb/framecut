//! The workspace: one project, the current page and everything the panels share (playhead,
//! selection, marks, layout). Panels are drawn in `ui/`; this file holds state and commands.
//! Project files are in `project_commands.rs`, grading in `grading.rs`.
//!
//! Every change to the timeline goes through [`Project::apply`], so each user action is one
//! undo step, and reloads the timeline into the playback engine. The view redraws only after a
//! real change (`cx.notify()`), never on a timer, except while the transport plays, when
//! playhead updates are limited to 30 per second (see [`pump_updates`]).

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use fc_catalog::{ImportEvent, ImportSummary, ThumbnailEvent};
use fc_core::{ClipId, FrameRate, MediaId, Rational, Rounding, Time, TrackId};
use fc_media::{ProviderRegistry, VideoStreamInfo};
use fc_playback::grade::LutCache;
use fc_playback::{PlaybackHealth, PreviewQuality};
use fc_power::{PowerProfile, PreviewCeiling, ProfileKind};
use fc_timeline::{
    Clip, Created, Edit, EditError, NO_MEDIA, NewClip, Project, Sequence, TrackFlags, TrackKind,
};
use futures::StreamExt;
use futures::channel::mpsc::{self, UnboundedReceiver};
use gpui::{
    App, Bounds, Context, FocusHandle, PathPromptOptions, Pixels, RenderImage, ScrollHandle,
    SharedString, Subscription, Task, Window,
};

use crate::commands;
use crate::delivery::Deliver;
use crate::demo;
use crate::devices::{DeviceReport, Devices, Playback, PlaybackEvents};
use crate::edit_errors::{ErrorNames, edit_error_text};
use crate::grade::{GradeEditor, GradeField};
use crate::held_keys::HeldKeys;
use crate::levels::LevelEditor;
use crate::library::{self, HeadKey, Library, LibraryEvent};
use crate::live_edit::LiveEdit;
use crate::media::{Marks, MediaItem, whole_frames};
use crate::names;
use crate::notice::{Notice, Notices};
use crate::playback::{PlaybackHub, Shown};
use crate::power::PowerWatch;
use crate::project_commands::{SaveQueue, Then};
use crate::project_file::{ProjectFile, RecoveryWriter};
use crate::recovery::RecoveryBar;
use crate::resolver::CatalogResolver;
use crate::selection::TimelineSelection;
use crate::settings::{Layout, Settings};
use crate::source_frames::{PictureTimes, SourceTransport};
use crate::theme::Theme;
use crate::timescale::{TimeScale, snap_to_frame};
use crate::title_editor::TitleEditor;
use crate::transport::{
    Program, Slot, Transport, TransportStatus, TransportSubscription, judge, pump_updates, shuttle,
};
use crate::ui::menu::Menu;
use crate::ui::panel::Panels;
use crate::ui::timecode_entry::TimecodeEntry;
use crate::ui::timeline::{EditUi, LaneCache, TimelineDrag};
use crate::ui::value_field::ValueEdit;
use crate::viewer::{SurfaceLink, VideoSurface};
use crate::waveforms::Waveforms;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Media,
    Edit,
    Color,
    Deliver,
}

impl Page {
    pub const ALL: [Page; 4] = [Page::Media, Page::Edit, Page::Color, Page::Deliver];

    pub fn label(self) -> &'static str {
        match self {
            Page::Media => "Media",
            Page::Edit => "Edit",
            Page::Color => "Color",
            Page::Deliver => "Deliver",
        }
    }
}

/// What the viewer shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewerMode {
    /// The selected media clip, with its own playhead and marks.
    Source,
    /// The sequence at the timeline playhead.
    Timeline,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InspectorTab {
    Cut,
    Color,
    Audio,
    Title,
}

impl InspectorTab {
    pub const ALL: [InspectorTab; 4] = [
        InspectorTab::Cut,
        InspectorTab::Color,
        InspectorTab::Audio,
        InspectorTab::Title,
    ];

    pub fn label(self) -> &'static str {
        match self {
            InspectorTab::Cut => "Cut",
            InspectorTab::Color => "Color",
            InspectorTab::Audio => "Audio",
            InspectorTab::Title => "Title",
        }
    }
}

/// The user's preview preference. Originals are used only when the power profile allows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quality {
    Proxy,
    Original,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DividerKind {
    Media,
    Inspector,
    Timeline,
}

#[derive(Debug, Clone, Copy)]
pub struct DividerDrag {
    pub kind: DividerKind,
    pub start: gpui::Point<Pixels>,
    pub start_value: f32,
}

/// Timeline view state that is not part of the project.
pub struct TimelineUi {
    pub scale: TimeScale,
    /// Track area bounds from the last layout, in window coordinates (they move with the
    /// vertical scroll).
    pub lanes: Rc<Cell<Bounds<Pixels>>>,
    pub drag: Option<TimelineDrag>,
    pub snapping: bool,
    pub linked: bool,
    pub fitted: bool,
    /// How much taller than their base height tracks are drawn, to fill the panel.
    pub row_fill: f32,
    /// Height of the visible track area, and how far the tracks are scrolled up in it when
    /// they don't fit.
    pub view_h: f32,
    pub scroll_y: f32,
    /// The sequence as the lanes draw it, rebuilt once per change to the project.
    pub cache: LaneCache,
    /// A scrub's latest playhead, sent to the engine with the next frame (one seek a frame).
    pub pending_seek: Option<Time>,
    /// The last seek sent: engine positions for other frames are stale until it shows.
    pub seek_target: Option<Time>,
    /// What the playhead snaps to during a scrub, collected when it starts.
    pub scrub_targets: Vec<Time>,
    /// Scrolls while a scrub is held past the lanes' edge, by how far past.
    pub autoscroll: Option<Task<()>>,
    pub autoscroll_over: f64,
    pub edit: EditUi,
}

pub struct PaletteState {
    pub query: String,
    pub selected: usize,
}

pub struct WorkspaceInit {
    pub settings: Settings,
    pub settings_path: Option<PathBuf>,
    pub surface: Box<dyn VideoSurface>,
    pub demo: bool,
    /// A project file to open at startup.
    pub open: Option<PathBuf>,
    pub power: PowerWatch,
    pub power_changes: UnboundedReceiver<PowerProfile>,
    /// The media providers registered at startup; the engine and catalog see only the registry.
    pub providers: ProviderRegistry,
    /// The same for exports, which are stricter about damaged files.
    pub export_providers: ProviderRegistry,
    /// This session's diagnostics, if its log folder could be opened.
    pub diag: Option<fc_diag::Diagnostics>,
}

pub struct Workspace {
    pub editor_focus: FocusHandle,
    pub palette_focus: FocusHandle,
    pub project: Project,
    /// Where the project is saved and whether it has unsaved changes.
    pub file: ProjectFile,
    pub seq: usize,
    pub page: Page,
    pub viewer_mode: ViewerMode,
    pub playhead: Time,
    pub timeline_rate: Rational,
    pub source_time: Time,
    pub source_rate: Rational,
    pub selection: TimelineSelection,
    pub timeline_marks: Marks,
    pub media: Vec<MediaItem>,
    pub selected_media: Option<MediaId>,
    pub marks: HashMap<MediaId, Marks>,
    pub thumbnails: HashMap<MediaId, Arc<RenderImage>>,
    /// Frames at clips' in points (timeline clips, the Color page's shots); `None` when the
    /// frame could not be rendered, so it is not asked for again.
    pub head_frames: HashMap<HeadKey, Option<Arc<RenderImage>>>,
    /// The Color page's shot strip: its scroll, and the shot it last brought into view.
    pub shots_scroll: ScrollHandle,
    pub shots_shown: Option<ClipId>,
    pub tl: TimelineUi,
    pub layout: Layout,
    pub divider_drag: Option<DividerDrag>,
    pub scrubbing_source: bool,
    /// The source viewer's latest seek, sent with the next frame, and the last one sent.
    pub(crate) source_seek: Option<Time>,
    pub(crate) source_seek_target: Option<Time>,
    /// The transport keys that are down.
    pub held_keys: HeldKeys,
    /// The timecode being typed to go to, if one is.
    pub timecode_entry: Option<TimecodeEntry>,
    /// Source trim bar bounds from the last layout, in window coordinates.
    pub scrub_bounds: Rc<Cell<Bounds<Pixels>>>,
    pub palette: Option<PaletteState>,
    pub inspector_tab: InspectorTab,
    pub power: PowerProfile,
    pub quality: Quality,
    /// The Deliver page and the exports (see `delivery.rs`).
    pub deliver: Deliver,
    /// The media providers registered at startup, for a new playback engine and picture times.
    pub(crate) providers: ProviderRegistry,
    pub surface: SurfaceLink,
    /// The viewer's video area from the last layout, in window coordinates: popups over it
    /// hide the native surface.
    pub viewer_bounds: Rc<Cell<Bounds<Pixels>>>,
    /// Physical pixels per logical pixel, from the last frame.
    pub(crate) scale_factor: f32,
    /// The status bar's notice.
    pub notices: Notices,
    /// The open right-click menu, which has the keyboard while open.
    pub menu: Option<Menu>,
    pub menu_focus: FocusHandle,
    /// The value field that is scrubbed, typed into or has focus.
    pub values: ValueEdit,
    pub value_focus: FocusHandle,
    /// The cached panels: lanes, media browser, inspector, shot strip.
    pub panels: Panels,
    /// Bumped when the catalog reports anything the panels show (names, thumbnails, proxy
    /// states), and when the source marks change.
    pub library_rev: u64,
    pub marks_rev: u64,
    /// The layout this frame is drawn with, for the panels.
    pub frame_layout: Layout,
    /// The media catalog, its importer and thumbnailer.
    pub library: Library,
    /// The Color inspector's drag and before/after state.
    pub grade: GradeEditor,
    /// Grade slider tracks from the last layout, in window coordinates.
    pub grade_sliders: Rc<RefCell<HashMap<GradeField, Bounds<Pixels>>>>,
    /// The inspector's opacity, gain and fade controls.
    pub levels: LevelEditor,
    /// The uncommitted change shown on the clips and in the viewer.
    pub live: LiveEdit,
    /// The inspector's text and color fields for the selected title or solid color.
    pub title: TitleEditor,
    /// The waveforms of the project's sound.
    pub waves: Waveforms,
    /// What the viewer shows, from the engine's sink.
    pub shown: Option<Shown>,
    pub(crate) resolver: Arc<CatalogResolver>,
    pub(crate) luts: LutCache,
    pub(crate) hub: Option<Rc<PlaybackHub>>,
    /// The engine's latest word on playback health (at risk, preview stepped down).
    pub health: PlaybackHealth,
    /// Problems that stay on screen until solved (autosave failing).
    pub alerts: crate::alerts::Alerts,
    /// Autosaved copies offered back at startup or when a project opens.
    pub recovery: RecoveryBar,
    /// The autosave timer, while there are changes no copy holds and none is being written.
    pub(crate) autosave_task: Option<Task<()>>,
    /// An autosave is writing a recovery copy on a background thread, of the project with
    /// this [`ProjectFile::id`]. It reports back when the write ends, whatever happened to
    /// the project meanwhile.
    pub(crate) autosave_writing: Option<u64>,
    /// This session's writes of recovery copies, one at a time: autosave's and the one
    /// made when Framecut quits without the user deciding about unsaved changes.
    pub(crate) recovery_writer: RecoveryWriter,
    pub(crate) save_task: Option<Task<()>>,
    /// Reading a project file to open it.
    pub(crate) open_task: Option<Task<()>>,
    /// Saves asked for while another was writing; each runs when the one before finishes.
    pub(crate) save_queue: SaveQueue,
    /// What waits for the save being written: closing the window, quitting or opening
    /// another project (see `confirm_discard`).
    pub(crate) after_saves: Option<Then>,
    pub(crate) window_title: String,
    pub(crate) settings_path: Option<PathBuf>,
    /// What is known of the graphics device and the sound output.
    pub(crate) devices: Devices,
    pub(crate) playback_events: PlaybackEvents,
    pub(crate) timeline_transport: Rc<dyn Transport>,
    pub(crate) source_transport: Rc<SourceTransport>,
    pub(crate) picture_times: PictureTimes,
    shuttle_hint_shown: bool,
    /// Clears the notice when its time is up; replaced (so cancelled) with the notice.
    notice_task: Option<Task<()>>,
    _power: PowerWatch,
    pub(crate) transport_subscriptions: Vec<TransportSubscription>,
    _tasks: Vec<Task<()>>,
    _appearance: Subscription,
    _visibility: Subscription,
    _value_blur: Subscription,
    _focus_lost: Subscription,
    _keys: [Subscription; 2],
    _quit: Subscription,
    /// This session's diagnostics: logs, crash markers and reports (`None` without a log
    /// folder).
    pub diag: Option<fc_diag::Diagnostics>,
    /// The "Save diagnostic report" dialog, while it is open.
    pub report: Option<crate::diagnostics::ReportDialog>,
    pub report_focus: FocusHandle,
    pub(crate) report_task: Option<Task<()>>,
    /// Whether the system writes crash dumps of Framecut (a setting).
    pub crash_dumps: bool,
    /// How the last frame shown was decoded (on the GPU), as the session details say it.
    decode_detail: Option<bool>,
}

impl Workspace {
    pub fn new(window: &mut Window, cx: &mut Context<Self>, init: WorkspaceInit) -> Workspace {
        let editor_focus = cx.focus_handle();
        let palette_focus = cx.focus_handle();
        let menu_focus = cx.focus_handle();
        let value_focus = cx.focus_handle();
        let report_focus = cx.focus_handle();
        window.focus(&editor_focus, cx);

        let (project, media) = if init.demo {
            let d = demo::demo();
            (d.project, d.media)
        } else {
            (demo::empty(), Vec::new())
        };
        let file = ProjectFile::new(if init.demo { "Demo" } else { "Untitled" });

        let mut power_watch = init.power;
        let sleep_task = power_watch.follow_sleep(cx);
        let power = power_watch.policy.current();
        let providers = init.providers;

        // The catalog reports from its own threads; forward to the UI in batches.
        let (library_tx, mut library_rx) = mpsc::unbounded::<LibraryEvent>();
        let library = Library::new(
            providers.clone(),
            &power,
            library_tx,
            library::cache_dir().as_deref(),
        );
        let library_task = cx.spawn(async move |this, cx| {
            while let Some(event) = library_rx.next().await {
                let mut events = vec![event];
                while let Ok(next) = library_rx.try_recv() {
                    events.push(next);
                }
                if this
                    .update(cx, |this, cx| this.apply_library_events(events, cx))
                    .is_err()
                {
                    break;
                }
            }
        });

        let waves = Waveforms::new(
            providers.clone(),
            library::cache_dir(),
            &power,
            init.settings.waveforms,
            cx,
        );

        // The engine presents into the platform surface (see `devices.rs` for none).
        let surface = SurfaceLink::new(init.surface);
        let resolver = Arc::new(CatalogResolver::default());

        // Playback reports from its own threads; these forward to the UI.
        let (status_tx, status_rx) = mpsc::unbounded::<(Slot, TransportStatus)>();
        let (health_tx, mut health_rx) = mpsc::unbounded::<PlaybackHealth>();
        let (devices_tx, mut devices_rx) = mpsc::unbounded::<DeviceReport>();
        let playback_events = PlaybackEvents {
            status: status_tx,
            health: health_tx,
            devices: devices_tx,
        };
        let playback = Playback::new(
            &surface,
            providers.clone(),
            power,
            Arc::clone(&resolver) as _,
            &playback_events,
            cx,
        );
        let transport_task = cx.spawn(async move |this, cx| {
            let executor = cx.background_executor().clone();
            pump_updates(
                status_rx,
                |latest| {
                    this.update(cx, |this, cx| this.apply_transport(latest, cx))
                        .ok()
                },
                |d| executor.timer(d),
            )
            .await;
        });

        let health_task = cx.spawn(async move |this, cx| {
            while let Some(mut health) = health_rx.next().await {
                while let Ok(next) = health_rx.try_recv() {
                    health = next;
                }
                if this
                    .update(cx, |this, cx| this.set_health(health, cx))
                    .is_err()
                {
                    break;
                }
            }
        });

        let devices_task = cx.spawn(async move |this, cx| {
            while let Some(report) = devices_rx.next().await {
                if this
                    .update(cx, |this, cx| this.device_report(report, cx))
                    .is_err()
                {
                    break;
                }
            }
        });

        let mut power_rx = init.power_changes;
        let power_task = cx.spawn(async move |this, cx| {
            while let Some(mut profile) = power_rx.next().await {
                while let Ok(next) = power_rx.try_recv() {
                    profile = next;
                }
                if this
                    .update(cx, |this, cx| this.set_power_profile(profile, cx))
                    .is_err()
                {
                    break;
                }
            }
        });

        let appearance = cx.observe_window_appearance(window, |_, window, cx| {
            cx.set_global(Theme::for_appearance(window.appearance()));
            cx.notify();
        });
        // Minimized or covered, the window is not drawn (GPUI asks for no frames) and the
        // viewer neither presents nor regrades.
        cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() {
                this.exports_window_activated(cx);
            }
        })
        .detach();
        let visibility = cx.observe_window_visibility(window, |this, visibility, _, cx| {
            this.set_on_screen(visibility.is_visible(), cx);
        });

        let keys = cx.observe_keystrokes(Self::key_pressed);
        let activation = cx.observe_window_activation(window, |this, _, _| this.forget_held_keys());

        // A value field that loses the keyboard stops drawing as focused. When it is gone with
        // what it edited, nothing took the keyboard: it goes back to the editor.
        let value_blur = cx.on_blur(&value_focus, window, |this, window, cx| {
            if this.value_focus.is_focused(window) {
                window.focus(&this.editor_focus, cx);
            }
            if this.values.focused.take().is_some() {
                cx.notify();
            }
        });
        let focus_lost = cx.on_focus_lost(window, Self::focus_lost);
        let panels = Panels::new(cx);

        // Quitting without the user having decided about unsaved changes (the operating
        // system ends the session) writes them to the recovery copy first, on this thread:
        // GPUI calls this before it closes the window, and nothing may run after it.
        let quit = cx.on_app_quit(|this, cx| {
            this.commit_title_draft(cx);
            this.write_recovery_at_quit();
            this.stop_exports_at_quit();
            async {}
        });

        // Closing the window with unsaved changes asks first.
        let this = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            this.update(cx, |ws, cx| ws.should_close(window, cx))
                .unwrap_or(true)
        });

        let rate = project
            .sequence(0)
            .map_or(FrameRate::FPS_24, Sequence::frame_rate);
        let deliver = Deliver::new(&init.settings.export, init.export_providers, cx);
        let mut ws = Workspace {
            editor_focus,
            palette_focus,
            project,
            file,
            seq: 0,
            page: Page::Edit,
            viewer_mode: ViewerMode::Timeline,
            playhead: Time::ZERO,
            timeline_rate: Rational::ZERO,
            source_time: Time::ZERO,
            source_rate: Rational::ZERO,
            selection: TimelineSelection::None,
            timeline_marks: Marks::default(),
            selected_media: media.first().map(|m| m.id),
            media,
            marks: HashMap::new(),
            thumbnails: HashMap::new(),
            head_frames: HashMap::new(),
            shots_scroll: ScrollHandle::new(),
            shots_shown: None,
            tl: TimelineUi {
                scale: TimeScale::new(rate),
                lanes: Rc::new(Cell::new(Bounds::default())),
                drag: None,
                snapping: true,
                linked: true,
                fitted: false,
                row_fill: 1.0,
                view_h: 0.0,
                scroll_y: 0.0,
                cache: LaneCache::default(),
                pending_seek: None,
                seek_target: None,
                scrub_targets: Vec::new(),
                autoscroll: None,
                autoscroll_over: 0.0,
                edit: EditUi::default(),
            },
            layout: init.settings.layout,
            divider_drag: None,
            scrubbing_source: false,
            source_seek: None,
            source_seek_target: None,
            held_keys: HeldKeys::default(),
            timecode_entry: None,
            scrub_bounds: Rc::new(Cell::new(Bounds::default())),
            palette: None,
            inspector_tab: InspectorTab::Cut,
            power,
            quality: Quality::Proxy,
            deliver,
            providers,
            surface,
            viewer_bounds: Rc::new(Cell::new(Bounds::default())),
            scale_factor: 1.0,
            notices: Notices::default(),
            menu: None,
            menu_focus,
            values: ValueEdit::default(),
            value_focus,
            panels,
            library_rev: 0,
            marks_rev: 0,
            frame_layout: init.settings.layout,
            library,
            grade: GradeEditor::default(),
            grade_sliders: Rc::new(RefCell::new(HashMap::new())),
            levels: LevelEditor::default(),
            live: LiveEdit::default(),
            title: TitleEditor::default(),
            waves,
            shown: None,
            resolver,
            luts: LutCache::default(),
            hub: playback.hub,
            health: PlaybackHealth::default(),
            alerts: Default::default(),
            recovery: RecoveryBar::default(),
            autosave_task: None,
            autosave_writing: None,
            recovery_writer: RecoveryWriter::default(),
            save_task: None,
            open_task: None,
            save_queue: SaveQueue::new(),
            after_saves: None,
            window_title: String::new(),
            settings_path: init.settings_path,
            devices: Devices::default(),
            playback_events,
            timeline_transport: playback.timeline,
            source_transport: playback.source,
            picture_times: PictureTimes::default(),
            shuttle_hint_shown: false,
            notice_task: None,
            _power: power_watch,
            transport_subscriptions: playback.subscriptions,
            _tasks: vec![
                transport_task,
                power_task,
                sleep_task,
                library_task,
                health_task,
                devices_task,
            ],
            _appearance: appearance,
            _visibility: visibility,
            _value_blur: value_blur,
            _focus_lost: focus_lost,
            _keys: [keys, activation],
            _quit: quit,
            diag: init.diag,
            report: None,
            report_focus,
            report_task: None,
            crash_dumps: init.settings.crash_dumps,
            decode_detail: None,
        };
        ws.note_surface();
        ws.set_on_screen(window.visibility().is_visible(), cx);
        ws.reload_timeline_program();
        ws.reload_source_program(cx);
        ws.sync_viewer();
        if let Some(path) = init.open {
            ws.open_project_at(path, window, cx);
        }
        // The scripted UI bench leaves the autosave folder and crash reports alone.
        if !crate::ui_bench::requested() {
            ws.offer_crash_report();
            ws.list_recoveries(false, cx);
        }
        ws
    }

    // ----- Queries -----------------------------------------------------------------------

    pub fn sequence(&self) -> &Sequence {
        self.project
            .sequence(self.seq)
            .expect("the open sequence exists")
    }

    /// The sequence's frame rate.
    pub fn rate(&self) -> FrameRate {
        self.sequence().frame_rate()
    }

    /// The rate a media clip plays, steps and is marked at in the source viewer: its own when
    /// the catalog knows it, else the sequence's.
    pub fn media_frame_rate(&self, id: MediaId) -> FrameRate {
        self.library
            .catalog
            .get(id)
            .and_then(|e| e.video())
            .and_then(clip_rate)
            .unwrap_or_else(|| self.rate())
    }

    /// The selected clip's rate (see [`Workspace::media_frame_rate`]).
    pub fn source_frame_rate(&self) -> FrameRate {
        self.selected_media
            .map_or_else(|| self.rate(), |id| self.media_frame_rate(id))
    }

    /// The frame rate of what the viewer shows.
    pub fn viewer_rate(&self) -> FrameRate {
        match self.effective_viewer() {
            ViewerMode::Source => self.source_frame_rate(),
            ViewerMode::Timeline => self.rate(),
        }
    }

    /// The viewer mode the current page actually uses.
    pub fn effective_viewer(&self) -> ViewerMode {
        match self.page {
            Page::Media => ViewerMode::Source,
            Page::Edit => self.viewer_mode,
            Page::Color | Page::Deliver => ViewerMode::Timeline,
        }
    }

    fn transport(&self, which: ViewerMode) -> Rc<dyn Transport> {
        match which {
            ViewerMode::Source => Rc::clone(&self.source_transport) as _,
            ViewerMode::Timeline => Rc::clone(&self.timeline_transport),
        }
    }

    /// Current time and rate of what the viewer shows.
    pub fn viewer_time(&self) -> (Time, Rational) {
        match self.effective_viewer() {
            ViewerMode::Source => (self.source_time, self.source_rate),
            ViewerMode::Timeline => (self.playhead, self.timeline_rate),
        }
    }

    pub fn viewer_duration(&self) -> Time {
        match self.effective_viewer() {
            ViewerMode::Source => self
                .selected_item()
                .and_then(|m| m.duration)
                .unwrap_or_default(),
            ViewerMode::Timeline => self.sequence().duration(),
        }
    }

    /// Whether the native video surface has a picture to show. Without one (no program, a gap
    /// or an offline clip) it is hidden and GPUI's placeholder with the timecode shows.
    pub fn viewer_has_picture(&self) -> bool {
        self.hub.as_ref().is_some_and(|h| h.active_has_program())
            && !matches!(self.shown, Some(Shown::Gap))
    }

    pub fn media_item(&self, id: MediaId) -> Option<&MediaItem> {
        self.media.iter().find(|m| m.id == id)
    }

    pub fn selected_item(&self) -> Option<&MediaItem> {
        self.selected_media.and_then(|id| self.media_item(id))
    }

    /// Display name of a clip: its media's name, or the file name.
    pub fn clip_name(&self, clip: &Clip) -> String {
        names::clip_name(clip, &self.media, &self.project)
    }

    /// The picture at a clip's in point: the media's poster when the clip starts at the
    /// media's first frame, else a frame rendered for it. A missing frame is asked for only
    /// with `request` and while nothing plays, so thumbnails never compete with playback; the
    /// slot that shows it promotes it once on screen ([`library::ThumbnailQueue::on_screen`]).
    pub fn head_frame(
        &mut self,
        media: MediaId,
        source_in: Time,
        request: bool,
    ) -> Option<Arc<RenderImage>> {
        // Titles and solid colors have no file to take a frame from.
        if media == NO_MEDIA {
            return None;
        }
        if source_in <= Time::ZERO {
            return self.thumbnail_image(media);
        }
        let key = (media, source_in);
        if let Some(image) = self.head_frames.get(&key) {
            return image.clone();
        }
        let playing = !self.timeline_rate.is_zero() || !self.source_rate.is_zero();
        // A project's media reach the catalog after it opens; ask once they are known.
        let known = self.library.catalog.get(media).is_some();
        if request
            && known
            && !playing
            && let Err(e) = self.library.request_head_frame(key)
        {
            log::warn!("no frame at {source_in:?} of {media}: {e}");
            self.head_frames.insert(key, None);
        }
        None
    }

    /// Forgets frames at in points no clip starts at any more (after trims, splits, deletes).
    fn prune_head_frames(&mut self) {
        if self.head_frames.is_empty() {
            return;
        }
        let used: HashSet<HeadKey> = self
            .project
            .sequences()
            .iter()
            .flat_map(|s| s.tracks())
            .flat_map(|t| t.clips())
            .map(|c| (c.media, c.source_in))
            .collect();
        self.head_frames.retain(|k, _| used.contains(k));
    }

    /// `V1`, `V2`, `A1`...
    pub fn track_title(&self, track: TrackId) -> String {
        names::track_title(self.sequence(), track)
    }

    fn first_track(&self, kind: TrackKind) -> Option<TrackId> {
        self.sequence().tracks_of(kind).next().map(|t| t.id())
    }

    /// Clip starts and ends on every track, sorted, without duplicates.
    pub fn edit_points(&self) -> Vec<Time> {
        let mut points: Vec<Time> = self
            .sequence()
            .tracks()
            .flat_map(|t| t.clips())
            .flat_map(|c| [c.timeline_start, c.timeline_end()])
            .collect();
        points.push(Time::ZERO);
        points.sort();
        points.dedup();
        points
    }

    pub fn effective_quality(&self) -> Quality {
        match (self.quality, self.power.preview) {
            (Quality::Original, PreviewCeiling::OriginalsAtViewerSize) => Quality::Original,
            _ => Quality::Proxy,
        }
    }

    pub fn quality_label(&self) -> &'static str {
        match self.effective_quality() {
            Quality::Proxy => "Camera proxy",
            Quality::Original => "Original media",
        }
    }

    /// While playback runs with the preview stepped down (see `PlaybackHealth`): the size
    /// the viewer renders at, in pixels. `None` at full quality, and while paused: a paused
    /// frame is always shown at full quality.
    pub fn reduced_preview(&self) -> Option<(u32, u32)> {
        let playing = !self.timeline_rate.is_zero() || !self.source_rate.is_zero();
        if !playing || self.health.quality == PreviewQuality::Full {
            return None;
        }
        let size = self.viewer_bounds.get().size;
        let px = |v: Pixels| (f32::from(v) * self.scale_factor).round().max(1.0) as u32;
        Some(
            self.health
                .quality
                .render_size((px(size.width), px(size.height))),
        )
    }

    pub fn power_label(&self) -> &'static str {
        match self.power.kind {
            ProfileKind::Battery => "On battery",
            ProfileKind::PluggedIn => "Plugged in",
        }
    }

    /// How the frame on screen was decoded, for the status bar: `Proxy · GPU decode`.
    pub fn decode_label(&self) -> Option<String> {
        let shown = self.shown?;
        let (gpu, width, height) = match shown {
            Shown::Gap => return None,
            Shown::Frame { gpu, width, height } => (gpu, width, height),
        };
        let (time, _) = self.viewer_time();
        let media = match self.effective_viewer() {
            ViewerMode::Source => self.selected_media,
            ViewerMode::Timeline => self.sequence().at(time).video.first().map(|l| l.media),
        };
        let source = media.and_then(|m| {
            let proxy = self.resolver.previews_proxy(m, self.power.preview)?;
            Some(match (proxy, self.original_note(m)) {
                (true, _) => "Proxy".to_string(),
                (false, Some(note)) => format!("Original ({note})"),
                (false, None) => "Original".to_string(),
            })
        });
        let decode = if gpu { "GPU decode" } else { "CPU decode" };
        let preview = self
            .reduced_preview()
            .map_or_else(String::new, |(_, h)| format!(" · preview {h}p"));
        Some(match source {
            Some(s) => format!("{s} {width}×{height} · {decode}{preview}"),
            None => format!("{width}×{height} · {decode}{preview}"),
        })
    }

    /// Why the original plays although proxies are preferred (see [`library::original_note`]);
    /// `None` when originals were asked for.
    fn original_note(&self, media: MediaId) -> Option<&'static str> {
        if self.effective_quality() == Quality::Original {
            return None;
        }
        let entry = self.library.catalog.get(media)?;
        let checking = self.library.is_verifying(media) || self.library.is_importing();
        library::original_note(entry, checking)
    }

    pub fn is_mac(&self, cx: &App) -> bool {
        cx.platform_info().os == gpui::OperatingSystem::Mac
    }

    // ----- State changes -----------------------------------------------------------------

    fn apply_transport(
        &mut self,
        latest: [Option<TransportStatus>; 2],
        cx: &mut Context<Self>,
    ) -> bool {
        let mut changed = false;
        if let Some(s) = latest[Slot::Timeline as usize] {
            // While a scrub or a seek is on its way, the playhead already shows where it
            // goes; positions of frames asked for before it are stale.
            let scrubbing = matches!(self.tl.drag, Some(TimelineDrag::Playhead))
                || self.tl.pending_seek.is_some()
                || self.tl.edit.view.is_away();
            // The frame the last seek shows: the transport clamps a seek to its program
            // (after an append the playhead asks for the end, and gets the last frame).
            let awaited = self
                .tl
                .seek_target
                .map(|t| self.timeline_transport.frame_at(t));
            let reported = judge(s, scrubbing, awaited);
            if reported.settled {
                self.tl.seek_target = None;
            }
            if reported.current {
                changed |= self.playhead != s.time;
                self.playhead = s.time;
            }
            changed |= self.timeline_rate != s.rate;
            self.timeline_rate = s.rate;
            if !s.rate.is_zero() {
                let width = f64::from(f32::from(self.tl.lanes.get().size.width));
                if width > 0.0 {
                    self.tl.scale.reveal(s.time, width);
                }
            }
        }
        if let Some(s) = latest[Slot::Source as usize] {
            // The same for the source viewer's scrub, whose bar reaches a last part of a frame
            // that the program does not play.
            let scrubbing = self.scrubbing_source || self.source_seek.is_some();
            let awaited = self
                .source_seek_target
                .map(|t| self.source_transport.frame_at(t));
            let reported = judge(s, scrubbing, awaited);
            if reported.settled {
                self.source_seek_target = None;
            }
            if reported.current {
                changed |= self.source_time != s.time;
                self.source_time = s.time;
            }
            changed |= self.source_rate != s.rate;
            self.source_rate = s.rate;
        }
        let shown = self.hub.as_ref().and_then(|h| h.shown());
        changed |= shown != self.shown;
        self.shown = shown;
        self.note_decode(shown);
        if changed {
            cx.notify();
        }
        !self.timeline_rate.is_zero() || !self.source_rate.is_zero()
    }

    pub(crate) fn reload_timeline_program(&mut self) {
        // Before/after: the same timeline without grades.
        let seq = self
            .grade
            .bypass
            .then(|| crate::grade::without_grades(&self.project, self.seq))
            .flatten()
            .unwrap_or_else(|| self.sequence().clone());
        self.timeline_transport.load(Program::Timeline(seq));
        self.tl.edit.view.reloaded();
        self.live.reloaded();
    }

    pub(crate) fn reload_source_program(&mut self, cx: &mut Context<Self>) {
        let Some(m) = self.selected_item() else {
            // Nothing selected (an empty project): show nothing, not the last clip.
            self.source_transport.unload();
            self.picture_times.cancel();
            return;
        };
        let program = Program::Source {
            media: m.id,
            frame_rate: self.media_frame_rate(m.id),
            duration: m.duration.unwrap_or_default(),
            has_audio: self
                .library
                .catalog
                .get(m.id)
                .is_some_and(|e| e.original.description.audio().is_some()),
            // The transport picks it.
            offset: Time::ZERO,
        };
        self.source_transport.load(program);
        self.read_picture_times(cx);
    }

    /// Puts the program the viewer shows into the engine.
    pub(crate) fn sync_viewer(&self) {
        self.transport(self.effective_viewer()).activate();
    }

    /// Applies one edit as one undo step. Says why in the status bar and returns `None` if
    /// refused.
    pub fn apply_edit(&mut self, edit: Edit, cx: &mut Context<Self>) -> Option<Created> {
        self.commit_title_draft(cx);
        match self.project.apply(self.seq, edit.clone()) {
            Ok(created) => {
                self.after_project_change(cx);
                if let Some(text) = crate::transitions::removed_notice(&edit, &created) {
                    self.show_notice(Notice::info(text).with_action("Undo", Workspace::undo), cx);
                }
                Some(created)
            }
            Err(e) => {
                let text = self.edit_error_text(&edit, &e, cx);
                self.show_message(text, true, cx);
                None
            }
        }
    }

    /// Plain words for a refused edit, naming clips and tracks as the timeline does.
    pub fn edit_error_text(&self, edit: &Edit, e: &EditError, cx: &App) -> String {
        self.with_names(cx, |names| edit_error_text(edit, e, names))
    }

    /// Runs `f` with the names messages use for clips and tracks.
    pub fn with_names<R>(&self, cx: &App, f: impl FnOnce(&ErrorNames) -> R) -> R {
        let keys = commands::command_for::<commands::ToggleLinkedSelection>()
            .and_then(|c| commands::shortcut(c, self.is_mac(cx)))
            .unwrap_or_default();
        f(&ErrorNames {
            project: &self.project,
            seq: self.seq,
            media: &self.media,
            linked_keys: &keys,
        })
    }

    fn after_project_change(&mut self, cx: &mut Context<Self>) {
        let seq = self
            .project
            .sequence(self.seq)
            .expect("the open sequence exists");
        self.selection.retain_existing(seq);
        // What a drag in progress, of a clip or of a value, would do was worked out for the
        // project before this.
        if self.tl.drag != Some(TimelineDrag::Playhead) && !self.cancel_drag(cx) {
            self.end_preview(cx);
        }
        // So was the edge a keyboard trim still shows in the viewer.
        self.end_trim_view();
        // A notice describes the state before this change; its Undo would undo this one.
        if self.notices.clear() {
            self.notice_task = None;
        }
        self.prune_head_frames();
        // A change still being dragged was worked out for the project before this one.
        self.levels.drop_drags();
        self.values.drop_scrub();
        self.live = LiveEdit::default();
        self.reload_timeline_program();
        self.project_changed(cx);
        cx.notify();
    }

    pub fn show_message(
        &mut self,
        text: impl Into<SharedString>,
        error: bool,
        cx: &mut Context<Self>,
    ) {
        let notice = if error {
            Notice::error(text)
        } else {
            Notice::info(text)
        };
        self.show_notice(notice, cx);
    }

    /// Shows `notice` in the status bar in place of the last one. One one-shot timer clears it;
    /// the next notice replaces (and so cancels) the timer.
    pub fn show_notice(&mut self, notice: Notice, cx: &mut Context<Self>) {
        let lifetime = notice.lifetime();
        let generation = self.notices.show(notice);
        self.notice_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(lifetime).await;
            let _ = this.update(cx, |this, cx| {
                if this.notices.expire(generation) {
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    /// Notes in the session details how the frame on screen was decoded, when that changes
    /// (hardware decoding falling back to software shows in reports).
    fn note_decode(&mut self, shown: Option<Shown>) {
        if let Some(Shown::Frame { gpu, .. }) = shown
            && self.decode_detail != Some(gpu)
        {
            self.decode_detail = Some(gpu);
            if let Some(d) = &self.diag {
                d.set_detail("video decode", if gpu { "GPU" } else { "CPU" });
            }
        }
    }

    /// The window became visible or was minimized or covered. Hidden, the viewer skips
    /// frames and regrades (playback and sound go on); visible again, it catches up.
    pub(crate) fn set_on_screen(&mut self, on_screen: bool, cx: &mut Context<Self>) {
        self.surface.set_on_screen(on_screen);
        if let Some(h) = &self.hub {
            h.set_on_screen(on_screen);
        }
        if on_screen {
            cx.notify();
        }
    }

    pub fn save_settings(&self) {
        if let Some(path) = &self.settings_path {
            let settings = Settings {
                layout: self.layout,
                crash_dumps: self.crash_dumps,
                export: self.deliver.choices(),
                waveforms: self.waves.on,
            };
            if let Err(e) = settings.save(path) {
                log::warn!("cannot save settings to {}: {e}", path.display());
            }
        }
    }

    /// The engine's playback health changed. Redraws only when it did.
    pub(crate) fn set_health(&mut self, health: PlaybackHealth, cx: &mut Context<Self>) {
        if self.health != health {
            let at_risk = self.health.at_risk;
            self.waves.hold(health.at_risk);
            self.health = health;
            if at_risk != health.at_risk {
                self.library.set_power_profile(&self.library_power());
            }
            cx.notify();
        }
    }

    /// What the thumbnails and imports may use: the profile, less its background work while
    /// playback struggles to show every frame on time.
    fn library_power(&self) -> PowerProfile {
        if self.health.at_risk {
            self.power.without_background()
        } else {
            self.power
        }
    }

    /// Takes a new power profile: the engine, thumbnails and imports follow it at their next
    /// safe point. While paused, the frame on screen is resolved again if the preview quality
    /// changed; playback is never interrupted to switch.
    fn set_power_profile(&mut self, profile: PowerProfile, cx: &mut Context<Self>) {
        if profile == self.power {
            return;
        }
        let quality = self.effective_quality();
        let was_on_battery = self.exports_on_battery();
        self.power = profile;
        if let Some(h) = &self.hub {
            h.set_profile(profile);
        }
        self.library.set_power_profile(&self.library_power());
        self.waves.set_power_profile(&profile);
        self.library_rev += 1;
        let paused = self.timeline_rate.is_zero() && self.source_rate.is_zero();
        if self.effective_quality() != quality && paused {
            self.refresh_resolver(None);
        }
        self.exports_follow_power(was_on_battery, cx);
        cx.notify();
    }

    /// Rebuilds the resolver from the catalog and hands it to the engine. `changed` limits the
    /// engine reload to programs that use those sources; `None` reloads the one on screen.
    pub(crate) fn refresh_resolver(&mut self, changed: Option<&HashSet<MediaId>>) {
        self.library_rev += 1;
        self.resolver = Arc::new(CatalogResolver::build(
            &self.library.catalog,
            self.library.profiles(),
            self.quality == Quality::Original,
        ));
        if let Some(h) = &self.hub {
            h.set_resolver(Arc::clone(&self.resolver) as _, changed);
        }
    }

    /// Moves the timeline playhead (snapped to a frame) now; the engine follows with the next
    /// frame, so quick repeats (a held arrow key) seek once a frame, to the latest.
    pub fn seek_timeline(&mut self, time: Time, cx: &mut Context<Self>) {
        let rate = self.rate();
        let t = snap_to_frame(time.max(Time::ZERO), rate, Rounding::Down);
        self.playhead = t;
        self.tl.pending_seek = Some(t);
        cx.notify();
    }

    pub fn seek_source(&mut self, time: Time, cx: &mut Context<Self>) {
        let t = self.source_transport.frame_at(time);
        self.source_time = t;
        self.source_seek = Some(t);
        cx.notify();
    }

    pub(crate) fn seek_viewer(&mut self, time: Time, cx: &mut Context<Self>) {
        if self.trim_held() {
            return;
        }
        match self.effective_viewer() {
            ViewerMode::Source => self.seek_source(time, cx),
            ViewerMode::Timeline => {
                self.seek_timeline(time, cx);
                self.reveal_playhead();
            }
        }
    }

    /// Scrolls the timeline to its playhead if that is out of sight.
    pub(crate) fn reveal_playhead(&mut self) {
        let width = f64::from(f32::from(self.tl.lanes.get().size.width));
        if width > 0.0 {
            self.tl.scale.reveal(self.playhead, width);
        }
    }

    /// Shows `mode` in the viewer (on the Edit page) and pauses the other transport.
    pub fn set_viewer_mode(&mut self, mode: ViewerMode, cx: &mut Context<Self>) {
        if self.viewer_mode != mode {
            self.transport(self.viewer_mode).pause();
            self.viewer_mode = mode;
            self.sync_viewer();
            self.read_picture_times(cx);
            cx.notify();
        }
    }

    pub fn set_page(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        if self.page == page {
            return;
        }
        let before = self.effective_viewer();
        self.page = page;
        if self.effective_viewer() != before {
            self.transport(before).pause();
            self.sync_viewer();
            self.read_picture_times(cx);
        }
        if page == Page::Color {
            self.inspector_tab = InspectorTab::Color;
        } else if self.inspector_tab == InspectorTab::Color && page == Page::Edit {
            self.inspector_tab = InspectorTab::Cut;
        }
        if page == Page::Deliver {
            self.check_export_presets(cx);
        }
        window.focus(&self.editor_focus, cx);
        cx.notify();
    }

    pub fn select_media(&mut self, id: MediaId, cx: &mut Context<Self>) {
        if self.selected_media != Some(id) {
            self.source_transport.pause();
            self.selected_media = Some(id);
            self.source_time = Time::ZERO;
            self.source_seek = None;
            self.source_seek_target = None;
            self.reload_source_program(cx);
            self.source_transport.seek(Time::ZERO);
        }
        self.verify_when_opened(id);
        self.library_rev += 1;
        self.set_viewer_mode(ViewerMode::Source, cx);
        cx.notify();
    }

    /// On battery, proxies are checked when a clip is opened rather than during the import.
    fn verify_when_opened(&mut self, id: MediaId) {
        if !self.power.background.thumbnails_offscreen {
            self.library.verify_on_demand(id);
        }
    }

    /// Selects a clip (and its linked clips when linked selection is on). With `toggle`, adds
    /// or removes it instead of replacing the selection.
    pub fn select_clip(&mut self, id: ClipId, toggle: bool, cx: &mut Context<Self>) {
        let group = if self.tl.linked {
            self.sequence().linked(id)
        } else {
            vec![id]
        };
        if toggle {
            self.selection.toggle_group(id, &group);
        } else if !self.selection.contains_clip(id) {
            self.selection = TimelineSelection::clips_from(group);
        }
        self.focus_track_of(id, cx);
        self.set_viewer_mode(ViewerMode::Timeline, cx);
        cx.notify();
    }

    pub fn set_track_flags(&mut self, track: TrackId, flags: TrackFlags, cx: &mut Context<Self>) {
        self.apply_edit(Edit::SetTrackFlags { track, flags }, cx);
    }

    /// Takes a batch of catalog reports: new and refreshed clips, proxy checks, thumbnails and
    /// finished imports.
    fn apply_library_events(&mut self, events: Vec<LibraryEvent>, cx: &mut Context<Self>) {
        let mut changed: HashSet<MediaId> = HashSet::new();
        let mut project_changed = false;
        // A thumbnail arrived; other reports (stale imports, failures) change nothing shown.
        let mut redraw = false;
        for event in events {
            // Frames at clips' in points come back under their own tickets.
            if let LibraryEvent::Thumbnail(t) = &event {
                let ticket = match t {
                    ThumbnailEvent::Ready { ticket, .. }
                    | ThumbnailEvent::Failed { ticket, .. } => *ticket,
                };
                if let Some(key) = self.library.head_frame_finished(ticket) {
                    let image = match t {
                        ThumbnailEvent::Ready { thumbnail, .. } => {
                            crate::ui::media_browser::render_image(&library::thumbnail(thumbnail))
                        }
                        ThumbnailEvent::Failed { error, .. } => {
                            log::warn!("no frame at {:?} of {}: {error}", key.1, key.0);
                            None
                        }
                    };
                    self.head_frames.insert(key, image);
                    redraw = true;
                    continue;
                }
            }
            match event {
                LibraryEvent::Import { generation, .. } if !self.library.is_current(generation) => {
                }
                LibraryEvent::Import { source, event, .. } => match event {
                    ImportEvent::Clip { clip, .. } => {
                        let (id, added) = self.library.add_clip(&mut self.project, *clip);
                        project_changed |= added;
                        self.waves.file_read(id);
                        changed.insert(id);
                    }
                    ImportEvent::Verified { original, pairing } => {
                        if let Some(id) = self.library.catalog.set_verified(*original, *pairing) {
                            self.library.verification_done(id);
                            changed.insert(id);
                        }
                    }
                    ImportEvent::Finished(summary) => {
                        self.library.import_finished();
                        let (text, error) = import_message(&source, &summary);
                        self.show_message(text, error, cx);
                    }
                    ImportEvent::Failed { path, error } => {
                        log::warn!("cannot import {}: {error}", path.display());
                    }
                    ImportEvent::ScanFinished { .. } | ImportEvent::Skipped { .. } => {}
                },
                LibraryEvent::Thumbnail(ThumbnailEvent::Ready {
                    ticket,
                    media,
                    thumbnail,
                    ..
                }) => {
                    let asked = self.library.thumbnail_finished(media, ticket);
                    if asked && let Some(item) = self.media.iter_mut().find(|m| m.id == media) {
                        item.thumbnail = Some(library::thumbnail(&thumbnail));
                        self.thumbnails.remove(&media);
                        redraw = true;
                    }
                }
                LibraryEvent::Thumbnail(ThumbnailEvent::Failed {
                    ticket,
                    media,
                    error,
                }) => {
                    let _ = self.library.thumbnail_finished(media, ticket);
                    log::warn!("no thumbnail for {media}: {error}");
                }
            }
        }
        if changed.is_empty() {
            if redraw {
                self.library_rev += 1;
                cx.notify();
            }
            return;
        }
        for &id in &changed {
            if let Some(entry) = self.library.catalog.get(id) {
                project_changed |= library::sync_media_ref(&mut self.project, entry);
            }
            self.upsert_item(id);
        }
        let catalog = &self.library.catalog;
        self.media.sort_by_cached_key(|m| {
            (
                m.day.clone(),
                library::recording_order(catalog.get(m.id), &m.name),
            )
        });
        if project_changed {
            self.project_changed(cx);
        }
        self.refresh_resolver(Some(&changed));
        self.library_rev += 1;
        if self.selected_media.is_some_and(|id| changed.contains(&id)) {
            self.reload_source_program(cx);
        }
        cx.notify();
    }

    /// Adds or refreshes the browser item for a catalog entry and asks for its thumbnail.
    fn upsert_item(&mut self, id: MediaId) {
        let Some(entry) = self.library.catalog.get(id) else {
            return;
        };
        let mut item = library::media_item(entry);
        match self.media.iter_mut().find(|m| m.id == id) {
            Some(existing) => {
                item.thumbnail = existing.thumbnail.take();
                *existing = item;
            }
            None => self.media.push(item),
        }
        if self
            .media_item(id)
            .is_some_and(|m| m.thumbnail.is_none() && m.duration.is_some())
            && entry.video().is_some()
        {
            self.library.request_thumbnail(id);
        }
        if self.selected_media.is_none() {
            self.selected_media = Some(id);
        }
    }

    /// Imports dropped or chosen folders and files through the catalog.
    pub fn import_paths(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        if paths.is_empty() {
            return;
        }
        self.library.import(paths);
        let what = match paths {
            [one] => one.file_name().map_or_else(
                || one.display().to_string(),
                |n| n.to_string_lossy().into_owned(),
            ),
            many => format!("{} items", many.len()),
        };
        self.library_rev += 1;
        self.show_message(format!("Importing {what}…"), false, cx);
    }

    /// The time on screen. While playing it comes from the transport itself (the UI's copy
    /// trails it by up to a redraw); paused, the UI's copy is already where the last seek goes,
    /// ahead of the engine.
    pub(crate) fn live_time(&self, mode: ViewerMode) -> Time {
        match mode {
            ViewerMode::Timeline if self.timeline_rate.is_zero() => return self.playhead,
            ViewerMode::Source if self.source_rate.is_zero() => return self.source_time,
            _ => {}
        }
        self.transport(mode).status().time
    }

    /// Pauses both programs, whichever plays.
    pub(crate) fn pause_all(&mut self, cx: &mut Context<Self>) {
        self.timeline_transport.pause();
        self.source_transport.pause();
        cx.notify();
    }

    fn step_frames(&mut self, frames: i64, cx: &mut Context<Self>) {
        let mode = self.effective_viewer();
        self.transport(mode).pause();
        let rate = self.viewer_rate();
        let t = self.live_time(mode);
        if mode == ViewerMode::Source {
            let target = self.source_transport.grid().step(t, frames);
            self.seek_source(target, cx);
            return;
        }
        let index = rate.frame_at(t, Rounding::Down) + frames;
        let mut target = rate.time_of_frame(index.max(0));
        let end = self.viewer_duration();
        if end > Time::ZERO {
            let last = rate.time_of_frame((rate.frame_at(end, Rounding::Up) - 1).max(0));
            target = target.min(last);
        }
        self.seek_viewer(target, cx);
    }

    /// One second on, or back with `seconds` negative.
    fn step_seconds(&mut self, seconds: i64, cx: &mut Context<Self>) {
        if self.effective_viewer() == ViewerMode::Source {
            self.source_transport.pause();
            let t = self.live_time(ViewerMode::Source);
            let by = Time::from_secs_int(seconds);
            let target = self.source_transport.grid().jump(t, by);
            self.seek_source(target, cx);
        } else {
            let fps = crate::timecode::nominal_fps(self.viewer_rate());
            self.step_frames(seconds * fps, cx);
        }
    }

    /// J/K/L. With K held, J and L step one frame. The engine plays forwards at 1× only for
    /// now: L plays at 1×, and J steps back one second per press instead of playing backwards.
    fn shuttle_to(&mut self, forward: Option<bool>, cx: &mut Context<Self>) {
        if let Some(f) = forward
            && self.held_keys.holds::<commands::ShuttleStop>()
        {
            self.step_frames(if f { 1 } else { -1 }, cx);
            return;
        }
        if !self.can_play(cx) || !self.ready_transport() {
            return;
        }
        let mode = self.effective_viewer();
        let transport = self.transport(mode);
        match forward {
            None => transport.pause(),
            Some(f) => {
                let (_, rate) = self.viewer_time();
                let next = shuttle(rate, f);
                let repeated = if f {
                    self.held_keys.holds::<commands::ShuttleForward>()
                } else {
                    self.held_keys.holds::<commands::ShuttleReverse>()
                };
                if next.is_zero() {
                    transport.pause();
                } else if transport.supports_rate(next) {
                    // Each press changes the speed; holding the key keeps it.
                    if !repeated {
                        transport.play(next);
                    }
                } else if f {
                    if rate != Rational::ONE {
                        transport.play(Rational::ONE);
                    }
                    self.shuttle_hint(cx);
                } else {
                    self.step_seconds(-1, cx);
                    self.shuttle_hint(cx);
                }
            }
        }
        cx.notify();
    }

    fn shuttle_hint(&mut self, cx: &mut Context<Self>) {
        if !self.shuttle_hint_shown {
            self.shuttle_hint_shown = true;
            self.show_message(
                "Playback runs at 1× for now: L plays, J steps back one second",
                false,
                cx,
            );
        }
    }

    // ----- Commands (see commands.rs for keys) ----------------------------------------------

    pub fn toggle_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.palette.take().is_some() {
            window.focus(&self.editor_focus, cx);
        } else {
            self.palette = Some(PaletteState {
                query: String::new(),
                selected: 0,
            });
            window.focus(&self.palette_focus, cx);
        }
        cx.notify();
    }

    pub fn show_media_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_page(Page::Media, window, cx);
    }

    pub fn show_edit_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_page(Page::Edit, window, cx);
    }

    pub fn show_color_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_page(Page::Color, window, cx);
    }

    pub fn show_deliver_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_page(Page::Deliver, window, cx);
    }

    pub fn play_pause(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if self.held_keys.holds::<commands::PlayPause>()
            || !self.can_play(cx)
            || !self.ready_transport()
        {
            return;
        }
        let mode = self.effective_viewer();
        let transport = self.transport(mode);
        if transport.status().rate.is_zero() {
            transport.play(Rational::ONE);
        } else {
            transport.pause();
        }
        cx.notify();
    }

    pub fn shuttle_reverse(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.shuttle_to(Some(false), cx);
    }

    pub fn shuttle_stop(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.shuttle_to(None, cx);
    }

    pub fn shuttle_forward(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.shuttle_to(Some(true), cx);
    }

    pub fn step_back(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.step_frames(-1, cx);
    }

    pub fn step_forward(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.step_frames(1, cx);
    }

    pub fn step_back_second(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.step_seconds(-1, cx);
    }

    pub fn step_forward_second(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.step_seconds(1, cx);
    }

    fn jump_points(&self) -> Vec<Time> {
        match self.effective_viewer() {
            ViewerMode::Timeline => self.edit_points(),
            ViewerMode::Source => {
                let marks = self
                    .selected_media
                    .and_then(|id| self.marks.get(&id))
                    .copied()
                    .unwrap_or_default();
                let mut v: Vec<Time> = [Some(Time::ZERO), marks.mark_in, marks.mark_out]
                    .into_iter()
                    .flatten()
                    .collect();
                v.sort();
                v.dedup();
                v
            }
        }
    }

    pub fn previous_edit(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let (t, _) = self.viewer_time();
        if let Some(p) = self.jump_points().into_iter().rev().find(|p| *p < t) {
            self.transport(self.effective_viewer()).pause();
            self.seek_viewer(p, cx);
            self.follow_edit_point(cx);
        }
    }

    pub fn next_edit(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let (t, _) = self.viewer_time();
        let end = self.viewer_duration();
        if let Some(p) = self.jump_points().into_iter().find(|p| *p > t && *p < end) {
            self.transport(self.effective_viewer()).pause();
            self.seek_viewer(p, cx);
            self.follow_edit_point(cx);
        }
    }

    pub fn go_to_start(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.transport(self.effective_viewer()).pause();
        self.seek_viewer(Time::ZERO, cx);
    }

    pub fn go_to_end(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.transport(self.effective_viewer()).pause();
        if self.effective_viewer() == ViewerMode::Source {
            let last = self.source_transport.grid().last();
            self.seek_source(last, cx);
            return;
        }
        let end = self.viewer_duration();
        let rate = self.viewer_rate();
        let last = rate.time_of_frame((rate.frame_at(end, Rounding::Up) - 1).max(0));
        self.seek_viewer(last, cx);
    }

    pub fn mark_in(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.set_mark(true, cx);
    }

    pub fn mark_out(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.set_mark(false, cx);
    }

    fn set_mark(&mut self, is_in: bool, cx: &mut Context<Self>) {
        self.marks_rev += 1;
        let mode = self.effective_viewer();
        // Marks land on the frame on screen, also while playing.
        let t = self.live_time(mode);
        let rate = self.viewer_rate();
        match mode {
            ViewerMode::Source => {
                let Some(id) = self.selected_media else {
                    self.show_message("Select a clip in the media browser first", true, cx);
                    return;
                };
                // Out is exclusive: it marks the end of the picture under the playhead, which
                // is not after the clip's.
                let end = self.source_transport.grid().picture_end(t);
                let length = self.viewer_duration();
                let out = if t < length { end.min(length) } else { end };
                let marks = self.marks.entry(id).or_default();
                if is_in {
                    marks.mark_in = Some(t);
                    if marks.mark_out.is_some_and(|o| o <= t) {
                        marks.mark_out = None;
                    }
                } else {
                    marks.mark_out = Some(out);
                    if marks.mark_in.is_some_and(|i| i >= out) {
                        marks.mark_in = None;
                    }
                }
            }
            ViewerMode::Timeline => {
                let m = &mut self.timeline_marks;
                if is_in {
                    m.mark_in = Some(t);
                    if m.mark_out.is_some_and(|o| o <= t) {
                        m.mark_out = None;
                    }
                } else {
                    let out = t + rate.frame_duration();
                    m.mark_out = Some(out);
                    if m.mark_in.is_some_and(|i| i >= out) {
                        m.mark_in = None;
                    }
                }
            }
        }
        cx.notify();
    }

    pub fn clear_marks(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        match self.effective_viewer() {
            ViewerMode::Source => {
                if let Some(id) = self.selected_media {
                    self.marks.remove(&id);
                }
            }
            ViewerMode::Timeline => self.timeline_marks = Marks::default(),
        }
        self.marks_rev += 1;
        cx.notify();
    }

    /// Appends the selected media clip's marked range to the end of V1 and A1, as one undo
    /// step, and moves the playhead to the end of it.
    pub fn append_to_timeline(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = self.selected_item().cloned() else {
            self.show_message("Select a clip in the media browser first", true, cx);
            return;
        };
        let marks = self.marks.get(&item.id).copied().unwrap_or_default();
        let Some(range) = marks.range(item.duration) else {
            let why = if item.duration.is_none() {
                "its length is not known yet; mark in and out first"
            } else {
                "the marked range is empty"
            };
            self.show_message(format!("Cannot append {}: {why}", item.name), true, cx);
            return;
        };
        self.verify_when_opened(item.id);
        let rate = self.rate();
        // Whole sequence frames, so later edits stay on the grid.
        let duration = rate.time_of_frame(whole_frames(range, item.duration, rate));
        let tracks: Vec<TrackId> = [TrackKind::Video, TrackKind::Audio]
            .into_iter()
            .filter_map(|k| self.first_track(k))
            .collect();
        let edit = Edit::Append {
            tracks,
            clip: NewClip::new(item.id, range.0, duration),
        };
        if let Some(created) = self.apply_edit(edit, cx)
            && let Some(first) = created
                .clips
                .first()
                .and_then(|id| self.sequence().clip(*id))
        {
            let end = first.timeline_end();
            self.selection = TimelineSelection::clips_from(created.clips.clone());
            self.seek_timeline(end, cx);
            let width = f64::from(f32::from(self.tl.lanes.get().size.width));
            if width > 0.0 {
                self.tl.scale.reveal(end, width);
            }
            self.show_message(format!("Appended {}", item.name), false, cx);
        }
    }

    /// Splits at the playhead, as one undo step: every selected clip under it, or else the top
    /// clip under it.
    pub fn split_at_playhead(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        // Splits at the frame on screen, also while playing.
        let at = self.live_time(ViewerMode::Timeline);
        let seq = self.sequence();
        let inside = |c: &Clip| c.timeline_start < at && at < c.timeline_end();
        let selected: Vec<ClipId> = self
            .selection
            .clips()
            .iter()
            .copied()
            .filter(|id| seq.clip(*id).is_some_and(inside))
            .collect();
        let targets = if selected.is_empty() {
            let video: Vec<_> = seq.tracks_of(TrackKind::Video).collect();
            let audio = seq.tracks_of(TrackKind::Audio);
            video
                .into_iter()
                .rev()
                .chain(audio)
                .filter(|t| !t.flags().locked)
                .filter_map(|t| t.clip_at(at))
                .find(|c| inside(c))
                .map(|c| vec![c.id])
                .unwrap_or_default()
        } else {
            one_per_group(seq, self.tl.linked, selected)
        };
        let with_linked = self.tl.linked;
        let edits = targets
            .into_iter()
            .map(|clip| Edit::Split {
                clip,
                at,
                with_linked,
            })
            .collect();
        match one_step(edits) {
            Some(edit) => {
                self.apply_edit(edit, cx);
            }
            None => self.show_message("No clip under the playhead to split", true, cx),
        }
    }

    /// Delete: the selected clips leave a gap; a selected transition leaves a cut.
    pub fn delete_selection(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let with_linked = self.tl.linked;
        let edit = match &self.selection {
            TimelineSelection::Clips(clips) => Edit::Delete {
                clips: clips.clone(),
                with_linked,
            },
            &TimelineSelection::Transition(transition) => Edit::RemoveTransition {
                transition,
                with_linked,
            },
            TimelineSelection::None | TimelineSelection::EditPoint { .. } => return,
        };
        if self.apply_edit(edit, cx).is_some() {
            self.selection.clear();
        }
    }

    /// Ripple-deletes every selected clip, as one undo step.
    pub fn ripple_delete(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let with_linked = self.tl.linked;
        let clips = one_per_group(
            self.sequence(),
            with_linked,
            self.selection.clips().to_vec(),
        );
        let edits = clips
            .into_iter()
            .map(|clip| Edit::RippleDelete { clip, with_linked })
            .collect();
        let Some(edit) = one_step(edits) else {
            return;
        };
        if self.apply_edit(edit, cx).is_some() {
            self.selection.clear();
        }
    }

    pub fn undo(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.commit_title_draft(cx);
        let label = self.project.undo_label();
        if self.project.undo() {
            self.after_project_change(cx);
            self.show_message(format!("Undo {}", label.unwrap_or("")), false, cx);
        }
    }

    pub fn redo(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.commit_title_draft(cx);
        let label = self.project.redo_label();
        if self.project.redo() {
            self.after_project_change(cx);
            self.show_message(format!("Redo {}", label.unwrap_or("")), false, cx);
        }
    }

    pub fn select_all(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.selection = TimelineSelection::clips_from(
            self.sequence()
                .tracks()
                .flat_map(|t| t.clips())
                .map(|c| c.id)
                .collect(),
        );
        cx.notify();
    }

    /// Esc: cancels a drag without applying it, else clears the selection.
    pub fn deselect(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if self.cancel_drag(cx) || self.cancel_level(cx) {
            return;
        }
        if self.selection.clear() {
            cx.notify();
        }
    }

    fn zoom(&mut self, factor: f64, cx: &mut Context<Self>) {
        let width = f64::from(f32::from(self.tl.lanes.get().size.width));
        let x = self.tl.scale.x_of(self.playhead);
        let anchor = if (0.0..=width).contains(&x) {
            x
        } else {
            width / 2.0
        };
        self.tl.scale.zoom_around(factor, anchor);
        cx.notify();
    }

    pub fn zoom_in(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.zoom(1.5, cx);
    }

    pub fn zoom_out(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.zoom(1.0 / 1.5, cx);
    }

    pub fn zoom_to_fit(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let width = f64::from(f32::from(self.tl.lanes.get().size.width));
        if width > 0.0 {
            let d = self.sequence().duration();
            self.tl.scale.fit(d, width);
            cx.notify();
        }
    }

    pub fn toggle_snapping(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.tl.snapping = !self.tl.snapping;
        let state = if self.tl.snapping { "on" } else { "off" };
        self.show_message(format!("Snapping {state}"), false, cx);
    }

    pub fn toggle_linked_selection(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.tl.linked = !self.tl.linked;
        let state = if self.tl.linked { "on" } else { "off" };
        self.show_message(format!("Linked selection {state}"), false, cx);
    }

    pub fn toggle_media_browser(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.layout.media_open = !self.layout.media_open;
        self.save_settings();
        cx.notify();
    }

    pub fn toggle_inspector(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.layout.inspector_open = !self.layout.inspector_open;
        self.save_settings();
        cx.notify();
    }

    pub fn toggle_viewer_source(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.page != Page::Edit {
            self.set_page(Page::Edit, window, cx);
        }
        let next = match self.viewer_mode {
            ViewerMode::Source => ViewerMode::Timeline,
            ViewerMode::Timeline => ViewerMode::Source,
        };
        self.set_viewer_mode(next, cx);
    }

    pub fn toggle_preview_quality(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.quality = match self.quality {
            Quality::Proxy => Quality::Original,
            Quality::Original => Quality::Proxy,
        };
        if self.quality == Quality::Original && self.effective_quality() == Quality::Proxy {
            self.show_message(
                "Originals are used when plugged in; on battery the viewer stays on proxies",
                false,
                cx,
            );
        }
        self.refresh_resolver(None);
        cx.notify();
    }

    pub fn import_folder(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: true,
            multiple: true,
            prompt: Some("Import".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = chosen.await {
                let _ = this.update(cx, |this, cx| this.import_paths(&paths, cx));
            }
        })
        .detach();
    }

    pub fn load_demo_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.confirm_discard(
            window,
            cx,
            Box::new(|this, window, cx| {
                let d = demo::demo();
                this.replace_project(d.project, ProjectFile::new("Demo"), d.media, window, cx);
            }),
        );
    }

    /// Replaces the open project and resets everything that belonged to the old one.
    pub(crate) fn replace_project(
        &mut self,
        project: Project,
        file: ProjectFile,
        media: Vec<MediaItem>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Playback stops, every decoder of the old project closes and the viewer lets go of
        // its frame; the new programs load below.
        if let Some(hub) = &self.hub {
            hub.clear();
        }
        self.timeline_transport.pause();
        // Media ids restart: nothing known about the old clip is about the new one.
        self.source_transport.unload();
        self.picture_times.clear();
        self.project = project;
        self.file = file;
        self.media = media;
        self.seq = 0;
        self.selection.clear();
        self.marks.clear();
        self.thumbnails.clear();
        self.head_frames.clear();
        self.shots_shown = None;
        self.library.clear();
        self.waves.clear();
        self.library_rev += 1;
        self.marks_rev += 1;
        self.menu = None;
        self.tl.scroll_y = 0.0;
        self.tl.drag = None;
        self.tl.edit.reset();
        self.tl.pending_seek = None;
        self.tl.seek_target = None;
        self.source_seek = None;
        self.source_seek_target = None;
        self.grade = GradeEditor::default();
        self.levels.drop_drags();
        self.values = ValueEdit::default();
        self.live = LiveEdit::default();
        self.drop_title_fields(window);
        self.autosave_task = None;
        // The old project's autosave trouble is not this one's (yet).
        self.alerts.clear(crate::alerts::AlertKind::AutosaveFailed);
        // A project still being read to open would replace this one later.
        self.open_task = None;
        self.timeline_marks = Marks::default();
        self.selected_media = self.media.first().map(|m| m.id);
        self.viewer_mode = ViewerMode::Timeline;
        self.tl.fitted = false;
        self.tl.scale = TimeScale::new(self.rate());
        self.playhead = Time::ZERO;
        self.source_time = Time::ZERO;
        // Media ids restart in every project: the new (empty) catalog goes to the engine
        // before the new programs, so no id ever resolves to the old project's files.
        self.refresh_resolver(None);
        self.reload_timeline_program();
        self.reload_source_program(cx);
        self.timeline_transport.seek(Time::ZERO);
        self.source_transport.seek(Time::ZERO);
        self.set_page(Page::Edit, window, cx);
        self.sync_viewer();
        cx.notify();
    }
}

/// `clips` in order, without repeats and, when `linked`, with one clip per link group: an edit
/// with `with_linked` acts on the whole group, and naming a partner again would be refused.
pub fn one_per_group(
    seq: &Sequence,
    linked: bool,
    clips: impl IntoIterator<Item = ClipId>,
) -> Vec<ClipId> {
    let mut seen: Vec<ClipId> = Vec::new();
    let mut out = Vec::new();
    for id in clips {
        if seen.contains(&id) {
            continue;
        }
        seen.push(id);
        if linked {
            seen.extend(seq.linked(id));
        }
        out.push(id);
    }
    out
}

/// `edits` as one undo step: the edit itself when there is one, a batch for more.
pub fn one_step(mut edits: Vec<Edit>) -> Option<Edit> {
    match edits.len() {
        0 => None,
        1 => edits.pop(),
        _ => Some(Edit::Batch { edits }),
    }
}

/// A clip's own frame rate: the rate its container declares, else its average, if it is a
/// picture rate (1 to 240 fps). Variable-rate files may declare a clock rate instead.
pub fn clip_rate(video: &VideoStreamInfo) -> Option<FrameRate> {
    let picture_rate = |r: &FrameRate| {
        let fps = r.as_rational();
        fps >= Rational::from_int(1) && fps <= Rational::from_int(240)
    };
    video
        .nominal_rate
        .filter(picture_rate)
        .or_else(|| video.average_rate.filter(picture_rate))
}

/// The status bar message for a finished import.
pub fn import_message(source: &str, s: &ImportSummary) -> (String, bool) {
    let clips = match s.clips {
        1 => "1 clip".to_string(),
        n => format!("{n} clips"),
    };
    let mut text = format!("Imported {clips} from {source}");
    let checked = s.verified + s.not_usable;
    if s.proxies > 0 {
        text.push_str(&format!(" · {} camera proxies", s.proxies));
        if s.deferred > 0 && checked < s.proxies {
            text.push_str(", checked when opened or plugged in");
        }
    }
    if s.failed > 0 {
        text.push_str(&format!(" · {} could not be read", s.failed));
    }
    if s.cancelled {
        text.push_str(" (stopped)");
    }
    (text, s.failed > 0 && s.clips == 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ripple-deleting (or splitting) several clips is one undo step that names each link
    /// group once when linked selection is on, and every clip when it is off.
    #[test]
    fn several_clips_are_one_step_naming_each_link_group_once() {
        let mut project = crate::demo::demo().project;
        let before = project.to_json().unwrap();
        let seq = project.sequence(0).unwrap();
        let v1 = seq.tracks_of(TrackKind::Video).next().unwrap();
        let picture: Vec<ClipId> = v1.clips().iter().take(2).map(|c| c.id).collect();
        let sound = seq
            .linked(picture[0])
            .into_iter()
            .find(|c| *c != picture[0])
            .expect("demo shots are linked to their sound");
        let named = [picture[0], sound, picture[1], picture[0]];
        assert_eq!(one_per_group(seq, true, named), picture);
        assert_eq!(
            one_per_group(seq, false, named),
            vec![picture[0], sound, picture[1]]
        );

        let edits = one_per_group(seq, true, named)
            .into_iter()
            .map(|clip| Edit::RippleDelete {
                clip,
                with_linked: true,
            })
            .collect();
        let edit = one_step(edits).unwrap();
        assert_eq!(edit.label(), "Ripple delete");
        project.apply(0, edit).unwrap();
        let seq = project.sequence(0).unwrap();
        assert!(
            picture
                .iter()
                .chain([&sound])
                .all(|c| seq.clip(*c).is_none())
        );
        assert!(project.undo());
        assert_eq!(project.to_json().unwrap(), before, "one undo restores all");
        assert!(one_step(Vec::new()).is_none());
    }

    #[test]
    fn clips_play_at_their_own_picture_rate() {
        let mut v = VideoStreamInfo {
            width: 1920,
            height: 1080,
            rotation: 0,
            nominal_rate: Some(FrameRate::FPS_60),
            average_rate: Some(FrameRate::new(5994, 100)),
            pixel: fc_media::PixelLayout {
                format: "yuv420p".into(),
                bit_depth: 8,
                chroma: fc_media::ChromaSubsampling::Cs420,
                planar: true,
                alpha: false,
            },
            color: fc_media::ColorTags::UNKNOWN,
            sample_aspect_ratio: None,
        };
        assert_eq!(clip_rate(&v), Some(FrameRate::FPS_60));
        // A clock rate instead of a picture rate: the average is the better guess.
        v.nominal_rate = Some(FrameRate::new(90_000, 1));
        assert_eq!(clip_rate(&v), Some(FrameRate::new(5994, 100)));
        v.average_rate = None;
        assert_eq!(clip_rate(&v), None, "the sequence rate is used then");
    }

    #[test]
    fn import_messages() {
        let s = ImportSummary {
            clips: 9,
            proxies: 9,
            verified: 2,
            deferred: 7,
            ..Default::default()
        };
        assert_eq!(
            import_message("iphone", &s),
            (
                "Imported 9 clips from iphone · 9 camera proxies, checked when opened or plugged in"
                    .to_string(),
                false
            )
        );
        let failed = ImportSummary {
            failed: 2,
            ..Default::default()
        };
        assert_eq!(
            import_message("x.txt", &failed),
            (
                "Imported 0 clips from x.txt · 2 could not be read".to_string(),
                true
            )
        );
    }
}
