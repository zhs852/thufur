//! Compile trusted VidMm paging instructions into one unpublished native DMA.
//! Projected PTE stores affect only scratch tables, never authoritative memory.
#![forbid(unsafe_code)]
use super::{Instruction, Packet, packet};
use crate::{
    aperture,
    mmu::{Error, Pte, TABLE_BYTES, VA_BITS},
    page_table::{Root, Translation, translate},
    protocol::{paging::Paging, registers::*},
};

mod copy;

const MAX_PACKETS: usize = MAX_DMA_BYTES as usize / 32;

/// One bit per native packet, retained with its DMA storage until retirement.
pub struct Metadata([u64; MAX_PACKETS / 64]);

impl Default for Metadata {
    fn default() -> Self {
        Self([0; MAX_PACKETS / 64])
    }
}

impl Metadata {
    fn contains(&self, packet: usize) -> bool {
        self.0[packet / 64] & (1 << (packet % 64)) != 0
    }

    fn insert(&mut self, packet: usize) {
        self.0[packet / 64] |= 1 << (packet % 64);
    }
}

#[derive(Clone, Copy)]
pub struct Batch<'a> {
    data: &'a [u8],
    metadata: &'a Metadata,
    aperture: &'a [u8],
}

impl<'a> Batch<'a> {
    pub const EMPTY: Self = Self {
        data: &[],
        metadata: &Metadata([0; MAX_PACKETS / 64]),
        aperture: &[],
    };

    pub fn new(
        data: &'a [u8],
        metadata: &'a Metadata,
        aperture: &'a [u8],
        segment: u64,
    ) -> Result<Self, Error> {
        if data.is_empty() || data.len() > MAX_DMA_BYTES as usize {
            return Err(Error::Invalid);
        }
        let mut at = 0;
        let mut index = 0;
        while at < data.len() {
            let p = Paging::decode(&data[at..], segment).map_err(|_| Error::Invalid)?;
            if metadata.contains(index) && p.command != PAGING_FILL {
                return Err(Error::Invalid);
            }
            at += p.packet_bytes as usize;
            index += 1;
        }
        aperture::validate(aperture)?;
        Ok(Self {
            data,
            metadata,
            aperture,
        })
    }

    fn apply(&self, base: u64, output: &mut [u8], segment: u64) -> Result<(), Error> {
        let mut at = 0;
        let mut index = 0;
        while at < self.data.len() {
            let p = Paging::decode(&self.data[at..], segment).map_err(|_| Error::Invalid)?;
            if self.metadata.contains(index) {
                store(base, output, p);
            }
            at += p.packet_bytes as usize;
            index += 1;
        }
        Ok(())
    }
}

fn store(base: u64, output: &mut [u8], p: Paging) {
    let first = base.max(p.offset);
    let end = (base + output.len() as u64).min(p.offset + p.bytes);
    if first < end {
        for word in output[(first - base) as usize..(end - base) as usize]
            .as_chunks_mut::<4>()
            .0
        {
            word.copy_from_slice(&p.id.to_le_bytes());
        }
    }
}

struct Window<'a> {
    base: Option<u64>,
    data: &'a mut [u8],
}

/// Two table-sized scratch windows amortize BAR mappings and pending overlays.
/// The caller pins pending batches during preparation and discards this derived
/// view if preemption/reset changes the queue epoch before publication.
pub struct Tables<'a, R> {
    read: R,
    pending: &'a [Batch<'a>],
    windows: [Window<'a>; 2],
    victim: usize,
    segment: u64,
    aperture: Option<aperture::Table<'a>>,
}

