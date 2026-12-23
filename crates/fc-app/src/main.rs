#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

//! Framecut desktop app: GPUI window, panels, input and startup wiring.
//!
//! Startup is the one place that knows every implementation: the platform power monitor, the
//! media providers, the presentation adapter (`platform.rs`) and through it the playback
//! engine's sink. Panels only talk to the workspace.
//!
//! Diagnostics start first, so everything after them is logged (`diagnostics.rs`): the log
//! is under the local data folder (`FRAMECUT_LOG` sets its level), and a session that never
//! reaches a clean quit, or the end of the user's Windows session, is reported at the next
//! start.
//!
//! Usage: `framecut [--demo] [project.framecut | files and folders to import]`. Without a
//! project it starts with an empty one; `--demo` fills it with made-up clips, for trying the
//! editor and for screenshots.
//!
//! Release builds are Windows GUI programs: no console window opens, and the log replaces
//! stderr. Debug builds keep the console.

mod alerts;
mod append;
mod cache_limits;
mod clip_copy;
mod commands;
mod decode_status;
mod delivery;
mod demo;
mod devices;
mod diagnostics;
mod edit_errors;
mod edit_preview;
mod export_checks;
mod export_queue;
mod export_run;
#[cfg(test)]
mod film_test;
mod grade;
mod grade_copy;
mod grading;
mod held_keys;
mod icons;
mod images;
mod imports;
mod late_sound;
mod levels;
mod library;
mod live_edit;
mod lut_files;
mod media;
mod media_bin;
mod media_page;
mod names;
mod no_window;
mod notice;
mod paths;
mod platform;
mod playback;
mod power;
mod profiles;
mod project_commands;
mod project_file;
mod project_save;
mod recovery;
mod relink;
mod report;
mod resolver;
mod safe_guides;
mod selection;
mod settings;
mod sound_room;
mod source_frames;
mod sources;
mod start;
mod stats;
#[cfg(test)]
mod testing;
mod theme;
mod timecode;
mod timescale;
mod title_editor;
mod titles;
mod toolbox;
mod transitions;
mod transport;
mod ui;
mod ui_bench;
mod viewer;
mod waveforms;
mod work_shares;
mod workspace;

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;

use fc_ffmpeg::DamagedAudio;
use fc_media::ProviderRegistry;
use fc_power::PowerProfile;
use futures::channel::mpsc;
use gpui::{AppContext, Bounds, TitlebarOptions, WindowBounds, WindowOptions, px, size};

use crate::settings::Settings;
use crate::theme::Theme;
use crate::workspace::{Workspace, WorkspaceInit};

/// How long the watcher for the end of the Windows session leaves the app's quit handlers to
/// write unsaved changes and end the session themselves, before it ends the session for them.
/// Windows allows an app a few seconds in all.
const SESSION_END_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// The media providers Framecut registers. The engine and catalog see only the registry.
fn media_providers() -> ProviderRegistry {
    let mut r = ProviderRegistry::new();
    r.register(Arc::new(fc_ffmpeg::FfmpegProvider::new()));
    r
}

/// The providers exports use: a file with damaged sound fails the export instead of leaving a
/// silent gap in it, which playback bridges.
fn export_providers() -> ProviderRegistry {
    let provider = fc_ffmpeg::FfmpegProvider::new().with_damaged_audio(DamagedAudio::Fail);
    let mut r = ProviderRegistry::new();
    r.register(Arc::new(provider));
    r
}

