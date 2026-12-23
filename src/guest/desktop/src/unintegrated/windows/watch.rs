//! Changes under the shared items: each report names the directories whose
//! entries changed, which the shared folder's guest then lists again.
use std::{
    collections::HashSet,
    ffi::OsString,
    fs::File,
    os::windows::{
        ffi::OsStringExt,
        fs::OpenOptionsExt,
        io::{AsRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    ptr::null_mut,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};
use thufur_platform::event;
use windows_sys::Win32::{
    Foundation::{ERROR_NOTIFY_ENUM_DIR, GetLastError, WAIT_OBJECT_0, WAIT_TIMEOUT},
    Storage::FileSystem::*,
    System::{
        IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
        Threading::{INFINITE, SetEvent, WaitForMultipleObjects},
    },
};

/// Coalesces bursts, such as a copy of many files, into one report.
const LATENCY: Duration = Duration::from_millis(300);
const CHANGES: u32 = FILE_NOTIFY_CHANGE_FILE_NAME
    | FILE_NOTIFY_CHANGE_DIR_NAME
    | FILE_NOTIFY_CHANGE_SIZE
    | FILE_NOTIFY_CHANGE_LAST_WRITE;
const READY: u32 = WAIT_OBJECT_0 + 1;
/// 64 KiB, the most a network share takes.
type Buffer = [u32; 1 << 14];

pub(crate) struct Watch {
    stop: Arc<OwnedHandle>,
}

impl Watch {
    pub(crate) fn start(
        paths: &[PathBuf],
        report: Box<dyn Fn(Vec<PathBuf>) + Send + Sync>,
    ) -> Option<Self> {
        let stop = Arc::new(event(true).ok()?);
        let report = Arc::new(report);
        for path in paths.iter().filter_map(|path| path.canonicalize().ok()) {
            // A shared file's changes are its folder's.
            let deep = path.is_dir();
            let Some(path) = (if deep { Some(&*path) } else { path.parent() }) else {
                continue;
            };
            let folder = File::options()
                .access_mode(FILE_LIST_DIRECTORY)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED)
                .open(path);
            let (Ok(folder), Ok(ready)) = (folder, event(false)) else {
                continue;
            };
            let folder = Folder {
                path: path.to_path_buf(),
                deep,
                folder,
                stop: Arc::clone(&stop),
                ready,
            };
            let report = Arc::clone(&report);
            let _ = thread::Builder::new()
                .name("sharing".into())
                .spawn(move || folder.run(&**report));
        }
        Some(Self { stop })
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        // SAFETY: The watch keeps its event open.
        unsafe { SetEvent(self.stop.as_raw_handle()) };
    }
}

struct Folder {
    path: PathBuf,
    deep: bool,
    folder: File,
    stop: Arc<OwnedHandle>,
    ready: OwnedHandle,
}

impl Folder {
    /// Reads the next changes into `buffer`: their length, zero for more
    /// than fit, or none to stop. `idle` runs before each wait and says how
    /// long that may last.
    fn read(&self, buffer: &mut Buffer, mut idle: impl FnMut() -> u32) -> Option<usize> {
        let folder = self.folder.as_raw_handle();
        let events = [self.stop.as_raw_handle(), self.ready.as_raw_handle()];
        let mut pending = OVERLAPPED {
            hEvent: events[1],
            ..Default::default()
        };
        let mut length = 0;
        // SAFETY: The buffer and the operation outlive the read, which ends
        // or is cancelled and waited for before this returns.
        unsafe {
            if ReadDirectoryChangesW(
                folder,
                buffer.as_mut_ptr().cast(),
                size_of::<Buffer>() as u32,
                self.deep.into(),
                CHANGES,
                null_mut(),
                &mut pending,
                None,
            ) == 0
            {
                return None;
            }
            let ended = loop {
                match WaitForMultipleObjects(2, events.as_ptr(), 0, idle()) {
                    WAIT_TIMEOUT => {}
                    ended => break ended,
                }
            };
            if ended != READY {
                CancelIoEx(folder, &pending);
            }
            let read = GetOverlappedResult(folder, &pending, &mut length, 1) != 0;
            (ended == READY && (read || GetLastError() == ERROR_NOTIFY_ENUM_DIR))
                .then_some(length as usize)
        }
    }

    fn run(self, report: &dyn Fn(Vec<PathBuf>)) {
        let mut buffer: Box<Buffer> = Box::new([0; _]);
        let mut changed = HashSet::new();
        let mut due: Option<Instant> = None;
        while let Some(length) = self.read(&mut buffer, || {
            let left = due.map(|due| due.saturating_duration_since(Instant::now()));
            if left == Some(Duration::ZERO) {
                report(changed.drain().collect());
                due = None;
            }
            // A wait rounded down would end just short of the time.
            due.and(left)
                .map_or(INFINITE, |left| left.as_millis() as u32 + 1)
        }) {
            if length == 0 {
                changed.insert(self.path.clone());
            }
            changed.extend(folders(&self.path, &buffer[..length.div_ceil(4)]));
            if !changed.is_empty() {
                due.get_or_insert_with(|| Instant::now() + LATENCY);
            }
        }
    }
}

/// The folders under `root` whose entries `changes`, a list of
/// FILE_NOTIFY_INFORMATION, names.
fn folders(root: &Path, changes: &[u32]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut rest = changes;
    while let [next, action, bytes, name @ ..] = rest {
        let length = *bytes as usize / 2;
        let name: Vec<u16> = (name.iter())
            .flat_map(|pair| [*pair as u16, (pair >> 16) as u16])
            .take(length)
            .collect();
        let path = root.join(OsString::from_wide(&name));
        // A folder is modified as its entries change, which are named too.
        if *action != FILE_ACTION_MODIFIED || !path.is_dir() {
            found.extend(path.parent().map(Path::to_path_buf));
        }
        rest = match next {
            0 => &[],
            next => rest.get(*next as usize / 4..).unwrap_or_default(),
        };
    }
    found
}
