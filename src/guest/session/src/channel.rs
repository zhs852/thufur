//! A session's channel on the socket the VMM's carrier connects to. Each
//! connection is an epoch: the session restarts as it arrives and as it
//! ends, and a fault closes it, which takes the carrier off its port until
//! it connects again, so the agent starts a new epoch too. A panic while
//! serving a connection is a fault of its own. The listeners, their sockets
//! and the connection end as the last [`Channel`] goes.
use crate::{
    Clipboard, ClipboardRead, Desktop, Fault, Policy, Session,
    protocol::message::{Answer, Query},
};
use std::{
    any::Any,
    io::{self, Read, Write},
    panic::{self, AssertUnwindSafe},
    path::Path,
    sync::{
        Arc, Condvar, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use thufur_platform::{Closing, LocalStream, SocketFile};
use thufur_vmm_protocol::{FileError, FileRelay, Relay};

struct Shared<D> {
    session: Mutex<Session<D>>,
    changed: Condvar,
    /// The current connection, gone between epochs.
    stream: Mutex<Option<LocalStream>>,
    vmport: Mutex<Option<LocalStream>>,
    files: Mutex<Option<LocalStream>>,
    /// Set as the channel closes, under each connection's lock, which a
    /// connection checks before it is served, so that none starts after.
    closed: AtomicBool,
    closing: Closing,
    sockets: Mutex<Vec<SocketFile>>,
}

impl<D> Shared<D> {
    fn lock(&self) -> MutexGuard<'_, Session<D>> {
        self.session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Wakes the writers after a connection ended, under the lock they check
    /// it with, so each either sees the end or already waits for this.
    fn wake(&self) {
        drop(self.lock());
        self.changed.notify_all();
    }

    fn close(&self) {
        for connection in [&self.stream, &self.vmport, &self.files] {
            let connection = connection.lock().unwrap_or_else(|p| p.into_inner());
            self.closed.store(true, Ordering::Relaxed);
            if let Some(stream) = connection.as_ref() {
                thufur_platform::disconnect(stream);
            }
        }
        self.closing.close();
        self.wake();
        self.sockets
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
    }

    /// Takes `stream` as the connection in `slot`, unless the channel closed.
    fn connect(&self, slot: &Mutex<Option<LocalStream>>, stream: LocalStream) -> bool {
        let mut slot = slot.lock().unwrap_or_else(|p| p.into_inner());
        let open = !self.closed.load(Ordering::Relaxed);
        if open {
            *slot = Some(stream);
        }
        open
    }
}

impl<D: Desktop> Shared<D> {
    /// Ends the current connection on `fault`, waking its reader.
    fn fail(&self, fault: Fault) {
        self.lock().fail(fault);
        if let Some(stream) = self
            .stream
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
        {
            thufur_platform::disconnect(stream);
        }
    }

    /// Has the front end log `fault`, unless it logged one within [`QUIET`]
    /// or the fault is a guest's ordinary change of agents.
    fn report(&self, fault: &Fault, logged: &mut Option<Instant>) {
        if *fault == Fault::Successor || logged.is_some_and(|at| at.elapsed() < QUIET) {
            return;
        }
        *logged = Some(Instant::now());
        let _ = guarded(|| self.lock().desktop_mut().faulted(fault));
    }
}

/// How long a listener that cannot accept waits to try again.
const RETRY: Duration = Duration::from_millis(100);

/// How long after a logged fault no other is logged: a guest can fault each
/// time its carrier returns, a few times a second.
const QUIET: Duration = Duration::from_secs(60);

/// Runs `work`, turning a panic into the fault it ends the connection on.
fn guarded<R>(work: impl FnOnce() -> R) -> Result<R, Fault> {
    panic::catch_unwind(AssertUnwindSafe(work)).map_err(|panic| Fault::Panic(message(&*panic)))
}

fn message(panic: &(dyn Any + Send)) -> String {
    match (panic.downcast_ref::<&str>(), panic.downcast_ref::<String>()) {
        (Some(message), _) => (*message).into(),
        (_, Some(message)) => message.clone(),
        _ => "without a message".into(),
    }
}

pub struct Channel<D> {
    owner: Arc<Owner<D>>,
}

/// Closes the channel as the last [`Channel`] goes; the threads serving it
/// hold only what they share.
struct Owner<D>(Arc<Shared<D>>);

impl<D> Drop for Owner<D> {
    fn drop(&mut self) {
        self.0.close();
    }
}

impl<D> Clone for Channel<D> {
    fn clone(&self) -> Self {
        Self {
            owner: Arc::clone(&self.owner),
        }
    }
}

/// A [`Channel`] that does not keep it open, for what the session's own
/// desktop holds.
pub struct WeakChannel<D>(Weak<Owner<D>>);

impl<D> WeakChannel<D> {
    pub fn upgrade(&self) -> Option<Channel<D>> {
        self.0.upgrade().map(|owner| Channel { owner })
    }
}

impl<D> Channel<D> {
    pub fn downgrade(&self) -> WeakChannel<D> {
        WeakChannel(Arc::downgrade(&self.owner))
    }

    fn shared(&self) -> &Arc<Shared<D>> {
        &self.owner.0
    }
}

impl<D: Desktop + Send + 'static> Channel<D> {
    /// Listens at `path` for the carrier and serves each connection.
    pub fn listen(path: &Path, desktop: D, policy: Policy) -> io::Result<Self> {
        let shared = Arc::new(Shared {
            session: Mutex::new(Session::new(desktop, policy)),
            changed: Condvar::new(),
            stream: Mutex::new(None),
            vmport: Mutex::new(None),
            files: Mutex::new(None),
            closed: AtomicBool::new(false),
            closing: Closing::new()?,
            sockets: Mutex::default(),
        });
        let channel = Self {
            owner: Arc::new(Owner(shared)),
        };
        channel.serve(path, "guest-tools", epoch)?;
        Ok(channel)
    }

    /// Serves the backdoor port's guest RPC at `path` as well; each
    /// connection starts it over.
    pub fn serve_vmport(&self, path: &Path) -> io::Result<()> {
        self.serve(path, "vmport", vmport)
    }

    /// Serves the virtio-fs device's requests for the shared folder.
    pub fn serve_files(&self, path: &Path) -> io::Result<()> {
        self.serve(path, "files", files)
    }

    /// Serves each connection at `path` in turn with `connection`, until
    /// the channel closes.
    fn serve(
        &self,
        path: &Path,
        name: &str,
        connection: fn(&Arc<Shared<D>>, LocalStream) -> Option<Fault>,
    ) -> io::Result<()> {
        let shared = Arc::clone(self.shared());
        let listener = thufur_platform::listen(path)?;
        shared
            .sockets
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(SocketFile::bound(path));
        listener.set_nonblocking(true)?;
        thread::Builder::new().name(name.into()).spawn(move || {
            let mut logged = None;
            while let Ok(true) = shared.closing.wait(&listener) {
                match listener.accept() {
                    // macOS gives an accepted socket the listener's mode.
                    Ok((stream, _)) if stream.set_nonblocking(false).is_ok() => {
                        if let Some(fault) = connection(&shared, stream) {
                            shared.report(&fault, &mut logged);
                        }
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                    // Out of descriptors, the waiting connection stays
                    // ready, so poll would return at once.
                    Err(_) => thread::sleep(RETRY),
                }
            }
        })?;
        Ok(())
    }

    /// Runs `work` on the session, then sends what it produced. A panic in
    /// `work` ends the connection before it goes on to the caller, since
    /// the session may be left halfway.
    pub fn with<R>(&self, work: impl FnOnce(&mut Session<D>) -> R) -> R {
        let result = panic::catch_unwind(AssertUnwindSafe(|| work(&mut self.shared().lock())));
        if let Err(panic) = &result {
            self.shared().fail(Fault::Panic(message(&**panic)));
        }
        self.shared().changed.notify_all();
        result.unwrap_or_else(|panic| panic::resume_unwind(panic))
    }

    pub fn query(&self, query: Query, limit: Duration) -> Result<Answer, String> {
        let answer = self.with(|session| session.query(query))?;
        answer
            .recv_timeout(limit)
            .map_err(|_| "The guest's agent did not answer in time.".into())
    }

    /// A program that runs past `limit` is ended, and answers with what it wrote.
    pub fn run(
        &self,
        program: &str,
        arguments: &[String],
        directory: Option<&str>,
        limit: Duration,
    ) -> Result<crate::Ran, String> {
        let (id, ran) = self.with(|session| session.run(program, arguments, directory))?;
        if let Ok(ran) = ran.recv_timeout(limit) {
            return Ok(ran);
        }
        self.with(|session| session.kill(id));
        match ran.recv_timeout(ENDING) {
            Ok(ran) => Ok(crate::Ran {
                timed_out: true,
                ..ran
            }),
            Err(_) => Err("The program did not end, or the guest's agent went away.".into()),
        }
    }

    pub fn put_file(
        &self,
        path: &str,
        source: Box<dyn std::io::Read + Send>,
        size: u64,
        limit: Duration,
    ) -> Result<u64, String> {
        let answer = self.with(|session| session.put_file(path, source, size))?;
        answer.recv_timeout(limit).map_err(|_| {
            "The file did not cross in time, or the guest's agent went away.".to_string()
        })?
    }

    pub fn get_file(&self, path: &str, sink: crate::Sink, limit: Duration) -> Result<u64, String> {
        let answer = self.with(|session| session.get_file(path, sink))?;
        answer.recv_timeout(limit).map_err(|_| {
            "The file did not cross in time, or the guest's agent went away.".to_string()
        })?
    }

    pub fn read_clipboard(&self, limit: Duration) -> Result<Clipboard, String> {
        let fetch = match self.with(Session::read_clipboard)? {
            ClipboardRead::Held(clipboard) => return Ok(clipboard),
            ClipboardRead::Fetching(fetch) => fetch,
            ClipboardRead::Requested(answer) => {
                return match answer.recv_timeout(limit) {
                    Ok(Some(clipboard)) => Ok(clipboard),
                    Ok(None) => Err("The guest's clipboard holds nothing of its own.".into()),
                    Err(_) => Err("The guest did not give its clipboard in time.".into()),
                };
            }
        };
        match fetch.done.recv_timeout(limit) {
            Ok(outcome) => fetch.finish(outcome).map_err(Into::into),
            Err(_) => {
                self.with(|session| session.cancel(fetch.stream));
                Err("The guest did not give its clipboard in time.".into())
            }
        }
    }
}

/// How long an ended program has to answer.
const ENDING: Duration = Duration::from_secs(10);

/// Serves one connection until it ends or the session faults, returning the
/// fault. The session restarts as the connection arrives and as it ends.
fn epoch<D: Desktop + Send + 'static>(
    shared: &Arc<Shared<D>>,
    stream: LocalStream,
) -> Option<Fault> {
    let writer = stream.try_clone().ok()?;
    if let Err(fault) = guarded(|| shared.lock().restart()) {
        return Some(fault);
    }
    if !shared.connect(&shared.stream, writer) {
        return None;
    }
    shared.changed.notify_all();
    let writing = {
        let shared = Arc::clone(shared);
        thread::spawn(move || write(&shared))
    };
    let mut reader = stream;
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let read = match reader.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(read) => read,
        };
        let received = guarded(|| shared.lock().receive(&buffer[..read]));
        shared.changed.notify_all();
        match received {
            Ok(Ok(())) => {}
            Ok(Err(_)) => break,
            Err(fault) => {
                shared.lock().fail(fault);
                break;
            }
        }
    }
    if let Some(stream) = shared
        .stream
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take()
    {
        thufur_platform::disconnect(&stream);
    }
    shared.wake();
    let _ = writing.join();
    let fault = shared.lock().fault().cloned();
    // Nothing of this connection waits for the next: its writes' files go,
    // its waiters hear, and the front end learns the agent left.
    let restarted = guarded(|| shared.lock().restart());
    fault.or(restarted.err())
}

