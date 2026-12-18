//! Saved state: the PCI configuration, the FIFO, the device's stream and
//! each memory's nonzero pages, kept in memory as a migration would carry
//! them.
use crate::machine::{Held, Machine};
use std::{
    sync::atomic::Ordering,
    thread,
    time::{Duration, Instant},
};

const SAVE_WAIT: Duration = Duration::from_secs(30);
const PAGE: usize = 4096;

/// A machine's saved state.
pub struct State {
    pci: Vec<u8>,
    fifo: Vec<u8>,
    pub(crate) stream: Vec<u8>,
    /// Each memory's nonzero pages by index.
    memory: Vec<Vec<(usize, Box<[u8]>)>>,
}

impl State {
    /// Saves `machine` once its submitted work allows.
    pub fn save(machine: &Machine) -> Result<Self, String> {
        let deadline = Instant::now() + SAVE_WAIT;
        machine.host.transferring.store(true, Ordering::Release);
        let saved = loop {
            let mut held = machine.hold();
            match held.device().save() {
                Err(result) if result == -libc::EBUSY && Instant::now() < deadline => {
                    drop(held);
                    thread::sleep(Duration::from_millis(1));
                }
                Err(result) => break Err(std::io::Error::from_raw_os_error(-result).to_string()),
                Ok(stream) => break Ok(Self::of(&mut held, stream)),
            }
        };
        machine.host.transferring.store(false, Ordering::Release);
        saved
    }

    fn of(held: &mut Held, stream: Vec<u8>) -> Self {
        let memory = held
            .memory()
            .into_iter()
            .map(|(base, bytes)| {
                // SAFETY: The machine's pages, which the device lock keeps
                // still.
                let pages = unsafe { std::slice::from_raw_parts(base, bytes as usize) };
                pages
                    .chunks(PAGE)
                    .enumerate()
                    .filter(|(_, page)| page.iter().any(|&byte| byte != 0))
                    .map(|(index, page)| (index, page.into()))
                    .collect()
            })
            .collect();
        Self {
            pci: held.pci(),
            fifo: held.device().fifo().to_vec(),
            stream,
            memory,
        }
    }

    /// The state as bytes, which [`State::decode`] reads.
    pub fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        for data in [&self.pci, &self.fifo, &self.stream] {
            bytes.extend((data.len() as u64).to_le_bytes());
            bytes.extend(data);
        }
        for pages in &self.memory {
            bytes.extend((pages.len() as u64).to_le_bytes());
            for (index, page) in pages {
                bytes.extend((*index as u64).to_le_bytes());
                bytes.extend(page.iter());
            }
        }
        bytes
    }

    pub fn decode(mut bytes: &[u8]) -> Result<Self, String> {
        let pci = data(&mut bytes)?;
        let fifo = data(&mut bytes)?;
        let stream = data(&mut bytes)?;
        let mut memory = Vec::new();
        while !bytes.is_empty() {
            let pages = (0..number(&mut bytes)?)
                .map(|_| Ok((number(&mut bytes)?, take(&mut bytes, PAGE)?.into())))
                .collect::<Result<_, String>>()?;
            memory.push(pages);
        }
        Ok(Self {
            pci,
            fifo,
            stream,
            memory,
        })
    }

    /// Loads the state into `machine`, which started incoming.
    pub fn load(&self, machine: &Machine) -> Result<(), String> {
        let mut held = machine.hold();
        held.set_pci(&self.pci);
        if self.memory.len() > 2 && !held.device().segment_create() {
            return Err("the segment could not be created".to_owned());
        }
        let memory = held.memory();
        if memory.len() != self.memory.len() {
            return Err("saved memory differs".to_owned());
        }
        for ((base, bytes), pages) in memory.into_iter().zip(&self.memory) {
            for (index, page) in pages {
                let offset = index * PAGE;
                if offset + PAGE > bytes as usize {
                    return Err("saved memory overruns".to_owned());
                }
                // SAFETY: A page within the machine's pages, held still.
                unsafe { std::ptr::copy_nonoverlapping(page.as_ptr(), base.add(offset), PAGE) };
            }
        }
        let fifo = held.device().fifo();
        if fifo.len() != self.fifo.len() {
            return Err("the saved FIFO differs".to_owned());
        }
        fifo.copy_from_slice(&self.fifo);
        held.device().load(&self.stream)?;
        machine.host.restoring.store(false, Ordering::Release);
        Ok(())
    }
}

fn take<'a>(bytes: &mut &'a [u8], len: usize) -> Result<&'a [u8], String> {
    let (taken, rest) = bytes
        .split_at_checked(len)
        .ok_or("the saved state ends early")?;
    *bytes = rest;
    Ok(taken)
}

fn number(bytes: &mut &[u8]) -> Result<usize, String> {
    Ok(u64::from_le_bytes(take(bytes, 8)?.try_into().unwrap()) as usize)
}

fn data(bytes: &mut &[u8]) -> Result<Vec<u8>, String> {
    let len = number(bytes)?;
    Ok(take(bytes, len)?.to_vec())
}
