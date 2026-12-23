//! USB function models shared by every host controller: a device answers
//! control requests on its default pipe, polls of its interrupt endpoints
//! and transfers on its bulk endpoints, and moves the packets of its
//! isochronous ones. Controllers own addressing and the wire protocol;
//! devices see only requests and payloads.
pub mod carrier;
pub mod ehci;
pub mod hid;
pub mod passthrough;
pub mod uhci;
mod wire;
pub mod xhci;

use std::sync::Arc;

/// A controller whose ports take a device while the machine runs.
pub trait Ports: Send + Sync {
    /// Plugs `device` into `port` (0-based) in place of what it held, which
    /// the guest sees as a connect status change.
    fn plug(&self, port: usize, device: Option<Arc<dyn UsbDevice>>);
}

impl Ports for Arc<xhci::Xhci> {
    fn plug(&self, port: usize, device: Option<Arc<dyn UsbDevice>>) {
        xhci::Xhci::plug(self, port, device);
    }
}

impl Ports for Arc<ehci::Ehci> {
    fn plug(&self, port: usize, device: Option<Arc<dyn UsbDevice>>) {
        ehci::Ehci::plug(self, port, device);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Speed {
    Low,
    Full,
    High,
    Super,
}

#[derive(Clone, Copy, Debug)]
pub struct Setup {
    pub request_type: u8,
    pub request: u8,
    pub value: u16,
    pub index: u16,
    pub length: u16,
}

impl Setup {
    pub fn from_bytes(bytes: [u8; 8]) -> Self {
        let word = |at: usize| u16::from_le_bytes([bytes[at], bytes[at + 1]]);
        Self {
            request_type: bytes[0],
            request: bytes[1],
            value: word(2),
            index: word(4),
            length: word(6),
        }
    }

    pub fn is_in(&self) -> bool {
        self.request_type & 0x80 != 0
    }
}

/// Called when a device has an answer for a transfer it left pending.
pub type Wake = Arc<dyn Fn() + Send + Sync>;

/// Bit 7 of an endpoint address, set for an IN endpoint.
pub const IN: u8 = 0x80;

/// How a device answered a transfer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Reply {
    /// The bytes moved.
    Done(usize),
    /// The device halted the endpoint.
    Stall,
    /// The transfer failed on the bus, as a host device's can.
    Error,
    /// Not answered yet. The device wakes the controller when it has the
    /// answer, and the controller asks again with the same transfer or
    /// cancels it; a device with nothing to send, or no room, answers so.
    Pending,
}

/// The most packets of one [`Run`].
pub const RUN: usize = 128;

/// Consecutive packets of an isochronous endpoint, one for each of its
/// service intervals.
#[derive(Clone, Debug, Default)]
pub struct Run {
    /// The packets' rooms one after another, whatever each moved.
    pub data: Vec<u8>,
    pub packets: Vec<Packet>,
}

#[derive(Clone, Copy, Debug)]
pub struct Packet {
    /// Its room in the data.
    pub length: usize,
    /// The bytes it moved, or `None` before that and for one the bus lost.
    pub moved: Option<usize>,
}

/// A request a device answers at once: the bytes moved, or `None` to stall.
impl From<Option<usize>> for Reply {
    fn from(moved: Option<usize>) -> Self {
        moved.map_or(Self::Stall, Self::Done)
    }
}

pub trait UsbDevice: Send + Sync {
    fn speed(&self) -> Speed;

    /// Whether the device is built into the machine, so that the guest
    /// offers no way to eject it.
    fn built_in(&self) -> bool {
        false
    }

    /// Handles a control request on the default pipe. Device-to-host
    /// requests fill `data`, which holds `setup.length` bytes, and
    /// host-to-device requests read it.
    fn control(&self, setup: &Setup, data: &mut [u8]) -> Reply;

    /// Moves a transfer on the interrupt or bulk endpoint at `address`: an
    /// IN transfer fills `data` and an OUT transfer reads it.
    fn transfer(&self, address: u8, data: &mut [u8]) -> Reply;

    /// Takes packets for the isochronous endpoint at `address`, to move after
    /// those it still has. A device without such endpoints never answers.
    fn queue(&self, _address: u8, _run: Run) {}

    /// Gives back the oldest run it took on the endpoint at `address` once it
    /// moved, for which it wakes the controller.
    fn finished(&self, _address: u8) -> Option<Run> {
        None
    }

    /// Forgets what is pending on the endpoint at `address`, 0 for the
    /// default pipe, which the controller gave up.
    fn cancel(&self, _address: u8) {}

    /// Returns the device to its default state, as a bus reset does, and
    /// forgets every pending transfer.
    fn reset(&self);

