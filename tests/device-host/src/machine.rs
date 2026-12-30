use crate::lease::Leases;
#[cfg(target_os = "macos")]
use std::path::{Path, PathBuf};
use std::{
    ffi::{CStr, c_void},
    ptr::{self, NonNull},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
};
use thufur_svga_device::{
    Access, Config, CursorImage, Device, DirtySnapshot, Host as Services, MemoryRange, Mmio,
    Scanout, SegmentSpan, Timers,
};

const RAM_BYTES: u64 = 64 << 20;
const VRAM_BYTES: u64 = 64 << 20;
const PAGE: u64 = 4096;
const REGISTERS_BYTES: u64 = 4096;
const PORTS_BYTES: u64 = 16;
const WORK: u32 = 1 << 20;
const COMMAND: usize = 4;
const COMMAND_IO: u8 = 1;
const COMMAND_MEMORY: u8 = 2;
const COMMAND_MASTER: u8 = 4;
/// The MSI capability: control, then a 64-bit address and data.
const MSI: usize = 0x50;

pub struct Options {
    #[cfg(target_os = "macos")]
    pub backend: PathBuf,
    pub svga3: bool,
    pub objects: bool,
    pub incoming: bool,
    pub memory_mb: u32,
    pub image_capacity: u32,
    pub buffer_capacity: u32,
    pub displays: u32,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            #[cfg(target_os = "macos")]
            backend: std::env::var_os("THUFUR_BACKEND").map_or_else(
                || {
                    Path::new(env!("CARGO_MANIFEST_DIR"))
                        .join("../../.build/metal/libthufur_render_metal.dylib")
                },
                PathBuf::from,
            ),
            svga3: true,
            objects: false,
            incoming: false,
            memory_mb: 256,
            image_capacity: 64,
            buffer_capacity: 128,
            displays: 1,
        }
    }
}

/// Zeroed host pages that outlive the device; their bytes change under
/// references only as guest memory does, so access goes through raw pointers.
struct Pages {
    base: *mut u8,
    bytes: u64,
}

// SAFETY: Pages owns its allocation and can free it on any thread.
unsafe impl Send for Pages {}
// SAFETY: The device and guest share raw pages without borrowing them as Rust slices.
unsafe impl Sync for Pages {}

impl Pages {
    fn new(bytes: u64) -> Self {
        let pages = vec![0u8; bytes as usize].into_boxed_slice();
        Self {
            base: Box::into_raw(pages).cast(),
            bytes,
        }
    }

    fn contains(&self, offset: u64, bytes: u64) -> bool {
        offset <= self.bytes && bytes <= self.bytes - offset
    }

    fn at(&self, offset: u64) -> *mut u8 {
        // SAFETY: Callers keep the offset within the pages.
        unsafe { self.base.add(offset as usize) }
    }

    pub fn read(&self, offset: u64, data: &mut [u8]) {
        assert!(self.contains(offset, data.len() as u64));
        // SAFETY: The range lies within the pages.
        unsafe { ptr::copy_nonoverlapping(self.at(offset), data.as_mut_ptr(), data.len()) };
    }

    pub fn write(&self, offset: u64, data: &[u8]) {
        assert!(self.contains(offset, data.len() as u64));
        // SAFETY: The range lies within the pages.
        unsafe { ptr::copy_nonoverlapping(data.as_ptr(), self.at(offset), data.len()) };
    }
}

#[derive(Default)]
struct Written(Vec<u64>);

impl Written {
    fn new(bytes: u64) -> Self {
        Self(vec![0; bytes.div_ceil(PAGE * 64) as usize])
    }

    fn mark(&mut self, offset: u64, bytes: u64) {
        if bytes != 0 {
            for page in offset / PAGE..=(offset + bytes - 1) / PAGE {
                if let Some(word) = self.0.get_mut((page / 64) as usize) {
                    *word |= 1 << (page % 64);
                }
            }
        }
    }

    fn contains(&self, page: u64) -> bool {
        self.0
            .get((page / 64) as usize)
            .is_some_and(|word| word & 1 << (page % 64) != 0)
    }

