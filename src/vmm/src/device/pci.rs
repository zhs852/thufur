//! PCI configuration access, the type-0 endpoint and the catalog's PCI
//! devices. Every host bridge, ECAM on ARM64 and the port mechanisms of the
//! x86 chipsets, reaches functions through [`Function`]; an [`Endpoint`]
//! decodes its BARs onto the machine's buses and gives its device a [`Link`]
//! for INTx, or MSI-X where the board delivers messages, and a [`Dma`]
//! handle that refuses guest memory without bus mastering. A [`PciDevice`]
//! builds itself from that [`Context`], and a board's [`PciBus`] places it at
//! a slot of bus 0 with its saved state.
pub mod msix;

use super::reply;
use crate::{
    Result,
    bus::{Bus, Device},
    clock::Clock,
    irq::{Line, Msi},
    memory::{Bytes, GuestAddress, Memory},
    snapshot::{self, Snapshot},
    tree::{Saved, Section, Tree},
};
use serde::{Deserialize, Serialize};
use std::sync::{
    Arc, Mutex, Weak,
    atomic::{AtomicBool, Ordering},
};
use vm_memory::{ByteValued, GuestMemoryError};

const COMMAND_IO: u16 = 1 << 0;
const COMMAND_MEMORY: u16 = 1 << 1;
const COMMAND_MASTER: u16 = 1 << 2;
const COMMAND_INTX_DISABLE: u16 = 1 << 10;
const STATUS_INTERRUPT: u16 = 1 << 3;
const STATUS_CAPABILITIES: u16 = 1 << 4;
/// Where the first capability, MSI-X where a function has it, sits.
const CAPABILITIES: u16 = 0x40;
const BARS: usize = 6;

/// A PCI function's configuration space. Accesses stay within one aligned
/// dword of the 4 KiB space.
pub trait Function: Send + Sync {
    fn read_config(&self, offset: u16, data: &mut [u8]);
    fn write_config(&self, offset: u16, data: &[u8]);
}

/// A function's device-specific configuration registers from 0x40 to 0xff,
/// read and written a dword at a time; `mask` holds the bits a write changes.
pub trait Vendor: Send + Sync {
    fn read_vendor(&self, offset: u16) -> u32;
    fn write_vendor(&self, offset: u16, value: u32, mask: u32);
}

/// The functions of bus 0 by device and function number.
#[derive(Clone)]
pub struct Slots(Vec<Option<Arc<dyn Function>>>);

impl Default for Slots {
    fn default() -> Self {
        Self(vec![None; 256])
    }
}

impl Slots {
    pub fn insert(&mut self, device: u8, function: u8, value: Arc<dyn Function>) {
        self.0[usize::from(device) << 3 | usize::from(function & 7)] = Some(value);
    }

    fn taken(&self, device: u8) -> bool {
        self.0[usize::from(device) << 3..][..8]
            .iter()
            .any(Option::is_some)
    }

    fn get(&self, bus: u64, devfn: u64) -> Option<&dyn Function> {
        if bus == 0 {
            self.0.get(devfn as usize)?.as_deref()
        } else {
            None
        }
    }
}

/// PCIe enhanced configuration access: one 4 KiB page per function.
pub struct Ecam(pub Slots);

impl Device for Ecam {
    fn read(&self, offset: u64, data: &mut [u8]) {
        match self.0.get(offset >> 20, offset >> 12 & 0xff) {
            Some(function) => function.read_config((offset & 0xfff) as u16, data),
            // Absent functions read as all ones.
            None => data.fill(0xff),
        }
    }

    fn write(&self, offset: u64, data: &[u8]) {
        if let Some(function) = self.0.get(offset >> 20, offset >> 12 & 0xff) {
            function.write_config((offset & 0xfff) as u16, data);
        }
    }
}

/// The PC's configuration mechanism: an address at port 0xcf8 and a data
/// window at 0xcfc; a byte access to 0xcf9 is the chipset's reset control.
pub struct ConfigPorts {
    slots: Slots,
    address: Mutex<u32>,
    reset: Box<dyn Fn() + Send + Sync>,
}

/// The ports' base and size, and the reset control's request.
pub const CONFIG_PORTS: u64 = 0xcf8;
pub const CONFIG_PORTS_SIZE: u64 = 8;
const RESET_CONTROL: u64 = 1;
const RESET_REQUEST: u8 = 1 << 2;
const ENABLE: u32 = 1 << 31;

