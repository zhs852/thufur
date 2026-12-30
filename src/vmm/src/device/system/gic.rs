//! Software GICv3: single security state (GICD_CTLR.DS = 1), 5 priority bits
//! to match the in-kernel GIC, and no LPIs or ITS (PCI uses INTx).
use crate::{
    Error, Result,
    bus::Device,
    device::{reply, value},
    irq::Line,
    snapshot::Snapshot,
};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

pub const DISTRIBUTOR_SIZE: u64 = 0x1_0000;
pub const REDISTRIBUTOR_SIZE: u64 = 0x2_0000;
pub const PHYSICAL_TIMER: u32 = 30;
pub const VIRTUAL_TIMER: u32 = 27;

const SPURIOUS: u64 = 1023;
/// vCPUs per affinity-1 cluster, the targets one SGI target list addresses.
const CLUSTER: u32 = 16;
const PRIORITY_MASK: u8 = 0xf8;
const PIDR2_GICV3: u64 = 0x3b;
const SGI_FRAME: u64 = 0x1_0000;

pub fn affinity(cpu: u32) -> u64 {
    u64::from(cpu / CLUSTER) << 8 | u64::from(cpu % CLUSTER)
}

pub fn cpu(affinity: u64) -> Option<u32> {
    let affinity = affinity & 0xff_00ff_ffff;
    (affinity & !0xff00 < u64::from(CLUSTER))
        .then(|| (affinity >> 8) as u32 * CLUSTER + (affinity & 0xf) as u32)
}

/// CPU interface registers in Hypervisor.framework's system-register encoding,
/// `op0 << 14 | op1 << 11 | CRn << 7 | CRm << 3 | op2`.
mod icc {
    pub const PMR: u16 = 0xc230;
    pub const IAR0: u16 = 0xc640;
    pub const EOIR0: u16 = 0xc641;
    pub const HPPIR0: u16 = 0xc642;
    pub const BPR0: u16 = 0xc643;
    pub const AP0R0: u16 = 0xc644;
    pub const AP1R0: u16 = 0xc648;
    pub const DIR: u16 = 0xc659;
    pub const RPR: u16 = 0xc65b;
    pub const SGI1R: u16 = 0xc65d;
    pub const ASGI1R: u16 = 0xc65e;
    pub const SGI0R: u16 = 0xc65f;
    pub const IAR1: u16 = 0xc660;
    pub const EOIR1: u16 = 0xc661;
    pub const HPPIR1: u16 = 0xc662;
    pub const BPR1: u16 = 0xc663;
    pub const CTLR: u16 = 0xc664;
    pub const SRE: u16 = 0xc665;
    pub const IGRPEN0: u16 = 0xc666;
    pub const IGRPEN1: u16 = 0xc667;
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
struct Irq {
    group1: bool,
    enabled: bool,
    latched: bool,
    level: bool,
    active: bool,
    edge: bool,
    priority: u8,
}

impl Irq {
    fn pending(&self) -> bool {
        self.latched || !self.edge && self.level
    }
}

#[derive(Clone, Deserialize, Serialize)]
struct Cpu {
    private: [Irq; 32],
    /// GICR_WAKER.ProcessorSleep clear. As on the in-kernel GIC it never
    /// stops delivery: EDK2 does not wake its redistributor.
    awake: bool,
    pmr: u8,
    bpr: [u8; 2],
    eoi_split: bool,
    groups: [bool; 2],
    /// Acknowledged interrupts awaiting priority drop, oldest first, with the
    /// group priority each was taken at.
    running: Vec<(u32, u8)>,
}

impl Cpu {
    fn new() -> Self {
        let mut private = [Irq::default(); 32];
        for sgi in &mut private[..16] {
            sgi.edge = true;
        }
        Self {
            private,
            awake: false,
            pmr: 0,
            bpr: [2, 3],
            eoi_split: false,
            groups: [false; 2],
            running: Vec::new(),
        }
    }

    fn running_priority(&self) -> u8 {
        self.running.last().map_or(0xff, |&(_, priority)| priority)
    }

