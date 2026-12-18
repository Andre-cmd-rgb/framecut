//! Task dialogs: questions, results, and a progress dialog whose work runs on a second thread.
//! `TaskDialogIndirect` is looked up at run time (it needs common controls 6, which the
//! application manifest selects), with a plain message box as the fallback, so a missing
//! manifest can never stop the setup or launcher from starting.

use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::{Mutex, mpsc};

use windows_sys::Win32::Foundation::{HWND, LPARAM, S_FALSE, S_OK, WPARAM};
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleHandleW, GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows_sys::Win32::UI::Controls::{
    TASKDIALOG_BUTTON, TASKDIALOGCONFIG, TD_ERROR_ICON, TD_INFORMATION_ICON, TD_WARNING_ICON,
    TDCBF_CANCEL_BUTTON, TDCBF_CLOSE_BUTTON, TDF_ALLOW_DIALOG_CANCELLATION, TDF_SHOW_PROGRESS_BAR,
    TDF_USE_COMMAND_LINKS, TDF_VERIFICATION_FLAG_CHECKED, TDM_CLICK_BUTTON,
    TDM_SET_PROGRESS_BAR_POS, TDM_SET_PROGRESS_BAR_RANGE, TDN_BUTTON_CLICKED, TDN_CREATED,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    IDCANCEL, IDOK, MB_ICONERROR, MB_ICONINFORMATION, MB_ICONWARNING, MB_OK, MB_OKCANCEL,
    MB_SETFOREGROUND, MessageBoxW, PostMessageW, SendMessageW,
};
use windows_sys::core::{BOOL, HRESULT, PCWSTR};

use super::wide;

/// The Cancel (or Close) button's ID.
pub const CANCEL: i32 = IDCANCEL;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Icon {
    /// The Framecut icon (resource 1 of this executable).
    #[default]
    App,
    Info,
    Warning,
    Error,
}

/// Which common button closes the dialog.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Dismiss {
    #[default]
    Cancel,
    Close,
    /// Only the custom buttons.
    None,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Dialog<'a> {
    /// Window title.
    pub title: &'a str,
    /// The large first line.
    pub instruction: &'a str,
    pub content: &'a str,
    /// Custom buttons: ID (above 100) and label. With `links`, a label's first line is the
    /// link and the rest its explanation.
    pub buttons: &'a [(i32, &'a str)],
    pub links: bool,
    pub dismiss: Dismiss,
    pub default_button: i32,
    pub icon: Icon,
    /// A check box under the buttons, and whether it starts checked.
    pub check: Option<(&'a str, bool)>,
    /// Text behind a "Show details" toggle.
    pub details: Option<&'a str>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Answer {
    pub button: i32,
    pub checked: bool,
}

type TaskDialogIndirectFn =
    unsafe extern "system" fn(*const TASKDIALOGCONFIG, *mut i32, *mut i32, *mut BOOL) -> HRESULT;
type Callback = unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM, isize) -> HRESULT;