impl ConfigPorts {
    /// The function and register the address selects with an access at
    /// `offset` of the data window.
    fn selected(&self, offset: u64) -> Option<(&dyn Function, u16)> {
        let address = *self.address.lock().unwrap();
        if address & ENABLE == 0 {
            return None;
        }
        let bus = u64::from(address >> 16 & 0xff);
        let function = self.slots.get(bus, u64::from(address >> 8 & 0xff))?;
        Some((function, (address & 0xfc) as u16 + (offset as u16 & 3)))
    }
}

impl Device for ConfigPorts {
    fn read(&self, offset: u64, data: &mut [u8]) {
        match offset {
            0 if data.len() == 4 => reply(data, (*self.address.lock().unwrap()).into()),
            4.. => match self.selected(offset) {
                Some((function, register)) => function.read_config(register, data),
                None => data.fill(0xff),
            },
            _ => data.fill(0),
        }
    }

    fn write(&self, offset: u64, data: &[u8]) {
        match offset {
            0 if data.len() == 4 => {
                *self.address.lock().unwrap() = super::value(data) as u32;
            }
            RESET_CONTROL if data.len() == 1 => {
                if data[0] & RESET_REQUEST != 0 {
                    (self.reset)();
                }
            }
            4.. => {
                if let Some((function, register)) = self.selected(offset) {
                    function.write_config(register, data);
                }
            }
            _ => {}
        }
    }
}

/// The host bridge at 00:00.0, with no BARs or capabilities. Its IDs are the
/// generic PCIe host bridge's, which installed guests already know.
pub struct HostBridge;

impl Function for HostBridge {
    fn read_config(&self, offset: u16, data: &mut [u8]) {
        let dword: u32 = match offset & !3 {
            0x00 => 0x0008_1b36,
            // Bridge, host bridge.
            0x08 => 0x0600_0000,
            0x2c => 0x1100_1af4,
            _ => 0,
        };
        reply(data, u64::from(dword) >> (8 * (offset & 3)));
    }

    fn write_config(&self, _: u16, _: &[u8]) {}
}

/// Ports of an architecture without port I/O, forwarded from an MMIO window.
pub struct PortWindow(pub Arc<Bus>);

impl Device for PortWindow {
    fn read(&self, offset: u64, data: &mut [u8]) {
        if !self.0.view().read(offset, data) {
            data.fill(0xff);
        }
    }