    fn take(&mut self, offset: u64, bytes: u64) -> bool {
        let mut written = false;
        if bytes != 0 {
            for page in offset / PAGE..=(offset + bytes - 1) / PAGE {
                written |= self.contains(page);
                if let Some(word) = self.0.get_mut((page / 64) as usize) {
                    *word &= !(1 << (page % 64));
                }
            }
        }
        written
    }
}

struct Segment {
    pages: Option<Pages>,
    io: Mmio,
    bytes: u64,
    log: bool,
    written: Written,
}

struct Dirty {
    first: u64,
    written: Vec<bool>,
}

#[derive(Clone, Copy, PartialEq)]
enum Window {
    Registers,
    Ports,
    Vram,
    Fifo,
    Extension,
    Segment,
}

#[derive(Clone, Copy)]
struct Bar {
    window: Window,
    bytes: u64,
    flags: u32,
}

struct Pci {
    config: [u8; 256],
    bars: [Option<Bar>; 6],
    address: u32,
}

impl Pci {
    fn new(svga3: bool) -> Self {
        let mut config = [0; 256];
        let id: u16 = if svga3 { 0x0406 } else { 0x0405 };
        config[0..2].copy_from_slice(&0x15adu16.to_le_bytes());
        config[2..4].copy_from_slice(&id.to_le_bytes());
        config[0x0a..0x0c].copy_from_slice(&0x0300u16.to_le_bytes());
        config[0x0c] = 8;
        config[0x0d] = 0x40;
        config[0x2c..0x2e].copy_from_slice(&0x15adu16.to_le_bytes());
        config[0x2e..0x30].copy_from_slice(&id.to_le_bytes());
        config[0x3c] = 0xff;
        config[0x3d] = 1;
        let bar = |window, bytes, flags| {
            Some(Bar {
                window,
                bytes,
                flags,
            })
        };
        let bars = if svga3 {
            [
                bar(Window::Registers, REGISTERS_BYTES, 0),
                None,
                bar(Window::Vram, VRAM_BYTES, 8),
                None,
                None,
                None,
            ]
        } else {
            [
                bar(Window::Ports, PORTS_BYTES, 1),
                bar(Window::Vram, VRAM_BYTES, 8),
                bar(Window::Fifo, 0, 8),
                None,
                None,
                None,
            ]
        };
        Self {
            config,
            bars,
            address: 0,
        }
    }

    fn settle_bars(&mut self) {
        for index in 0..6 {
            if let Some(bar) = self.bars[index] {
                let low = 0x10 + index * 4;
                let mask = !(bar.bytes.next_power_of_two().max(16) as u32 - 1);
                let keep = self.word(low) & mask | bar.flags;
                self.config[low..low + 4].copy_from_slice(&keep.to_le_bytes());
            }
        }
    }

    fn word(&self, offset: usize) -> u32 {
        u32::from_le_bytes(self.config[offset..offset + 4].try_into().unwrap())
    }

    fn programmed(&self, index: usize) -> u64 {
        let Some(bar) = self.bars[index] else {
            return 0;
        };
        let offset = 0x10 + index * 4;
        let low = u64::from(self.word(offset) & !(if bar.flags & 1 != 0 { 3 } else { 15 }));
        if bar.flags & 4 != 0 {
            low | u64::from(self.word(offset + 4)) << 32
        } else {
            low
        }
    }

    fn decoded(&self, index: usize) -> u64 {
        let Some(bar) = self.bars[index] else {
            return 0;
        };
        let enable = if bar.flags & 1 != 0 {
            COMMAND_IO
        } else {
            COMMAND_MEMORY
        };
        if self.config[COMMAND] & enable == 0 {
            return 0;
        }
        self.programmed(index)
    }

    fn decode(&self, address: u64, io: bool) -> Option<(Window, u64)> {
        (0..6).find_map(|index| {
            let bar = self.bars[index]?;
            if (bar.flags & 1 != 0) != io {
                return None;
            }
            let base = self.decoded(index);
            let offset = address.checked_sub(base)?;
            (base != 0 && offset < bar.bytes).then_some((bar.window, offset))
        })
    }