    fn group_priority(&self, group: usize, priority: u8) -> u8 {
        priority & (0xffu16 << (self.bpr[group] + 1)) as u8
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub struct State {
    groups: [bool; 2],
    spis: Vec<Irq>,
    routes: Vec<u64>,
    cpus: Vec<Cpu>,
}

#[derive(Clone, Copy, Default, Eq, PartialEq)]
pub struct Signal {
    pub irq: bool,
    pub fiq: bool,
}

impl Signal {
    pub fn any(self) -> bool {
        self.irq || self.fiq
    }
}

impl State {
    fn target(&self, route: u64) -> Option<usize> {
        if route & 1 << 31 != 0 {
            return Some(self.cpus.iter().position(|cpu| cpu.awake).unwrap_or(0));
        }
        cpu(route)
            .map(|cpu| cpu as usize)
            .filter(|&cpu| cpu < self.cpus.len())
    }

    fn group1(&self, cpu: usize, intid: u32) -> bool {
        match intid {
            0..32 => self.cpus[cpu].private[intid as usize].group1,
            _ => self
                .spis
                .get(intid as usize - 32)
                .is_some_and(|irq| irq.group1),
        }
    }

    fn active_priorities(&self, cpu: usize, group1: bool) -> u64 {
        self.cpus[cpu]
            .running
            .iter()
            .filter(|&&(intid, _)| self.group1(cpu, intid) == group1)
            .fold(0, |bits, &(_, priority)| bits | 1 << (priority >> 3))
    }

    fn irq(&mut self, cpu: usize, intid: u32) -> Option<&mut Irq> {
        match intid {
            0..32 => Some(&mut self.cpus[cpu].private[intid as usize]),
            _ => self.spis.get_mut(intid as usize - 32),
        }
    }

    fn best(&self, cpu: usize, group: Option<usize>) -> Option<(u32, Irq, usize)> {
        let interface = &self.cpus[cpu];
        let shared = self
            .spis
            .iter()
            .zip(&self.routes)
            .enumerate()
            .filter(|&(_, (_, &route))| self.target(route) == Some(cpu))
            .map(|(index, (irq, _))| (index as u32 + 32, irq));
        (0..32)
            .zip(&interface.private)
            .chain(shared)
            .filter_map(|(intid, &irq)| {
                let irq_group = usize::from(irq.group1);
                (irq.pending()
                    && irq.enabled
                    && !irq.active
                    && self.groups[irq_group]
                    && interface.groups[irq_group]
                    && group.is_none_or(|group| group == irq_group))
                .then_some((intid, irq, irq_group))
            })
            .min_by_key(|&(intid, irq, _)| (irq.priority, intid))
    }

    fn deliverable(&self, cpu: usize, group: Option<usize>) -> Option<(u32, Irq, usize)> {
        let interface = &self.cpus[cpu];
        self.best(cpu, group).filter(|&(_, irq, group)| {
            irq.priority < interface.pmr
                && interface.group_priority(group, irq.priority) < interface.running_priority()
        })
    }

    fn signal(&self, cpu: usize) -> Signal {
        match self.deliverable(cpu, None) {
            Some((_, _, 1)) => Signal {
                irq: true,
                fiq: false,
            },
            Some(_) => Signal {
                irq: false,
                fiq: true,
            },
            None => Signal::default(),
        }
    }

    fn acknowledge(&mut self, cpu: usize, group: usize) -> u64 {
        let Some((intid, irq, _)) = self.deliverable(cpu, Some(group)) else {
            return SPURIOUS;
        };
        let priority = self.cpus[cpu].group_priority(group, irq.priority);
        let irq = self.irq(cpu, intid).unwrap();
        irq.active = true;
        irq.latched = false;
        self.cpus[cpu].running.push((intid, priority));
        u64::from(intid)
    }

    fn end(&mut self, cpu: usize, intid: u64) {
        let intid = (intid & 0xff_ffff) as u32;
        if intid >= 1020 {
            return;
        }
        let running = &mut self.cpus[cpu].running;
        if let Some(index) = running.iter().rposition(|&(id, _)| id == intid) {
            running.remove(index);
        }
        if !self.cpus[cpu].eoi_split {
            self.deactivate(cpu, intid);
        }
    }

    fn deactivate(&mut self, cpu: usize, intid: u32) {
        if let Some(irq) = self.irq(cpu, intid) {
            irq.active = false;
        }
    }

    fn generate_sgi(&mut self, source: usize, value: u64) {
        let intid = (value >> 24 & 0xf) as usize;
        let all = value & 1 << 40 != 0;
        for (index, cpu) in self.cpus.iter_mut().enumerate() {
            let selected = if all {
                index != source
            } else {
                let affinity = affinity(index as u32);
                value >> 16 & 0xff == affinity >> 8
                    && value & 0x00ff_f0ff_0000_0000 == 0
                    && value >> (affinity & 0xf) & 1 != 0
            };
            if selected {
                cpu.private[intid].latched = true;
            }
        }
    }

    fn read_icc(&mut self, cpu: usize, reg: u16) -> Option<u64> {
        match reg {
            icc::IAR0 => return Some(self.acknowledge(cpu, 0)),
            icc::IAR1 => return Some(self.acknowledge(cpu, 1)),
            icc::HPPIR0 | icc::HPPIR1 => {
                let group = usize::from(reg == icc::HPPIR1);
                return Some(
                    self.best(cpu, Some(group))
                        .map_or(SPURIOUS, |(intid, _, _)| u64::from(intid)),
                );
            }
            icc::AP0R0 | icc::AP1R0 => {
                return Some(self.active_priorities(cpu, reg == icc::AP1R0));
            }
            _ => {}
        }
        let interface = &self.cpus[cpu];
        Some(match reg {
            icc::PMR => u64::from(interface.pmr),
            icc::BPR0 => u64::from(interface.bpr[0]),
            icc::BPR1 => u64::from(interface.bpr[1]),
            icc::RPR => u64::from(interface.running_priority()),
            // PRIbits = 4: five priority bits.
            icc::CTLR => u64::from(interface.eoi_split) << 1 | 4 << 8,
            icc::SRE => 0x7,
            icc::IGRPEN0 => u64::from(interface.groups[0]),
            icc::IGRPEN1 => u64::from(interface.groups[1]),
            _ => return None,
        })
    }

    fn write_icc(&mut self, cpu: usize, reg: u16, value: u64) -> bool {
        let interface = &mut self.cpus[cpu];
        match reg {
            icc::EOIR0 | icc::EOIR1 => self.end(cpu, value),
            icc::DIR => self.deactivate(cpu, value as u32 & 0xff_ffff),
            icc::SGI0R | icc::SGI1R | icc::ASGI1R => self.generate_sgi(cpu, value),
            icc::PMR => interface.pmr = value as u8 & PRIORITY_MASK,
            icc::BPR0 => interface.bpr[0] = (value as u8 & 7).max(2),
            icc::BPR1 => interface.bpr[1] = (value as u8 & 7).max(3),
            icc::CTLR => interface.eoi_split = value & 2 != 0,
            icc::IGRPEN0 => interface.groups[0] = value & 1 != 0,
            icc::IGRPEN1 => interface.groups[1] = value & 1 != 0,
            // System registers are always enabled; active priorities follow the
            // interrupts the guest acknowledges.
            icc::SRE | icc::AP0R0 | icc::AP1R0 => {}
            _ => return false,
        }
        true
    }
}

#[derive(Clone, Copy)]
enum Bank {
    Group,
    SetEnable,
    ClearEnable,
    SetPending,
    ClearPending,
    SetActive,
    ClearActive,
}

impl Bank {
    fn at(offset: u64) -> Option<(Self, usize)> {
        let bank = match offset >> 7 {
            1 => Self::Group,
            2 => Self::SetEnable,
            3 => Self::ClearEnable,
            4 => Self::SetPending,
            5 => Self::ClearPending,
            6 => Self::SetActive,
            7 => Self::ClearActive,
            _ => return None,
        };
        Some((bank, (offset as usize & 0x7f) / 4))
    }

    fn read(self, irqs: &[Irq]) -> u64 {
        irqs.iter().enumerate().fold(0, |bits, (index, irq)| {
            let bit = match self {
                Self::Group => irq.group1,
                Self::SetEnable | Self::ClearEnable => irq.enabled,
                Self::SetPending | Self::ClearPending => irq.pending(),
                Self::SetActive | Self::ClearActive => irq.active,
            };
            bits | u64::from(bit) << index
        })
    }

    fn write(self, irqs: &mut [Irq], value: u64) {
        for (index, irq) in irqs.iter_mut().enumerate() {
            let bit = value >> index & 1 != 0;
            match self {
                Self::Group => irq.group1 = bit,
                Self::SetEnable => irq.enabled |= bit,
                Self::ClearEnable => irq.enabled &= !bit,
                Self::SetPending => irq.latched |= bit,
                Self::ClearPending => irq.latched &= !bit,
                Self::SetActive => irq.active |= bit,
                Self::ClearActive => irq.active &= !bit,
            }
        }
    }
}

fn read_config(irqs: &[Irq]) -> u64 {
    irqs.iter().enumerate().fold(0, |bits, (index, irq)| {
        bits | u64::from(irq.edge) << (2 * index + 1)
    })
}

fn write_config(irqs: &mut [Irq], value: u64) {
    for (index, irq) in irqs.iter_mut().enumerate() {
        irq.edge = value >> (2 * index + 1) & 1 != 0;
    }
}

struct Inner {
    state: State,
    signaled: Vec<Signal>,
}

impl Inner {
    fn refresh(&mut self, cpu: usize) -> bool {
        let now = self.state.signal(cpu);
        let old = std::mem::replace(&mut self.signaled[cpu], now);
        now.any() && old != now
    }
}

pub struct Gic {
    inner: Mutex<Inner>,
    notify: OnceLock<Box<dyn Fn(u32) + Send + Sync>>,
}

impl Gic {
    pub fn new(cpus: u32, spis: u32) -> Result<Arc<Self>> {
        if cpus == 0 || spis == 0 || !spis.is_multiple_of(32) || 32 + spis > 1020 {
            return Err(Error::Config(format!(
                "GIC with {cpus} vCPUs and {spis} SPIs"
            )));
        }
        let state = State {
            groups: [false; 2],
            spis: vec![Irq::default(); spis as usize],
            routes: vec![0; spis as usize],
            cpus: vec![Cpu::new(); cpus as usize],
        };
        Ok(Arc::new(Self {
            inner: Mutex::new(Inner {
                state,
                signaled: vec![Signal::default(); cpus as usize],
            }),
            notify: OnceLock::new(),
        }))
    }

    pub fn cpus(&self) -> u32 {
        self.inner.lock().unwrap().state.cpus.len() as u32
    }

    pub fn connect(&self, notify: impl Fn(u32) + Send + Sync + 'static) -> Result<()> {
        self.notify
            .set(Box::new(notify))
            .map_err(|_| Error::Config("the GIC already serves a VM".into()))
    }

    pub fn signal(&self, cpu: u32) -> Signal {
        self.inner.lock().unwrap().signaled[cpu as usize]
    }

    pub fn line(self: &Arc<Self>, intid: u32) -> Result<GicLine> {
        let spis = self.inner.lock().unwrap().state.spis.len() as u32;
        if (32..32 + spis).contains(&intid) {
            Ok(GicLine {
                gic: Arc::clone(self),
                intid,
            })
        } else {
            Err(Error::Config(format!(
                "SPI {intid} is outside 32..{}",
                32 + spis
            )))
        }
    }

    pub fn distributor(self: &Arc<Self>) -> Arc<dyn Device> {
        Arc::new(Distributor(Arc::clone(self)))
    }

    pub fn redistributor(self: &Arc<Self>, cpu: u32) -> Arc<dyn Device> {
        Arc::new(Redistributor(Arc::clone(self), cpu as usize))
    }

    pub fn set_private(&self, cpu: u32, intid: u32, level: bool) {
        let mut inner = self.inner.lock().unwrap();
        let line = &mut inner.state.cpus[cpu as usize].private[intid as usize].level;
        if *line == level {
            return;
        }
        *line = level;
        // A private interrupt can only change its owner's signal.
        let raised = inner.refresh(cpu as usize);
        drop(inner);
        if raised && let Some(notify) = self.notify.get() {
            notify(cpu);
        }
    }

    pub fn read_register(&self, cpu: u32, reg: u16) -> Option<u64> {
        let mut inner = self.inner.lock().unwrap();
        let value = inner.state.read_icc(cpu as usize, reg);
        if matches!(reg, icc::IAR0 | icc::IAR1) {
            self.commit(inner);
        }
        value
    }

    pub fn write_register(&self, cpu: u32, reg: u16, value: u64) -> bool {
        let mut inner = self.inner.lock().unwrap();
        let handled = inner.state.write_icc(cpu as usize, reg, value);
        self.commit(inner);
        handled
    }

    fn commit(&self, mut inner: MutexGuard<'_, Inner>) {
        let raised: Vec<u32> = (0..inner.signaled.len())
            .filter(|&cpu| inner.refresh(cpu))
            .map(|cpu| cpu as u32)
            .collect();
        drop(inner);
        if let Some(notify) = self.notify.get() {
            raised.into_iter().for_each(notify);
        }
    }

    fn read_distributor(&self, offset: u64, len: usize) -> u64 {
        let mut inner = self.inner.lock().unwrap();
        let state = &mut inner.state;
        let spis = state.spis.len();
        match (offset, len) {
            (0x0000, 4) => u64::from(state.groups[0]) | u64::from(state.groups[1]) << 1 | 0x50,
            // ITLinesNumber, IDbits = 9.
            (0x0004, 4) => (spis / 32) as u64 | 9 << 19,
            (0x0080..0x0400, 4) => match Bank::at(offset) {
                Some((bank, index @ 1..)) => state
                    .spis
                    .get((index - 1) * 32..index * 32)
                    .map_or(0, |irqs| bank.read(irqs)),
                _ => 0,
            },
            (0x0420..0x0800, 1 | 4) => (0..len).fold(0, |value, byte| {
                let intid = (offset - 0x400) as usize + byte;
                value
                    | state
                        .spis
                        .get(intid - 32)
                        .map_or(0, |irq| u64::from(irq.priority) << (8 * byte))
            }),
            (0x0c08..0x0d00, 4) => {
                let first = (offset - 0xc00) as usize / 4 * 16 - 32;
                state.spis.get(first..first + 16).map_or(0, read_config)
            }
            (0x6100..0x8000, 4 | 8) => {
                let intid = (offset - 0x6000) as usize / 8;
                let route = state.routes.get(intid - 32).copied().unwrap_or(0);
                if len == 8 {
                    route
                } else {
                    route >> ((offset & 4) * 8) & 0xffff_ffff
                }
            }
            (0xffe8, 4) => PIDR2_GICV3,
            _ => 0,
        }
    }

    fn write_distributor(&self, offset: u64, len: usize, value: u64) {
        let mut inner = self.inner.lock().unwrap();
        let state = &mut inner.state;
        match (offset, len) {
            (0x0000, 4) => state.groups = [value & 1 != 0, value & 2 != 0],
            (0x0080..0x0400, 4) => {
                if let Some((bank, index @ 1..)) = Bank::at(offset)
                    && let Some(irqs) = state.spis.get_mut((index - 1) * 32..index * 32)
                {
                    bank.write(irqs, value);
                }
            }
            (0x0420..0x0800, 1 | 4) => {
                for byte in 0..len {
                    let intid = (offset - 0x400) as usize + byte;
                    if let Some(irq) = state.spis.get_mut(intid - 32) {
                        irq.priority = (value >> (8 * byte)) as u8 & PRIORITY_MASK;
                    }
                }
            }
            (0x0c08..0x0d00, 4) => {
                let first = (offset - 0xc00) as usize / 4 * 16 - 32;
                if let Some(irqs) = state.spis.get_mut(first..first + 16) {
                    write_config(irqs, value);
                }
            }
            (0x6100..0x8000, 4 | 8) => {
                let intid = (offset - 0x6000) as usize / 8;
                if let Some(route) = state.routes.get_mut(intid - 32) {
                    *route = if len == 8 {
                        value
                    } else {
                        let shift = (offset & 4) * 8;
                        *route & !(0xffff_ffff << shift) | value << shift
                    };
                }
            }
            _ => {}
        }
        self.commit(inner);
    }

    fn read_redistributor(&self, cpu: usize, offset: u64, len: usize) -> u64 {
        let mut inner = self.inner.lock().unwrap();
        let state = &mut inner.state;
        let count = state.cpus.len();
        let interface = &state.cpus[cpu];
        match (offset, len) {
            (0x0008, 4 | 8) => {
                let affinity = affinity(cpu as u32);
                let last = u64::from(cpu + 1 == count) << 4;
                let typer = affinity << 32 | (cpu as u64) << 8 | last;
                if len == 8 { typer } else { typer & 0xffff_ffff }
            }
            (0x000c, 4) => affinity(cpu as u32),
            (0x0014, 4) => u64::from(!interface.awake) * 0b110,
            (0xffe8, 4) => PIDR2_GICV3,
            (0x1_0080..0x1_0400, 4) => match Bank::at(offset - SGI_FRAME) {
                Some((bank, 0)) => bank.read(&interface.private),
                _ => 0,
            },
            (0x1_0400..0x1_0420, 1 | 4) => (0..len).fold(0, |value, byte| {
                let intid = (offset - SGI_FRAME - 0x400) as usize + byte;
                let priority = interface.private.get(intid).map_or(0, |irq| irq.priority);
                value | u64::from(priority) << (8 * byte)
            }),
            (0x1_0c00, 4) => read_config(&interface.private[..16]),
            (0x1_0c04, 4) => read_config(&interface.private[16..]),
            _ => 0,
        }
    }

    fn write_redistributor(&self, cpu: usize, offset: u64, len: usize, value: u64) {
        let mut inner = self.inner.lock().unwrap();
        let interface = &mut inner.state.cpus[cpu];
        match (offset, len) {
            (0x0014, 4) => interface.awake = value & 2 == 0,
            (0x1_0080..0x1_0400, 4) => {
                if let Some((bank, 0)) = Bank::at(offset - SGI_FRAME) {
                    bank.write(&mut interface.private, value);
                }
            }
            (0x1_0400..0x1_0420, 1 | 4) => {
                for byte in 0..len {
                    let intid = (offset - SGI_FRAME - 0x400) as usize + byte;
                    if let Some(irq) = interface.private.get_mut(intid) {
                        irq.priority = (value >> (8 * byte)) as u8 & PRIORITY_MASK;
                    }
                }
            }
            // SGIs are always edge-triggered.
            (0x1_0c04, 4) => write_config(&mut interface.private[16..], value),
            _ => {}
        }
        self.commit(inner);
    }
}

impl Snapshot for Gic {
    type State = State;

    fn save(&self) -> State {
        self.inner.lock().unwrap().state.clone()
    }

    fn restore(&self, state: State) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        if state.cpus.len() != inner.state.cpus.len() || state.spis.len() != inner.state.spis.len()
        {
            return Err(Error::State("GIC state from another machine".into()));
        }
        inner.state = state;
        inner.signaled.fill(Signal::default());
        self.commit(inner);
        Ok(())
    }
}

pub struct GicLine {
    gic: Arc<Gic>,
    intid: u32,
}

impl Line for GicLine {
    fn set(&self, level: bool) {
        let mut inner = self.gic.inner.lock().unwrap();
        let irq = &mut inner.state.spis[self.intid as usize - 32];
        irq.latched |= irq.edge && level && !irq.level;
        irq.level = level;
        self.gic.commit(inner);
    }
}

struct Distributor(Arc<Gic>);

impl Device for Distributor {
    fn read(&self, offset: u64, data: &mut [u8]) {
        reply(data, self.0.read_distributor(offset, data.len()));
    }

    fn write(&self, offset: u64, data: &[u8]) {
        self.0.write_distributor(offset, data.len(), value(data));
    }
}

struct Redistributor(Arc<Gic>, usize);

impl Device for Redistributor {
    fn read(&self, offset: u64, data: &mut [u8]) {
        reply(data, self.0.read_redistributor(self.1, offset, data.len()));
    }

    fn write(&self, offset: u64, data: &[u8]) {
        self.0
            .write_redistributor(self.1, offset, data.len(), value(data));
    }
}
