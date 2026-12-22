//! Windows: the helper reads the app's settings beside its agent socket,
//! and starts the app installed beside it.
use crate::helper;
use std::{
    os::windows::process::CommandExt,
    process::{Command, ExitCode, Stdio},
};
use thufur_mcp::access::Access;

pub fn main() -> ExitCode {
    helper::main(|| Access::stored(thufur_mcp::package::settings()), open_app)
}

/// Starts the app in the background, detached from the client's console, so
/// that the client's end or its Ctrl+C leaves it running.
fn open_app() -> Result<(), String> {
    const DETACHED_PROCESS: u32 = 0x8;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x200;
    let executable = std::env::current_exe().map_err(|e| e.to_string())?;
    let app = executable.with_file_name("thufur-app.exe");
    Command::new(&app)
        .env("THUFUR_BACKGROUND", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
        .spawn()
        .map(drop)
        .map_err(|error| format!("{}: {error}", app.display()))
}
