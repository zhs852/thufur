use crate::{
    Card, IDENTITY, Model, Options, VRAM_SIZE,
    extension::Extension,
    fifo::Fifo,
    forward_report,
    host::{Host, damage, hides_cursor, publish},
    lock::Lock,
    pages::Pages,
    vram::Vram,
};
use serde::{Deserialize, Serialize};
use std::{
    ptr,
    sync::{Arc, Mutex, OnceLock, atomic::AtomicU64},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use thufur_svga_device::{self as library, Device as Library, Interrupts, Timers, Watch};
use thufur_vmm::{
    Error, Result,
    bus::Device,
    device::{
        self,
        display::{self as seam, Frame, Guest},
        pci::{Bar, Bars, Context, Endpoint, Identity, Link, PciDevice, Rom, Window},
        vga::{self, Vga},
    },
    host::display::{self, Sender},
    memory::{self, Memory},
    reclaim::Reclaim,
    snapshot::{self, Snapshot},
    tree::{Saved, Section},
};

/// SVGA3's registers: four bytes each through the palette's last, index
/// 1791, which vmwgfx writes through the BAR it maps when a display server
/// sets a gamma ramp.
const REGISTERS_SIZE: u64 = 0x2000;
const EXTENSION_SIZE: u64 = 0x1000;
const PORTS_SIZE: u64 = 0x10;

/// Images and buffers the device may hold.
const CAPACITY: u32 = 32768;

const SAVE_WAIT: Duration = Duration::from_secs(5);

/// The adapter's saved state: the library's stream, its FIFO
/// and the size of its segment, if negotiated. The VRAM and the segment's
/// contents are written beside it.
#[derive(Deserialize, Serialize)]
pub struct State<Bytes = Vec<u8>> {
    stream: Bytes,
    fifo: Bytes,
    segment: u64,
    vga: Option<vga::State>,
}

impl<'a> State<&'a [u8]> {
    fn decode(section: &'a [u8], svga3: bool) -> Result<Self> {
        let saved: Self = snapshot::decode(section)?;
        if saved.vga.is_some() == svga3 || saved.fifo.len() != Library::fifo_size(svga3) as usize {
            return Err(Error::State("the saved display adapter differs".into()));
        }
        Ok(saved)
    }

    pub fn graphics_memory(section: &'a [u8], svga3: bool) -> Result<u32> {
        let saved = Self::decode(section, svga3)?;
        Library::saved_memory(saved.stream)
            .ok_or_else(|| Error::State("incomplete saved display state".into()))
    }
}

/// An adapter over guest RAM, which the library reaches directly and which
/// checks bus mastering itself.
impl PciDevice for Svga {
    type Options = Options;
    const IDENTITY: Identity = IDENTITY;
    const MAPS_RAM: bool = true;

    fn build(context: Context, options: Options) -> Result<Arc<Self>> {
        let ram = context
            .ram
            .ok_or_else(|| Error::Config("the display adapter needs guest RAM".into()))?;
        Self::new(ram, context.link, options.guest, &options.card)
    }

    fn bars(self: &Arc<Self>) -> Bars {
        let mut bars = Bars::default();
        let vram = (
            Bar::Prefetch32(VRAM_SIZE),
            Window::Memory(Arc::clone(&self.core.host.vram) as _),
        );
        if let Some(fifo) = &self.fifo {
            bars[0] = Some((
                Bar::Io(PORTS_SIZE),
                Window::Registers(Arc::new(Ports(Arc::clone(self)))),
            ));
            bars[1] = Some(vram);
            bars[2] = Some((
                Bar::Prefetch32(fifo.bytes),
                Window::Memory(Arc::clone(fifo) as _),
            ));
            return bars;
        }
        bars[0] = Some((
            Bar::Memory32(REGISTERS_SIZE),
            Window::Registers(Arc::clone(self) as _),
        ));
        bars[2] = Some(vram);
        if let Some((_, bytes)) = *self.core.host.extension.lock().unwrap() {
            bars[1] = Some((
                Bar::Memory32(EXTENSION_SIZE),
                Window::Registers(Arc::new(Extension(Arc::clone(self)))),
            ));
            bars[4] = Some((
                Bar::Prefetch64(bytes.next_power_of_two()),
                Window::Memory(Arc::clone(&self.core.host.segment) as _),
            ));
        }
        bars
    }

    fn identity(&self) -> Identity {
        self.model.identity()
    }

    fn rom(&self) -> Option<Arc<Rom>> {
        match &self.model {
            Model::Svga3 { .. } => None,
            Model::Svga2 { rom, .. } => Some(Arc::clone(rom)),
        }
    }

    fn section(self: &Arc<Self>) -> Arc<dyn Section> {
        self.clone()
    }

    /// Gives the adapter its function, whose BAR addresses it reports, and
    /// resets it.
    fn attached(self: &Arc<Self>, endpoint: &Arc<Endpoint>) {
        let _ = self.core.host.endpoint.set(Arc::downgrade(endpoint));
        self.reset();
    }
}

pub struct Svga {
    pub(crate) core: Arc<Core>,
    /// Answers SVGA II's ports while the device thread holds the lock.
    watch: Arc<Watch>,
    /// Answers the extension's interrupt path likewise.
    pub(crate) interrupts: Arc<Interrupts>,
    model: Model,
    fifo: Option<Arc<Fifo>>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

/// What the device thread shares with the adapter. The thread never holds the
/// adapter itself, so the adapter, and the VM its windows map into, always go
/// on a machine thread, after the device thread has ended.
pub(crate) struct Core {
    /// Dropped before the host it calls back into.
    pub(crate) device: Lock<Library>,
    pub(crate) host: Box<Host>,
}

impl Svga {
    fn new(ram: Memory, link: Arc<Link>, guest: Arc<dyn Guest>, card: &Card) -> Result<Arc<Self>> {
        let ram_bytes = memory::size(&ram);
        let vram = Vram::new(Arc::clone(&guest), ram.clone())?;
        let svga3 = matches!(card.model, Model::Svga3 { .. });
        let objects = matches!(card.model, Model::Svga2 { objects: true, .. });
        let reclaim = svga3
            .then(|| Reclaim::new(&ram))
            .flatten()
            .map(|reclaim| (reclaim, AtomicU64::new(0)));
        let host = Box::new(Host {
            timers: Arc::new(Timers::default()),
            vga: (!svga3).then(|| Vga::new(vram.memory.clone(), VRAM_SIZE)),
            frames: Mutex::default(),
            vram,
            ram,
            link,
            endpoint: OnceLock::new(),
            display: Mutex::default(),
            // The GPU fills leases whether or not they go anywhere.
            leases: card.leases.clone().unwrap_or_else(|| {
                Arc::new(Sender::local(Arc::new(|_, _| {}), Arc::new(|_, _| {})))
            }),
            native: card.native.clone(),
            segment: Pages::new(Arc::clone(&guest)),
            extension: Mutex::default(),
            rates: Mutex::default(),
            reclaim,
        });
        library::set_reporter(forward_report);
        // SAFETY: The host and its VRAM outlive the device, which `Core` drops
        // first, and the host starts with its timers.
        let mut device = unsafe {
            Library::new(&library::Config {
                host: &*host,
                vram: host.vram.host(),
                vram_bytes: VRAM_SIZE,
                ram_bytes,
                #[cfg(target_os = "macos")]
                backend: &card.backend,
                memory_mb: card.memory_mb,
                display_count: 1,
                image_capacity: CAPACITY,
                buffer_capacity: CAPACITY,
                svga3,
                objects,
                auto_resize: card.auto_resize,
            })
        }
        .map_err(Error::Config)?;
        let fifo = (!svga3).then(|| {
            let window = device.fifo();
            Fifo::new(guest, window.as_mut_ptr(), window.len() as u64)
        });
        let timers = Arc::clone(&host.timers);
        let wake = Arc::clone(&timers);
        host.leases.set_wake(Some(Arc::new(move || wake.wake())));
        let model = card.model.clone();
        let (watch, interrupts) = (device.watch(), device.interrupts());
        let core = Arc::new(Core {
            device: Lock::new(device),
            host,
        });
        let shared = Arc::clone(&core);
        let thread = thread::Builder::new()
            .name("svga".into())
            .spawn(move || run(&timers, &shared))
            .expect("starting the SVGA device thread");
        Ok(Arc::new(Self {
            core,
            watch,
            interrupts,
            model,
            fifo,
            thread: Mutex::new(Some(thread)),
        }))
    }

    pub fn reset(&self) {
        self.core.device.lock().reset();
    }
}

impl Section for Svga {
    // Keep the device locked until the writer has drained VRAM and any segment.
    fn save(&self) -> Result<Saved<'_>> {
        let deadline = Instant::now() + SAVE_WAIT;
        let failed = |what: &dyn std::fmt::Display| {
            Error::State(format!("saving the display adapter: {what}"))
        };
        loop {
            let mut device = self.core.device.lock();
            let stream = match device.save() {
                Err(result) if result == -libc::EBUSY && Instant::now() < deadline => {
                    drop(device);
                    thread::sleep(Duration::from_millis(1));
                    continue;
                }
                Err(result) => {
                    return Err(failed(&std::io::Error::from_raw_os_error(-result)));
                }
                Ok(stream) => stream,
            };
            let mut memory = vec![self.core.host.vram.memory.clone()];
            let segment = self.core.host.segment.memory()?;
            let segment = segment.map_or(0, |segment| {
                let bytes = memory::size(&segment);
                memory.push(segment);
                bytes
            });
            let state = State {
                stream: stream.as_slice(),
                fifo: device.fifo(),
                segment,
                vga: self
                    .core
                    .host
                    .vga
                    .as_ref()
                    .map(|vga| Snapshot::save(&**vga)),
            };
            return Ok(Saved {
                state: snapshot::encode(&state)?,
                memory,
                hold: Some(Box::new(device)),
            });
        }
    }

    fn restore(&self, section: &[u8], fill: &mut dyn FnMut(&Memory) -> Result<()>) -> Result<()> {
        let failed = |what: &dyn std::fmt::Display| {
            Error::State(format!("restoring the display adapter: {what}"))
        };
        let state = State::decode(section, matches!(self.model, Model::Svga3 { .. }))?;
        let mut device = self.core.device.lock();
        fill(&self.core.host.vram.memory)?;
        if state.segment != 0 {
            let bytes = self
                .core
                .host
                .extension
                .lock()
                .unwrap()
                .map(|(_, bytes)| bytes);
            if bytes != Some(state.segment) || !device.segment_create() {
                return Err(failed(&"its segment"));
            }
            fill(
                &self
                    .core
                    .host
                    .segment
                    .memory()?
                    .expect("an attached segment"),
            )?;
        }
        device.fifo().copy_from_slice(state.fifo);
        if let (Some(vga), Some(saved)) = (&self.core.host.vga, state.vga) {
            Snapshot::restore(&**vga, saved)?;
        }
        device.load(state.stream).map_err(|error| failed(&error))
    }
}

impl seam::Adapter for Svga {
    fn vga(&self) -> Option<Arc<Vga>> {
        self.core.host.vga.clone()
    }

    fn display_info(&self, head: u32, width: u32, height: u32, refresh_mhz: u32) {
        {
            let mut rates = self.core.host.rates.lock().unwrap();
            if width == 0 || height == 0 || refresh_mhz == 0 {
                rates.remove(&head);
            } else {
                rates.insert(head, refresh_mhz);
            }
        }
        let mut device = self.core.device.lock();
        device.display_info(head, width, height, refresh_mhz);
    }

    fn host_pointer(&self, on: bool) {
        let mut display = self.core.host.display.lock().unwrap();
        display.host_pointer = on;
        for (index, head) in (0..display::HEADS).zip(&mut display.heads) {
            let hidden = hides_cursor(on, index);
            if std::mem::replace(&mut head.cursor.hidden, hidden) != hidden {
                self.core.host.leases.cover_changed(index);
            }
            damage(&self.core.host, index, 0, 0, 0, 0);
        }
    }

    fn desktop_paced(&self, paced: bool) {
        self.core.device.lock().desktop_paced(paced);
    }

    fn backdoor(&self, registers: &mut [u64; 8]) -> bool {
        self.core.device.guest().backdoor(registers)
    }

    fn reclaim(&self) -> Option<Arc<Reclaim>> {
        let (reclaim, _) = self.core.host.reclaim.as_ref()?;
        Some(Arc::clone(reclaim))
    }

    fn frame(&self, head: u32) -> Option<Frame> {
        // The lock keeps the pixels valid while they are copied.
        let _device = self.core.device.lock();
        let display = self.core.host.display.lock().unwrap();
        let scanout = display.heads.get(head as usize)?.scanout;
        if !scanout.enabled {
            return None;
        }
        if let Some((width, height, pixels)) = self.core.host.leases.leased_frame(head) {
            return Some(Frame {
                width,
                height,
                pixels,
            });
        }
        let (width, height) = (scanout.width, scanout.height);
        let mut pixels = vec![0; width as usize * height as usize];
        if !scanout.pixels.is_null() {
            for (row, line) in pixels.chunks_mut(width as usize).enumerate() {
                // SAFETY: The library keeps `height` rows of `stride` bytes valid
                // until the next scanout of the head, which the lock excludes.
                unsafe {
                    let source = scanout.pixels.add(row * scanout.stride as usize);
                    ptr::copy_nonoverlapping(source, line.as_mut_ptr().cast(), line.len() * 4);
                }
            }
        }
        Some(Frame {
            width,
            height,
            pixels,
        })
    }
}

impl Drop for Svga {
    fn drop(&mut self) {
        self.core.host.leases.set_wake(None);
        for head in 0..display::HEADS {
            self.core.host.leases.publish(head, None);
        }
        self.core.host.timers.stop();
        if let Some(thread) = self.thread.lock().unwrap().take() {
            let _ = thread.join();
        }
    }
}

impl Device for Svga {
    fn read(&self, offset: u64, data: &mut [u8]) {
        if !matches!(data.len(), 4 | 8) || !offset.is_multiple_of(4) {
            data.fill(0xff);
            return;
        }
        let value = self.core.device.guest().read(offset, data.len() as u32);
        device::reply(data, value);
    }

    fn write(&self, offset: u64, data: &[u8]) {
        if !matches!(data.len(), 4 | 8) || !offset.is_multiple_of(4) {
            return;
        }
        let mut device = self.core.device.guest();
        device.write(offset, device::value(data), data.len() as u32);
    }
}

struct Ports(Arc<Svga>);

impl Device for Ports {
    fn read(&self, offset: u64, data: &mut [u8]) {
        let value = match self.0.watch.port_read(offset as u32) {
            Some(value) => value.into(),
            None => self.0.core.device.guest().port_read(offset as u32),
        };
        device::reply(data, value);
    }

    fn write(&self, offset: u64, data: &[u8]) {
        let value = device::value(data) as u32;
        if !self.0.watch.port_write(offset as u32, value) {
            let mut device = self.0.core.device.guest();
            device.port_write(offset as u32, value);
        }
    }
}

/// The device thread: runs timers as they fall due and refreshes the
/// display, each under the device lock, until the adapter stops the timers.
fn run(timers: &Timers, core: &Core) {
    let mut refresh = Instant::now();
    let mut native = false;
    while let Some(now) = timers.wait(Some(refresh)) {
        let mut device = core.device.slice();
        // SAFETY: The device lock is held.
        unsafe { timers.run(now) };
        if Instant::now() >= refresh {
            device.refresh();
            refresh = Instant::now() + core.host.refresh_period();
        }
        // A lease the GPU filled shows a change composed over it, as the
        // cursor's, only in the GPU's next picture.
        for head in 0..thufur_svga_device::FIRST_WINDOW_HEAD {
            if core.host.leases.stale(head) {
                device.redisplay(head);
            }
        }
        publish(&core.host, &core.host.leases);
        if let Some(report) = &core.host.native {
            let now = device.native_display();
            if now != native {
                native = now;
                report(now);
            }
        }
    }
}
