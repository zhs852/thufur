use crate::{Agent, Desktop};
use std::{
    collections::{HashMap, VecDeque},
    io::{self, Write},
    sync::{Arc, Condvar, Mutex, MutexGuard, mpsc},
    thread,
    time::{Duration, Instant},
};
use thufur_guest_protocol::{
    StreamId,
    message::{Exit, FolderAnswer, Item, MAX_OUTPUT, Outcome, Run},
    transfer::Sink,
};

pub trait Carrier: Send + Sync + 'static {
    fn read(&self, buffer: &mut [u8]) -> io::Result<usize>;
    fn write(&self, bytes: &[u8]) -> io::Result<()>;
    fn close(&self);
    fn closed(&self) -> bool;
}

pub struct Shared<D> {
    agent: Mutex<Agent<D>>,
    changed: Condvar,
}

impl<D: Desktop + Send + 'static> Shared<D> {
    pub fn new(agent: Agent<D>) -> Arc<Self> {
        Arc::new(Self {
            agent: Mutex::new(agent),
            changed: Condvar::new(),
        })
    }

    pub fn with<R>(&self, work: impl FnOnce(&mut Agent<D>) -> R) -> R {
        let result = work(&mut self.lock());
        self.changed.notify_all();
        result
    }

    fn lock(&self) -> MutexGuard<'_, Agent<D>> {
        self.agent
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn epoch(self: &Arc<Self>, carrier: Arc<impl Carrier>) {
        self.with(|agent| agent.restart());
        let writer = {
            let (shared, carrier) = (Arc::clone(self), Arc::clone(&carrier));
            thread::spawn(move || shared.write(&*carrier))
        };
        let mut buffer = vec![0; 64 * 1024];
        let mut faulted = false;
        while let Ok(read) = carrier.read(&mut buffer) {
            if read == 0 || faulted {
                continue;
            }
            // A fault leaves its report for the writer, and the host replugs.
            faulted = self.with(|agent| agent.receive(&buffer[..read])).is_err();
        }
        carrier.close();
        // Under the lock the writer checks the carrier with, so it either
        // sees the close or already waits for this.
        drop(self.lock());
        self.changed.notify_all();
        let _ = writer.join();
    }

    fn write(&self, carrier: &impl Carrier) {
        loop {
            let output = {
                let mut agent = self.lock();
                loop {
                    if carrier.closed() {
                        return;
                    }
                    let output = agent.take_output();
                    if !output.is_empty() {
                        break output;
                    }
                    agent = self
                        .changed
                        .wait(agent)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                }
            };
            if carrier.write(&output).is_err() {
                return;
            }
        }
    }
}

const RUN_LINGER: Duration = Duration::from_millis(200);

pub fn run<D: Desktop + Send + 'static>(shared: Arc<Shared<D>>, id: u32, run: Run) {
    let spawned = thread::Builder::new().name("run".into()).spawn(move || {
        let (exit, output, errors) = execute(id, &run);
        shared.with(|agent| agent.ran(id, exit, output, errors));
    });
    drop(spawned);
}

