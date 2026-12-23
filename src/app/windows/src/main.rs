#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
#[cfg(windows)]
mod agents;
#[cfg(windows)]
mod app;
#[cfg(windows)]
mod cards;
#[cfg(windows)]
mod clipboard;
#[cfg(windows)]
mod console;
#[cfg(windows)]
mod dialog;
#[cfg(windows)]
mod editor;
#[cfg(windows)]
mod i18n;
#[cfg(windows)]
mod icons;
#[cfg(windows)]
mod keys;
#[cfg(windows)]
mod layout;
#[cfg(windows)]
mod library;
#[cfg(windows)]
mod logs;
#[cfg(windows)]
mod media;
#[cfg(windows)]
mod model;
#[cfg(windows)]
mod monitor;
#[cfg(windows)]
mod notifications;
#[cfg(windows)]
mod pick;
#[cfg(windows)]
mod pointer;
#[cfg(windows)]
mod screen;
#[cfg(windows)]
mod sdk;
#[cfg(windows)]
mod settings;
#[cfg(windows)]
mod sharing;
#[cfg(windows)]
mod shell;
#[cfg(windows)]
mod snapshots;
#[cfg(windows)]
mod usb;
#[cfg(windows)]
mod window;

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    app::run()
}

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("This app runs on Windows.");
    std::process::ExitCode::FAILURE
}