    fn write(&self, offset: u64, data: &[u8]) {
        self.0.view().write(offset, data);
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Bar {
    Memory32(u64),
    /// Prefetchable memory below 4 GiB.
    Prefetch32(u64),
    Memory64(u64),
    /// Prefetchable 64-bit memory.
    Prefetch64(u64),
    Io(u64),
}

impl Bar {
    fn size(self) -> u64 {
        match self {
            Self::Memory32(size)
            | Self::Prefetch32(size)
            | Self::Memory64(size)
            | Self::Prefetch64(size)
            | Self::Io(size) => size,
        }
    }

    fn flags(self) -> u64 {
        match self {
            Self::Memory32(_) => 0,
            Self::Prefetch32(_) => 0b1000,
            Self::Memory64(_) => 0b100,
            Self::Prefetch64(_) => 0b1100,
            Self::Io(_) => 1,
        }
    }

    fn wide(self) -> bool {
        matches!(self, Self::Memory64(_) | Self::Prefetch64(_))
    }
}

/// What a BAR decodes: registers the bus traps, or memory the guest maps
/// directly, whose unmapped parts the bus may trap.
#[derive(Clone)]
pub enum Window {
    Registers(Arc<dyn Device>),
    Memory(Arc<dyn Placed>),
}

/// Windows by BAR number. A 64-bit BAR reserves the next slot as well.
pub type Bars = [Option<(Bar, Window)>; BARS];

pub(super) fn register_bars<const N: usize>(entries: [(usize, Bar, Arc<dyn Device>); N]) -> Bars {
    let mut bars = Bars::default();
    for (slot, bar, device) in entries {
        bars[slot] = Some((bar, Window::Registers(device)));
    }
    bars
}

/// Memory a BAR maps into the guest, placed at the BAR's address while it
/// decodes and removed otherwise.
pub trait Placed: Send + Sync {
    /// Maps the window at `address`, or removes it; an address another
    /// region holds fails.
    fn place(&self, address: Option<u64>) -> Result<()>;

    /// What serves the window's parts that are not mapped, which the bus
    /// traps; none leaves them to master abort.
    fn trapped(&self) -> Option<Arc<dyn Device>> {
        None
    }
}

/// VMware's PCI vendor.
pub const VMWARE: u16 = 0x15ad;

#[derive(Clone, Copy)]
pub struct Identity {
    pub vendor: u16,
    pub device: u16,
    pub revision: u8,
    /// Class, subclass and programming interface.
    pub class: u32,
    pub subsystem_vendor: u16,
    pub subsystem: u16,
}

/// What a device behind an [`Endpoint`] sees of its bus.
pub struct Link {
    line: Box<dyn Line>,
    vectors: Option<Arc<msix::Vectors>>,
    state: Mutex<LinkState>,
    /// The command register's bus master enable, which DMA reads.
    master: AtomicBool,
}

#[derive(Default)]
struct LinkState {
    command: u16,
    level: bool,
}

impl Link {
    /// A link driving `line`, the function's INTx, or the MSI-X `vectors`
    /// of a function that has them while the guest has enabled them.
    pub fn new(line: Box<dyn Line>, vectors: Option<Arc<msix::Vectors>>) -> Arc<Self> {
        Arc::new(Self {
            line,
            vectors,
            state: Mutex::default(),
            master: AtomicBool::new(false),
        })
    }

    /// Whether the function may master the bus, as DMA requires.
    pub fn master(&self) -> bool {
        self.master.load(Ordering::Acquire)
    }

    /// Whether the guest has enabled MSI-X, so that the device signals
    /// each of its interrupts with [`Link::message`] instead of INTx.
    pub fn messages(&self) -> bool {
        self.vectors
            .as_ref()
            .is_some_and(|vectors| vectors.enabled())
    }

    pub fn message(&self, vector: u16) {
        if let Some(vectors) = &self.vectors {
            vectors.notify(vector, self.master());
        }
    }

    /// Drives INTx, which the command register can disable, as MSI-X does.
    pub fn interrupt(&self, level: bool) {
        let mut state = self.state.lock().unwrap();
        state.level = level;
        self.drive(&state);
    }

    fn drive(&self, state: &LinkState) {
        let enabled = state.command & COMMAND_INTX_DISABLE == 0 && !self.messages();
        self.line.set(state.level && enabled);
    }

    fn set_command(&self, command: u16) {
        let mut state = self.state.lock().unwrap();
        state.command = command;
        self.master
            .store(command & COMMAND_MASTER != 0, Ordering::Release);
        self.drive(&state);
    }

    /// Drives INTx again after MSI-X was turned on or off.
    fn refresh(&self) {
        self.drive(&self.state.lock().unwrap());
    }
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub struct State {
    command: u16,
    addresses: [u64; BARS],
    line: u8,
    cache_line: u8,
    latency: u8,
    /// The expansion ROM's register: its address and enable bit.
    rom: u32,
    vectors: Option<msix::State>,
}

/// A type-0 function with memory and I/O BARs and INTA.
pub struct Endpoint {
    identity: Identity,
    bars: Bars,
    extra: Extra,
    /// The buses hold the endpoint through its configuration space.
    mmio: Weak<Bus>,
    pio: Weak<Bus>,
    link: Arc<Link>,
    state: Mutex<EndpointState>,
}

/// What sets a function apart beyond its identity and BARs.
#[derive(Clone)]
pub struct Extra {
    /// INTA to INTD as 1 to 4, or 0 for none.
    pub pin: u8,
    /// Whether the slot holds further functions.
    pub multifunction: bool,
    pub vendor: Option<Arc<dyn Vendor>>,
    /// Whether the vendor area holds a capability list from 0x40.
    pub capabilities: bool,
    pub rom: Option<Arc<Rom>>,
}

pub struct Rom(pub Vec<u8>);

impl Rom {
    fn size(&self) -> u64 {
        (self.0.len() as u64).next_power_of_two().max(0x800)
    }
}

impl Device for Rom {
    fn read(&self, offset: u64, data: &mut [u8]) {
        for (at, byte) in (offset as usize..).zip(data) {
            *byte = self.0.get(at).copied().unwrap_or(0xff);
        }
    }

    fn write(&self, _: u64, _: &[u8]) {}
}

impl Default for Extra {
    fn default() -> Self {
        Self {
            pin: 1,
            multifunction: false,
            vendor: None,
            capabilities: false,
            rom: None,
        }
    }
}

struct EndpointState {
    saved: State,
    /// Windows on the buses, by BAR.
    mapped: [Option<(bool, u64)>; BARS],
    /// Where the expansion ROM decodes.
    rom: Option<u64>,
}

impl Endpoint {
    /// The device behind the endpoint holds `link`.
    pub fn new(
        identity: Identity,
        bars: Bars,
        extra: Extra,
        mmio: &Arc<Bus>,
        pio: &Arc<Bus>,
        link: Arc<Link>,
    ) -> Arc<Self> {
        Arc::new(Self {
            identity,
            bars,
            extra,
            mmio: Arc::downgrade(mmio),
            pio: Arc::downgrade(pio),
            link,
            state: Mutex::new(EndpointState {
                saved: State::default(),
                mapped: [None; BARS],
                rom: None,
            }),
        })
    }

    pub fn address(&self, index: usize) -> u64 {
        let state = self.state.lock().unwrap();
        state.mapped[index].map_or(0, |(_, base)| base)
    }

    /// Moves each BAR's window to where the command register and its address
    /// place it now. Every window that moves comes down first, so that two
    /// trading places do not meet. A window that cannot go where it should,
    /// because another is still there while the guest moves its BARs one at
    /// a time, stays down and goes up at the next change.
    fn remap(&self, state: &mut EndpointState) {
        let (Some(mmio), Some(pio)) = (self.mmio.upgrade(), self.pio.upgrade()) else {
            return;
        };
        let wanted: [Option<(bool, u64)>; BARS] = std::array::from_fn(|index| {
            let (bar, _) = self.bars[index].as_ref()?;
            let io = matches!(bar, Bar::Io(_));
            let enabled = state.saved.command & if io { COMMAND_IO } else { COMMAND_MEMORY } != 0;
            let address = state.saved.addresses[index];
            (enabled && address != 0).then_some((io, address))
        });
        let bus = |io: bool| if io { &pio } else { &mmio };
        for (index, bar) in self.bars.iter().enumerate() {
            let Some((_, window)) = bar else { continue };
            if state.mapped[index] == wanted[index] {
                continue;
            }
            let Some((io, base)) = state.mapped[index].take() else {
                continue;
            };
            let trapped = match window {
                Window::Registers(_) => true,
                Window::Memory(memory) => {
                    let _ = memory.place(None);
                    memory.trapped().is_some()
                }
            };
            if trapped {
                bus(io).remove(base).expect("mapped BAR window");
            }
        }
        for (index, bar) in self.bars.iter().enumerate() {
            let (Some((bar, window)), Some((io, base))) = (bar, wanted[index]) else {
                continue;
            };
            if state.mapped[index].is_some() {
                continue;
            }
            let placed = match window {
                Window::Registers(device) => {
                    bus(io).insert(base, bar.size(), Arc::clone(device)).is_ok()
                }
                Window::Memory(memory) => {
                    memory.place(Some(base)).is_ok()
                        && memory.trapped().is_none_or(|device| {
                            let inserted = bus(io).insert(base, bar.size(), device).is_ok();
                            if !inserted {
                                let _ = memory.place(None);
                            }
                            inserted
                        })
                }
            };
            if placed {
                state.mapped[index] = wanted[index];
            }
        }
        if let Some(rom) = &self.extra.rom {
            let enabled = state.saved.command & COMMAND_MEMORY != 0 && state.saved.rom & 1 != 0;
            let address = u64::from(state.saved.rom & !1);
            let wanted = (enabled && address != 0).then_some(address);
            if wanted != state.rom {
                if let Some(base) = state.rom.take() {
                    mmio.remove(base).expect("mapped ROM window");
                }
                if let Some(base) = wanted
                    && mmio.insert(base, rom.size(), Arc::clone(rom) as _).is_ok()
                {
                    state.rom = wanted;
                }
            }
        }
    }

    fn read_dword(&self, offset: u16) -> u32 {
        let state = &self.state.lock().unwrap().saved;
        let identity = &self.identity;
        let listed = self.link.vectors.is_some() || self.extra.capabilities;
        let bar = |index: usize| -> u64 {
            match &self.bars[index] {
                Some((bar, _)) => state.addresses[index] | bar.flags(),
                // The upper half of the 64-bit BAR before it.
                None if index > 0
                    && self.bars[index - 1].as_ref().is_some_and(|(b, _)| b.wide()) =>
                {
                    state.addresses[index - 1] >> 32
                }
                None => 0,
            }
        };
        match offset {
            0x00 => u32::from(identity.device) << 16 | u32::from(identity.vendor),
            0x04 => {
                let level = self.link.state.lock().unwrap().level;
                let status = if level { STATUS_INTERRUPT } else { 0 }
                    | if listed { STATUS_CAPABILITIES } else { 0 };
                u32::from(status) << 16 | u32::from(state.command)
            }
            0x08 => identity.class << 8 | u32::from(identity.revision),
            0x0c => {
                let header = u32::from(self.extra.multifunction) << 23;
                header | u32::from(state.latency) << 8 | u32::from(state.cache_line)
            }
            0x10..0x28 => bar(usize::from(offset - 0x10) / 4) as u32,
            0x2c => u32::from(identity.subsystem) << 16 | u32::from(identity.subsystem_vendor),
            0x30 => state.rom,
            0x34 if listed => CAPABILITIES.into(),
            0x3c => u32::from(self.extra.pin) << 8 | u32::from(state.line),
            CAPABILITIES..0x4c if let Some(vectors) = &self.link.vectors => {
                vectors.read_capability(offset - CAPABILITIES)
            }
            0x40..0x100 => match &self.extra.vendor {
                Some(vendor) => vendor.read_vendor(offset),
                None => 0,
            },
            _ => 0,
        }
    }

    fn write_dword(&self, offset: u16, value: u32, mask: u32) {
        if let Some(vectors) = &self.link.vectors
            && (CAPABILITIES..0x4c).contains(&offset)
        {
            vectors.write_capability(offset - CAPABILITIES, value, mask);
            self.link.refresh();
            return;
        }
        if (0x40..0x100).contains(&offset) {
            if let Some(vendor) = &self.extra.vendor {
                vendor.write_vendor(offset, value, mask);
            }
            return;
        }
        let mut state = self.state.lock().unwrap();
        let merged = |old: u32| old & !mask | value & mask;
        match offset {
            0x04 => {
                let command = merged(u32::from(state.saved.command)) as u16
                    & (COMMAND_IO | COMMAND_MEMORY | COMMAND_MASTER | COMMAND_INTX_DISABLE);
                state.saved.command = command;
                self.link.set_command(command);
                self.remap(&mut state);
            }
            0x0c => {
                let old = u32::from(state.saved.latency) << 8 | u32::from(state.saved.cache_line);
                let new = merged(old);
                state.saved.cache_line = new as u8;
                state.saved.latency = (new >> 8) as u8;
            }
            0x10..0x28 => {
                let index = usize::from(offset - 0x10) / 4;
                let (index, high) = match &self.bars[index] {
                    Some(_) => (index, false),
                    None if index > 0
                        && self.bars[index - 1].as_ref().is_some_and(|(b, _)| b.wide()) =>
                    {
                        (index - 1, true)
                    }
                    None => return,
                };
                let bar = self.bars[index].as_ref().unwrap().0;
                let address = &mut state.saved.addresses[index];
                *address = if high {
                    *address & 0xffff_ffff | u64::from(merged((*address >> 32) as u32)) << 32
                } else {
                    *address & !0xffff_ffff | u64::from(merged(*address as u32))
                };
                // Sizing: the bits below the BAR's size read as zero.
                *address &= !(bar.size() - 1);
                if !bar.wide() {
                    *address &= 0xffff_ffff;
                }
                self.remap(&mut state);
            }
            0x30 => {
                if let Some(rom) = &self.extra.rom {
                    state.saved.rom = merged(state.saved.rom) & (!(rom.size() as u32 - 1) | 1);
                    self.remap(&mut state);
                }
            }
            0x3c => state.saved.line = merged(u32::from(state.saved.line)) as u8,
            _ => {}
        }
    }
}

impl Function for Endpoint {
    fn read_config(&self, offset: u16, data: &mut [u8]) {
        let dword = self.read_dword(offset & !3);
        reply(data, u64::from(dword) >> (8 * (offset & 3)));
    }

    fn write_config(&self, offset: u16, data: &[u8]) {
        let shift = 8 * u32::from(offset & 3);
        let value = (super::value(data) as u32) << shift;
        let mask = (u64::MAX >> (64 - 8 * data.len()) << shift) as u32;
        self.write_dword(offset & !3, value, mask);
    }
}

impl Snapshot for Endpoint {
    type State = State;

    fn save(&self) -> State {
        State {
            vectors: self.link.vectors.as_ref().map(|vectors| vectors.save()),
            ..self.state.lock().unwrap().saved.clone()
        }
    }

    fn restore(&self, saved: State) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        if let (Some(vectors), Some(restored)) = (&self.link.vectors, saved.vectors.clone()) {
            vectors.restore(restored);
        }
        self.link.set_command(saved.command);
        state.saved = saved;
        self.remap(&mut state);
        Ok(())
    }
}

/// A function's address space for DMA: guest RAM, reached only while the
/// function may master the bus.
#[derive(Clone)]
pub struct Dma {
    memory: Memory,
    link: Arc<Link>,
    /// Told of each write, for a backend that must notice them.
    watch: Option<Watch>,
}

/// What a machine's backend hears of device writes to guest memory.
pub type Watch = Arc<dyn Fn(u64, u64) + Send + Sync>;

impl Dma {
    pub fn new(memory: Memory, link: Arc<Link>) -> Self {
        Self {
            memory,
            link,
            watch: None,
        }
    }

    fn wrote(&self, address: GuestAddress, bytes: usize) {
        if let Some(watch) = &self.watch {
            watch(address.0, bytes as u64);
        }
    }

    fn gate(&self, address: GuestAddress) -> std::result::Result<&Memory, GuestMemoryError> {
        match self.link.master() {
            true => Ok(&self.memory),
            false => Err(GuestMemoryError::InvalidGuestAddress(address)),
        }
    }

    pub fn read_obj<T: ByteValued>(
        &self,
        address: GuestAddress,
    ) -> std::result::Result<T, GuestMemoryError> {
        self.gate(address)?.read_obj(address)
    }

    pub fn write_obj<T: ByteValued>(
        &self,
        value: T,
        address: GuestAddress,
    ) -> std::result::Result<(), GuestMemoryError> {
        self.gate(address)?.write_obj(value, address)?;
        self.wrote(address, size_of::<T>());
        Ok(())
    }

    pub fn read_slice(
        &self,
        data: &mut [u8],
        address: GuestAddress,
    ) -> std::result::Result<(), GuestMemoryError> {
        self.gate(address)?.read_slice(data, address)
    }

    pub fn write_slice(
        &self,
        data: &[u8],
        address: GuestAddress,
    ) -> std::result::Result<(), GuestMemoryError> {
        self.gate(address)?.write_slice(data, address)?;
        self.wrote(address, data.len());
        Ok(())
    }
}

/// What a PCI device builds itself from: its DMA address space, its link
/// and the virtual clock, and guest RAM itself only for a device that maps
/// RAM ([`PciDevice::MAPS_RAM`]).
pub struct Context {
    pub dma: Dma,
    pub link: Arc<Link>,
    pub clock: Arc<Clock>,
    pub ram: Option<Memory>,
}

/// A PCI catalog entry: a type-0 function a board places at a slot of its
/// PCI bus, whichever board that is.
pub trait PciDevice: Send + Sync + Sized + 'static {
    type Options;
    const IDENTITY: Identity;
    /// Whether the device maps guest RAM pages into its BARs, which only the
    /// display adapter's library does: it receives RAM itself and must check
    /// bus mastering on every use.
    const MAPS_RAM: bool = false;
    /// Its interrupt pin, INTA to INTD as 1 to 4, or 0 for none.
    const PIN: u8 = 1;
    /// Whether it is function 0 of a slot with further functions.
    const MULTIFUNCTION: bool = false;
    /// Its MSI-X structures, which it offers on a board that delivers
    /// messages.
    const MSIX: Option<msix::Layout> = None;
    /// Whether its [`PciDevice::vendor`] area starts a capability list at
    /// 0x40, which MSI-X's would take.
    const CAPABILITIES: bool = false;

    fn build(context: Context, options: Self::Options) -> Result<Arc<Self>>;

    fn identity(&self) -> Identity {
        Self::IDENTITY
    }

    fn multifunction(&self) -> bool {
        Self::MULTIFUNCTION
    }

    fn vendor(self: &Arc<Self>) -> Option<Arc<dyn Vendor>> {
        None
    }

    fn rom(&self) -> Option<Arc<Rom>> {
        None
    }

    fn bars(self: &Arc<Self>) -> Bars {
        Bars::default()
    }

    fn section(self: &Arc<Self>) -> Arc<dyn Section>;

    /// Called once its endpoint exists, before the guest runs.
    fn attached(self: &Arc<Self>, _endpoint: &Arc<Endpoint>) {}
}

/// A function's section: its configuration, then its device's state, which
/// a restore applies in that order so the device drives its line through
/// the restored command register.
struct FunctionSection {
    endpoint: Arc<Endpoint>,
    device: Arc<dyn Section>,
}

pub(crate) fn function_path(bus: &str, slot: u8, function: u8) -> String {
    format!("{bus}/{slot:02x}.{function}")
}

pub(crate) fn split_state(state: &[u8]) -> Result<(State, &[u8])> {
    snapshot::decode(state)
}

impl Section for FunctionSection {
    fn save(&self) -> Result<Saved<'_>> {
        let mut saved = self.device.save()?;
        saved.state = snapshot::encode(&(self.endpoint.save(), saved.state))?;
        Ok(saved)
    }