/// Drains pipes past [`MAX_OUTPUT`] so the child never blocks on a full pipe,
/// and caps post-exit draining to [`RUN_LINGER`] so detached grandchildren
/// holding stdio open do not hang the run.
fn execute(id: u32, run: &Run) -> (Exit, Vec<u8>, Vec<u8>) {
    use std::process::{Command, Stdio};
    {
        let mut command = Command::new(&run.program);
        command
            .args(&run.arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(directory) = run.directory.as_ref().or(home().as_ref()) {
            command.current_dir(directory);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        // A group of its own, so that ending it ends what it started.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        match command.spawn() {
            Ok(mut child) => {
                let output = child.stdout.take().map(Drained::start);
                let errors = child.stderr.take().map(Drained::start);
                let stopper = Stopper::of(&child).map(Arc::new);
                if let Some(stopper) = &stopper {
                    lock(&RUNNING).push((id, Arc::clone(stopper)));
                    // The program leaves the list before it is reaped, so a
                    // kill never reaches an id that is another's by then.
                    stopper.ended();
                    lock(&RUNNING).retain(|(running, _)| *running != id);
                }
                let status = child.wait();
                let deadline = Instant::now() + RUN_LINGER;
                let output = output.map(|pipe| pipe.take(deadline)).unwrap_or_default();
                let errors = errors.map(|pipe| pipe.take(deadline)).unwrap_or_default();
                (ended(status), output, errors)
            }
            Err(error) => (Exit::Failed(error.to_string()), Vec::new(), Vec::new()),
        }
    }
}

type Running = Mutex<Vec<(u32, Arc<Stopper>)>>;
static RUNNING: Running = Mutex::new(Vec::new());

/// Separate handle/PID so `kill` and `ended` work without holding `Child`.
#[cfg(target_os = "linux")]
struct Stopper(rustix::process::Pid);
#[cfg(windows)]
struct Stopper(std::os::windows::io::OwnedHandle);
/// Elsewhere, as for the host's tests, a run cannot be ended.
#[cfg(not(any(target_os = "linux", windows)))]
struct Stopper;

impl Stopper {
    #[cfg(target_os = "linux")]
    fn of(child: &std::process::Child) -> Option<Self> {
        Some(Self(rustix::process::Pid::from_child(child)))
    }

    #[cfg(windows)]
    fn of(child: &std::process::Child) -> Option<Self> {
        use std::os::windows::io::AsHandle;
        child.as_handle().try_clone_to_owned().ok().map(Self)
    }

    #[cfg(not(any(target_os = "linux", windows)))]
    fn of(_: &std::process::Child) -> Option<Self> {
        None
    }

    /// Waits until the program ended, leaving it to be reaped.
    #[cfg(target_os = "linux")]
    fn ended(&self) {
        use rustix::process::{WaitId, WaitIdOptions, waitid};
        let options = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT;
        while matches!(
            waitid(WaitId::Pid(self.0), options),
            Err(rustix::io::Errno::INTR)
        ) {}
    }

    #[cfg(windows)]
    fn ended(&self) {
        crate::windows::ended(&self.0);
    }

    #[cfg(not(any(target_os = "linux", windows)))]
    fn ended(&self) {}

    #[cfg(target_os = "linux")]
    fn stop(&self) {
        use rustix::process::{Signal, kill_process, kill_process_group};
        if kill_process_group(self.0, Signal::KILL).is_err() {
            let _ = kill_process(self.0, Signal::KILL);
        }
    }

    #[cfg(windows)]
    fn stop(&self) {
        crate::windows::terminate(&self.0);
    }

    #[cfg(not(any(target_os = "linux", windows)))]
    fn stop(&self) {}
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub fn kill(id: u32) {
    let running = lock(&RUNNING);
    if let Some((_, stopper)) = running.iter().find(|(running, _)| *running == id) {
        stopper.stop();
    }
}

pub mod files {
    use super::home;
    use std::{
        fs::{self, File},
        io::Read,
        path::{Path, PathBuf},
    };
    use thufur_guest_protocol::transfer::Sink;

    fn resolve(path: &str) -> Result<PathBuf, String> {
        let path = Path::new(path);
        match path.is_absolute() {
            true => Ok(path.to_path_buf()),
            false => Ok(Path::new(&home().ok_or("the user has no home")?).join(path)),
        }
    }

    fn partial(target: &Path) -> Result<PathBuf, String> {
        let name = target
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or("not a file's path")?;
        Ok(target.with_file_name(format!(".{name}.thufur-partial")))
    }

    pub fn create(path: &str) -> Result<Sink, String> {
        let target = resolve(path)?;
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        let partial = partial(&target)?;
        let file = File::create(&partial).map_err(|e| format!("{}: {e}", target.display()))?;
        Ok(Box::new(file))
    }

    pub fn finish(path: &str, complete: bool) -> Result<u64, String> {
        let target = resolve(path)?;
        let partial = partial(&target)?;
        if !complete {
            let _ = fs::remove_file(&partial);
            return Ok(0);
        }
        fs::rename(&partial, &target).map_err(|e| {
            let _ = fs::remove_file(&partial);
            format!("{}: {e}", target.display())
        })?;
        let size = fs::metadata(&target).map_err(|e| e.to_string())?.len();
        Ok(size)
    }

    pub fn open(path: &str) -> Result<(Box<dyn Read + Send>, u64), String> {
        let target = resolve(path)?;
        let file = File::open(&target).map_err(|e| format!("{}: {e}", target.display()))?;
        let metadata = file.metadata().map_err(|e| e.to_string())?;
        match metadata.is_file() {
            true => Ok((Box::new(file), metadata.len())),
            false => Err(format!("{} is not a file", target.display())),
        }
    }
}

fn home() -> Option<String> {
    std::env::var(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).ok()
}

struct Drained {
    kept: Arc<Mutex<Vec<u8>>>,
    /// Disconnects when the reader ends.
    ended: mpsc::Receiver<()>,
}

impl Drained {
    fn start(mut pipe: impl io::Read + Send + 'static) -> Self {
        let kept = Arc::new(Mutex::new(Vec::new()));
        let filled = Arc::clone(&kept);
        let (done, ended) = mpsc::channel::<()>();
        let _ = thread::Builder::new()
            .name("run output".into())
            .spawn(move || {
                let _done = done;
                let mut buffer = [0; 64 * 1024];
                while let Ok(read) = pipe.read(&mut buffer) {
                    if read == 0 {
                        break;
                    }
                    let mut kept = lock(&filled);
                    let room = MAX_OUTPUT.saturating_sub(kept.len());
                    kept.extend_from_slice(&buffer[..read.min(room)]);
                }
            });
        Self { kept, ended }
    }

    fn take(self, deadline: Instant) -> Vec<u8> {
        let _ = self
            .ended
            .recv_timeout(deadline.saturating_duration_since(Instant::now()));
        std::mem::take(&mut *lock(&self.kept))
    }
}

fn ended(status: io::Result<std::process::ExitStatus>) -> Exit {
    match status {
        Ok(status) => match status.code() {
            Some(code) => Exit::Code(code),
            #[cfg(unix)]
            None => {
                use std::os::unix::process::ExitStatusExt;
                Exit::Signal(status.signal().unwrap_or(0))
            }
            #[cfg(not(unix))]
            None => Exit::Failed("the program ended without a code".into()),
        },
        Err(error) => Exit::Failed(error.to_string()),
    }
}

const WAIT: Duration = Duration::from_millis(100);

#[derive(Default)]
struct Waiting {
    fetches: HashMap<StreamId, Outcome>,
    pipes: HashMap<StreamId, Arc<Pipe>>,
    answers: HashMap<u32, FolderAnswer>,
}

#[derive(Default)]
pub struct Waits {
    state: Mutex<Waiting>,
    changed: Condvar,
}

impl Waits {
    fn lock(&self) -> MutexGuard<'_, Waiting> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn fetch<D: Desktop + Send + 'static>(
        &self,
        shared: &Shared<D>,
        offer: u32,
        item: Item,
        sink: Sink,
        go_on: impl FnMut() -> bool,
    ) -> Option<Outcome> {
        self.wait(shared, |agent| agent.fetch(offer, item, sink), go_on)
    }

    pub fn wait<D: Desktop + Send + 'static>(
        &self,
        shared: &Shared<D>,
        start: impl FnOnce(&mut Agent<D>) -> Option<StreamId>,
        mut go_on: impl FnMut() -> bool,
    ) -> Option<Outcome> {
        // The carrier's reader reports outcomes holding the agent, so the
        // state is taken only after it; an outcome may already be there.
        let stream = shared.with(start)?;
        let mut state = self.lock();
        let outcome = loop {
            if let Some(outcome) = state.fetches.remove(&stream) {
                break Some(outcome);
            }
            if !go_on() {
                break None;
            }
            state = self
                .changed
                .wait_timeout(state, WAIT)
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .0;
        };
        drop(state);
        if outcome.is_none() {
            shared.with(|agent| agent.cancel(stream));
        }
        outcome
    }

    pub fn fetch_into_pipe<D: Desktop + Send + 'static>(
        &self,
        shared: &Shared<D>,
        offer: u32,
        item: Item,
        pipe: &Arc<Pipe>,
    ) -> Option<StreamId> {
        let sink = Box::new(PipeWriter(Arc::clone(pipe)));
        self.pipe(shared, |agent| agent.fetch(offer, item, sink), pipe)
    }

    pub fn pipe<D: Desktop + Send + 'static>(
        &self,
        shared: &Shared<D>,
        start: impl FnOnce(&mut Agent<D>) -> Option<StreamId>,
        pipe: &Arc<Pipe>,
    ) -> Option<StreamId> {
        let stream = shared.with(start)?;
        let mut state = self.lock();
        match state.fetches.remove(&stream) {
            Some(outcome) => pipe.finish(outcome),
            None => drop(state.pipes.insert(stream, Arc::clone(pipe))),
        }
        Some(stream)
    }

    pub fn answer(&self, id: u32, limit: Duration) -> Option<FolderAnswer> {
        let deadline = Instant::now() + limit;
        let mut state = self.lock();
        loop {
            if let Some(answer) = state.answers.remove(&id) {
                return Some(answer);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            state = self
                .changed
                .wait_timeout(state, left.min(WAIT))
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .0;
        }
    }

    pub fn answered(&self, id: u32, answer: FolderAnswer) {
        self.lock().answers.insert(id, answer);
        self.changed.notify_all();
    }

    pub fn fetched(&self, stream: StreamId, outcome: Outcome) {
        let mut state = self.lock();
        match state.pipes.remove(&stream) {
            Some(pipe) => pipe.finish(outcome),
            None => drop(state.fetches.insert(stream, outcome)),
        }
        self.changed.notify_all();
    }
}

