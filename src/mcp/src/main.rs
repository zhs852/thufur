//! Sandboxed independently of the app so any MCP client can launch it. Answers
//! the handshake and tool list locally and only connects to (or launches) the
//! app on the first tool call.
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "macos")]
fn main() -> std::process::ExitCode {
    macos::main()
}

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    linux::main()
}

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    thufur_mcp::windows::main()
}