impl<'a, R: FnMut(u64, &mut [u8]) -> Result<(), Error>> Tables<'a, R> {
    pub fn new(
        read: R,
        pending: &'a [Batch<'a>],
        scratch: &'a mut [u8],
        segment: u64,
    ) -> Result<Self, Error> {
        if scratch.len() < TABLE_BYTES as usize * 2
            || segment == 0
            || pending.len() > crate::submission::SLOTS
        {
            return Err(Error::Buffer);
        }
        let (a, b) = scratch[..TABLE_BYTES as usize * 2].split_at_mut(TABLE_BYTES as usize);
        Ok(Self {
            read,
            pending,
            windows: [
                Window {
                    base: None,
                    data: a,
                },
                Window {
                    base: None,
                    data: b,
                },
            ],
            victim: 0,
            segment,
            aperture: None,
        })
    }

    pub fn with_aperture(mut self, table: aperture::Table<'a>) -> Self {
        self.aperture = Some(table);
        self
    }

    /// Copy an unpublished DMA through projected PTEs, reading its bytes from
    /// authoritative backing rather than treating metadata stores as data.
    /// The caller must discard the output if any translation or read fails.
    pub fn copy_dma(
        &mut self,
        root: Root,
        address: u64,
        output: &mut [u8],
        mut read_system: impl FnMut(u64, &mut [u8]) -> Result<(), Error>,
    ) -> Result<(), Error> {
        if output.is_empty()
            || output.len() > MAX_DMA_BYTES as usize
            || address
                .checked_add(output.len() as u64)
                .is_none_or(|end| end > 1 << VA_BITS)
        {
            return Err(Error::Invalid);
        }
        let mut used = 0;
        while used < output.len() {
            let translation = self.translation(root, address + used as u64, false, None)?;
            let count = translation.bytes.min((output.len() - used) as u64) as usize;
            let data = &mut output[used..used + count];
            match translation.page {
                Pte::Local { address, .. } => (self.read)(address, data)?,
                Pte::System { address, .. } => {
                    address.checked_add(count as u64).ok_or(Error::Invalid)?;
                    read_system(address, data)?;
                }
                Pte::Invalid | Pte::Aperture { .. } => return Err(Error::Invalid),
            }
            used += count;
        }
        Ok(())
    }

    fn translation(
        &mut self,
        root: Root,
        va: u64,
        write: bool,
        current: Option<Batch<'_>>,
    ) -> Result<Translation, Error> {
        let mut translation = translate(root, va, write, self.segment, |at| {
            self.word(at, current).ok()
        })?;
        if let Pte::Aperture { address, writable } = translation.page {
            let mut pending = [&[][..]; crate::submission::SLOTS + 1];
            for (entry, batch) in pending.iter_mut().zip(self.pending) {
                *entry = batch.aperture;
            }
            pending[self.pending.len()] = current.map_or(&[], |b| b.aperture);
            translation.page = Pte::System {
                address: self
                    .aperture
                    .ok_or(Error::Invalid)?
                    .address(address, &pending[..self.pending.len() + 1])?,
                writable,
            };
            translation.bytes = translation.bytes.min(4096 - (address & 4095));
        }
        Ok(translation)
    }

    /// Resolve a contiguous local allocation against the same pending PTE
    /// snapshot used to fetch its DMA. System and aperture pages are not resources.
    pub fn local_range(
        &mut self,
        root: Root,
        va: u64,
        bytes: u64,
        write: bool,
    ) -> Result<u64, Error> {
        if bytes == 0 || va.checked_add(bytes).is_none_or(|end| end > 1 << VA_BITS) {
            return Err(Error::Invalid);
        }
        let first = match self.translation(root, va, write, None)?.page {
            Pte::Local { address, .. } => address,
            _ => return Err(Error::Invalid),
        };
        let mut used = 0;
        while used < bytes {
            let t = self.translation(root, va + used, write, None)?;
            if !matches!(t.page, Pte::Local {address,..} if first.checked_add(used)==Some(address))
            {
                return Err(Error::Invalid);
            }
            used += t.bytes.min(bytes - used);
        }
        Ok(first)
    }

    /// Every page of a system image lives in the aperture and must resolve to
    /// system memory against the same pending PTE snapshot.
    pub fn system_pages(
        &mut self,
        root: Root,
        first: u64,
        count: u64,
        write: bool,
        output: &mut [u8],
    ) -> Result<(), Error> {
        let page = BLT_SYSTEM_PAGE;
        if count == 0
            || output.len() as u64 != count.checked_mul(8).ok_or(Error::Invalid)?
            || first
                .checked_add(count)
                .and_then(|end| end.checked_mul(page))
                .is_none_or(|end| end > 1 << VA_BITS)
        {
            return Err(Error::Invalid);
        }
        for (i, out) in output.as_chunks_mut::<8>().0.iter_mut().enumerate() {
            match self
                .translation(root, (first + i as u64) * page, write, None)?
                .page
            {
                Pte::System { address, .. } if address % page == 0 => {
                    *out = address.to_le_bytes();
                }
                _ => return Err(Error::Invalid),
            }
        }
        Ok(())
    }

    fn word(&mut self, address: u64, current: Option<Batch<'_>>) -> Result<u64, Error> {
        if address & 7 != 0 || address.checked_add(8).is_none_or(|end| end > self.segment) {
            return Err(Error::Invalid);
        }
        let base = address & !(u64::from(TABLE_BYTES) - 1);
        let index = if let Some(i) = self.windows.iter().position(|w| w.base == Some(base)) {
            i
        } else {
            let i = self.victim;
            let window = &mut self.windows[i];
            window.base = None;
            let n = (self.segment - base).min(u64::from(TABLE_BYTES)) as usize;
            (self.read)(base, &mut window.data[..n])?;
            for batch in self.pending {
                batch.apply(base, &mut window.data[..n], self.segment)?;
            }
            if let Some(current) = current {
                current.apply(base, &mut window.data[..n], self.segment)?;
            }
            window.base = Some(base);
            i
        };
        self.victim = 1 - index;
        let at = (address - base) as usize;
        Ok(u64::from_le_bytes(
            self.windows[index].data[at..at + 8].try_into().unwrap(),
        ))
    }

    fn store(&mut self, p: Paging) {
        for window in &mut self.windows {
            if let Some(base) = window.base {
                store(base, window.data, p);
            }
        }
    }
}