const AHEAD: usize = 8 << 20;
const STALL: Duration = Duration::from_secs(60);
const TICK: Duration = Duration::from_millis(100);

#[derive(Default)]
pub struct Pipe {
    state: Mutex<PipeState>,
    changed: Condvar,
}

#[derive(Default)]
struct PipeState {
    bytes: VecDeque<u8>,
    outcome: Option<Outcome>,
    closed: bool,
}

impl Pipe {
    fn lock(&self) -> MutexGuard<'_, PipeState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn finished(&self) -> bool {
        self.lock().outcome.is_some()
    }

    pub fn finish(&self, outcome: Outcome) {
        self.lock().outcome = Some(outcome);
        self.changed.notify_all();
    }

    pub fn close(&self) {
        self.lock().closed = true;
        self.changed.notify_all();
    }

    pub fn read(&self, buffer: &mut [u8]) -> io::Result<usize> {
        let mut read = 0;
        let mut waited = Instant::now();
        let mut state = self.lock();
        while read < buffer.len() {
            if !state.bytes.is_empty() {
                let length = state.bytes.len().min(buffer.len() - read);
                for (slot, byte) in buffer[read..read + length]
                    .iter_mut()
                    .zip(state.bytes.drain(..length))
                {
                    *slot = byte;
                }
                read += length;
                waited = Instant::now();
                self.changed.notify_all();
                continue;
            }
            match state.outcome {
                Some(Outcome::Complete) => break,
                Some(_) => return Err(io::ErrorKind::Interrupted.into()),
                None if waited.elapsed() > STALL => return Err(io::ErrorKind::TimedOut.into()),
                None => {}
            }
            state = self
                .changed
                .wait_timeout(state, TICK)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
        Ok(read)
    }
}

pub struct PipeWriter(pub Arc<Pipe>);

impl Write for PipeWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut state = self.0.lock();
        while state.bytes.len() >= AHEAD && !state.closed {
            state = self
                .0
                .changed
                .wait_timeout(state, TICK)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
        if state.closed {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        state.bytes.extend(bytes);
        self.0.changed.notify_all();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::{Exit, Run, StreamId, execute};
    use std::time::{Duration, Instant};

    #[test]
    fn a_run_ends_with_its_program_not_with_what_it_started() {
        let run = Run {
            program: "/bin/sh".into(),
            arguments: vec!["-c".into(), "sleep 5 & echo started".into()],
            directory: None,
            output: StreamId(0),
            errors: StreamId(0),
        };
        let start = Instant::now();
        let (exit, output, errors) = execute(1, &run);
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "the run waited for its child"
        );
        assert_eq!(exit, Exit::Code(0));
        assert_eq!(output, b"started\n");
        assert!(errors.is_empty());
    }
}