    fn restore(&self, state: &[u8], memory: &mut dyn FnMut(&Memory) -> Result<()>) -> Result<()> {
        let (endpoint, device) = split_state(state)?;
        self.endpoint.restore(endpoint)?;
        self.device.restore(device, memory)
    }
}

/// A function's INTx line by its slot and pin.
type Intx<'a> = Box<dyn Fn(u8, u8) -> Result<Box<dyn Line>> + 'a>;

/// A board's PCI bus 0 while it is populated: the slots, the buses BARs
/// decode onto, guest RAM, and how each slot's INTA reaches the interrupt
/// controller.
pub struct PciBus<'a> {
    pub path: String,
    slots: Slots,
    mmio: Arc<Bus>,
    pio: Arc<Bus>,
    ram: Memory,
    clock: Arc<Clock>,
    intx: Intx<'a>,
    watch: Option<Watch>,
    msi: Option<Arc<dyn Msi>>,
}

impl<'a> PciBus<'a> {
    pub fn new(
        path: String,
        mmio: &Arc<Bus>,
        pio: &Arc<Bus>,
        ram: &Memory,
        clock: &Arc<Clock>,
        intx: impl Fn(u8) -> Result<Box<dyn Line>> + 'a,
    ) -> Self {
        let mut bus = Self::bare(path, mmio, pio, ram, clock, move |slot, _| intx(slot));
        bus.slots.insert(0, 0, Arc::new(HostBridge));
        bus
    }