    fn read(&self, offset: usize, bytes: usize) -> u32 {
        let mut value = [0xff; 4];
        if self.selected_function() {
            value[..bytes].copy_from_slice(&self.config[offset..offset + bytes]);
        }
        u32::from_le_bytes(value)
    }

    /// Only slot two has a function, as on the suites' PC.
    fn selected_function(&self) -> bool {
        self.address >> 8 & 0xffff == 2 << 3
    }

    fn write(&mut self, offset: usize, value: u32, bytes: usize) {
        if !self.selected_function() {
            return;
        }
        for (at, byte) in (offset..offset + bytes).zip(value.to_le_bytes()) {
            let bar = (0x10..0x28).contains(&at).then(|| (at - 0x10) / 4);
            match at {
                COMMAND | 0x3c => self.config[at] = byte,
                x if (MSI + 2..MSI + 16).contains(&x) => self.config[at] = byte,
                _ if bar.is_some() => self.config[at] = byte,
                _ => {}
            }
        }
        self.settle_bars();
    }

    fn msi(&self) -> Option<(u64, u32)> {
        (self.config[MSI + 2] & 1 != 0).then(|| {
            let low = u64::from(self.word(MSI + 4));
            let high = u64::from(self.word(MSI + 8));
            (low | high << 32, self.word(MSI + 12))
        })
    }
}

/// A cursor's size and hotspot (width, height, x, y) with its pixels.
pub type Shape = ([u32; 4], Vec<u32>);
pub type Pointer = (i32, i32, bool);

/// What the library's callbacks reach, starting with its timers.
#[repr(C)]
pub struct Host {
    timers: Arc<Timers>,
    ram: Pages,
    vram: Pages,
    pci: Mutex<Pci>,
    gart: Mutex<Vec<Option<u64>>>,
    vram_written: Mutex<Written>,
    segment: Mutex<Option<Segment>>,
    heads: Mutex<Vec<Scanout>>,
    pub leases: Mutex<Leases>,
    pub cursor: Mutex<Option<Shape>>,
    pub pointer: Mutex<Option<Pointer>>,
    pub restoring: AtomicBool,
    pub transferring: AtomicBool,
}

// SAFETY: Moving the host leaves the scanouts' backing storage in place.
unsafe impl Send for Host {}
// SAFETY: The device lock keeps pixel pointers valid while a scanout is read.
unsafe impl Sync for Host {}

impl Host {
    fn resolve(&self, address: u64, bytes: u64) -> Option<*mut u8> {
        if self.ram.contains(address, bytes) {
            return Some(self.ram.at(address));
        }
        let (base, size, at) = self.placed()?;
        let offset = address.checked_sub(base)?;
        // SAFETY: The offset lies within the segment's pages.
        (offset <= size && bytes <= size - offset).then(|| unsafe { at.add(offset as usize) })
    }

    fn placed(&self) -> Option<(u64, u64, *mut u8)> {
        let base = self.pci.lock().unwrap().decoded(4);
        let segment = self.segment.lock().unwrap();
        let segment = segment.as_ref()?;
        let pages = segment.pages.as_ref()?;
        (base != 0).then_some((base, segment.bytes, pages.base))
    }

    fn master(&self) -> bool {
        self.pci.lock().unwrap().config[COMMAND] & COMMAND_MASTER != 0
    }

    fn mark_vram(&self, offset: u64, bytes: u64) {
        self.vram_written.lock().unwrap().mark(offset, bytes);
    }

    fn mark_segment(&self, offset: u64, bytes: u64) {
        if let Some(segment) = self.segment.lock().unwrap().as_mut() {
            segment.written.mark(offset, bytes);
        }
    }

    fn vram_at(&self, offset: u64) -> *mut u8 {
        let gart = self.gart.lock().unwrap();
        let mapped = gart.get((offset / PAGE) as usize).copied().flatten();
        mapped
            .and_then(|page| self.resolve(page + offset % PAGE, 1))
            .unwrap_or_else(|| self.vram.at(offset))
    }
}

pub struct Machine {
    device: Mutex<Option<Device>>,
    /// Accesses waiting for the device, which go ahead of its thread as a
    /// vCPU's would between slices of the device's work.
    waiting: AtomicU64,
    pub host: Box<Host>,
}

