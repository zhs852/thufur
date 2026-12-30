use nusb::{
    MaybeFuture,
    io::{EndpointRead, EndpointWrite},
    transfer::{Bulk, In, Out},
};
use std::{
    io::{self, Read, Write},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

/// Unregistered VID/PID; match `NAME` too so a passed-through device cannot collide.
pub(super) const VENDOR: u16 = 0x5448;
pub(super) const PRODUCT: u16 = 0x0001;
const NAME: &str = "Thufur Tools";
const BULK_IN: u8 = 0x81;
const BULK_OUT: u8 = 0x02;
const TRANSFER: usize = 64 * 1024;
/// How long a read waits before it looks whether the carrier closed.
const WAKE: Duration = Duration::from_millis(500);

pub struct Carrier {
    reader: Mutex<EndpointRead<Bulk>>,
    writer: Mutex<EndpointWrite<Bulk>>,
    closed: AtomicBool,
}

impl Carrier {
    pub fn open() -> Option<Self> {
        let device = nusb::list_devices().wait().ok()?.find(|device| {
            device.vendor_id() == VENDOR
                && device.product_id() == PRODUCT
                && device.product_string() == Some(NAME)
        })?;
        let interface = device.open().wait().ok()?.claim_interface(0).wait().ok()?;
        let reader = interface
            .endpoint::<Bulk, In>(BULK_IN)
            .ok()?
            .reader(TRANSFER)
            .with_read_timeout(WAKE);
        let writer = interface
            .endpoint::<Bulk, Out>(BULK_OUT)
            .ok()?
            .writer(TRANSFER);
        Some(Self {
            reader: Mutex::new(reader),
            writer: Mutex::new(writer),
            closed: AtomicBool::new(false),
        })
    }
}

impl crate::runtime::Carrier for Carrier {
    fn read(&self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.closed() {
            return Err(io::ErrorKind::NotConnected.into());
        }
        let mut reader = self.reader.lock().unwrap_or_else(|p| p.into_inner());
        match reader.read(buffer) {
            Err(error) if error.kind() == io::ErrorKind::TimedOut => Ok(0),
            result => result,
        }
    }

    fn write(&self, bytes: &[u8]) -> io::Result<()> {
        if self.closed() {
            return Err(io::ErrorKind::NotConnected.into());
        }
        let mut writer = self.writer.lock().unwrap_or_else(|p| p.into_inner());
        writer.write_all(bytes)?;
        writer.flush()
    }

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    fn closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }
}
