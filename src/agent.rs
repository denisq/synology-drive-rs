//! `sdrive-agent <label>` (Windows): keeps one background sync running, like launchd and systemd
//! do elsewhere. Started at login from the user's `Run` registry key and by `sdrive service
//! install`. No window. Runs `sdrive sync … --watch` with its output in the task's log file and
//! starts it again 30 s after it ends. Ends when the task is paused or removed.
#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(not(windows))]
fn main() {
    eprintln!("sdrive-agent is only used on Windows");
    std::process::exit(1);
}

#[cfg(windows)]
fn main() {
    let Some(label) = std::env::args().nth(1) else {
        std::process::exit(2);
    };
    if synology_drive_rs::service::windows::run_agent(&label).is_err() {
        std::process::exit(1);
    }
}
