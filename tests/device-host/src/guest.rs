//! A guest's view of the machine: registers, guest memory, the FIFO or
//! command buffers, and the surfaces and transfers the suites share.
use crate::{
    extension::Channel,
    machine::{Machine, Options, Pointer, Shape},
    state::State,
};
use std::{
    cell::RefCell,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

/// The render target's size.
pub const W: u32 = 8;
pub const H: u32 = 8;
/// Where the suites map the SVGA3 registers and VRAM, and the SVGA2 ports.
const REGISTERS: u64 = 0xf100_0000;
const VRAM: u64 = 0xe000_0000;
const FIFO: u64 = 0xf000_0000;
const PORTS: u64 = 0xc000;
/// A command buffer's header and its commands.
const HEADER: u64 = 0x20_0000;
const COMMANDS: u64 = 0x21_0000;
/// GMR 11's two pages, through which surface transfers pass.
pub const TRANSFER: u64 = 0xa0_0000;
const GMR: u32 = 11;
/// The SVGA2 FIFO's command area.
const FIFO_MIN: u32 = 0x48c;
const FIFO_MAX: u32 = 0x2_0000;

/// A command buffer the device completed with an error.
#[derive(Debug)]
pub struct Rejected(pub [u32; 2]);

/// Waits up to ten seconds for `ready`.
pub fn wait(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready() {
        assert!(Instant::now() < deadline, "the device made no progress");
        thread::sleep(Duration::from_millis(1));
    }
}

/// Little-endian bytes of 32-bit words.
pub fn bytes(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|word| word.to_le_bytes()).collect()
}

/// 32-bit words of little-endian bytes.
pub fn words(bytes: &[u8]) -> Vec<u32> {
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|&word| u32::from_le_bytes(word))
        .collect()
}

pub struct Guest {
    machine: Arc<Machine>,
    pub svga3: bool,
    /// Whether the device offers command buffers.
    pub objects: bool,
    /// The extension channel commands go through, once negotiated.
    pub(crate) ring: RefCell<Option<Channel>>,
}

impl Drop for Guest {
    fn drop(&mut self) {
        self.machine.quit();
    }
}

/// Why no machine of `options` starts, if none does.
pub fn refusal(options: Options) -> Option<String> {
    Machine::new(options).err()
}

impl Guest {
    pub fn new(options: Options) -> Self {
        let (svga3, objects) = (options.svga3, options.svga3 || options.objects);
        let machine = Machine::new(options).expect("starting the device");
        Self {
            machine,
            svga3,
            objects,
            ring: RefCell::default(),
        }
    }

    /// The cursor head 0 shows: its size and hotspot with its pixels, and
    /// its position and visibility.
    pub fn cursor(&self) -> (Option<Shape>, Option<Pointer>) {
        let host = &self.machine.host;
        (
            host.cursor.lock().unwrap().clone(),
            *host.pointer.lock().unwrap(),
        )
    }

    /// Saves the machine's state and ends it.
    pub fn save(self) -> State {
        State::save(&self.machine).expect("saving the device")
    }

    /// A machine that continues from `state`.
    pub fn restore(state: &State, options: Options) -> Self {
        assert_eq!(
            thufur_svga_device::Device::saved_memory(&state.stream),
            Some(options.memory_mb)
        );
        let guest = Self::new(Options {
            incoming: true,
            ..options
        });
        state.load(&guest.machine).expect("loading the device");
        guest
    }

    pub fn read(&self, address: u64, bytes: usize) -> Vec<u8> {
        let mut data = vec![0; bytes];
        self.machine.hold().memory_read(address, &mut data);
        data
    }

    pub fn write(&self, address: u64, data: &[u8]) {
        self.machine.hold().memory_write(address, data);
    }

    pub fn read32(&self, address: u64) -> u32 {
        u32::from_le_bytes(self.read(address, 4).try_into().unwrap())
    }

    pub fn read64(&self, address: u64) -> u64 {
        u64::from_le_bytes(self.read(address, 8).try_into().unwrap())
    }

    pub fn write32(&self, address: u64, value: u32) {
        self.write(address, &value.to_le_bytes());
    }

    pub fn write64(&self, address: u64, value: u64) {
        self.write(address, &value.to_le_bytes());
    }

    pub fn inl(&self, port: u64) -> u32 {
        self.machine.hold().port_read(port, 4) as u32
    }

    pub fn outl(&self, port: u64, value: u32) {
        self.machine.hold().port_write(port, value, 4);
    }

