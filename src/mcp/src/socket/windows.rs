use std::{
    env, fs, io,
    path::{Path, PathBuf},
};
use thufur_platform::{LocalListener, LocalStream};

pub fn agents() -> Option<PathBuf> {
    env::var_os("THUFUR_AGENTS")
        .map(PathBuf::from)
        .or_else(|| Some(PathBuf::from(env::var_os("LOCALAPPDATA")?).join("Thufur/agents.sock")))
}

pub fn bind(path: &Path) -> io::Result<LocalListener> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    thufur_platform::listen(path)
}

pub fn connect(path: &Path) -> io::Result<LocalStream> {
    LocalStream::connect(path)
}
