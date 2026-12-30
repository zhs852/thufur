#[cfg(not(windows))]
use std::{fs::File, io, path::Path};

pub mod pasteboard {
    use std::sync::OnceLock;
    use thufur_guest::protocol::MAX_CLIPBOARD;

    pub(crate) const TYPES: [(&str, &str); 4] = [
        ("text/plain;charset=utf-8", "text/plain;charset=utf-8"),
        ("text/html", "text/html"),
        ("text/rtf", "text/rtf"),
        ("image/png", "image/png"),
    ];

    /// Called from each session's own thread.
    pub trait HostClipboard: Send + Sync {
        fn change_count(&self) -> i64;
        fn types(&self) -> Vec<String>;
        /// The clipboard's bytes of `kind`, `None` past `limit` bytes.
        fn read(&self, kind: &str, limit: usize) -> Option<Vec<u8>>;
        /// Puts `kinds` on the clipboard, each supplied by
        /// [`crate::provide`] for `token` once something pastes it, and
        /// returns the change count that leaves.
        fn offer(&self, token: u64, kinds: &[&str]) -> i64;
    }

    static SUPPLIED: OnceLock<Box<dyn HostClipboard>> = OnceLock::new();

    /// Registers the host clipboard; subsequent calls are ignored.
    pub fn supply(pasteboard: Box<dyn HostClipboard>) {
        let _ = SUPPLIED.set(pasteboard);
    }

    pub(crate) fn change_count() -> i64 {
        SUPPLIED
            .get()
            .map_or(0, |pasteboard| pasteboard.change_count())
    }

    pub(crate) fn types() -> Vec<String> {
        SUPPLIED
            .get()
            .map_or_else(Vec::new, |pasteboard| pasteboard.types())
    }

    pub(crate) fn read(kind: &str) -> Option<Vec<u8>> {
        SUPPLIED.get()?.read(kind, MAX_CLIPBOARD)
    }

    pub(crate) fn offer(token: u64, kinds: &[&str]) -> i64 {
        SUPPLIED
            .get()
            .map_or(0, |pasteboard| pasteboard.offer(token, kinds))
    }
}

pub mod now_playing {
    pub use crate::media::{Commands, Players, Update, position_us, rate};
    use std::sync::OnceLock;
    pub use thufur_guest::protocol::message::{MediaCommand, Playback, Player, Repeat, commands};

    /// Called from each session's own thread.
    pub trait NowPlaying: Send + Sync {
        fn update(&self, update: Update, commands: Commands);
    }

    static SUPPLIED: OnceLock<Box<dyn NowPlaying>> = OnceLock::new();

    /// Registers the host media controls; subsequent calls are ignored.
    pub fn supply(now_playing: Box<dyn NowPlaying>) {
        let _ = SUPPLIED.set(now_playing);
    }

    pub(crate) fn update(update: Update, commands: Commands) {
        if let Some(now_playing) = SUPPLIED.get() {
            now_playing.update(update, commands);
        }
    }
}

#[cfg_attr(windows, path = "unintegrated/windows/watch.rs")]
pub(crate) mod watch;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::{attributes, received};

#[cfg(not(windows))]
pub(crate) fn received(_path: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(not(windows))]
pub(crate) fn attributes(path: &Path) -> io::Result<File> {
    File::open(path)
}