fn write<D: Desktop>(shared: &Shared<D>) {
    if let Err(fault) = guarded(|| writing(shared)) {
        shared.fail(fault);
    }
}

fn writing<D: Desktop>(shared: &Shared<D>) {
    loop {
        let output = {
            let mut session = shared.lock();
            loop {
                let connected = shared
                    .stream
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .is_some();
                if !connected {
                    return;
                }
                let output = session.take_output();
                if !output.is_empty() {
                    break output;
                }
                session = shared
                    .changed
                    .wait(session)
                    .unwrap_or_else(|p| p.into_inner());
            }
        };
        let stream = shared
            .stream
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .and_then(|stream| stream.try_clone().ok());
        let Some(mut stream) = stream else {
            return;
        };
        if stream.write_all(&output).is_err() {
            return;
        }
    }
}

/// Serves one connection of the backdoor port until it ends, answering each
/// of its messages at once and sending what else the session produces; it
/// ends early only on a panic, which it returns.
fn vmport<D: Desktop + Send + 'static>(
    shared: &Arc<Shared<D>>,
    stream: LocalStream,
) -> Option<Fault> {
    let writer = stream.try_clone().ok()?;
    if !shared.connect(&shared.vmport, writer) {
        return None;
    }
    let restarted = guarded(|| shared.lock().vmport_restart());
    let writing = {
        let shared = Arc::clone(shared);
        thread::spawn(move || {
            let fault = guarded(|| write_vmport(&shared)).err();
            if fault.is_some() {
                end_vmport(&shared);
            }
            fault
        })
    };
    let mut reader = stream;
    let mut fault = restarted.err();
    while fault.is_none()
        && let Ok(Some(message)) = thufur_vmm_protocol::receive::<Relay>(&mut reader)
    {
        let output = match guarded(|| {
            let mut session = shared.lock();
            session.vmport(message);
            session.take_vmport()
        }) {
            Ok(output) => output,
            Err(panicked) => {
                fault = Some(panicked);
                break;
            }
        };
        if !send(shared, &output) {
            break;
        }
        shared.changed.notify_all();
    }
    end_vmport(shared);
    shared.wake();
    let written = writing.join().ok().flatten();
    fault.or(written)
}