    /// A bus whose board places its own host bridge, and whose `intx` takes
    /// a function's slot and pin, 0 for INTA.
    pub fn bare(
        path: String,
        mmio: &Arc<Bus>,
        pio: &Arc<Bus>,
        ram: &Memory,
        clock: &Arc<Clock>,
        intx: impl Fn(u8, u8) -> Result<Box<dyn Line>> + 'a,
    ) -> Self {
        Self {
            path,
            slots: Slots::default(),
            mmio: Arc::clone(mmio),
            pio: Arc::clone(pio),
            ram: ram.clone(),
            clock: Arc::clone(clock),
            intx: Box::new(intx),
            watch: None,
            msi: None,
        }
    }

    /// Tells `watch` of every DMA write of the devices attached from now on.
    pub fn watch(&mut self, watch: Watch) {
        self.watch = Some(watch);
    }

    /// Delivers the MSI-X messages of the devices attached from now on to
    /// `msi`; without it they have INTx alone.
    pub fn messages(&mut self, msi: Arc<dyn Msi>) {
        self.msi = Some(msi);
    }

    pub fn free(&self, slot: u8) -> bool {
        slot < 32 && !self.slots.taken(slot)
    }

    pub fn attach<D: PciDevice>(
        &mut self,
        tree: &mut Tree,
        slot: u8,
        options: D::Options,
    ) -> Result<Arc<D>> {
        if !self.free(slot) {
            return Err(crate::Error::Config(format!(
                "PCI slot {slot} is taken or absent"
            )));
        }
        self.attach_function::<D>(tree, slot, 0, options)
    }

