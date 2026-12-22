//! Changes under the shared items, through inotify, which watches one
//! directory at a time: each report names the directories whose entries
//! changed, which the shared folder's guest then lists again.
use rustix::{
    event::{EventfdFlags, PollFd, PollFlags, Timespec, eventfd, poll},
    fs::inotify::{self, CreateFlags, ReadFlags, Reader, WatchFlags},
    io::{Errno, write},
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    ffi::OsStr,
    fs,
    mem::MaybeUninit,
    os::{
        fd::{AsFd, OwnedFd},
        unix::ffi::OsStrExt,
    },
    path::PathBuf,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

/// Coalesces bursts, such as a copy of many files, into one report.
const LATENCY: Duration = Duration::from_millis(300);
/// The user's other programs share the kernel's limit on watches. The
/// directories nearest the shared items come first.
const LIMIT: usize = 1 << 15;
const CHANGES: WatchFlags = WatchFlags::CREATE
    .union(WatchFlags::DELETE)
    .union(WatchFlags::MOVED_FROM)
    .union(WatchFlags::MOVED_TO)
    .union(WatchFlags::CLOSE_WRITE)
    .union(WatchFlags::ONLYDIR);

pub(crate) struct Watch {
    stop: Arc<OwnedFd>,
}

impl Watch {
    pub(crate) fn start(
        paths: &[PathBuf],
        report: Box<dyn Fn(Vec<PathBuf>) + Send + Sync>,
    ) -> Option<Self> {
        let stop = Arc::new(eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK).ok()?);
        let folders = Folders {
            inotify: inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK).ok()?,
            stop: Arc::clone(&stop),
            watched: HashMap::new(),
        };
        // A shared file's changes are its folder's.
        let roots = (paths.iter().filter_map(|path| path.canonicalize().ok()))
            .filter_map(|path| match path.is_dir() {
                true => Some((path, true)),
                false => Some((path.parent()?.to_path_buf(), false)),
            })
            .collect();
        thread::Builder::new()
            .name("sharing".into())
            .spawn(move || folders.run(roots, &*report))
            .ok()?;
        Some(Self { stop })
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let _ = write(&self.stop, &1u64.to_ne_bytes());
    }
}

struct Folders {
    inotify: OwnedFd,
    stop: Arc<OwnedFd>,
    watched: HashMap<i32, PathBuf>,
}

impl Folders {
    /// Waits for a change, for `limit` at most; `None` to stop.
    fn wait(&self, limit: Option<Duration>) -> Option<bool> {
        let limit = limit.and_then(|limit| Timespec::try_from(limit).ok());
        let mut ready = [self.stop.as_fd(), self.inotify.as_fd()]
            .map(|fd| PollFd::from_borrowed_fd(fd, PollFlags::IN));
        match poll(&mut ready, limit.as_ref()) {
            Ok(_) | Err(Errno::INTR) => {}
            Err(_) => return None,
        }
        (ready[0].revents().is_empty()).then(|| !ready[1].revents().is_empty())
    }

    /// Watches `folders` and, where asked, what is under them; `watched`
    /// hears of each.
    fn add(&mut self, folders: Vec<(PathBuf, bool)>, mut watched: impl FnMut(&PathBuf)) {
        let mut folders = VecDeque::from(folders);
        while let Some((path, deep)) = folders.pop_front()
            && self.watched.len() < LIMIT
            && self.wait(Some(Duration::ZERO)).is_some()
        {
            let Ok(watch) = inotify::add_watch(&self.inotify, &path, CHANGES) else {
                continue;
            };
            if deep && let Ok(entries) = fs::read_dir(&path) {
                let inside = entries.flatten().filter(|entry| {
                    // Links do not lead out of the share.
                    entry.file_type().is_ok_and(|kind| kind.is_dir())
                });
                folders.extend(inside.map(|entry| (entry.path(), true)));
            }
            watched(&path);
            self.watched.insert(watch, path);
        }
    }

    fn run(mut self, roots: Vec<(PathBuf, bool)>, report: &dyn Fn(Vec<PathBuf>)) {
        self.add(roots.clone(), |_| {});
        let mut changed = HashSet::new();
        let mut due = None;
        loop {
            let left = due.map(|due: Instant| due.saturating_duration_since(Instant::now()));
            match self.wait(left) {
                Some(true) => self.read(&roots, &mut changed),
                Some(false) => {}
                None => return,
            }
            if changed.is_empty() {
                continue;
            }
            if *due.get_or_insert_with(|| Instant::now() + LATENCY) <= Instant::now() {
                report(changed.drain().collect());
                due = None;
            }
        }
    }

    fn read(&mut self, roots: &[(PathBuf, bool)], changed: &mut HashSet<PathBuf>) {
        let mut buffer = [MaybeUninit::uninit(); 4096];
        let mut made = Vec::new();
        let mut events = Reader::new(&self.inotify, &mut buffer);
        while let Ok(event) = events.next() {
            let flags = event.events();
            if flags.contains(ReadFlags::QUEUE_OVERFLOW) {
                changed.extend(roots.iter().map(|(root, _)| root.clone()));
                made.extend(roots.iter().cloned());
            } else if flags.contains(ReadFlags::IGNORED) {
                self.watched.remove(&event.wd());
            } else if let Some(folder) = self.watched.get(&event.wd()) {
                changed.insert(folder.clone());
                let arrived = flags.intersects(ReadFlags::CREATE | ReadFlags::MOVED_TO);
                if let Some(name) = event.file_name()
                    && flags.contains(ReadFlags::ISDIR)
                    && arrived
                {
                    made.push((folder.join(OsStr::from_bytes(name.to_bytes())), true));
                }
            }
        }
        // What a folder that arrived holds may have changed before its watch,
        // or under the name it had: one that moved keeps its watch.
        self.add(made, |path| {
            changed.insert(path.clone());
        });
    }
}