pub struct Held<'a> {
    machine: &'a Machine,
    device: MutexGuard<'a, Option<Device>>,
}

impl Machine {
    pub fn new(options: Options) -> Result<Arc<Self>, String> {
        let host = Box::new(Host {
            timers: Arc::new(Timers::default()),
            ram: Pages::new(RAM_BYTES),
            vram: Pages::new(VRAM_BYTES),
            pci: Mutex::new(Pci::new(options.svga3)),
            gart: Mutex::default(),
            vram_written: Mutex::new(Written::new(VRAM_BYTES)),
            segment: Mutex::default(),
            heads: Mutex::default(),
            leases: Mutex::default(),
            cursor: Mutex::default(),
            pointer: Mutex::default(),
            restoring: AtomicBool::new(options.incoming),
            transferring: AtomicBool::new(false),
        });
        thufur_svga_device::set_reporter(crate::collect);
        // SAFETY: The host and its VRAM outlive the device, which the machine
        // frees only at `quit`, and the host starts with its timers.
        let mut device = unsafe {
            Device::new(&Config {
                host: &*host,
                vram: host.vram.base,
                vram_bytes: VRAM_BYTES,
                ram_bytes: RAM_BYTES,
                #[cfg(target_os = "macos")]
                backend: &options.backend,
                memory_mb: options.memory_mb,
                display_count: options.displays,
                image_capacity: options.image_capacity,
                buffer_capacity: options.buffer_capacity,
                svga3: options.svga3,
                objects: options.objects,
                auto_resize: false,
            })
        }?;
        let fifo = device.fifo().len() as u64;
        {
            let mut pci = host.pci.lock().unwrap();
            if !options.svga3 {
                pci.bars[2].as_mut().unwrap().bytes = fifo;
            }
            if let Some(segment) = host.segment.lock().unwrap().as_ref() {
                pci.bars[1] = Some(Bar {
                    window: Window::Extension,
                    bytes: REGISTERS_BYTES,
                    flags: 0,
                });
                pci.bars[4] = Some(Bar {
                    window: Window::Segment,
                    bytes: segment.bytes.next_power_of_two(),
                    flags: 0xc,
                });
            }
        }
        device.reset();
        let machine = Arc::new(Self {
            device: Mutex::new(Some(device)),
            waiting: AtomicU64::new(0),
            host,
        });
        let thread = Arc::downgrade(&machine);
        let timers = Arc::clone(&machine.host.timers);
        thread::Builder::new()
            .name("device".into())
            .spawn(move || {
                while let Some(now) = timers.wait(None) {
                    let Some(machine) = thread.upgrade() else {
                        return;
                    };
                    while machine.waiting.load(Ordering::Acquire) != 0 {
                        thread::yield_now();
                    }
                    let _device = machine.device.lock().unwrap();
                    // SAFETY: The device lock is held.
                    unsafe { timers.run(now) };
                }
            })
            .expect("starting the device thread");
        Ok(machine)
    }

    pub fn hold(&self) -> Held<'_> {
        self.waiting.fetch_add(1, Ordering::AcqRel);
        let device = self.device.lock().unwrap();
        self.waiting.fetch_sub(1, Ordering::AcqRel);
        Held {
            machine: self,
            device,
        }
    }

    pub fn quit(&self) {
        self.host.timers.stop();
        self.device.lock().unwrap().take();
    }
}

