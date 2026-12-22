//! `thufur-mcp`: the helper an MCP client launches to reach the app's
//! machines. It is sandboxed on its own rather than inheriting the app's
//! sandbox, so any process can launch it. Clients launch their servers for
//! every session, so it answers the handshake and the tool list itself and
//! reaches the app only at the first tool call; from then on it relays
//! standard input and output to the app's agent socket, so the client talks
//! to the app's own server. The app's Allow External Agents setting
//! decides what that call does when the app is not serving agents: with
//! Always it opens the app in the background, and otherwise it answers
//! with the reason.
mod helper;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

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
    windows::main()
}
