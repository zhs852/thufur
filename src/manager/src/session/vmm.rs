//! Sessions on the in-house VMM: the manager describes the machine over
//! `thufur-vmm-protocol`, turns the session's actions into requests and
//! follows the machine's events.
use super::{
    Action, AssignedPort, Status, Usb,
    queue::Commands,
    state::{SessionState, UsbDevice},
};
use crate::{
    Resources,
    config::{Config, Protocol},
    display::Display,
    input::Event,
    logs::{Archive, Tail},
    peripherals, profile, ves,
};
use std::{
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use thufur_guest::protocol::message::FirmwareSetting;
use thufur_vmm_protocol::{self as protocol, Envelope, Exit, Request, Severity};

/// What a request may take before the VMM is considered stuck; saving a
/// large machine is the slowest.
const ANSWER: Duration = Duration::from_secs(180);
/// How often a request that waits for its answer looks for a force stop.
const LOOK: Duration = Duration::from_millis(50);
/// What a request returns once the user forces a stop while it waits.
const FORCED: &str = "The machine was forced to stop.";

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}

fn wait_exit(child: &mut Child, timeout: Duration) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if child.try_wait().map_err(|e| e.to_string())?.is_some() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(25));
    }
    child.kill().map_err(|e| e.to_string())?;
    child.wait().map_err(|e| e.to_string())?;
    Ok(())
}

/// The machine `config` and `hardware` describe, on the files given, its
/// network on `bridge` if any, else on the user network with `ports`.
pub(super) fn machine(
    config: &Config,
    hardware: &profile::Hardware,
    ports: &[AssignedPort],
    bridge: Option<protocol::NetworkBackend>,
    files: thufur_config::machine::Files,
) -> protocol::Machine {
    let backend = bridge.unwrap_or_else(|| protocol::NetworkBackend::User {
        forwards: ports
            .iter()
            .map(|port| protocol::Forward {
                protocol: match port.protocol {
                    Protocol::Tcp => protocol::Protocol::Tcp,
                    Protocol::Udp => protocol::Protocol::Udp,
                },
                host: port.host_port,
                guest: port.guest_port,
            })
            .collect(),
    });
    thufur_config::machine::machine(
        config,
        hardware.graphics.as_ref().map(|graphics| graphics.memory),
        // Older PC saves could carry an unused Thufur identity beside SVGA II.
        if hardware.svga3 {
            hardware.identity
        } else {
            protocol::Identity::Vmware
        },
        hardware.battery,
        backend,
        files,
    )
}

pub(super) struct Control {
    commands: io::PipeWriter,
    events: io::PipeReader,
}

pub(super) fn spawn(
    resources: &Resources,
    runtime: &Path,
    start: &protocol::Start,
    translate: bool,
) -> Result<(Child, Control), String> {
    let (input, commands) = io::pipe().map_err(|e| e.to_string())?;
    let (events, output) = io::pipe().map_err(|e| e.to_string())?;
    let mut child = Command::new(&resources.vmm)
        .arg("vm")
        .args(translate.then_some("--translate"))
        .current_dir(runtime)
        .env("TMPDIR", runtime.join("tmp"))
        .stdin(input)
        .stdout(output)
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Cannot start the bundled VMM: {e}"))?;
    if let Err(error) = protocol::send(&commands, &protocol::VERSION)
        .and_then(|()| protocol::send(&commands, start))
    {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!("Cannot start the bundled VMM: {error}"));
    }
    Ok((child, Control { commands, events }))
}

struct Connection {
    writer: io::PipeWriter,
    events: mpsc::Receiver<protocol::Event>,
    next: u64,
    /// Events that arrived while a request waited for its answer.
    pending: Vec<protocol::Event>,
    log: Archive,
    /// The session's commands, whose force stop ends a request a stuck VMM
    /// never answers.
    commands: Arc<Commands>,
}

impl Connection {
    fn new(control: Control, log: Archive, commands: Arc<Commands>) -> Self {
        let (sender, events) = mpsc::channel();
        // Each event, and the VMM's end, wakes the session's loop.
        let waker = Arc::clone(&commands);
        thread::spawn(move || {
            while let Ok(Some(event)) = protocol::receive(&control.events) {
                if sender.send(event).is_err() {
                    break;
                }
                waker.wake();
            }
            waker.wake();
        });
        Self {
            writer: control.commands,
            events,
            next: 0,
            pending: Vec::new(),
            log,
            commands,
        }
    }

    /// Sends `request` without waiting; a rejection is logged. A VMM that
    /// has gone, as one whose guest powered off while the window still sent
    /// input, loses it: the session reads its exit next, which says how it
    /// ended, and a request waiting for an answer learns it stopped.
    fn send(&mut self, request: Request) -> Result<u64, String> {
        let id = self.next;
        self.next += 1;
        match protocol::send(&self.writer, &Envelope { id, request }) {
            Err(error)
                if !matches!(
                    error.kind(),
                    io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                ) =>
            {
                Err(format!("Cannot reach the VMM: {error}"))
            }
            _ => Ok(id),
        }
    }

    /// Sends `request` and waits for its answer, or for a force stop.
    fn request(&mut self, request: Request) -> Result<(), String> {
        let id = self.send(request)?;
        let deadline = Instant::now() + ANSWER;
        loop {
            if self.commands.force_stop_pending() {
                return Err(FORCED.into());
            }
            let wait = deadline.saturating_duration_since(Instant::now()).min(LOOK);
            match self.events.recv_timeout(wait) {
                Ok(protocol::Event::Done { id: done, result }) if done == id => return result,
                Ok(event) => self.pending.push(event),
                Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() < deadline => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    return Err("The VMM did not answer in time.".into());
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("The VMM stopped.".into());
                }
            }
        }
    }

    /// The events reported since the last call; rejected requests sent with
    /// [`Connection::send`] are logged instead.
    fn poll(&mut self) -> Vec<protocol::Event> {
        let mut events = std::mem::take(&mut self.pending);
        events.extend(self.events.try_iter());
        events.retain(|event| match event {
            protocol::Event::Done {
                result: Err(error), ..
            } => {
                // A request may cross the machine's end, which is no failure.
                if error != protocol::STOPPED {
                    let _ = self.log.record(Severity::Error, error, None);
                }
                false
            }
            protocol::Event::Done { .. } => false,
            _ => true,
        });
        events
    }
}

mod supervise;
pub(super) use supervise::{Session, supervise};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_force_stop_ends_a_request_the_vmm_never_answers() {
        let root = std::env::temp_dir().join(format!("thufur-force-{}", std::process::id()));
        let log = crate::logs::Store::new(root.clone(), 1 << 20)
            .unwrap()
            .archive("test");
        let (_input, writer) = io::pipe().unwrap();
        let (events, _output) = io::pipe().unwrap();
        let control = Control {
            commands: writer,
            events,
        };
        let commands = Arc::new(Commands::default());
        let mut connection = Connection::new(control, log, Arc::clone(&commands));
        let stopper = {
            let commands = Arc::clone(&commands);
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(100));
                commands.send(Action::ForceStop).unwrap();
            })
        };
        let started = Instant::now();
        assert_eq!(connection.request(Request::Reset), Err(FORCED.into()));
        assert!(started.elapsed() < Duration::from_secs(2));
        stopper.join().unwrap();
        commands.close();
        assert!(commands.force_stop_pending());
        drop(connection);
        let _ = fs::remove_dir_all(root);
    }
}
