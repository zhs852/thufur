//! A copy or an import that can take minutes: how far it is, and the user's
//! word to stop it.
use crate::Updates;
use serde::Serialize;
use std::{
    fs::{self, File},
    io,
    path::Path,
    process::{Child, Command, Output, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};
use thufur_platform::{FileExt, create_sparse, data_range};

pub const CANCELLED: &str = "The operation was cancelled.";

/// The steps the frontend hears of, from none done to all.
const STEPS: u64 = 1000;

#[derive(Clone, Copy, Serialize)]
pub struct Progress {
    pub done: u64,
    pub total: u64,
}

#[derive(Default)]
pub struct Transfer {
    done: AtomicU64,
    total: AtomicU64,
    step: AtomicU64,
    cancelled: AtomicBool,
    /// The import running now, which a cancellation ends.
    import: Mutex<Option<Child>>,
    updates: Option<Arc<Updates>>,
}

impl Transfer {
    /// A transfer whose steps wake the frontend through `updates`.
    pub fn new(updates: Arc<Updates>) -> Self {
        Self {
            updates: Some(updates),
            ..Self::default()
        }
    }

    pub fn progress(&self) -> Progress {
        Progress {
            done: self.done.load(Ordering::Relaxed),
            total: self.total.load(Ordering::Relaxed),
        }
    }

    /// Stops the transfer at its next piece, and its import at once.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
        if let Some(import) = self.import.lock().unwrap().as_mut() {
            let _ = import.kill();
        }
    }

    /// Counts `bytes` more to do.
    pub fn expect(&self, bytes: u64) {
        self.total.fetch_add(bytes, Ordering::Relaxed);
    }

    /// Counts the size of the file at `path` as to do, which a file that
    /// cannot be read leaves to the copy to report.
    pub fn expect_file(&self, path: &Path) -> u64 {
        let size = fs::metadata(path).map_or(0, |metadata| metadata.len());
        self.expect(size);
        size
    }

    fn check(&self) -> Result<(), String> {
        if self.cancelled.load(Ordering::Relaxed) {
            return Err(CANCELLED.into());
        }
        Ok(())
    }

    /// Counts `bytes` done, unless the transfer was cancelled.
    fn advance(&self, bytes: u64) -> Result<(), String> {
        self.check()?;
        self.show(self.done.fetch_add(bytes, Ordering::Relaxed) + bytes);
        Ok(())
    }

    fn show(&self, done: u64) {
        let total = self.total.load(Ordering::Relaxed).max(1);
        let step = (u128::from(done) * u128::from(STEPS) / u128::from(total)) as u64;
        if self.step.swap(step, Ordering::Relaxed) != step
            && let Some(updates) = &self.updates
        {
            updates.notify();
        }
    }

    /// Copies the file `from` to the new file `to` with its permissions,
    /// cloned where the volume can, else piece by piece without its holes,
    /// which a disk's discards leave.
    pub fn copy(&self, from: &Path, to: &Path) -> Result<(), String> {
        self.check()?;
        let text = |error: io::Error| error.to_string();
        let source = File::open(from).map_err(text)?;
        let metadata = source.metadata().map_err(text)?;
        let size = metadata.len();
        if thufur_platform::clone_file(&source, to).is_ok() {
            self.advance(size)?;
        } else {
            let target = create_sparse(to).map_err(text)?;
            self.pieces(&source, &target, size)?;
        }
        let permissions = metadata.permissions();
        if permissions.readonly() {
            // Not every host can flush it once it is read-only.
            thufur_platform::sync_file(to).map_err(text)?;
        }
        fs::set_permissions(to, permissions).map_err(text)
    }

    /// Fills the new file `target` with `source`'s `size` bytes, leaving
    /// its holes out.
    fn pieces(&self, source: &File, target: &File, size: u64) -> Result<(), String> {
        let text = |error: io::Error| error.to_string();
        target.set_len(size).map_err(text)?;
        let mut piece = vec![0; 4 << 20];
        let mut at = 0;
        while at < size {
            let (data, hole) = data_range(source, at, size);
            self.advance(data - at)?;
            at = data;
            while at < hole {
                let piece = &mut piece[..(hole - at).min(4 << 20) as usize];
                source.read_exact_at(piece, at).map_err(text)?;
                target.write_all_at(piece, at).map_err(text)?;
                at += piece.len() as u64;
                self.advance(piece.len() as u64)?;
            }
        }
        Ok(())
    }

    /// Runs `import`, which prints the bytes it has done and their total a
    /// line at a time, as `bytes` of this transfer.
    pub fn import(&self, import: &mut Command, bytes: u64) -> io::Result<Output> {
        let mut child = import
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let lines = child.stdout.take().unwrap();
        *self.import.lock().unwrap() = Some(child);
        // A cancellation that came before the import was there to end.
        if self.check().is_err() {
            self.cancel();
        }
        let before = self.done.load(Ordering::Relaxed);
        for line in io::BufRead::lines(io::BufReader::new(lines)).map_while(Result::ok) {
            let mut numbers = line.split(' ').map(str::parse::<u64>);
            if let (Some(Ok(done)), Some(Ok(total))) = (numbers.next(), numbers.next()) {
                let share =
                    (u128::from(bytes) * u128::from(done) / u128::from(total.max(1))) as u64;
                self.done.store(before + share, Ordering::Relaxed);
                self.show(before + share);
            }
        }
        let child = self.import.lock().unwrap().take().unwrap();
        let output = child.wait_with_output()?;
        if output.status.success() {
            self.done.store(before + bytes, Ordering::Relaxed);
            self.show(before + bytes);
        }
        Ok(output)
    }

    /// `error`, or that the transfer was cancelled, which is why it failed.
    pub fn failure(&self, error: String) -> String {
        match self.check() {
            Ok(()) => error,
            Err(cancelled) => cancelled,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file copied piece by piece keeps its bytes on both sides of a hole
    /// and counts all of it done; cancelled, a transfer copies nothing.
    #[test]
    fn pieces_copy_around_a_hole_until_cancelled() {
        let folder = std::env::temp_dir().join(format!("thufur-transfer-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        let (from, to) = (folder.join("from"), folder.join("to"));
        let size = 9 << 20;
        let source = create_sparse(&from).unwrap();
        source.set_len(size).unwrap();
        source.write_all_at(b"head", 0).unwrap();
        source.write_all_at(b"tail", size - 4).unwrap();
        let source = File::open(&from).unwrap();
        let transfer = Transfer::default();
        transfer.expect(size);
        let target = create_sparse(&to).unwrap();
        transfer.pieces(&source, &target, size).unwrap();
        assert!(fs::read(&from).unwrap() == fs::read(&to).unwrap());
        assert_eq!(transfer.progress().done, size);
        transfer.cancel();
        assert_eq!(
            transfer.pieces(&source, &target, size).unwrap_err(),
            CANCELLED
        );
        fs::remove_dir_all(&folder).unwrap();
    }
}