impl Held<'_> {
    pub fn device(&mut self) -> &mut Device {
        self.device.as_mut().expect("a running device")
    }

    fn host(&self) -> &Host {
        &self.machine.host
    }

    pub fn port_read(&mut self, port: u64, bytes: usize) -> u64 {
        let pci = self.host().pci.lock().unwrap();
        match port {
            0xcf8 => u64::from(pci.address),
            0xcfc..=0xcff => {
                let offset = (pci.address & 0xfc) as usize + (port & 3) as usize;
                u64::from(pci.read(offset, bytes))
            }
            _ => {
                let decoded = pci.decode(port, true);
                drop(pci);
                match decoded {
                    Some((Window::Ports, offset)) => self.device().port_read(offset as u32),
                    _ => u64::MAX,
                }
            }
        }
    }

    pub fn port_write(&mut self, port: u64, value: u32, bytes: usize) {
        let mut pci = self.host().pci.lock().unwrap();
        match port {
            0xcf8 => pci.address = value,
            0xcfc..=0xcff => {
                let offset = (pci.address & 0xfc) as usize + (port & 3) as usize;
                pci.write(offset, value, bytes);
            }
            _ => {
                let decoded = pci.decode(port, true);
                drop(pci);
                if let Some((Window::Ports, offset)) = decoded {
                    self.device().port_write(offset as u32, value);
                }
            }
        }
    }

    pub fn memory_read(&mut self, mut address: u64, data: &mut [u8]) {
        let mut done = 0;
        while done < data.len() {
            let rest = &mut data[done..];
            let count = self.read_span(address, rest);
            address += count as u64;
            done += count;
        }
    }

    pub fn memory_write(&mut self, mut address: u64, mut data: &[u8]) {
        while !data.is_empty() {
            let count = self.write_span(address, data);
            address += count as u64;
            data = &data[count..];
        }
    }

    fn decode(&self, address: u64) -> Option<(Window, u64)> {
        self.host().pci.lock().unwrap().decode(address, false)
    }

    fn read_span(&mut self, address: u64, data: &mut [u8]) -> usize {
        let host: *const Host = self.host();
        // SAFETY: The host outlives the machine's borrow of its device.
        let host = unsafe { &*host };
        let bytes = data.len() as u64;
        if address < RAM_BYTES {
            let count = bytes.min(RAM_BYTES - address) as usize;
            host.ram.read(address, &mut data[..count]);
            return count;
        }
        match self.decode(address) {
            Some((Window::Vram, offset)) => {
                let count = bytes.min(PAGE - offset % PAGE) as usize;
                // SAFETY: The range stays within one page of guest memory.
                unsafe {
                    ptr::copy_nonoverlapping(host.vram_at(offset), data.as_mut_ptr(), count);
                }
                count
            }
            Some((Window::Segment, offset)) => {
                let segment = host.segment.lock().unwrap();
                let backed = segment.as_ref().filter(|segment| segment.pages.is_some());
                let Some(segment) = backed.filter(|segment| offset < segment.bytes) else {
                    data[0] = 0;
                    return 1;
                };
                let count = bytes.min(segment.bytes - offset) as usize;
                segment
                    .pages
                    .as_ref()
                    .unwrap()
                    .read(offset, &mut data[..count]);
                count
            }
            Some((Window::Fifo, offset)) => {
                let fifo = self.device().fifo();
                let count = data.len().min(fifo.len() - offset as usize);
                data[..count].copy_from_slice(&fifo[offset as usize..][..count]);
                count
            }
            Some((Window::Registers, offset)) => {
                let size = if data.len() >= 8 { 8 } else { 4 };
                let value = self.device().read(offset, size);
                let count = data.len().min(size as usize);
                data[..count].copy_from_slice(&value.to_le_bytes()[..count]);
                count
            }
            Some((Window::Extension, offset)) => {
                let io = host.segment.lock().unwrap().as_ref().map(|s| s.io);
                // SAFETY: The extension is attached and the device lock held.
                let value = io
                    .filter(|_| data.len() == 8)
                    .and_then(|io| unsafe { io.get(offset, 8) });
                let count = data.len().min(8);
                let value = value.unwrap_or(u64::MAX);
                data[..count].copy_from_slice(&value.to_le_bytes()[..count]);
                count
            }
            _ => {
                data[0] = 0;
                1
            }
        }
    }

    fn write_span(&mut self, address: u64, data: &[u8]) -> usize {
        let host: *const Host = self.host();
        // SAFETY: The host outlives the machine's borrow of its device.
        let host = unsafe { &*host };
        let bytes = data.len() as u64;
        if address < RAM_BYTES {
            let count = bytes.min(RAM_BYTES - address) as usize;
            host.ram.write(address, &data[..count]);
            return count;
        }
        match self.decode(address) {
            Some((Window::Vram, offset)) => {
                let count = bytes.min(PAGE - offset % PAGE) as usize;
                // SAFETY: The range stays within one page of guest memory.
                unsafe {
                    ptr::copy_nonoverlapping(data.as_ptr(), host.vram_at(offset), count);
                }
                host.mark_vram(offset, count as u64);
                count
            }
            Some((Window::Segment, offset)) => {
                let mut segment = host.segment.lock().unwrap();
                let backed = segment.as_mut().filter(|segment| segment.pages.is_some());
                let Some(segment) = backed.filter(|segment| offset < segment.bytes) else {
                    return 1;
                };
                let count = bytes.min(segment.bytes - offset) as usize;
                segment
                    .pages
                    .as_ref()
                    .unwrap()
                    .write(offset, &data[..count]);
                if segment.log {
                    segment.written.mark(offset, count as u64);
                }
                count
            }
            Some((Window::Fifo, offset)) => {
                let fifo = self.device().fifo();
                let count = data.len().min(fifo.len() - offset as usize);
                fifo[offset as usize..][..count].copy_from_slice(&data[..count]);
                count
            }
            Some((Window::Registers, offset)) => {
                let mut word = [0; 8];
                let size = if data.len() >= 8 { 8 } else { 4 };
                let count = data.len().min(size);
                word[..count].copy_from_slice(&data[..count]);
                self.device()
                    .write(offset, u64::from_le_bytes(word), size as u32);
                count
            }
            Some((Window::Extension, offset)) => {
                let io = host.segment.lock().unwrap().as_ref().map(|s| s.io);
                if let Some(io) = io.filter(|_| data.len() == 8) {
                    let value = u64::from_le_bytes(data.try_into().unwrap());
                    // SAFETY: The extension is attached and the device lock held.
                    unsafe { io.set(offset, value, 8) };
                }
                data.len().min(8)
            }
            _ => 1,
        }
    }

    pub fn off(&self, head: u32) -> bool {
        let heads = self.host().heads.lock().unwrap();
        heads.get(head as usize).is_some_and(|scanout| scanout.off)
    }

    pub fn frame(&self, head: u32) -> Option<(u32, u32, Vec<u8>)> {
        if let Some(frame) = self.host().leases.lock().unwrap().frame(head) {
            return Some(frame);
        }
        let heads = self.host().heads.lock().unwrap();
        let scanout = heads.get(head as usize)?;
        let (width, height) = (scanout.width, scanout.height);
        let mut rgb = Vec::with_capacity(width as usize * height as usize * 3);
        for row in 0..height as usize {
            for column in 0..width as usize {
                if scanout.pixels.is_null() {
                    rgb.extend_from_slice(&[0, 0, 0]);
                    continue;
                }
                // SAFETY: The library keeps `height` rows of `stride` bytes
                // valid until the next scanout, which the device lock excludes.
                let pixel = unsafe {
                    scanout
                        .pixels
                        .add(row * scanout.stride as usize + column * 4)
                        .cast::<u32>()
                        .read_unaligned()
                };
                rgb.extend_from_slice(&[(pixel >> 16) as u8, (pixel >> 8) as u8, pixel as u8]);
            }
        }
        Some((width, height, rgb))
    }

    pub fn pci(&self) -> Vec<u8> {
        self.host().pci.lock().unwrap().config.to_vec()
    }

    pub fn set_pci(&self, config: &[u8]) {
        self.host()
            .pci
            .lock()
            .unwrap()
            .config
            .copy_from_slice(config);
    }

    pub fn memory(&self) -> Vec<(*mut u8, u64)> {
        let host = self.host();
        let mut memory = vec![
            (host.ram.base, host.ram.bytes),
            (host.vram.base, host.vram.bytes),
        ];
        let segment = host.segment.lock().unwrap();
        if let Some(segment) = segment.as_ref()
            && let Some(pages) = &segment.pages
        {
            memory.push((pages.base, segment.bytes));
        }
        memory
    }
}

