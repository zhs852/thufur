use std::{
    fs,
    io::{self, Write},
    path::PathBuf,
};

pub fn long_version() -> String {
    let version = env!("CARGO_PKG_VERSION");
    format!(
        "{version}\n\
         saved-state: {}\n\
         worker-protocol: {}\n\
         guest-protocol: {}\n\
         guest-tools: {}",
        thufur_vmm::machine::saved::FORMAT,
        thufur_vmm_protocol::VERSION,
        thufur_guest::protocol::MAJOR,
        thufur_guest::protocol::AGENT_VERSION,
    )
}

pub fn licenses() -> Result<(), String> {
    let executable = std::env::current_exe().map_err(|e| e.to_string())?;
    let bin = executable
        .parent()
        .ok_or("the executable has no directory")?;
    let candidates: [PathBuf; 4] = [
        bin.join("../Resources/Licenses.txt"),
        bin.join("../share/thufur/Licenses.txt"),
        bin.join("../../.build/licenses/Licenses.txt"),
        bin.join("../../.build/licenses/linux/Licenses.txt"),
    ];
    let path = candidates
        .iter()
        .find(|path| path.exists())
        .ok_or("cannot find Licenses.txt, which Thufur is installed with; run script/generate-licenses in a build tree")?;
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    // A pager or `head` that has read enough closes the pipe early.
    match io::stdout().lock().write_all(text.as_bytes()) {
        Err(e) if e.kind() != io::ErrorKind::BrokenPipe => Err(e.to_string()),
        _ => Ok(()),
    }
}
