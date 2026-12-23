//! The platform presentation adapter, chosen once at startup, and the app's other startup
//! wiring that needs the operating system. This is the only module of the app that names a
//! platform: Windows presents through Direct3D 11, other platforms keep the stub surface (and
//! the placeholder transport) until their adapter exists.

use crate::export_run::Launch;
use crate::viewer::VideoSurfaceFactory;

/// The video surface factory for this platform.
#[cfg(windows)]
pub const VIDEO_SURFACE: VideoSurfaceFactory = d3d11::surface;
#[cfg(not(windows))]
pub const VIDEO_SURFACE: VideoSurfaceFactory = crate::viewer::stub_surface;

/// Starts an export with this platform's renderer.
#[cfg(windows)]
pub const LAUNCH_EXPORT: Launch = |job, context| {
    fc_export::ExportHandle::spawn(job, context, fc_export::d3d11::D3d11FrameRenderer::new)
};

/// No GPU renderer for this platform yet: the CPU draws the same pictures, slowly.
#[cfg(not(windows))]
pub const LAUNCH_EXPORT: Launch = |job, context| {
    let threads = fc_export::export_threads(&context.profile);
    fc_export::ExportHandle::spawn(job, context, move || {
        Ok(fc_export::CpuFrameRenderer::new(threads))
    })
};

/// The operating system and its version, for logs and diagnostic reports:
/// `Windows 10.0.26300 (Windows 11)`.
pub fn os_description() -> String {
    #[cfg(windows)]
    {
        session::windows_version()
    }
    #[cfg(not(windows))]
    {
        format!("{} {}", std::env::consts::OS, std::env::consts::ARCH)
    }
}

/// Windows: DLLs loaded at run time (`LoadLibrary` by Framecut, FFmpeg's hardware paths,
/// drivers) come only from Framecut's own folder and System32, never from the current
/// folder or `PATH`, where a planted or mismatched DLL could wait. The FFmpeg DLLs Framecut
/// imports are resolved before `main`; packaged builds restrict those too (`build.rs`).
/// Elsewhere nothing to do.
pub fn harden_dll_search() -> Result<(), String> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::LibraryLoader::{
            LOAD_LIBRARY_SEARCH_APPLICATION_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
            SetDefaultDllDirectories,
        };
        let flags = LOAD_LIBRARY_SEARCH_APPLICATION_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32;
        // SAFETY: takes flags only.
        if unsafe { SetDefaultDllDirectories(flags) } == 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
    }
    Ok(())
}

/// Tells the user something while Framecut has no window: a message box of Windows', until it is
/// closed. Elsewhere (no packaged builds yet), and where nobody could see or close the box, only
/// the terminal hears it.
pub fn tell(text: &str) {
    use std::io::Write as _;
    // Not eprintln!, which panics on a closed stderr.
    let _ = writeln!(std::io::stderr(), "framecut: {text}");
    #[cfg(windows)]
    if has_desktop() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MessageBoxW,
        };
        let wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain(Some(0)).collect() };
        let (text, title) = (wide(&text.replace('\0', "")), wide("Framecut"));
        // On a thread of its own: the box runs a message loop, which on the main thread would
        // go on running the app that just failed.
        let shown = std::thread::Builder::new().spawn(move || {
            // SAFETY: NUL-terminated strings that outlive the call; no owner window.
            unsafe {
                MessageBoxW(
                    std::ptr::null_mut(),
                    text.as_ptr(),
                    title.as_ptr(),
                    MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
                )
            }
        });
        if let Ok(shown) = shown {
            let _ = shown.join();
        }
    }
}

/// Whether this process's windows are on a desktop somebody can see. Those of a service, a
/// scheduled task that runs without its user, or a login over SSH aren't: a message box there
/// would wait forever.
#[cfg(windows)]
fn has_desktop() -> bool {
    use windows_sys::Win32::System::StationsAndDesktops::{
        GetProcessWindowStation, GetUserObjectInformationW, UOI_FLAGS, USEROBJECTFLAGS,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::WSF_VISIBLE;
    let mut flags = USEROBJECTFLAGS::default();
    // SAFETY: the station is the process's own (never closed here); `flags` takes the size passed.
    let known = unsafe {
        GetUserObjectInformationW(
            GetProcessWindowStation(),
            UOI_FLAGS,
            (&raw mut flags).cast(),
            size_of::<USEROBJECTFLAGS>() as u32,
            std::ptr::null_mut(),
        )
    } != 0;
    known && flags.dwFlags & WSF_VISIBLE as u32 != 0
}

/// Calls `ended` when the user's session ends (sign-out, shutdown, restart) and the system is
/// about to end Framecut, on a thread of its own: Windows sends `WM_ENDSESSION` to a hidden
/// window that thread owns, which sleeps in the message loop until then. Elsewhere the app's
/// quit handler is all there is.
pub fn on_session_end(ended: Box<dyn Fn() + Send + Sync>) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        session::watch(ended)
    }
    #[cfg(not(windows))]
    {
        let _ = ended;
        Ok(())
    }
}

