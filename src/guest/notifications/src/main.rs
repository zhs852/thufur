#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
mod listener;

fn main() {
    #[cfg(windows)]
    if listener::run().is_err() {
        std::process::exit(1);
    }
}
