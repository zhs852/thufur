//! Thufur on Linux: GTK 4 and libadwaita over the manager.
#[cfg(target_os = "linux")]
mod actions;
#[cfg(target_os = "linux")]
mod agents;
#[cfg(target_os = "linux")]
mod app;
#[cfg(target_os = "linux")]
mod clipboard;
#[cfg(target_os = "linux")]
mod console;
#[cfg(target_os = "linux")]
mod details;
#[cfg(target_os = "linux")]
mod dialogs;
#[cfg(target_os = "linux")]
mod editor;
#[cfg(target_os = "linux")]
mod i18n;
#[cfg(target_os = "linux")]
mod keys;
#[cfg(target_os = "linux")]
mod library;
#[cfg(target_os = "linux")]
mod logs;
#[cfg(target_os = "linux")]
mod model;
#[cfg(target_os = "linux")]
mod mpris;
#[cfg(target_os = "linux")]
mod packages;
#[cfg(target_os = "linux")]
mod preferences;
#[cfg(target_os = "linux")]
mod quit;
#[cfg(target_os = "linux")]
mod screen;
#[cfg(target_os = "linux")]
mod settings;
#[cfg(target_os = "linux")]
mod sharing;
#[cfg(target_os = "linux")]
mod shortcuts;
#[cfg(target_os = "linux")]
mod snapshots;
#[cfg(target_os = "linux")]
mod symbol;
#[cfg(target_os = "linux")]
mod usb;

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    app::run()
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("This app runs on Linux.");
    std::process::ExitCode::FAILURE
}