#[cfg(windows)]
mod session {
    use std::sync::OnceLock;

    use windows_sys::Wdk::System::SystemServices::RtlGetVersion;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::SystemInformation::OSVERSIONINFOW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, MSG, RegisterClassW,
        TranslateMessage, WM_ENDSESSION, WNDCLASSW, WS_EX_TOOLWINDOW, WS_OVERLAPPED,
    };

    /// The hidden window's class.
    pub(super) const CLASS: &str = "FramecutSessionEnd";

    static ENDED: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();

    pub(super) fn windows_version() -> String {
        let mut info = OSVERSIONINFOW {
            dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32,
            ..Default::default()
        };
        // SAFETY: `info` is a valid OSVERSIONINFOW with its size set, as RtlGetVersion needs.
        // Unlike GetVersionEx it reports the real version without an application manifest.
        if unsafe { RtlGetVersion(&mut info) } != 0 {
            return "Windows (version unknown)".to_string();
        }
        let name = if info.dwMajorVersion == 10 && info.dwBuildNumber >= 22000 {
            " (Windows 11)"
        } else {
            ""
        };
        format!(
            "Windows {}.{}.{}{name}",
            info.dwMajorVersion, info.dwMinorVersion, info.dwBuildNumber
        )
    }

    unsafe extern "system" fn window_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        // WPARAM is nonzero when the session really ends (not when a shutdown was cancelled).
        if msg == WM_ENDSESSION && wparam != 0 {
            if let Some(ended) = ENDED.get() {
                ended();
            }
            return 0;
        }
        // SAFETY: the arguments are the window procedure's own.
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    pub(super) fn watch(ended: Box<dyn Fn() + Send + Sync>) -> std::io::Result<()> {
        if ENDED.set(ended).is_err() {
            // Already watching; one watcher per process.
            return Ok(());
        }
        std::thread::Builder::new()
            .name("framecut-session-end".into())
            .spawn(run)?;
        Ok(())
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    /// Owns a hidden top-level window (message-only windows get no session broadcasts) and
    /// waits in its message loop for the rest of the process.
    fn run() {
        let class = wide(CLASS);
        // SAFETY: a null name asks for this executable's module, which lives as long as the
        // process.
        let instance = unsafe { GetModuleHandleW(std::ptr::null()) };
        let wc = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            lpszClassName: class.as_ptr(),
            ..Default::default()
        };
        // SAFETY: `wc` and the class name it points to outlive the call.
        if unsafe { RegisterClassW(&wc) } == 0 {
            log::warn!(
                "session end: can't register the window class ({})",
                std::io::Error::last_os_error()
            );
            return;
        }
        // SAFETY: the class was registered above with this module; the window is hidden,
        // has no parent or menu and takes no creation parameter.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                class.as_ptr(),
                std::ptr::null(),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                instance,
                std::ptr::null(),
            )
        };
        if hwnd.is_null() {
            log::warn!(
                "session end: can't create the window ({})",
                std::io::Error::last_os_error()
            );
            return;
        }
        let mut msg = MSG::default();
        // SAFETY: `msg` is a valid MSG this thread owns; the loop ends on WM_QUIT or an error.
        while unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) } > 0 {
            // SAFETY: `msg` was filled in by GetMessageW.
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};

        use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowW, SendMessageW};

        use super::*;

        /// Windows ending the session reaches the callback; a cancelled shutdown doesn't.
        #[test]
        fn the_session_end_reaches_the_callback() {
            let ended = Arc::new(AtomicBool::new(false));
            let flag = Arc::clone(&ended);
            watch(Box::new(move || flag.store(true, Ordering::SeqCst))).unwrap();
            let class = wide(CLASS);
            let deadline = Instant::now() + Duration::from_secs(10);
            let hwnd = loop {
                // SAFETY: a NUL-terminated class name, any window title.
                let hwnd = unsafe { FindWindowW(class.as_ptr(), std::ptr::null()) };
                if !hwnd.is_null() || Instant::now() > deadline {
                    break hwnd;
                }
                std::thread::sleep(Duration::from_millis(20));
            };
            assert!(!hwnd.is_null(), "the hidden window exists");
            // SAFETY: a window of this process; SendMessage waits for its thread to handle it.
            unsafe { SendMessageW(hwnd, WM_ENDSESSION, 0, 0) };
            assert!(!ended.load(Ordering::SeqCst), "the session goes on");
            // SAFETY: as above.
            unsafe { SendMessageW(hwnd, WM_ENDSESSION, 1, 0) };
            assert!(ended.load(Ordering::SeqCst));
            assert!(windows_version().starts_with("Windows "));
        }
    }
}