fn task_dialog_indirect() -> Option<TaskDialogIndirectFn> {
    // SAFETY: loading a system DLL; the activation context from the manifest selects v6.
    let module = unsafe {
        LoadLibraryExW(
            wide("comctl32.dll").as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    };
    if module.is_null() {
        return None;
    }
    // SAFETY: the export has this signature in comctl32 6.
    let proc = unsafe { GetProcAddress(module, c"TaskDialogIndirect".as_ptr().cast()) }?;
    Some(unsafe {
        std::mem::transmute::<unsafe extern "system" fn() -> isize, TaskDialogIndirectFn>(proc)
    })
}

/// `MAKEINTRESOURCEW`.
fn int_resource(id: u16) -> PCWSTR {
    id as usize as PCWSTR
}

/// Shows the dialog and waits for an answer. The dialog closes with [`CANCEL`] when dismissed.
pub fn show(d: &Dialog) -> Answer {
    run(d, false, None, 0)
}

/// Builds and runs the dialog; `progress` adds a progress bar and a callback.
fn run(d: &Dialog, progress: bool, callback: Option<Callback>, data: isize) -> Answer {
    let strings: Vec<Vec<u16>> = d.buttons.iter().map(|(_, label)| wide(label)).collect();
    let buttons: Vec<TASKDIALOG_BUTTON> = d
        .buttons
        .iter()
        .zip(&strings)
        .map(|((id, _), s)| TASKDIALOG_BUTTON {
            nButtonID: *id,
            pszButtonText: s.as_ptr(),
        })
        .collect();
    let (title, instruction, content) = (wide(d.title), wide(d.instruction), wide(d.content));
    let check = d.check.map(|(text, _)| wide(text));
    let details = d.details.map(wide);

    let Some(task_dialog) = task_dialog_indirect() else {
        return message_box(d);
    };
    let mut config = TASKDIALOGCONFIG {
        cbSize: std::mem::size_of::<TASKDIALOGCONFIG>() as u32,
        ..Default::default()
    };
    // SAFETY: the module handle of this executable.
    config.hInstance = unsafe { GetModuleHandleW(std::ptr::null()) };
    config.pszWindowTitle = title.as_ptr();
    config.pszMainInstruction = instruction.as_ptr();
    config.pszContent = content.as_ptr();
    config.Anonymous1.pszMainIcon = match d.icon {
        Icon::App => int_resource(1),
        Icon::Info => TD_INFORMATION_ICON,
        Icon::Warning => TD_WARNING_ICON,
        Icon::Error => TD_ERROR_ICON,
    };
    config.cButtons = buttons.len() as u32;
    config.pButtons = buttons.as_ptr();
    config.nDefaultButton = d.default_button;
    config.dwCommonButtons = match d.dismiss {
        Dismiss::Cancel => TDCBF_CANCEL_BUTTON,
        Dismiss::Close => TDCBF_CLOSE_BUTTON,
        Dismiss::None => 0,
    };
    let mut flags = 0;
    if d.dismiss != Dismiss::None {
        flags |= TDF_ALLOW_DIALOG_CANCELLATION;
    }
    if d.links {
        flags |= TDF_USE_COMMAND_LINKS;
    }
    if let (Some(text), Some((_, checked))) = (&check, d.check) {
        config.pszVerificationText = text.as_ptr();
        if checked {
            flags |= TDF_VERIFICATION_FLAG_CHECKED;
        }
    }
    if let Some(details) = &details {
        config.pszExpandedInformation = details.as_ptr();
    }
    if progress {
        flags |= TDF_SHOW_PROGRESS_BAR;
    }
    config.dwFlags = flags;
    config.pfCallback = callback;
    config.lpCallbackData = data;

    let (mut button, mut checked) = (0, 0);
    // SAFETY: every pointer in `config` refers to a local that outlives the call.
    let hr = unsafe { task_dialog(&config, &mut button, std::ptr::null_mut(), &mut checked) };
    if hr < 0 {
        // A progress dialog must never turn into a blocking message box.
        return if progress {
            Answer {
                button: CANCEL,
                checked: false,
            }
        } else {
            message_box(d)
        };
    }
    Answer {
        button,
        checked: checked != 0,
    }
}

/// The fallback: the same text in a message box; OK stands for the first button.
fn message_box(d: &Dialog) -> Answer {
    let mut text = format!("{}\n\n{}", d.instruction, d.content);
    if let Some(details) = d.details {
        text.push_str("\n\n");
        text.push_str(details);
    }
    let first = d.buttons.first().map(|b| b.0);
    let style = match (first, d.dismiss) {
        (Some(_), Dismiss::Cancel | Dismiss::Close) => MB_OKCANCEL,
        _ => MB_OK,
    } | match d.icon {
        Icon::App | Icon::Info => MB_ICONINFORMATION,
        Icon::Warning => MB_ICONWARNING,
        Icon::Error => MB_ICONERROR,
    } | MB_SETFOREGROUND;
    // SAFETY: valid wide strings.
    let r = unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            wide(&text).as_ptr(),
            wide(d.title).as_ptr(),
            style,
        )
    };
    let button = if r == IDOK {
        first.unwrap_or(CANCEL)
    } else {
        CANCEL
    };
    Answer {
        button,
        checked: d.check.is_some_and(|c| c.1),
    }
}

struct Shared {
    hwnd: AtomicIsize,
    done: AtomicBool,
    cancel: AtomicBool,
    last: AtomicU32,
    created: Mutex<Option<mpsc::SyncSender<isize>>>,
}

impl std::fmt::Debug for Shared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Shared")
            .field("done", &self.done)
            .field("cancel", &self.cancel)
            .finish_non_exhaustive()
    }
}

/// Progress reporting for work running under [`with_progress`].
#[derive(Debug)]
pub struct ProgressSink<'a> {
    shared: Option<&'a Shared>,
}

