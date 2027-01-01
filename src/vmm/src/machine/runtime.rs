use super::saved::{self, Resume, Saved};
use crate::report::{self, Source};
use crate::{
    Error, Result,
    bus::{Backdoor, Bus, Io},
    clock::Clock,
    device::Paced,
    exec::{Sleep, Stop, Stopper, Vcpu, Vm},
    host,
    memory::{self, Memory},
    snapshot,
    tree::Tree,
};
use std::{
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Barrier, Condvar, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

const PACE_PERIOD: Duration = Duration::from_millis(1);
const PACE_IDLE: Duration = Duration::from_millis(100);

pub trait Disks: Send + Sync {
    fn flush(&self) -> io::Result<()>;
    fn snapshot(&self, name: &str) -> io::Result<()>;
}

pub struct Parts<V> {
    pub vm: Arc<V>,
    pub clock: Arc<Clock>,
    pub mmio: Arc<Bus>,
    pub pio: Arc<Bus>,
    pub cpus: u32,
    pub ram: Memory,
    pub tree: Tree,
    /// Boot PC and first argument. None keeps the reset vector.
    pub entry: Option<(u64, u64)>,
    pub paced: Vec<Arc<dyn Paced>>,
    pub backdoor: Option<Backdoor>,
    pub disks: Box<dyn Disks>,
}

pub struct Runtime<V: Vm> {
    parts: Parts<V>,
    hold: Arc<Hold>,
    restored: Mutex<Option<Resume<V::State>>>,
}

impl<V: Vm + Send> Runtime<V> {
    pub fn new(parts: Parts<V>) -> Self {
        Self {
            parts,
            hold: Arc::default(),
            restored: Mutex::default(),
        }
    }

    pub fn vm(&self) -> &Arc<V> {
        &self.parts.vm
    }

    pub fn ram(&self) -> &Memory {
        &self.parts.ram
    }

    pub fn stopper(&self) -> Stopper {
        self.parts.vm.stopper()
    }

    pub fn control(&self) -> Control {
        Control {
            hold: Arc::clone(&self.hold),
            stopper: self.parts.vm.stopper(),
            sleep: self.parts.vm.sleep(),
        }
    }

    pub fn restore(&self, image: saved::Image) -> Result<()> {
        image.check(memory::size(&self.parts.ram), self.parts.cpus)?;
        let saved::Image {
            header: saved,
            mut tail,
        } = image;
        let mut resume = Resume {
            vm: self.parts.vm.decode_state(&saved.resume.vm)?,
            vcpus: saved.resume.vcpus,
        };
        let ticks = if V::Vcpu::SAVES_NANOSECONDS {
            host::clock::ticks(Duration::from_nanos(saved.clock))
        } else {
            saved.clock
        };
        let ticks = V::Vcpu::restore_clock(ticks, &mut resume.vcpus)?;
        tail.fill(&self.parts.ram)?;
        self.parts.clock.pause_at(ticks);
        if V::RESTORE_BEFORE_DEVICES {
            self.parts.vm.restore(&resume.vm)?;
        }
        self.parts
            .tree
            .restore(saved.sections, &mut |memory| tail.fill(memory))?;
        tail.finish()?;
        *self.restored.lock().unwrap() = Some(resume);
        Ok(())
    }

    pub fn run(&self) -> Result<Stop> {
        let resume = self.restored.lock().unwrap().take();
        let result = self.run_vcpus(resume);
        let mut requests = self.hold.requests.lock().unwrap();
        (requests.held, requests.finished) = (false, true);
        if let Some(save) = requests.save.take() {
            let _ = save
                .reply
                .send(Err(Error::State("the machine stopped first".into())));
        }
        self.hold.changed.notify_all();
        let end = requests.end.take();
        result.map(|stop| match stop {
            Stop::Requested => end.unwrap_or(stop),
            stop => stop,
        })
    }

    fn write(&self, save: &Save, capture: &dyn Fn() -> Result<Resume>) -> Result<()> {
        self.parts
            .disks
            .flush()
            .map_err(|e| Error::State(format!("flushing the disks: {e}")))?;
        match save {
            Save::State(path) => self.write_state(path, capture),
            Save::Machine { path, name } => {
                self.write_state(path, capture)?;
                self.snapshot_disks(name).inspect_err(|_| {
                    let _ = std::fs::remove_file(path);
                })
            }
            Save::Disks { name, copies } => {
                for (from, to) in copies {
                    std::fs::copy(from, to)
                        .map_err(|e| Error::State(format!("copying {}: {e}", from.display())))?;
                }
                self.snapshot_disks(name)
            }
        }
    }

    fn snapshot_disks(&self, name: &str) -> Result<()> {
        self.parts
            .disks
            .snapshot(name)
            .map_err(|e| Error::State(format!("taking the disk snapshot: {e}")))
    }

    // Capture vCPUs last so they include every interrupt the devices saved as sent.
    fn write_state(&self, path: &Path, capture: &dyn Fn() -> Result<Resume>) -> Result<()> {
        let parts = &self.parts;
        let mut saving = parts.tree.save()?;
        let resume = capture().map_err(|e| Error::State(format!("capturing the machine: {e}")))?;
        let saved = Saved {
            ram: memory::size(&parts.ram),
            clock: if V::Vcpu::SAVES_NANOSECONDS {
                parts.clock.nanoseconds()
            } else {
                parts.clock.now()
            },
            resume: &resume,
            sections: std::mem::take(&mut saving.sections),
        };
        saved::write(path, &saved, &parts.ram, &saving.memory)
    }

    fn hold(&self, capture: &dyn Fn() -> Result<Resume>) -> Option<Stop> {
        let mut requests = self.hold.requests.lock().unwrap();
        requests.held = true;
        self.hold.changed.notify_all();
        let end = loop {
            if let Some(save) = requests.save.take() {
                drop(requests);
                let result = self.write(&save.what, capture);
                requests = self.hold.requests.lock().unwrap();
                if result.is_err() || matches!(save.what, Save::Disks { .. }) {
                    requests.paused = save.paused;
                }
                let _ = save.reply.send(result);
                continue;
            }
            if let Some(stop) = requests.end.take() {
                break Some(stop);
            }
            if !requests.paused {
                break None;
            }
            requests = self.hold.changed.wait(requests).unwrap();
        };
        requests.held = false;
        self.hold.changed.notify_all();
        end
    }

    // Late audio DMA interrupts can make the guest replay an old period.
    fn pace(&self, running: &AtomicUsize) {
        if let Err(error) = host::realtime::promote(PACE_PERIOD, PACE_PERIOD / 4) {
            report::warning(
                Source::Vmm,
                format!("Device pacing runs at normal priority: {error}"),
            );
        }
        let paced = &self.parts.paced;
        while running.load(Ordering::Acquire) > 0 {
            let busy = paced
                .iter()
                .fold(false, |busy, device| device.advance() | busy);
            if busy {
                thread::sleep(PACE_PERIOD);
            } else {
                thread::park_timeout(PACE_IDLE);
            }
        }
    }

    // The interrupt controller needs live, stopped vCPUs during save and restore.
    // Even a failed vCPU must reach every barrier until the run ends.
    fn run_vcpus(&self, resume: Option<Resume<V::State>>) -> Result<Stop> {
        let parts = &self.parts;
        let cpus = parts.cpus as usize;
        let stopper = parts.vm.stopper();
        let pending = || {
            stopper.clear();
            // A request made before the clear still stops the vCPUs.
            if self.hold.requests.lock().unwrap().pending() {
                stopper.request();
            }
        };
        pending();
        let phase = Barrier::new(cpus + 1);
        let outcome = Mutex::new(None);
        let fail = |result: Result<Stop>| {
            let mut outcome = outcome.lock().unwrap();
            if !matches!(result, Ok(Stop::Requested)) && outcome.is_none() {
                *outcome = Some(result);
                stopper.request();
            }
        };
        let (capturing, ending) = (AtomicBool::new(false), AtomicBool::new(false));
        let running = AtomicUsize::new(cpus);
        let unsaved = || (0..cpus).map(|_| None).collect::<Vec<_>>();
        let states = Mutex::new(unsaved());
        let mut end = Stop::Requested;
        thread::scope(|scope| {
            if !parts.paced.is_empty() {
                let running = &running;
                let thread = scope.spawn(move || self.pace(running));
                for device in &parts.paced {
                    if let Some(wake) = device.wake() {
                        wake.set(Some(thread.thread().clone()));
                    }
                }
            }
            for index in 0..parts.cpus {
                let (phase, fail, running, states) = (&phase, &fail, &running, &states);
                let (resume, capturing, ending) = (&resume, &capturing, &ending);
                scope.spawn(move || {
                    let vcpu = parts.vm.vcpu(index);
                    phase.wait();
                    phase.wait();
                    let vcpu = vcpu.and_then(|mut vcpu| {
                        match resume {
                            Some(resume) => {
                                vcpu.restore(&vcpu.decode_state(&resume.vcpus[index as usize])?)?
                            }
                            None if index == 0 => {
                                if let Some((pc, context)) = parts.entry {
                                    vcpu.set_entry(pc, context)?;
                                }
                            }
                            None => {}
                        }
                        Ok(vcpu)
                    });
                    phase.wait();
                    phase.wait();
                    let mut vcpu = match vcpu {
                        Ok(vcpu) => Some(vcpu),
                        Err(error) => {
                            fail(Err(error));
                            None
                        }
                    };
                    loop {
                        if let Some(vcpu) = &mut vcpu {
                            let mut io = Io::new(&parts.mmio, &parts.pio);
                            io.backdoor = parts.backdoor.clone();
                            fail(vcpu.run(&mut io));
                        }
                        phase.wait();
                        phase.wait();
                        while capturing.load(Ordering::Acquire) {
                            let state = vcpu
                                .as_mut()
                                .map(|vcpu| vcpu.save().and_then(|state| snapshot::encode(&state)));
                            states.lock().unwrap()[index as usize] = state;
                            phase.wait();
                            phase.wait();
                        }
                        if ending.load(Ordering::Acquire) {
                            break;
                        }
                    }
                    if running.fetch_sub(1, Ordering::Release) == 1 {
                        for wake in parts.paced.iter().filter_map(|device| device.wake()) {
                            wake.wake();
                        }
                    }
                });
            }
            phase.wait();
            if !V::RESTORE_BEFORE_DEVICES
                && let Some(resume) = &resume
                && let Err(error) = parts.vm.restore(&resume.vm)
            {
                fail(Err(error));
            }
            phase.wait();
            phase.wait();
            parts.clock.resume();
            phase.wait();
            let capture = || {
                capturing.store(true, Ordering::Release);
                phase.wait();
                phase.wait();
                let vcpus = std::mem::replace(&mut *states.lock().unwrap(), unsaved());
                let vcpus = vcpus.into_iter().map(|state| {
                    state.unwrap_or_else(|| Err(Error::State("a vCPU was not saved".into())))
                });
                // VM save must pause the clock even if a vCPU failed to save.
                let vm = parts.vm.save();
                let vcpus = vcpus.collect::<Result<_>>()?;
                Ok(Resume {
                    vcpus,
                    vm: snapshot::encode(&vm?)?,
                })
            };
            loop {
                phase.wait();
                parts.clock.pause();
                let hold = outcome.lock().unwrap().is_none()
                    && self.hold.requests.lock().unwrap().capturing();
                let stop = if hold {
                    // The backend clock must stop even for a pause without a save.
                    let _ = capture();
                    let stop = self.hold(&capture);
                    pending();
                    stop
                } else {
                    Some(Stop::Requested)
                };
                capturing.store(false, Ordering::Release);
                ending.store(stop.is_some(), Ordering::Release);
                if stop.is_none() {
                    parts.clock.resume();
                }
                phase.wait();
                if let Some(stop) = stop {
                    end = stop;
                    break;
                }
            }
        });
        match outcome.into_inner().unwrap() {
            Some(result) => result,
            None => Ok(end),
        }
    }
}

#[derive(Default)]
struct Requests {
    paused: bool,
    save: Option<SaveRequest>,
    end: Option<Stop>,
    // A pause request can precede the last vCPU stopping.
    held: bool,
    finished: bool,
}

impl Requests {
    fn capturing(&self) -> bool {
        self.paused || self.save.is_some()
    }

    fn pending(&self) -> bool {
        self.capturing() || self.end.is_some()
    }
}

#[derive(Default)]
struct Hold {
    requests: Mutex<Requests>,
    changed: Condvar,
}

enum Save {
    State(PathBuf),
    Machine {
        path: PathBuf,
        name: String,
    },
    Disks {
        name: String,
        copies: Vec<(PathBuf, PathBuf)>,
    },
}

struct SaveRequest {
    what: Save,
    paused: bool,
    reply: mpsc::Sender<Result<()>>,
}

/// Saving memory leaves the machine paused on success. A failed save or a
/// disk-only snapshot restores the previous pause state.
#[derive(Clone)]
pub struct Control {
    hold: Arc<Hold>,
    stopper: Stopper,
    sleep: Sleep,
}

impl Control {
    fn request(&self, change: impl FnOnce(&mut Requests)) -> Result<MutexGuard<'_, Requests>> {
        let mut requests = self.hold.requests.lock().unwrap();
        if requests.finished {
            return Err(Error::State(thufur_vmm_protocol::STOPPED.into()));
        }
        change(&mut requests);
        self.stopper.request();
        self.hold.changed.notify_all();
        Ok(requests)
    }

    pub(crate) fn wait_running(&self, duration: Duration) -> bool {
        let mut state = self.hold.requests.lock().unwrap();
        while !state.finished && state.end.is_none() {
            if state.paused {
                state = self.hold.changed.wait(state).unwrap();
                continue;
            }
            let awake = !self.sleep.asleep();
            let (next, timeout) = self.hold.changed.wait_timeout(state, duration).unwrap();
            if timeout.timed_out()
                && !next.pending()
                && !next.finished
                && awake
                && !self.sleep.asleep()
            {
                return true;
            }
            state = next;
        }
        false
    }

    pub fn pause(&self) -> Result<()> {
        let requests = self.request(|requests| requests.paused = true)?;
        let requests = self
            .hold
            .changed
            .wait_while(requests, |requests| !requests.held && !requests.finished)
            .unwrap();
        if requests.finished {
            return Err(Error::State("the machine stopped first".into()));
        }
        Ok(())
    }

    pub fn resume(&self) -> Result<()> {
        let mut requests = self.hold.requests.lock().unwrap();
        if requests.finished {
            return Err(Error::State(thufur_vmm_protocol::STOPPED.into()));
        }
        requests.paused = false;
        self.hold.changed.notify_all();
        Ok(())
    }

    pub fn save(&self, path: PathBuf) -> Result<()> {
        self.write(Save::State(path))
    }

    pub fn snapshot(&self, name: String, path: PathBuf) -> Result<()> {
        self.write(Save::Machine { path, name })
    }

    /// The files and the disk snapshot must represent the same instant.
    pub fn snapshot_disks(&self, name: String, copies: Vec<(PathBuf, PathBuf)>) -> Result<()> {
        self.write(Save::Disks { name, copies })
    }

    fn write(&self, what: Save) -> Result<()> {
        let (reply, outcome) = mpsc::channel();
        drop(self.request(|requests| {
            requests.save = Some(SaveRequest {
                what,
                paused: requests.paused,
                reply,
            });
            requests.paused = true;
        })?);
        outcome
            .recv()
            .unwrap_or_else(|_| Err(Error::State("the machine stopped first".into())))
    }

    pub fn reset(&self) -> Result<()> {
        self.request(|requests| requests.end = Some(Stop::Reset))
            .map(drop)
    }

    pub fn quit(&self) -> Result<()> {
        self.request(|requests| requests.end = Some(Stop::Requested))
            .map(drop)
    }

    /// Returns whether the guest was asleep.
    pub fn wake(&self) -> bool {
        self.sleep.wake()
    }

    pub fn watch_sleep(&self, watch: impl Fn(bool) + Send + Sync + 'static) {
        self.sleep.watch(watch);
    }
}