pub struct Images<'t, 'a, R> {
    pub tables: &'t mut Tables<'a, R>,
    pub root: Root,
}

impl<R: FnMut(u64, &mut [u8]) -> Result<(), Error>> crate::present::Resolve for Images<'_, '_, R> {
    fn local(&mut self, va: u64, bytes: u64, write: bool) -> Result<u64, Error> {
        self.tables.local_range(self.root, va, bytes, write)
    }

    fn system(
        &mut self,
        first: u64,
        count: u64,
        write: bool,
        output: &mut [u8],
    ) -> Result<(), Error> {
        self.tables
            .system_pages(self.root, first, count, write, output)
    }
}

#[derive(Clone, Copy)]
pub struct Environment {
    pub root: Root,
    pub segment: u64,
}

struct Compiler<'a, 'b, R> {
    environment: Environment,
    tables: Tables<'a, R>,
    output: &'b mut [u8],
    metadata: &'b mut Metadata,
    literal: &'b mut [u8],
    used: usize,
    packets: usize,
    aperture: &'b mut [u8],
    aperture_bytes: usize,
}

impl<R: FnMut(u64, &mut [u8]) -> Result<(), Error>> Compiler<'_, '_, R> {
    fn translation(&mut self, va: u64, write: bool) -> Result<Translation, Error> {
        let current = Batch {
            data: &self.output[..self.used],
            metadata: self.metadata,
            aperture: &self.aperture[..self.aperture_bytes],
        };
        self.tables
            .translation(self.environment.root, va, write, Some(current))
    }

    fn emit(&mut self, p: Paging, pages: &[u64], metadata: bool) -> Result<(), Error> {
        let n = p
            .encode(pages, &mut self.output[self.used..])
            .ok_or(Error::Buffer)?;
        Paging::decode(
            &self.output[self.used..self.used + n],
            self.environment.segment,
        )
        .map_err(|_| Error::Invalid)?;
        if metadata {
            self.metadata.insert(self.packets);
            self.tables.store(p);
        }
        self.used += n;
        self.packets += 1;
        Ok(())
    }

    fn local(&mut self, va: u64, write: bool) -> Result<u64, Error> {
        let Pte::Local { address, .. } = self.translation(va, write)?.page else {
            return Err(Error::Invalid);
        };
        if address & (PAGE_BYTES - 1) != 0 {
            return Err(Error::Invalid);
        }
        for i in 1..16 {
            if !matches!(self.translation(va + i * 4096, write)?.page,
                Pte::Local { address: next, .. } if next == address + i * 4096)
            {
                return Err(Error::Invalid);
            }
        }
        Ok(address)
    }

    fn system(&mut self, va: u64, write: bool) -> Result<[u64; 16], Error> {
        let mut pages = [0; 16];
        for (i, page) in pages.iter_mut().enumerate() {
            let t = self.translation(va + i as u64 * 4096, write)?;
            let Pte::System { address, .. } = t.page else {
                return Err(Error::Invalid);
            };
            if address & 4095 != 0 || t.bytes < 4096 {
                return Err(Error::Invalid);
            }
            *page = address;
        }
        Ok(pages)
    }

    fn transfer(&mut self, local: u64, pages: &[u64; 16], output: bool) -> Result<(), Error> {
        self.emit(
            Paging {
                command: PAGING_TRANSFER,
                offset: local,
                bytes: PAGE_BYTES,
                flags: u32::from(output),
                ..Paging::default()
            },
            pages,
            false,
        )
    }