    /// Writes PCI configuration of the SVGA function in `slot`.
    pub fn pci_write(&self, slot: u32, offset: u32, value: u32) {
        self.outl(0xcf8, 0x8000_0000 | slot << 11 | offset);
        self.outl(0xcfc, value);
    }

    /// The slot of the SVGA function.
    pub fn slot(&self) -> u32 {
        let id = if self.svga3 { 0x0406_15ad } else { 0x0405_15ad };
        (0..32)
            .find(|slot| {
                self.outl(0xcf8, 0x8000_0000 | slot << 11);
                self.inl(0xcfc) == id
            })
            .expect("the SVGA PCI function")
    }

    pub fn reg(&self, index: u32, value: u32) {
        if self.svga3 {
            self.write32(REGISTERS + u64::from(index) * 4, value);
        } else {
            self.outl(PORTS, index);
            self.outl(PORTS + 1, value);
        }
    }

    pub fn get(&self, index: u32) -> u32 {
        if self.svga3 {
            self.read32(REGISTERS + u64::from(index) * 4)
        } else {
            self.outl(PORTS, index);
            self.inl(PORTS + 1)
        }
    }

    /// A 3D capability.
    pub fn cap(&self, index: u32) -> u32 {
        self.reg(52, index);
        if self.svga3 {
            self.read32(REGISTERS + 0xd0)
        } else {
            self.inl(PORTS + 1)
        }
    }

    /// Decodes the BARs, enables the device at 8x8 and maps GMR 11 over
    /// [`TRANSFER`].
    pub fn configure(&self) {
        let slot = self.slot();
        let bars: &[(u32, u64)] = if self.svga3 {
            &[(0x10, REGISTERS), (0x18, VRAM)]
        } else {
            &[(0x10, PORTS + 1), (0x14, VRAM), (0x18, FIFO)]
        };
        for &(offset, address) in bars {
            self.pci_write(slot, offset, address as u32);
        }
        self.pci_write(slot, 4, 7);
        let id = if self.svga3 { 0x9000_0003 } else { 0x9000_0002 };
        for (index, value) in [(0, id), (1, 1), (2, W), (3, H), (7, 32)] {
            self.reg(index, value);
        }
        if !self.svga3 {
            for (offset, value) in [(0, FIFO_MIN), (4, FIFO_MAX), (8, FIFO_MIN), (12, FIFO_MIN)] {
                self.write32(FIFO + offset, value);
            }
        }
        self.reg(20, 1);
        if self.objects {
            self.submit(&[1, 1, 0], 0x3f, None)
                .expect("starting context 0x3f");
        }
        self.map_transfer(2);
    }

    /// Points GMR 11 at `pages` pages from [`TRANSFER`].
    pub fn map_transfer(&self, pages: u32) {
        self.write(0x11_0000, &bytes(&[(TRANSFER >> 12) as u32, pages, 0, 0]));
        self.reg(41, GMR);
        self.reg(42, 0x110);
    }

    /// Runs `commands` as one SVGA3 command buffer, or packet once the
    /// extension is negotiated, for DX context `dx` if any, and waits for
    /// its completion.
    pub fn submit(&self, commands: &[u32], context: u64, dx: Option<u32>) -> Result<(), Rejected> {
        if let Some(channel) = self.ring.borrow_mut().as_mut() {
            return channel.run(self, commands, dx.unwrap_or(0));
        }
        let data = bytes(commands);
        self.write(COMMANDS, &data);
        let header = [
            0,
            0,
            1,
            0,
            if dx.is_some() { 3 } else { 1 },
            data.len() as u32,
            COMMANDS as u32,
            0,
            0,
            dx.unwrap_or(0),
            0,
            0,
            0,
            0,
            0,
            0,
        ];
        self.write(HEADER, &bytes(&header));
        if self.svga3 {
            self.write64(REGISTERS + 0xc0, HEADER | context);
        } else {
            // SVGA II takes the address through its ports, the low half last.
            let address = HEADER | context;
            self.reg(49, (address >> 32) as u32);
            self.reg(48, address as u32);
        }
        let mut status = [0; 2];
        wait(|| {
            status = [self.read32(HEADER), self.read32(HEADER + 4)];
            status[0] != 0
        });
        if status == [1, 0] {
            Ok(())
        } else {
            Err(Rejected(status))
        }
    }