    pub fn attach_function<D: PciDevice>(
        &mut self,
        tree: &mut Tree,
        slot: u8,
        function: u8,
        options: D::Options,
    ) -> Result<Arc<D>> {
        let pin = D::PIN.saturating_sub(1);
        let vectors = D::MSIX
            .zip(self.msi.clone())
            .map(|(layout, msi)| msix::Vectors::new(layout, msi));
        let link = Link::new((self.intx)(slot, pin)?, vectors.clone());
        let mut dma = Dma::new(self.ram.clone(), Arc::clone(&link));
        dma.watch.clone_from(&self.watch);
        let context = Context {
            dma,
            link: Arc::clone(&link),
            clock: Arc::clone(&self.clock),
            ram: D::MAPS_RAM.then(|| self.ram.clone()),
        };
        let device = D::build(context, options)?;
        let extra = Extra {
            pin: D::PIN,
            multifunction: device.multifunction(),
            vendor: device.vendor(),
            capabilities: D::CAPABILITIES,
            rom: device.rom(),
        };
        let mut bars = device.bars();
        // The table and pending bits answer in their BAR.
        if let Some(vectors) = vectors {
            let bar = &mut bars[usize::from(vectors.layout().bar)];
            if let Some((_, window)) = bar {
                *window = Window::Registers(vectors);
            }
        }
        let endpoint = Endpoint::new(device.identity(), bars, extra, &self.mmio, &self.pio, link);
        device.attached(&endpoint);
        self.slots
            .insert(slot, function, Arc::clone(&endpoint) as _);
        let section = FunctionSection {
            endpoint,
            device: device.section(),
        };
        let path = function_path(&self.path, slot, function);
        tree.add(path, Arc::new(section))?;
        Ok(device)
    }