fn write_vmport<D: Desktop>(shared: &Shared<D>) {
    loop {
        let output = {
            let mut session = shared.lock();
            loop {
                if shared
                    .vmport
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .is_none()
                {
                    return;
                }
                let output = session.take_vmport();
                if !output.is_empty() {
                    break output;
                }
                session = shared
                    .changed
                    .wait(session)
                    .unwrap_or_else(|p| p.into_inner());
            }
        };
        if !send(shared, &output) {
            return;
        }
    }
}

/// Answers the shared folder's device, taking the server under the session's
/// lock and doing the I/O outside it.
fn files<D: Desktop>(shared: &Arc<Shared<D>>, stream: LocalStream) -> Option<Fault> {
    let writer = stream.try_clone().ok()?;
    if !shared.connect(&shared.files, writer) {
        return None;
    }
    let mut reader = stream;
    while let Ok(Some(FileRelay::Request { id, request })) =
        thufur_vmm_protocol::receive::<FileRelay>(&mut reader)
    {
        let server = shared.lock().file_server();
        let answer = match server {
            Some(server) => server.file(request),
            None => Err(FileError::NotFound),
        };
        let files = shared.files.lock().unwrap_or_else(|p| p.into_inner());
        let sent = files.as_ref().is_some_and(|stream| {
            thufur_vmm_protocol::send(stream, &FileRelay::Answer { id, answer }).is_ok()
        });
        if !sent {
            break;
        }
    }
    shared
        .files
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    None
}

/// Takes the backdoor port's connection and shuts it down, ending its reader
/// and writer.
fn end_vmport<D>(shared: &Shared<D>) {
    if let Some(stream) = shared
        .vmport
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take()
    {
        thufur_platform::disconnect(&stream);
    }
}

/// Sends `output` on the backdoor port's connection; false once it is gone.
/// The session's lock is never held here, so the writer may look at the
/// connection under it.
fn send<D: Desktop>(shared: &Shared<D>, output: &[Relay]) -> bool {
    let stream = shared.vmport.lock().unwrap_or_else(|p| p.into_inner());
    let Some(stream) = stream.as_ref() else {
        return false;
    };
    output
        .iter()
        .all(|message| thufur_vmm_protocol::send(stream, message).is_ok())
}