    fn instruction(&mut self, instruction: Instruction) -> Result<(), Error> {
        match instruction {
            Instruction::Fill {
                mut destination,
                mut bytes,
                pattern,
            } => {
                while bytes != 0 {
                    let t = self.translation(destination, true)?;
                    let Pte::Local { address, .. } = t.page else {
                        return Err(Error::Invalid);
                    };
                    let count = bytes.min(t.bytes);
                    self.emit(
                        Paging {
                            command: PAGING_FILL,
                            offset: address,
                            bytes: count,
                            id: pattern,
                            ..Paging::default()
                        },
                        &[],
                        false,
                    )?;
                    destination += count;
                    bytes -= count;
                }
            }
            Instruction::Transfer {
                source,
                destination,
                bytes,
                direction,
            } => {
                if direction >= 2 {
                    return self.copy(source, destination, bytes, direction == 3);
                }
                for at in (0..bytes).step_by(PAGE_BYTES as usize) {
                    match direction {
                        0 => {
                            let local = self.local(source + at, false)?;
                            let pages = self.system(destination + at, true)?;
                            self.transfer(local, &pages, true)?;
                        }
                        1 => {
                            let pages = self.system(source + at, false)?;
                            let local = self.local(destination + at, true)?;
                            self.transfer(local, &pages, false)?;
                        }
                        _ => return Err(Error::Invalid),
                    }
                }
            }
            Instruction::CopyTable {
                source,
                destination,
                bytes,
            } => {
                if bytes as usize > self.literal.len() {
                    return Err(Error::Buffer);
                }
                // Gather before any destination store, including overlapping copies.
                for at in (0..bytes).step_by(8) {
                    let Pte::Local { address, .. } = self.translation(source + at, false)?.page
                    else {
                        return Err(Error::Invalid);
                    };
                    let current = Batch {
                        data: &self.output[..self.used],
                        metadata: self.metadata,
                        aperture: &self.aperture[..self.aperture_bytes],
                    };
                    let word = self.tables.word(address, Some(current))?;
                    self.literal[at as usize..at as usize + 8].copy_from_slice(&word.to_le_bytes());
                }
                for at in (0..bytes).step_by(8) {
                    let Pte::Local { address, .. } = self.translation(destination + at, true)?.page
                    else {
                        return Err(Error::Invalid);
                    };
                    let word = u64::from_le_bytes(
                        self.literal[at as usize..at as usize + 8]
                            .try_into()
                            .unwrap(),
                    );
                    self.emit(
                        Paging {
                            command: PAGING_FILL,
                            id: word as u32,
                            offset: address,
                            bytes: 4,
                            ..Paging::default()
                        },
                        &[],
                        true,
                    )?;
                    self.emit(
                        Paging {
                            command: PAGING_FILL,
                            id: (word >> 32) as u32,
                            offset: address + 4,
                            bytes: 4,
                            ..Paging::default()
                        },
                        &[],
                        true,
                    )?;
                }
            }
        }
        Ok(())
    }
}

/// On error all output is unpublished and must be discarded. Native FILLs in
/// the trusted builder's input are PTE stores; translated data FILLs are not.
/// Returned bytes never exceed the input's pre-reserved native expansion.
pub fn compile<R: FnMut(u64, &mut [u8]) -> Result<(), Error>>(
    input: &[u8],
    environment: Environment,
    tables: Tables<'_, R>,
    output: &mut [u8],
    metadata: &mut Metadata,
    literal: &mut [u8],
    aperture: &mut [u8],
) -> Result<Compiled, Error> {
    if input.is_empty()
        || input.len() > MAX_DMA_BYTES as usize
        || tables.segment != environment.segment
    {
        return Err(Error::Invalid);
    }
    *metadata = Metadata::default();
    let limit = input.len().min(output.len());
    let mut compiler = Compiler {
        environment,
        tables,
        output: &mut output[..limit],
        metadata,
        literal,
        used: 0,
        packets: 0,
        aperture,
        aperture_bytes: 0,
    };
    let mut at = 0;
    while at < input.len() {
        let (p, n) = packet(&input[at..], environment.segment)?;
        match p {
            Packet::Native(data) => {
                let p = Paging::decode(data, environment.segment).map_err(|_| Error::Invalid)?;
                let start = compiler.used;
                if compiler.output.len() - start < n {
                    return Err(Error::Buffer);
                }
                compiler.output[start..start + n].copy_from_slice(data);
                if p.command == PAGING_FILL {
                    compiler.metadata.insert(compiler.packets);
                    compiler.tables.store(p);
                }
                compiler.used += n;
                compiler.packets += 1;
            }
            Packet::Virtual(instruction) => compiler.instruction(instruction)?,
            Packet::Aperture(data) => {
                let start = compiler.aperture_bytes;
                let target = compiler
                    .aperture
                    .get_mut(start..start + n)
                    .ok_or(Error::Buffer)?;
                target.copy_from_slice(data);
                compiler.aperture_bytes += n;
                // The existing ordered transport fence retires this KMD-only
                // operation. No aperture address is exposed to the device.
                compiler.emit(
                    Paging {
                        command: PAGING_FLUSH_TLB,
                        ..Paging::default()
                    },
                    &[],
                    false,
                )?;
            }
        }
        at += n;
    }
    Ok(Compiled {
        bytes: compiler.used,
        aperture_bytes: compiler.aperture_bytes,
    })
}

pub struct Compiled {
    pub bytes: usize,
    pub aperture_bytes: usize,
}

#[cfg(test)]
mod tests;