impl DirtySnapshot for Dirty {
    fn changed(&self, offset: u64, bytes: u64) -> bool {
        (offset / PAGE..(offset + bytes).div_ceil(PAGE)).any(|page| {
            let index = page.checked_sub(self.first).map(|index| index as usize);
            index.is_some_and(|index| self.written.get(index).copied().unwrap_or(false))
        })
    }
}

impl Services for Host {
    fn timers(&self) -> &Arc<Timers> {
        &self.timers
    }

    fn memory_enabled(&self) -> bool {
        self.master()
    }

    fn state_transfer_active(&self) -> bool {
        self.transferring.load(Ordering::Acquire)
    }

    fn restoring(&self) -> bool {
        self.restoring.load(Ordering::Acquire)
    }

    fn memory_access(&self, address: u64, access: Access<'_>, work: Option<&mut u32>) -> bool {
        if let Some(work) = work {
            *work += 1;
            if *work > WORK {
                return false;
            }
        }
        let bytes = access.bytes();
        let Some(at) = self.resolve(address, bytes) else {
            return false;
        };
        match access {
            Access::Check { .. } => {}
            // SAFETY: The resolved guest bytes outlive the call; guest
            // memory may change under the copy, as on hardware.
            Access::Read(data) => unsafe {
                ptr::copy_nonoverlapping(at, data.as_mut_ptr(), data.len())
            },
            Access::Write(data) => {
                // SAFETY: As for a read.
                unsafe { ptr::copy_nonoverlapping(data.as_ptr(), at, data.len()) };
                if let Some((base, ..)) = self.placed()
                    && address >= base
                {
                    self.mark_segment(address - base, bytes);
                }
            }
        }
        true
    }