    /// The configuration space of every function, for the host bridge.
    pub fn finish(self) -> Ecam {
        Ecam(self.slots)
    }

    /// The PC's configuration ports over every function; `reset` runs when
    /// the guest asks through the reset control.
    pub fn finish_ports(self, reset: impl Fn() + Send + Sync + 'static) -> ConfigPorts {
        ConfigPorts {
            slots: self.slots,
            address: Mutex::default(),
            reset: Box::new(reset),
        }
    }

    /// The enhanced configuration window, beside the ports.
    pub fn ecam(&self) -> Ecam {
        Ecam(self.slots.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    struct Quiet;

    impl Line for Quiet {
        fn set(&self, _: bool) {}
    }

    /// A window that, as the VM's memory map does, refuses an address
    /// another holds.
    struct Region {
        map: Arc<Mutex<HashMap<u64, usize>>>,
        id: usize,
        at: Mutex<Option<u64>>,
    }

    impl Placed for Region {
        fn place(&self, address: Option<u64>) -> Result<()> {
            let mut map = self.map.lock().unwrap();
            if let Some(old) = self.at.lock().unwrap().take() {
                map.remove(&old);
            }
            if let Some(address) = address {
                if map.contains_key(&address) {
                    return Err(crate::Error::Config("overlap".into()));
                }
                map.insert(address, self.id);
                *self.at.lock().unwrap() = Some(address);
            }
            Ok(())
        }
    }

    /// Windows XP moves an adapter's BARs one at a time, the second onto
    /// the first's address before the first leaves: both end where the
    /// guest put them.
    #[test]
    fn bars_trading_addresses_both_end_mapped() {
        let map = Arc::default();
        let region = |id| {
            Arc::new(Region {
                map: Arc::clone(&map),
                id,
                at: Mutex::default(),
            })
        };
        let (first, second) = (region(0), region(1));
        let mut bars = Bars::default();
        bars[0] = Some((Bar::Memory32(0x1000), Window::Memory(first.clone())));
        bars[1] = Some((Bar::Memory32(0x1000), Window::Memory(second.clone())));
        let identity = Identity {
            vendor: 0,
            device: 0,
            revision: 0,
            class: 0,
            subsystem_vendor: 0,
            subsystem: 0,
        };
        let (mmio, pio) = (Arc::default(), Arc::default());
        let link = Link::new(Box::new(Quiet), None);
        let endpoint = Endpoint::new(identity, bars, Extra::default(), &mmio, &pio, link);
        let write = |offset, value: u32| endpoint.write_config(offset, &value.to_le_bytes());
        write(0x10, 0xa000);
        write(0x14, 0xb000);
        write(0x04, COMMAND_MEMORY.into());
        write(0x14, 0xa000);
        write(0x10, 0xb000);
        let at = |region: &Region| *region.at.lock().unwrap();
        assert_eq!((at(&first), at(&second)), (Some(0xb000), Some(0xa000)));
    }
}