#[cfg(windows)]
mod d3d11 {
    use std::sync::Arc;

    use fc_gpu_d3d11::{AdapterPreference, D3d11Device, Viewer};
    use fc_playback::VideoSink;
    use fc_power::{GpuPreference, PowerProfile};
    use fc_render::ViewerGuides;
    use raw_window_handle::RawWindowHandle;

    use crate::viewer::{NoVideo, StubSurface, VideoSurface};

    /// Integrated by default in every profile. Playback is not a job that measurably benefits
    /// from a discrete GPU, and switching adapters live is a later optimization.
    pub(super) fn adapter_preference(gpu: GpuPreference) -> AdapterPreference {
        match gpu {
            GpuPreference::Integrated | GpuPreference::DiscreteWhenBeneficial => {
                AdapterPreference::MinimumPower
            }
        }
    }

    /// One Direct3D 11 device for the viewer and the hardware decoders, so decoded surfaces are
    /// drawn without copies, and the viewer's child window over the GPUI window.
    pub(super) fn surface(window: RawWindowHandle, power: &PowerProfile) -> Box<dyn VideoSurface> {
        let RawWindowHandle::Win32(handle) = window else {
            return none("not a Win32 window".to_string());
        };
        let device = match D3d11Device::new(adapter_preference(power.gpu)) {
            Ok(d) => d,
            Err(e) => return none(format!("no Direct3D 11 device: {e}")),
        };
        match Viewer::new(Arc::clone(&device), handle.hwnd.get()) {
            Ok(viewer) => Box::new(D3d11Surface { viewer }),
            Err(e) => none(format!("the viewer can't be made: {e}")),
        }
    }

    fn none(why: String) -> Box<dyn VideoSurface> {
        Box::new(StubSurface(NoVideo::Failed(why)))
    }

    struct D3d11Surface {
        viewer: Arc<Viewer>,
    }

    impl VideoSurface for D3d11Surface {
        fn set_bounds(&self, x: i32, y: i32, width: u32, height: u32) {
            self.viewer.set_bounds(x, y, width, height);
        }

        fn set_visible(&self, visible: bool) {
            self.viewer.set_visible(visible);
        }

        fn set_guides(&self, guides: Option<ViewerGuides>) {
            self.viewer.set_guides(guides);
        }

        fn sink(&self) -> Option<Arc<dyn VideoSink>> {
            Some(Arc::clone(&self.viewer) as Arc<dyn VideoSink>)
        }

        fn adapter_name(&self) -> Option<String> {
            Some(self.viewer.device().adapter_name().to_string())
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use fc_gpu_d3d11::AdapterPreference;
    use fc_power::GpuPreference;

    #[test]
    fn integrated_gpu_in_every_profile() {
        for gpu in [
            GpuPreference::Integrated,
            GpuPreference::DiscreteWhenBeneficial,
        ] {
            assert_eq!(
                super::d3d11::adapter_preference(gpu),
                AdapterPreference::MinimumPower
            );
        }
    }

    /// Run-time DLL loads are restricted to the app's folder and System32, and a system DLL
    /// still loads by name afterwards.
    #[test]
    fn dll_search_is_restricted() {
        super::harden_dll_search().unwrap();
        let name: Vec<u16> = "version.dll".encode_utf16().chain(Some(0)).collect();
        // SAFETY: a NUL-terminated name; the module is freed below.
        let module =
            unsafe { windows_sys::Win32::System::LibraryLoader::LoadLibraryW(name.as_ptr()) };
        assert!(!module.is_null(), "System32 is still searched");
        // SAFETY: loaded above.
        unsafe { windows_sys::Win32::Foundation::FreeLibrary(module) };
    }
}
