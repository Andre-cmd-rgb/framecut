//! The panic hook is process-wide, so it gets its own test binary.

use std::fs;
use std::time::Duration;

use fc_diag::{DiagConfig, Diagnostics, SessionInfo};

#[test]
fn a_panic_is_recorded_with_a_backtrace_and_logged() {
    let dir = std::env::temp_dir().join(format!("fc-diag-hook-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let diag = Diagnostics::start(
        DiagConfig::new(&dir),
        SessionInfo::new("Framecut", "0.1.0", "TestOS"),
    )
    .unwrap();
    diag.install_logger().unwrap();
    diag.install_panic_hook();
    log::info!("before the panic");

    let worker = std::thread::Builder::new()
        .name("decode".into())
        .spawn(|| panic!("frame index {} out of range", 7))
        .unwrap();
    assert!(worker.join().is_err());

    let panic_file = dir
        .join("sessions")
        .join(format!("{}.panic", diag.session_id()));
    let text = fs::read_to_string(&panic_file).unwrap();
    assert!(text.contains("panic in thread 'decode'"), "{text}");
    assert!(text.contains("frame index 7 out of range"), "{text}");
    assert!(text.contains("tests"), "location missing: {text}");
    assert!(text.contains("backtrace:"), "{text}");

    assert!(diag.flush(Duration::from_secs(5)));
    let log = fs::read_to_string(diag.log_path()).unwrap();
    assert!(log.contains("] panic_hook: before the panic"), "{log}");
    assert!(log.contains("ERROR [decode] panic:"), "{log}");

    diag.end_session();
    assert!(!panic_file.exists());
    let _ = fs::remove_dir_all(&dir);
}