impl ProgressSink<'_> {
    /// A sink that shows nothing (quiet mode).
    pub fn none() -> ProgressSink<'static> {
        ProgressSink { shared: None }
    }

    /// Moves the bar to `done / total`. Posts a message only when the bar moves a thousandth.
    pub fn set(&self, done: u64, total: u64) {
        let Some(s) = self.shared else { return };
        let permille = (done.min(total) * 1000)
            .checked_div(total)
            .map_or(1000, |p| p as u32);
        let hwnd = s.hwnd.load(Ordering::Acquire);
        if s.last.swap(permille, Ordering::AcqRel) != permille && hwnd != 0 {
            // SAFETY: posting to the dialog's window; harmless if it is gone.
            unsafe {
                PostMessageW(
                    hwnd as HWND,
                    TDM_SET_PROGRESS_BAR_POS as u32,
                    permille as usize,
                    0,
                )
            };
        }
    }

    /// Whether the user asked to cancel.
    pub fn cancelled(&self) -> bool {
        self.shared
            .is_some_and(|s| s.cancel.load(Ordering::Acquire))
    }
}

unsafe extern "system" fn progress_callback(
    hwnd: HWND,
    msg: u32,
    _: WPARAM,
    _: LPARAM,
    data: isize,
) -> HRESULT {
    // SAFETY: `data` is the `Shared` that `with_progress` keeps alive while the dialog runs.
    let s = unsafe { &*(data as *const Shared) };
    match msg as i32 {
        TDN_CREATED => {
            // SAFETY: a message to the dialog from its own thread.
            unsafe { SendMessageW(hwnd, TDM_SET_PROGRESS_BAR_RANGE as u32, 0, 1000 << 16) };
            s.hwnd.store(hwnd as isize, Ordering::Release);
            if let Some(tx) = s.created.lock().ok().and_then(|mut t| t.take()) {
                let _ = tx.send(hwnd as isize);
            }
        }
        // Closing is possible only once the work is done; before, it asks the work to stop.
        TDN_BUTTON_CLICKED if !s.done.load(Ordering::Acquire) => {
            s.cancel.store(true, Ordering::Release);
            return S_FALSE;
        }
        _ => {}
    }
    S_OK
}

/// Runs `work` on a second thread while a progress dialog shows on this one. The dialog's
/// Cancel button asks the work to stop ([`ProgressSink::cancelled`]); it closes when the work
/// returns. Without task dialogs the work simply runs.
pub fn with_progress<R: Send>(
    title: &str,
    instruction: &str,
    content: &str,
    work: impl FnOnce(&ProgressSink) -> R + Send,
) -> R {
    let (tx, rx) = mpsc::sync_channel::<isize>(1);
    let shared = Shared {
        hwnd: AtomicIsize::new(0),
        done: AtomicBool::new(false),
        cancel: AtomicBool::new(false),
        last: AtomicU32::new(u32::MAX),
        created: Mutex::new(Some(tx)),
    };
    let dialog = Dialog {
        title,
        instruction,
        content,
        dismiss: Dismiss::Cancel,
        ..Dialog::default()
    };
    std::thread::scope(|scope| {
        let shared_ref = &shared;
        let worker = scope.spawn(move || {
            // Wait until the dialog exists (or failed to): then progress has somewhere to go.
            let hwnd = rx.recv().unwrap_or(0);
            let sink = ProgressSink {
                shared: Some(shared_ref),
            };
            let result = work(&sink);
            shared_ref.done.store(true, Ordering::Release);
            if hwnd != 0 {
                // SAFETY: closes the dialog through its own Cancel button.
                unsafe {
                    PostMessageW(hwnd as HWND, TDM_CLICK_BUTTON as u32, IDCANCEL as usize, 0)
                };
            }
            result
        });
        if task_dialog_indirect().is_some() {
            run(
                &dialog,
                true,
                Some(progress_callback),
                shared_ref as *const Shared as isize,
            );
        }
        // If the dialog never opened, let the work go on without it.
        drop(shared_ref.created.lock().ok().and_then(|mut t| t.take()));
        worker
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}

/// An error dialog with optional details.
pub fn error(title: &str, instruction: &str, content: &str, details: Option<&str>) {
    show(&Dialog {
        title,
        instruction,
        content,
        details,
        icon: Icon::Error,
        dismiss: Dismiss::Close,
        ..Dialog::default()
    });
}