    fn dma_access(&self, address: u64, access: Access<'_>) -> bool {
        self.master() && self.memory_access(address, access, None)
    }

    fn publish_fence(&self, address: u64, value: u64) -> bool {
        if !address.is_multiple_of(8) || !self.master() {
            return false;
        }
        let Some(at) = self.resolve(address, 8) else {
            return false;
        };
        // SAFETY: Eight aligned bytes of guest memory, which outlives the call.
        unsafe { AtomicU64::from_ptr(at.cast()) }.store(value, Ordering::Release);
        true
    }

    fn aperture_map(&self, pages: &[u64]) -> Result<(), &'static CStr> {
        let mut gart = Vec::new();
        for &page in pages {
            gart.push(match page {
                u64::MAX => None,
                page if !page.is_multiple_of(PAGE) => return Err(c"invalid GART page address"),
                page if self.resolve(page, PAGE).is_none() => {
                    return Err(c"GART pages must reference guest RAM");
                }
                page => Some(page),
            });
        }
        *self.gart.lock().unwrap() = gart;
        Ok(())
    }

    fn segment_span(&self, address: u64, bytes: u64) -> SegmentSpan {
        let span = |bytes, offset, segment| SegmentSpan {
            bytes,
            offset,
            segment,
        };
        match self.placed() {
            Some((base, size, _)) if (base..base + size).contains(&address) => {
                span(bytes.min(base + size - address), address - base, true)
            }
            Some((base, ..)) if address < base => span(bytes.min(base - address), 0, false),
            _ => span(bytes, 0, false),
        }
    }

    fn segment_dirty(&self, offset: u64, bytes: u64) {
        self.mark_segment(offset, bytes);
    }

    fn extension_attach(&self, bytes: u64, io: Mmio) {
        *self.segment.lock().unwrap() = Some(Segment {
            pages: None,
            io,
            bytes,
            log: false,
            written: Written::new(bytes),
        });
    }

    fn segment_attach(&self, pages: *mut u8, bytes: u64) -> bool {
        let mut segment = self.segment.lock().unwrap();
        let Some(segment) = segment.as_mut() else {
            return false;
        };
        segment.pages = Some(Pages { base: pages, bytes });
        true
    }

    fn extension_detach(&self) {
        self.segment.lock().unwrap().take();
    }

    /// RAM's identity is its guest address, as RAM has no aliases.
    fn page_identity(&self, address: u64, _: bool) -> Option<u64> {
        (address.is_multiple_of(PAGE) && self.master() && self.ram.contains(address, PAGE))
            .then_some(address)
    }

    fn segment_log(&self, enable: bool) {
        if let Some(segment) = self.segment.lock().unwrap().as_mut() {
            segment.log = enable;
        }
    }

    fn segment_dirty_range(&self, offset: u64, bytes: u64) -> MemoryRange {
        let segment = self.segment.lock().unwrap();
        let size = segment.as_ref().map_or(0, |segment| segment.bytes);
        let first = (offset / PAGE * PAGE).min(size);
        let last = offset
            .saturating_add(bytes)
            .next_multiple_of(PAGE)
            .min(size);
        MemoryRange {
            address: first,
            length: last.saturating_sub(first),
        }
    }

    fn segment_snapshot(&self, offset: u64, bytes: u64) -> Option<Box<dyn DirtySnapshot + '_>> {
        let mut segment = self.segment.lock().unwrap();
        let segment = segment.as_mut().filter(|_| bytes != 0)?;
        let (first, last) = (offset / PAGE, (offset + bytes - 1) / PAGE);
        let written: Vec<bool> = (first..=last)
            .map(|page| segment.written.take(page * PAGE, PAGE))
            .collect();
        written
            .iter()
            .any(|&page| page)
            .then(|| Box::new(Dirty { first, written }) as Box<dyn DirtySnapshot>)
    }

    /// Writes an MSI on each rise while it is enabled; the suites poll
    /// rather than take INTx.
    fn interrupt(&self, active: bool) {
        let msi = self.pci.lock().unwrap().msi();
        if let Some((address, data)) = msi
            && active
            && let Some(at) = self.resolve(address, 4)
        {
            // SAFETY: Four bytes of guest memory, which outlives the call.
            unsafe { at.cast::<u32>().write_unaligned(data) };
        }
    }

    fn bar_address(&self, bar: u32) -> u64 {
        let pci = self.pci.lock().unwrap();
        if bar == 4 {
            pci.programmed(4)
        } else {
            pci.decoded(bar as usize)
        }
    }

    fn vram_dirty(&self, offset: u64, bytes: u64) {
        self.mark_vram(offset, bytes);
    }

    fn vram_written(&self, offset: u64, bytes: u64) -> bool {
        self.vram_written.lock().unwrap().take(offset, bytes)
    }

    /// The test host has no VGA core.
    fn vga_active(&self, _: bool, _: bool) {}

    fn vga_update(&self) {}

    fn scanout(&self, index: u32, scanout: &Scanout) {
        let mut heads = self.heads.lock().unwrap();
        let index = index as usize;
        if heads.len() <= index {
            heads.resize_with(index + 1, Scanout::default);
        }
        heads[index] = *scanout;
        drop(heads);
        self.leases.lock().unwrap().leave(index as u32);
    }

    fn scanout_update(&self, head: u32, _: u32, _: u32, _: u32, _: u32) {
        self.leases.lock().unwrap().leave(head);
    }

    fn shown(&self, head: u32) -> Scanout {
        self.heads
            .lock()
            .unwrap()
            .get(head as usize)
            .copied()
            .unwrap_or_default()
    }

    fn lease_acquire(&self, head: u32, width: u32, height: u32) -> Option<NonNull<c_void>> {
        let mut leases = self.leases.lock().unwrap();
        leases
            .acquire(head, width, height)
            .and_then(|lease| NonNull::new(lease.cast_mut()))
    }

    fn lease_publish(&self, head: u32, lease: NonNull<c_void>) {
        self.leases.lock().unwrap().publish(head, lease.as_ptr());
    }

    fn lease_release(&self, head: u32, lease: NonNull<c_void>) {
        self.leases.lock().unwrap().release(head, lease.as_ptr());
    }

    fn cursor_shape(&self, head: u32, image: &CursorImage) {
        if head == 0 {
            let size = [image.width, image.height, image.hot_x, image.hot_y];
            *self.cursor.lock().unwrap() = Some((size, image.pixels().to_vec()));
        }
    }

    fn cursor_position(&self, head: u32, x: i32, y: i32, visible: bool) {
        if head == 0 {
            *self.pointer.lock().unwrap() = Some((x, y, visible));
        }
    }
}
