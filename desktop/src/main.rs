//! Runs the Rust application directly on the machine's native backend.

#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

#[cfg(target_os = "linux")]
use nsh_platform_linux as platform;
#[cfg(target_os = "macos")]
use nsh_platform_macos as platform;
#[cfg(target_os = "windows")]
use nsh_platform_windows as platform;

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
fn main() -> std::process::ExitCode {
    env_logger::init();
    if std::env::args().any(|a| a == "--uninstall") {
        tide_desktop::uninstall();
        return std::process::ExitCode::SUCCESS;
    }
    // One instance per user: two would sync the same folder at once.
    // (A preview syncs nothing.)
    let _instance = match single_instance() {
        Some(lock) => Some(lock),
        None if tide_desktop::is_preview() => None,
        None => {
            // The running one may have only its tray icon: have it show.
            tide_desktop::ask_to_show();
            return std::process::ExitCode::SUCCESS;
        }
    };
    let code = platform::run_app(
        platform::AppSource::Rust(platform::Root::of::<tide_desktop::App>().tokens(tide_desktop::tokens())),
        platform::AppOptions {
            title: "Tide".to_owned(),
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            app_id: "com.stonejing.tide".to_owned(),
            size: (980, 680),
            // "Start at login" does nothing without it.
            #[cfg(target_os = "windows")]
            login_item: true,
            ..Default::default()
        },
    );
    tide_desktop::shutdown();
    code
}

/// Holds `%LOCALAPPDATA%\tide\instance.lock` open with no sharing for the
/// process's life; `None` when another instance holds it.
fn single_instance() -> Option<std::fs::File> {
    let dir = std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("tide");
    let _ = std::fs::create_dir_all(&dir);
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).truncate(false).write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.share_mode(0);
    }
    opts.open(dir.join("instance.lock")).ok()
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
compile_error!(
    "Run this binary on macOS, Windows or Linux; use the TSX entry with nsh run for iOS and Android."
);