    fn set_wake(&self, wake: Wake);
}

const GET_STATUS: u8 = 0x00;
const CLEAR_FEATURE: u8 = 0x01;
const SET_FEATURE: u8 = 0x03;
pub(crate) const GET_DESCRIPTOR: u8 = 0x06;
const GET_CONFIGURATION: u8 = 0x08;
const SET_CONFIGURATION: u8 = 0x09;
const GET_INTERFACE: u8 = 0x0a;
const SET_INTERFACE: u8 = 0x0b;
const SET_SEL: u8 = 0x30;
const SET_ISOCH_DELAY: u8 = 0x31;

const DEVICE: u8 = 1;
const CONFIGURATION: u8 = 2;
const STRING: u8 = 3;
const BOS: u8 = 15;

/// What a simple single-configuration device reports about itself.
pub struct Descriptors {
    pub vendor: u16,
    pub product: u16,
    /// Manufacturer, product and serial number.
    pub strings: [&'static str; 3],
    /// The configuration descriptor's interfaces and endpoints, after its
    /// nine-byte header.
    pub interfaces: Vec<u8>,
    pub interface_count: u8,
    /// A USB 3 device on a SuperSpeed port, with a BOS descriptor.
    pub super_speed: bool,
    /// A platform capability for the BOS descriptor, which a USB 2 device
    /// then reports as USB 2.1 so that Windows asks for it.
    pub platform: Option<Vec<u8>>,
}

impl Descriptors {
    fn device(&self) -> Vec<u8> {
        let mut data = vec![18, DEVICE];
        // USB 2.0 with a 64-byte default pipe, or USB 3.0 with a 512-byte
        // one; the class is defined by the interface.
        if self.super_speed {
            data.extend(0x0300u16.to_le_bytes());
            data.extend([0, 0, 0, 9]);
        } else {
            let version: u16 = if self.platform.is_some() {
                0x0210
            } else {
                0x0200
            };
            data.extend(version.to_le_bytes());
            data.extend([0, 0, 0, 64]);
        }
        data.extend(self.vendor.to_le_bytes());
        data.extend(self.product.to_le_bytes());
        data.extend(0x0001u16.to_le_bytes());
        // String indices, one configuration.
        data.extend([1, 2, 3, 1]);
        data
    }

    fn configuration(&self) -> Vec<u8> {
        let total = 9 + self.interfaces.len() as u16;
        let mut data = vec![9, CONFIGURATION];
        data.extend(total.to_le_bytes());
        // Configuration 1, no string, bus powered, 100 mA.
        data.extend([self.interface_count, 1, 0, 0x80, 50]);
        data.extend(&self.interfaces);
        data
    }

    /// The USB 2.0 extension, without LPM; on SuperSpeed the SuperSpeed
    /// capability, full, high and SuperSpeed with fixed exit latencies;
    /// then any platform capability.
    fn bos(&self) -> Option<Vec<u8>> {
        if !self.super_speed && self.platform.is_none() {
            return None;
        }
        let mut data = vec![5, BOS, 0, 0, 1];
        data.extend([7, 16, 2, 0, 0, 0, 0]);
        if self.super_speed {
            data.extend([10, 16, 3, 0, 0x0e, 0, 1, 0x0a, 0xff, 0x07]);
            data[4] += 1;
        }
        if let Some(platform) = &self.platform {
            data.extend(platform);
            data[4] += 1;
        }
        let total = data.len() as u16;
        data[2..4].copy_from_slice(&total.to_le_bytes());
        Some(data)
    }

    fn string(&self, index: u8) -> Option<Vec<u8>> {
        let text = match index {
            // English (United States).
            0 => return Some(vec![4, STRING, 0x09, 0x04]),
            1..=3 => self.strings[usize::from(index) - 1],
            _ => return None,
        };
        let mut data = vec![0, STRING];
        data.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        data[0] = data.len() as u8;
        Some(data)
    }
}

/// Device state the standard requests change.
#[derive(Clone, Copy, Debug, Default, serde::Deserialize, serde::Serialize)]
pub struct Standard {
    pub configuration: u8,
    pub remote_wakeup: bool,
}

/// Copies `source` into `data` up to the requested length.
pub fn reply(source: &[u8], data: &mut [u8]) -> Option<usize> {
    let len = source.len().min(data.len());
    data[..len].copy_from_slice(&source[..len]);
    Some(len)
}

impl Standard {
    /// Handles a standard request: the reply as [`UsbDevice::control`]
    /// gives it, or `None` for a request the device handles itself.
    pub fn handle(
        &mut self,
        descriptors: &Descriptors,
        setup: &Setup,
        data: &mut [u8],
    ) -> Option<Option<usize>> {
        let recipient = setup.request_type & 0x1f;
        if setup.request_type & 0x60 != 0 {
            return None;
        }
        Some(match (setup.request, recipient) {
            (GET_STATUS, 0) => reply(&[u8::from(self.remote_wakeup) << 1, 0], data),
            (GET_STATUS, _) => reply(&[0, 0], data),
            (CLEAR_FEATURE | SET_FEATURE, 0) if setup.value == 1 => {
                self.remote_wakeup = setup.request == SET_FEATURE;
                Some(0)
            }
            // Exit latencies and the isochronous delay are noted, not used.
            (SET_SEL, 0) => Some(data.len()),
            (SET_ISOCH_DELAY, 0) => Some(0),
            // Endpoint halt: endpoints never halt here.
            (CLEAR_FEATURE | SET_FEATURE, 2) if setup.value == 0 => Some(0),
            (GET_DESCRIPTOR, 0) => {
                let [index, kind] = setup.value.to_le_bytes();
                let descriptor = match kind {
                    DEVICE => Some(descriptors.device()),
                    CONFIGURATION if index == 0 => Some(descriptors.configuration()),
                    STRING => descriptors.string(index),
                    BOS => descriptors.bos(),
                    _ => None,
                };
                descriptor.and_then(|descriptor| reply(&descriptor, data))
            }
            (GET_DESCRIPTOR, _) => return None,
            (GET_CONFIGURATION, 0) => reply(&[self.configuration], data),
            (SET_CONFIGURATION, 0) if setup.value <= 1 => {
                self.configuration = setup.value as u8;
                Some(0)
            }
            (GET_INTERFACE, 1) => reply(&[0], data),
            (SET_INTERFACE, 1) if setup.value == 0 => Some(0),
            _ => None,
        })
    }
}
