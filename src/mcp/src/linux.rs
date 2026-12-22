//! Linux: the helper reads the app's settings where the XDG base
//! directories put them, and starts the app installed beside it.
use crate::helper;
use std::{
    os::unix::process::CommandExt,
    process::{Command, ExitCode, Stdio},
};
use thufur_mcp::access::Access;

pub fn main() -> ExitCode {
    helper::main(
        || Access::stored(thufur_mcp::freedesktop::settings()),
        open_app,
    )
}

/// Starts the app without a window, in a process group of its own, so the
/// client's end or its terminal's signals leave it running.
fn open_app() -> Result<(), String> {
    let executable = std::env::current_exe().map_err(|e| e.to_string())?;
    let app = executable.with_file_name("thufur-app");
    Command::new(&app)
        .env("THUFUR_BACKGROUND", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map(drop)
        .map_err(|error| format!("{}: {error}", app.display()))
}