    /// Runs `commands` through the FIFO or a command buffer.
    pub fn fifo(&self, commands: &[u32]) {
        if self.svga3 {
            self.submit(commands, 0, None)
                .expect("a completed command buffer");
            return;
        }
        let next = self.post(commands);
        self.reg(21, 1);
        wait(|| self.read32(FIFO + 12) == next && self.get(22) == 0);
    }

    /// Writes `commands` to the FIFO and moves NEXT past them, as a driver
    /// does before it rings or without ringing at all; NEXT's new value.
    pub fn post(&self, commands: &[u32]) -> u32 {
        let mut data = bytes(commands).into_iter().peekable();
        let mut next = self.read32(FIFO + 8);
        assert!(data.len() < (FIFO_MAX - FIFO_MIN) as usize);
        while data.peek().is_some() {
            let chunk: Vec<u8> = data.by_ref().take((FIFO_MAX - next) as usize).collect();
            self.write(FIFO + u64::from(next), &chunk);
            next += chunk.len() as u32;
            if next == FIFO_MAX {
                next = FIFO_MIN;
            }
        }
        self.write32(FIFO + 8, next);
        next
    }

    /// The fence the FIFO last passed.
    pub fn fifo_fence(&self) -> u32 {
        self.read32(FIFO + 24)
    }

    /// Runs one 3D command.
    pub fn send(&self, command: u32, words: &[u32]) {
        self.fifo(&command3d(command, words));
    }

    /// Runs one 3D command of DX context `cid`.
    pub fn send_dx(&self, cid: u32, command: u32, words: &[u32]) {
        self.submit(&command3d(command, words), 0, Some(cid))
            .unwrap_or_else(|error| panic!("command {command} rejected: {error:?}"));
    }

    /// Asserts that the device rejects one 3D command.
    pub fn rejects(&self, command: u32, words: &[u32], dx: Option<u32>) {
        assert!(
            self.submit(&command3d(command, words), 0, dx).is_err(),
            "command {command} accepted"
        );
    }

    /// Defines a surface of one level.
    pub fn define(&self, sid: u32, format: u32, width: u32, height: u32, flags: u32) {
        self.send(
            1040,
            &[sid, flags, format, 1, 0, 0, 0, 0, 0, width, height, 1],
        );
    }

    /// Uploads `data` into level 0 of surface `sid`, or with none, reads it
    /// back through bytes of 0xa5.
    pub fn dma(
        &self,
        sid: u32,
        width: u32,
        height: u32,
        pixel: u32,
        data: Option<&[u8]>,
    ) -> Vec<u8> {
        self.dma_level(sid, 0, width, height, pixel, data)
    }

    /// `dma` of mip `level`.
    pub fn dma_level(
        &self,
        sid: u32,
        level: u32,
        width: u32,
        height: u32,
        pixel: u32,
        data: Option<&[u8]>,
    ) -> Vec<u8> {
        self.dma_image(sid, [0, level, 0], width, height, pixel, data)
    }

    /// `dma` of the image at `[layer, level, slice]`.
    pub fn dma_image(
        &self,
        sid: u32,
        [layer, level, slice]: [u32; 3],
        width: u32,
        height: u32,
        pixel: u32,
        data: Option<&[u8]>,
    ) -> Vec<u8> {
        let size = (width * height * pixel) as usize;
        self.write(TRANSFER, data.unwrap_or(&vec![0xa5; size]));
        let direction = if data.is_some() { 1 } else { 2 };
        #[rustfmt::skip]
        let words = [
            GMR, 0, width * pixel, sid, layer, level, direction,
            0, 0, slice, width, height, 1, 0, 0, 0,
        ];
        self.send(1044, &words);
        self.read(TRANSFER, size)
    }

    /// What `head` shows as RGB rows, once its scanout passes finish.
    pub fn screen(&self, head: u32) -> (u32, u32, Vec<u8>) {
        let mut held = self.machine.hold();
        held.device().scanout_drain();
        held.device().refresh();
        held.frame(head).expect("a head")
    }

    /// Has the displays publish at a slow pace, as while the host shows none
    /// of them, or at the guest's again.
    pub fn desktop_paced(&self, paced: bool) {
        self.machine.hold().device().desktop_paced(paced);
    }

    /// Whether the guest turned `head` off, which its black picture alone
    /// does not say.
    pub fn off(&self, head: u32) -> bool {
        self.machine.hold().off(head)
    }
}

pub fn command3d(command: u32, words: &[u32]) -> Vec<u32> {
    let mut commands = vec![command, words.len() as u32 * 4];
    commands.extend_from_slice(words);
    commands
}
