#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    thufur_agent::windows::main()
}

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    thufur_agent::linux::main()
}

#[cfg(not(any(windows, target_os = "linux")))]
fn main() -> std::process::ExitCode {
    eprintln!("thufur-agent runs in a Windows or Linux guest");
    std::process::ExitCode::FAILURE
}