fn main() {
    // Before anything can load a DLL at run time.
    let dll_search = platform::harden_dll_search();
    let diag = diagnostics::start(platform::os_description());
    no_window::install();
    if let Err(e) = dll_search {
        log::warn!("DLL search not restricted: {e}");
    }
    if let Some(d) = &diag {
        d.set_detail(
            "decoders",
            &format!("FFmpeg ({})", fc_ffmpeg::library_versions()),
        );
        // The user signing out or shutting down ends the session cleanly too. The app's quit
        // handlers do that (GPUI runs them when Windows ends the session): the workspace
        // writes unsaved changes to their recovery copy, then the session ends. This watcher
        // is for when they can't run in time. It waits a moment first, so that it never
        // closes the log, or calls the session clean, ahead of that write.
        let ending = d.clone();
        let ended = move || {
            let later = ending.clone();
            let waiting = std::thread::Builder::new()
                .name("framecut-session-ended".into())
                .spawn(move || {
                    std::thread::sleep(SESSION_END_GRACE);
                    later.end_session();
                });
            if waiting.is_err() {
                ending.end_session();
            }
        };
        if let Err(e) = platform::on_session_end(Box::new(ended)) {
            log::warn!("the end of the Windows session won't be noticed ({e})");
        }
    }

    // Not args(): a project path that isn't valid Unicode (Windows allows lone surrogates)
    // would make it panic.
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let demo = args.iter().any(|a| a == "--demo");
    let open: Vec<PathBuf> = args
        .iter()
        .filter(|a| !a.as_encoded_bytes().starts_with(b"--"))
        .map(PathBuf::from)
        .collect();
    let settings_path = Settings::default_path();
    let settings = settings_path
        .as_deref()
        .map(Settings::load)
        .unwrap_or_default();
    if let Err(e) = diagnostics::apply_crash_dumps(diag.as_ref(), settings.crash_dumps) {
        log::warn!("crash dumps: {e}");
    }

    // The power profile decides the GPU before the first window exists.
    let (power_tx, power_changes) = mpsc::unbounded::<PowerProfile>();
    let power = power::watch(power_tx);
    let profile = power.policy.current();

    let app_diag = diag.clone();
    gpui_platform::application()
        .with_assets(icons::Assets)
        .run(move |cx| {
            // The identity the installer's shortcuts carry (Windows AppUserModelID): the taskbar
            // groups the window with them and pins the app, not the launcher.
            cx.set_app_identity("Framecut.Framecut", "Framecut");
            let quit_diag = app_diag.clone();
            cx.bind_keys(commands::key_bindings(cx));
            cx.bind_keys(ui::text_input::key_bindings(cx));
            cx.bind_keys(ui::focus::key_bindings());
            cx.bind_keys(ui::value_keys::key_bindings());
            cx.bind_keys(ui::media_keys::key_bindings());
            cx.bind_keys(ui::toolbox::key_bindings());
            cx.bind_keys(ui::deliver::key_bindings());
            cx.on_window_closed(|cx, _| cx.quit()).detach();

            let bounds = Bounds::centered(None, size(px(1440.), px(900.)), cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("Framecut".into()),
                    ..Default::default()
                }),
                // Fits a 1920x1080 screen at 200 % scaling, with the taskbar and title bar.
                window_min_size: Some(size(px(960.), px(440.))),
                app_id: Some("framecut".into()),
                ..Default::default()
            };
            let opening = cx.open_window(options, move |window, cx| {
                cx.set_global(Theme::for_appearance(window.appearance()));
                let surface = devices::video_surface(window, &profile);
                let init = WorkspaceInit {
                    settings,
                    settings_path,
                    surface,
                    demo,
                    open,
                    power,
                    power_changes,
                    providers: media_providers(),
                    export_providers: export_providers(),
                    diag: app_diag,
                };
                cx.new(|cx| Workspace::new(window, cx, init))
            });
            cx.spawn(async move |cx| {
                match opening.await {
                    Ok(window) => {
                        no_window::opened();
                        cx.update(|cx| {
                            cache_limits::start(paths::cache_dir(), cx);
                            ui_bench::start(window, cx);
                        });
                    }
                    Err(e) => no_window::failed(quit_diag.as_ref(), &format!("{e:#}")),
                }
                // Quitting (the window closed, Quit, or Windows ending the session through
                // GPUI) ends the session cleanly. Registered once the workspace exists, so it
                // runs after the workspace's own quit handler, which writes unsaved changes
                // to their recovery copy and logs how that went: the log closes here.
                if let Some(d) = quit_diag {
                    cx.update(|cx| {
                        cx.on_app_quit(move |_| {
                            d.end_session();
                            async {}
                        })
                        .detach();
                    });
                }
            })
            .detach();
            cx.activate(true);
        });
    if let Some(d) = &diag {
        d.end_session();
    }
}
