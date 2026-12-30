//! Shared UHCI/EHCI packet layer. Neither controller notifies devices when the
//! guest abandons a transfer, so the pipe tracks each pending transfer by
//! descriptor address and cancels it on descriptor change, doorbell sweep, or
//! stale schedule walks so late answers never land in reused guest memory.
use super::{IN, Reply, Setup, UsbDevice};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const SET_ADDRESS: u8 = 0x05;
/// Walks of the schedule after which a transfer nobody asked for again is
/// given up: an asynchronous queue's, which every walk visits, as QEMU's
/// `QH_VALID`, and a periodic one's, which a walk visits at its interval,
/// after a frame list's length.
const STALE_ASYNCHRONOUS: u64 = 32;
const STALE_PERIODIC: u64 = 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    Done(usize),
    Nak,
    Stall,
    Error,
}

#[derive(Clone, Copy, Debug)]
pub struct Visit {
    pub descriptor: u32,
    pub asynchronous: bool,
}

#[derive(Clone, Copy, Debug)]
struct Waiting {
    visit: Visit,
    seen: u64,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
enum Stage {
    #[default]
    Idle,
    /// A device-to-host request, which runs at the first IN token.
    Asked {
        setup: [u8; 8],
    },
    Reply {
        data: Vec<u8>,
        sent: usize,
    },
    /// Collecting the data of a request, which runs at the status stage.
    Request {
        setup: [u8; 8],
        data: Vec<u8>,
    },
    Stalled,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Pipe {
    address: u8,
    stage: Stage,
    /// By endpoint address. A save carries none: no device that leaves a
    /// transfer pending stays through a restore.
    #[serde(skip)]
    waiting: BTreeMap<u8, Waiting>,
    #[serde(skip)]
    walks: u64,
}

fn outcome(reply: Reply) -> Outcome {
    match reply {
        Reply::Done(moved) => Outcome::Done(moved),
        Reply::Pending => Outcome::Nak,
        Reply::Stall => Outcome::Stall,
        Reply::Error => Outcome::Error,
    }
}

impl Pipe {
    pub fn address(&self) -> u8 {
        self.address
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn setup(&mut self, device: &dyn UsbDevice, bytes: [u8; 8]) {
        // A new SETUP abandons a request the device may still be answering.
        if matches!(self.stage, Stage::Asked { .. } | Stage::Request { .. }) {
            self.waiting.remove(&0);
            device.cancel(0);
        }
        let setup = Setup::from_bytes(bytes);
        self.stage = if setup.is_in() {
            Stage::Asked { setup: bytes }
        } else {
            Stage::Request {
                setup: bytes,
                data: Vec::with_capacity(setup.length.into()),
            }
        };
    }

    fn ask(&mut self, device: &dyn UsbDevice, visit: Visit) -> Option<Outcome> {
        let Stage::Asked { setup: bytes } = self.stage else {
            return None;
        };
        let setup = Setup::from_bytes(bytes);
        let mut data = vec![0; setup.length.into()];
        match self.track(device, 0, visit, |device| device.control(&setup, &mut data)) {
            Reply::Done(length) => {
                data.truncate(length);
                self.stage = Stage::Reply { data, sent: 0 };
                None
            }
            Reply::Pending => Some(Outcome::Nak),
            reply => {
                self.stage = Stage::Stalled;
                Some(outcome(reply))
            }
        }
    }

    fn finish(
        &mut self,
        device: &dyn UsbDevice,
        bytes: [u8; 8],
        data: Vec<u8>,
        visit: Visit,
    ) -> Outcome {
        let setup = Setup::from_bytes(bytes);
        if setup.request_type == 0 && setup.request == SET_ADDRESS {
            self.address = setup.value as u8 & 0x7f;
            return Outcome::Done(0);
        }
        let mut sent = data.clone();
        sent.resize(setup.length.into(), 0);
        let reply = self.track(device, 0, visit, |device| device.control(&setup, &mut sent));
        match outcome(reply) {
            Outcome::Done(_) => Outcome::Done(0),
            Outcome::Nak => {
                self.stage = Stage::Request { setup: bytes, data };
                Outcome::Nak
            }
            failed => {
                self.stage = Stage::Stalled;
                failed
            }
        }
    }

    pub fn input(
        &mut self,
        device: &dyn UsbDevice,
        endpoint: u8,
        data: &mut [u8],
        visit: Visit,
    ) -> Outcome {
        if endpoint != 0 {
            let address = IN | endpoint;
            return outcome(self.track(device, address, visit, |device| {
                device.transfer(address, data)
            }));
        }
        if let Some(outcome) = self.ask(device, visit) {
            return outcome;
        }
        match std::mem::take(&mut self.stage) {
            Stage::Reply { data: reply, sent } => {
                let length = (reply.len() - sent).min(data.len());
                data[..length].copy_from_slice(&reply[sent..sent + length]);
                let sent = sent + length;
                self.stage = Stage::Reply { data: reply, sent };
                Outcome::Done(length)
            }
            Stage::Request { setup, data } => self.finish(device, setup, data, visit),
            Stage::Idle | Stage::Stalled | Stage::Asked { .. } => {
                self.stage = Stage::Stalled;
                Outcome::Stall
            }
        }
    }

    pub fn output(
        &mut self,
        device: &dyn UsbDevice,
        endpoint: u8,
        data: &[u8],
        visit: Visit,
    ) -> Outcome {
        if endpoint != 0 {
            return outcome(self.track(device, endpoint, visit, |device| {
                device.transfer(endpoint, &mut data.to_vec())
            }));
        }
        // A request with no data stage, whose status stage this is.
        if let Some(outcome) = self.ask(device, visit) {
            return outcome;
        }
        match &mut self.stage {
            // The device takes no more than the setup packet's length, and
            // a guest could otherwise send without end.
            Stage::Request {
                setup,
                data: received,
            } => {
                let length = Setup::from_bytes(*setup).length;
                let taken = data
                    .len()
                    .min(usize::from(length).saturating_sub(received.len()));
                received.extend(&data[..taken]);
                Outcome::Done(taken)
            }
            // The status stage of a reply, which may end it early.
            Stage::Reply { .. } => {
                self.stage = Stage::Idle;
                Outcome::Done(0)
            }
            Stage::Idle | Stage::Stalled | Stage::Asked { .. } => {
                self.stage = Stage::Stalled;
                Outcome::Stall
            }
        }
    }

    fn track(
        &mut self,
        device: &dyn UsbDevice,
        address: u8,
        visit: Visit,
        transfer: impl FnOnce(&dyn UsbDevice) -> Reply,
    ) -> Reply {
        if self
            .waiting
            .get(&address)
            .is_some_and(|waiting| waiting.visit.descriptor != visit.descriptor)
        {
            self.waiting.remove(&address);
            device.cancel(address);
        }
        let reply = transfer(device);
        if reply == Reply::Pending {
            let seen = self.walks;
            self.waiting.insert(address, Waiting { visit, seen });
        } else {
            self.waiting.remove(&address);
        }
        reply
    }

    pub fn sweep(&mut self, device: Option<&dyn UsbDevice>, doorbell: bool) {
        let walks = self.walks;
        self.waiting.retain(|&address, waiting| {
            let unseen = walks - waiting.seen;
            let stale = match waiting.visit.asynchronous {
                true => unseen >= STALE_ASYNCHRONOUS || doorbell && unseen != 0,
                false => unseen >= STALE_PERIODIC,
            };
            if stale && let Some(device) = device {
                device.cancel(address);
            }
            !stale
        });
        self.walks += 1;
    }
}
