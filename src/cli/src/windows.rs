use std::{io, os::windows::io::AsRawHandle, path::Path, sync::Mutex};
use windows_sys::Win32::System::Console::*;

/// Whether the `thufur-mcp` alias started this process: all aliases of a
/// packaged application start one executable.
pub fn started_as_helper() -> bool {
    let name = std::env::args_os().next().unwrap_or_default();
    Path::new(&name)
        .file_stem()
        .is_some_and(|name| name.eq_ignore_ascii_case("thufur-mcp"))
}

pub fn watch() {
    unsafe extern "system" fn interrupt(event: u32) -> i32 {
        i32::from(matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT) && crate::run::quit())
    }
    // SAFETY: The handler remains installed for the process lifetime.
    unsafe { SetConsoleCtrlHandler(Some(interrupt), 1) };
}

static TERMINAL: Mutex<Option<u32>> = Mutex::new(None);

pub fn character_mode() {
    let mut saved = TERMINAL.lock().unwrap();
    let input = io::stdin().as_raw_handle();
    let mut mode = 0;
    // SAFETY: Both calls use the same console handle and a live mode.
    unsafe {
        if GetConsoleMode(input, &mut mode) != 0
            && SetConsoleMode(input, mode & !(ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT)) != 0
        {
            *saved = Some(mode);
        }
    }
}

pub fn restore() {
    if let Some(mode) = TERMINAL.lock().unwrap().take() {
        // SAFETY: This mode came from the input console.
        unsafe { SetConsoleMode(io::stdin().as_raw_handle(), mode) };
    }
}
