//! The NDIS 6.30 boundary: driver and adapter lifetime, the interrupt, the
//! send and receive paths and OID requests. NDIS-owned pointers and the
//! callback ABI stay in this module; the adapter's logic is [`device`].
mod raw {
    #![allow(
        non_camel_case_types,
        non_snake_case,
        non_upper_case_globals,
        dead_code,
        unsafe_op_in_unsafe_fn,
        clippy::all,
        clippy::undocumented_unsafe_blocks
    )]
    include!(concat!(env!("OUT_DIR"), "/bindings.rs"));
}
mod oid;

use crate::device::{self, Bar, Control, Device, Offload, Packet, Receive, Transmit};
use core::{
    cell::UnsafeCell,
    ffi::c_void,
    mem::{size_of, zeroed},
    ptr::{self, null_mut},
    sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering, fence},
};
use raw::*;

include!(concat!(env!("OUT_DIR"), "/version.rs"));

const TAG: u32 = u32::from_le_bytes(*b"ThNt");
/// Transmit bounce buffers, each holding the largest packet.
const TX_BUFFERS: usize = 16;
const TX_BUFFER: u32 = device::MAX_PACKET as u32;
/// Receive buffers: one behind each ring slot, and three times as many
/// spares to stand in for the ones the stack holds.
const RX_BUFFERS: usize = 4 * device::RING as usize;
const RX_SIZE: u32 = RX_BUFFERS as u32 * device::RX_BUFFER;

static DRIVER: AtomicPtr<c_void> = AtomicPtr::new(null_mut());

struct Mmio {
    pass_through: *mut u32,
    virtual_device: *mut u32,
}

impl device::Registers for Mmio {
    fn read(&self, bar: Bar, offset: u32) -> u32 {
        let base = match bar {
            Bar::PassThrough => self.pass_through,
            Bar::Virtual => self.virtual_device,
        };
        // SAFETY: Both BARs are mapped for the adapter's lifetime, and every
        // offset the device logic uses lies inside their 4 KiB.
        unsafe { base.add(offset as usize / 4).read_volatile() }
    }

    fn write(&self, bar: Bar, offset: u32, value: u32) {
        let base = match bar {
            Bar::PassThrough => self.pass_through,
            Bar::Virtual => self.virtual_device,
        };
        // SAFETY: As for read.
        unsafe { base.add(offset as usize / 4).write_volatile(value) }
    }
}

#[derive(Clone, Copy)]
struct Shared {
    virtual_address: *mut u8,
    physical: u64,
    length: u32,
}

impl Shared {
    const EMPTY: Self = Self {
        virtual_address: null_mut(),
        physical: 0,
        length: 0,
    };
}

impl Control for Shared {
    fn physical(&self) -> u64 {
        self.physical
    }

    fn read(&self, offset: usize, out: &mut [u8]) {
        // SAFETY: The device logic stays inside the control block it sized.
        unsafe {
            ptr::copy_nonoverlapping(
                self.virtual_address.add(offset),
                out.as_mut_ptr(),
                out.len(),
            )
        }
    }

    fn write(&mut self, offset: usize, data: &[u8]) {
        // SAFETY: As for read.
        unsafe {
            ptr::copy_nonoverlapping(data.as_ptr(), self.virtual_address.add(offset), data.len())
        }
    }

    fn barrier(&self) {
        fence(Ordering::SeqCst);
    }
}

#[derive(Default)]
struct Statistics {
    sent: AtomicU64,
    sent_bytes: AtomicU64,
    received: AtomicU64,
    received_bytes: AtomicU64,
    dropped: AtomicU64,
}

/// The receive buffers, in nonpaged memory of their own, whose zeroed state
/// is empty. Received frames go up in their buffers, which the stack returns
/// later; the ring takes a spare in each one's place meanwhile.
struct Buffers {
    /// Each buffer's list, set once at initialization; its first miniport
    /// field holds the buffer's number.
    lists: [*mut NET_BUFFER_LIST; RX_BUFFERS],
    /// The buffer behind each ring slot, touched only by the DPC.
    slots: UnsafeCell<[u16; device::RING as usize]>,
    /// Under [`Adapter::receiving`].
    spare: UnsafeCell<Spare>,
}

/// Buffers neither the ring nor the stack holds, and the pause the stack's
/// holds keep waiting.
struct Spare {
    free: [u16; RX_BUFFERS],
    count: usize,
    /// Buffers the stack holds, and indications under way.
    held: u32,
    /// A pause waits for the stack to return everything it holds.
    pausing: bool,
}

/// What the send path changes, under the adapter's lock.
struct Sending {
    transmit: Transmit,
    control: Shared,
    free: u32,
}

struct Adapter {
    handle: NDIS_HANDLE,
    dma: NDIS_HANDLE,
    interrupt: NDIS_HANDLE,
    pool: NDIS_HANDLE,
    mmio: Mmio,
    registers: [(u64, u32); 2],
    mac: [u8; 6],
    control: Shared,
    rx: Shared,
    tx: [Shared; TX_BUFFERS],
    buffers: *mut Buffers,
    lock: UnsafeCell<KSPIN_LOCK>,
    receiving: UnsafeCell<KSPIN_LOCK>,
    /// Keeps a command and the result read after it together.
    commanding: UnsafeCell<KSPIN_LOCK>,
    sending: UnsafeCell<Option<Sending>>,
    /// Touched only by the interrupt's DPC, and by halt once it has stopped.
    receive: UnsafeCell<Option<Receive>>,
    paused: AtomicBool,
    filter: UnsafeCell<u32>,
    statistics: Statistics,
    /// The step of initialization under way, logged if it fails.
    stage: u32,
}

impl Adapter {
    fn sending<R>(&self, work: impl FnOnce(&mut Sending) -> R) -> Option<R> {
        // SAFETY: The spin lock serializes every user of `sending`, and the
        // adapter outlives every NDIS call into it.
        unsafe {
            let irql = KeAcquireSpinLockRaiseToDpc(self.lock.get());
            let result = (*self.sending.get()).as_mut().map(work);
            KeReleaseSpinLock(self.lock.get(), irql);
            result
        }
    }

    fn command<R>(&self, work: impl FnOnce(&Mmio) -> R) -> R {
        // SAFETY: The spin lock serializes every command.
        unsafe {
            let irql = KeAcquireSpinLockRaiseToDpc(self.commanding.get());
            let result = work(&self.mmio);
            KeReleaseSpinLock(self.commanding.get(), irql);
            result
        }
    }

    fn buffers(&self) -> &Buffers {
        // SAFETY: Initialization allocates the buffers before NDIS can call
        // anything that reaches them, and halt frees them last.
        unsafe { &*self.buffers }
    }

    fn spare<R>(&self, work: impl FnOnce(&mut Spare) -> R) -> R {
        // SAFETY: The spin lock serializes every user of the spares.
        unsafe {
            let irql = KeAcquireSpinLockRaiseToDpc(self.receiving.get());
            let result = work(&mut *self.buffers().spare.get());
            KeReleaseSpinLock(self.receiving.get(), irql);
            result
        }
    }

    /// Ends the holds `returned` counts, which the stack or an indication
    /// had; the last one completes a waiting pause.
    fn release(&self, returned: impl FnOnce(&mut Spare) -> u32) {
        let finished = self.spare(|spare| {
            spare.held -= returned(spare);
            let finished = spare.held == 0 && spare.pausing;
            spare.pausing &= !finished;
            finished
        });
        if finished {
            // SAFETY: Pause returned pending and nothing is held any longer.
            unsafe { NdisMPauseComplete(self.handle) }
        }
    }

    fn reap(sending: &mut Sending) {
        let free = &mut sending.free;
        sending
            .transmit
            .complete(&sending.control, |token| *free |= 1 << token);
    }
}

fn status_ok(status: NDIS_STATUS) -> bool {
    status >= 0
}

fn allocate<T>(value: T) -> Option<*mut T> {
    let pointer = zeroed_pool::<T>()?;
    // SAFETY: A nonpaged allocation of the type's size, written once.
    unsafe { pointer.write(value) };
    Some(pointer)
}

fn zeroed_pool<T>() -> Option<*mut T> {
    // SAFETY: ExAllocatePool2 returns zeroed memory of the size asked or
    // null.
    let pointer = unsafe { ExAllocatePool2(THUFUR_NONPAGED, size_of::<T>() as u64, TAG) };
    (!pointer.is_null()).then_some(pointer.cast())
}

fn header(kind: u32, revision: u8, size: u16) -> NDIS_OBJECT_HEADER {
    NDIS_OBJECT_HEADER {
        Type: kind as u8,
        Revision: revision,
        Size: size,
    }
}

/// # Safety
/// `adapter` came from [`initialize`] and NDIS gives it out to no one else.
unsafe fn shared(adapter: &mut Adapter, length: u32) -> Option<Shared> {
    // SAFETY: The adapter registered for DMA, so NDIS may allocate shared
    // memory for it; both outputs are written before the call returns.
    unsafe {
        let mut virtual_address = null_mut();
        let mut physical: PHYSICAL_ADDRESS = zeroed();
        NdisMAllocateSharedMemory(
            adapter.handle,
            length,
            1,
            &mut virtual_address,
            &mut physical,
        );
        if virtual_address.is_null() {
            return None;
        }
        Some(Shared {
            virtual_address: virtual_address.cast(),
            physical: physical.QuadPart as u64,
            length,
        })
    }
}

/// Releases what [`initialize`] acquired, in reverse.
///
/// # Safety
/// `adapter` came from [`initialize`]; the device and interrupt are stopped.
unsafe fn release(adapter: *mut Adapter) {
    // SAFETY: Each handle and allocation is released once, and only when it
    // was acquired.
    unsafe {
        let a = &mut *adapter;
        if !a.buffers.is_null() {
            for list in (*a.buffers).lists {
                if !list.is_null() {
                    let buffer = (*list).__bindgen_anon_1.__bindgen_anon_1.FirstNetBuffer;
                    let mdl = (*buffer).__bindgen_anon_1.__bindgen_anon_1.MdlChain;
                    NdisFreeNetBufferList(list);
                    NdisFreeMdl(mdl);
                }
            }
            ExFreePoolWithTag(a.buffers.cast(), TAG);
        }
        if !a.pool.is_null() {
            NdisFreeNetBufferListPool(a.pool);
        }
        for memory in a.tx.iter().chain([&a.rx, &a.control]) {
            if !memory.virtual_address.is_null() {
                let mut physical: PHYSICAL_ADDRESS = zeroed();
                physical.QuadPart = memory.physical as i64;
                NdisMFreeSharedMemory(
                    a.handle,
                    memory.length,
                    1,
                    memory.virtual_address.cast(),
                    physical,
                );
            }
        }
        if !a.dma.is_null() {
            NdisMDeregisterScatterGatherDma(a.dma);
        }
        for (mapped, (_, length)) in [a.mmio.pass_through, a.mmio.virtual_device]
            .into_iter()
            .zip(a.registers)
        {
            if !mapped.is_null() {
                NdisMUnmapIoSpace(a.handle, mapped.cast(), length);
            }
        }
        ptr::drop_in_place(adapter);
        ExFreePoolWithTag(adapter.cast(), TAG);
    }
}

unsafe extern "C" fn process_sg_list(
    _: PDEVICE_OBJECT,
    _: PVOID,
    _: PSCATTER_GATHER_LIST,
    _: PVOID,
) {
}

/// # Safety
/// NDIS calls this once per adapter at PASSIVE_LEVEL with valid parameters.
unsafe extern "C" fn initialize(
    handle: NDIS_HANDLE,
    _driver: NDIS_HANDLE,
    parameters: PNDIS_MINIPORT_INIT_PARAMETERS,
) -> NDIS_STATUS {
    let adapter = Adapter {
        handle,
        dma: null_mut(),
        interrupt: null_mut(),
        pool: null_mut(),
        mmio: Mmio {
            pass_through: null_mut(),
            virtual_device: null_mut(),
        },
        registers: [(0, 0); 2],
        mac: [0; 6],
        control: Shared::EMPTY,
        rx: Shared::EMPTY,
        tx: [Shared::EMPTY; TX_BUFFERS],
        buffers: null_mut(),
        lock: UnsafeCell::new(0),
        receiving: UnsafeCell::new(0),
        commanding: UnsafeCell::new(0),
        sending: UnsafeCell::new(None),
        receive: UnsafeCell::new(None),
        paused: AtomicBool::new(true),
        filter: UnsafeCell::new(0),
        statistics: Statistics::default(),
        stage: 0,
    };
    let Some(adapter) = allocate(adapter) else {
        return THUFUR_RESOURCES;
    };
    // SAFETY: The adapter is this call's alone until it returns success.
    let status = unsafe { start(adapter, parameters) };
    if !status_ok(status) {
        // SAFETY: Start stopped the device again before failing; the log
        // entry takes its two values by value.
        unsafe {
            let stage = (*adapter).stage;
            NdisWriteErrorLogEntry(handle, THUFUR_DRIVER_FAILURE, 2, stage, status as u32);
            release(adapter);
        }
    }
    status
}

/// # Safety
/// As for [`initialize`], with `adapter` freshly allocated.
unsafe fn start(adapter: *mut Adapter, parameters: PNDIS_MINIPORT_INIT_PARAMETERS) -> NDIS_STATUS {
    // SAFETY: NDIS's structures are valid for the call, and every pointer
    // this stores outlives the adapter or is released by halt.
    unsafe {
        let a = &mut *adapter;
        let mut attributes: NDIS_MINIPORT_ADAPTER_ATTRIBUTES = zeroed();
        let registration = &mut attributes.RegistrationAttributes;
        registration.Header = header(
            NDIS_OBJECT_TYPE_MINIPORT_ADAPTER_REGISTRATION_ATTRIBUTES,
            THUFUR_REGISTRATION_REVISION,
            THUFUR_REGISTRATION_SIZE,
        );
        registration.MiniportAdapterContext = adapter.cast();
        registration.AttributeFlags =
            NDIS_MINIPORT_ATTRIBUTES_HARDWARE_DEVICE | NDIS_MINIPORT_ATTRIBUTES_BUS_MASTER;
        registration.InterfaceType = _NDIS_INTERFACE_TYPE_NdisInterfacePci;
        a.stage = 1;
        let status = NdisMSetMiniportAttributes(a.handle, &mut attributes);
        if !status_ok(status) {
            return status;
        }

        // The two 4 KiB register BARs, in order; the MSI-X BAR is unused.
        a.stage = 2;
        let resources = (*parameters).AllocatedResources;
        if resources.is_null() {
            return THUFUR_ADAPTER_NOT_FOUND;
        }
        let descriptors = (*resources).PartialDescriptors.as_ptr();
        let mut found = 0;
        for index in 0..(*resources).Count as usize {
            let descriptor = &*descriptors.add(index);
            if descriptor.Type != THUFUR_RESOURCE_MEMORY || found == 2 {
                continue;
            }
            let memory = descriptor.u.Memory;
            if memory.Length != 0x1000 {
                continue;
            }
            a.registers[found] = (memory.Start.QuadPart as u64, memory.Length);
            found += 1;
        }
        if found < 2 {
            return THUFUR_ADAPTER_NOT_FOUND;
        }
        a.stage = 3;
        for (index, (start, length)) in a.registers.into_iter().enumerate() {
            let mut mapped = null_mut();
            let mut physical: PHYSICAL_ADDRESS = zeroed();
            physical.QuadPart = start as i64;
            let status = NdisMMapIoSpace(&mut mapped, a.handle, physical, length);
            if !status_ok(status) {
                return status;
            }
            match index {
                0 => a.mmio.pass_through = mapped.cast(),
                _ => a.mmio.virtual_device = mapped.cast(),
            }
        }

        a.stage = 4;
        let mut dma: NDIS_SG_DMA_DESCRIPTION = zeroed();
        dma.Header = header(
            NDIS_OBJECT_TYPE_SG_DMA_DESCRIPTION,
            THUFUR_DMA_REVISION,
            THUFUR_DMA_SIZE,
        );
        dma.Flags = NDIS_SG_DMA_64_BIT_ADDRESS;
        dma.MaximumPhysicalMapping = TX_BUFFER;
        dma.ProcessSGListHandler = Some(process_sg_list);
        let status = NdisMRegisterScatterGatherDma(a.handle, &mut dma, &mut a.dma);
        if !status_ok(status) {
            return status;
        }
        a.stage = 5;
        let (Some(control), Some(rx)) =
            (shared(a, device::CONTROL_SIZE as u32), shared(a, RX_SIZE))
        else {
            return THUFUR_RESOURCES;
        };
        a.control = control;
        a.rx = rx;
        for index in 0..TX_BUFFERS {
            let Some(buffer) = shared(a, TX_BUFFER) else {
                return THUFUR_RESOURCES;
            };
            a.tx[index] = buffer;
        }

        a.stage = 6;
        let mut pool: NET_BUFFER_LIST_POOL_PARAMETERS = zeroed();
        pool.Header = header(
            NDIS_OBJECT_TYPE_DEFAULT,
            THUFUR_POOL_REVISION,
            THUFUR_POOL_SIZE,
        );
        pool.fAllocateNetBuffer = 1;
        pool.PoolTag = TAG;
        a.pool = NdisAllocateNetBufferListPool(a.handle, &pool);
        let Some(buffers) = zeroed_pool::<Buffers>() else {
            return THUFUR_RESOURCES;
        };
        a.buffers = buffers;
        if a.pool.is_null() {
            return THUFUR_RESOURCES;
        }
        let buffers = &mut *buffers;
        for number in 0..RX_BUFFERS {
            let address =
                a.rx.virtual_address
                    .add(number * device::RX_BUFFER as usize);
            let mdl = NdisAllocateMdl(a.handle, address.cast(), device::RX_BUFFER);
            if mdl.is_null() {
                return THUFUR_RESOURCES;
            }
            let list = NdisAllocateNetBufferAndNetBufferList(
                a.pool,
                0,
                0,
                mdl,
                0,
                device::RX_BUFFER as u64,
            );
            if list.is_null() {
                NdisFreeMdl(mdl);
                return THUFUR_RESOURCES;
            }
            (*list).MiniportReserved[0] = number as PVOID;
            buffers.lists[number] = list;
        }
        // The ring starts on the first buffers; the rest are spares.
        let slots = &mut *buffers.slots.get();
        for (slot, number) in slots.iter_mut().enumerate() {
            *number = slot as u16;
        }
        let spare = &mut *buffers.spare.get();
        for number in slots.len()..RX_BUFFERS {
            spare.free[spare.count] = number as u16;
            spare.count += 1;
        }

        a.stage = 7;
        let rx_base = a.rx.physical;
        let buffer = |slot: u32| rx_base + u64::from(slot * device::RX_BUFFER);
        let mut control = a.control;
        let Ok(started) = Device::start(&a.mmio, &mut control, buffer, 0) else {
            return THUFUR_ADAPTER_NOT_FOUND;
        };
        a.mac = started.mac;
        *a.sending.get() = Some(Sending {
            transmit: started.transmit,
            control,
            free: (1 << TX_BUFFERS) - 1,
        });
        *a.receive.get() = Some(started.receive);

        a.stage = 8;
        let mut interrupt: NDIS_MINIPORT_INTERRUPT_CHARACTERISTICS = zeroed();
        interrupt.Header = header(
            NDIS_OBJECT_TYPE_MINIPORT_INTERRUPT,
            THUFUR_INTERRUPT_REVISION,
            THUFUR_INTERRUPT_SIZE,
        );
        interrupt.InterruptHandler = Some(isr);
        interrupt.InterruptDpcHandler = Some(dpc);
        interrupt.DisableInterruptHandler = Some(disable);
        interrupt.EnableInterruptHandler = Some(enable);
        let status =
            NdisMRegisterInterruptEx(a.handle, adapter.cast(), &mut interrupt, &mut a.interrupt);
        if !status_ok(status) {
            Device::stop(&a.mmio);
            return status;
        }

        a.stage = 9;
        let status = oid::attributes(a);
        if !status_ok(status) {
            NdisMDeregisterInterruptEx(a.interrupt);
            Device::stop(&a.mmio);
        }
        status
    }
}

/// # Safety
/// NDIS calls this once, after the adapter's last other call.
unsafe extern "C" fn halt(context: NDIS_HANDLE, _: NDIS_HALT_ACTION) {
    // SAFETY: The device stops before the interrupt goes, and nothing runs
    // in the adapter afterwards.
    unsafe {
        let adapter = context.cast::<Adapter>();
        Device::stop(&(*adapter).mmio);
        NdisMDeregisterInterruptEx((*adapter).interrupt);
        release(adapter);
    }
}

/// # Safety
/// NDIS passes the context [`start`] registered.
unsafe extern "C" fn shutdown(context: NDIS_HANDLE, _: NDIS_SHUTDOWN_ACTION) {
    // SAFETY: Stopping the device needs only its mapped registers.
    unsafe { Device::stop(&(*context.cast::<Adapter>()).mmio) }
}

unsafe extern "C" fn pause(
    context: NDIS_HANDLE,
    _: PNDIS_MINIPORT_PAUSE_PARAMETERS,
) -> NDIS_STATUS {
    // SAFETY: NDIS passes the context [`start`] registered.
    let adapter = unsafe { &*context.cast::<Adapter>() };
    // The DPC reads the flag under the same lock, so no indication starts
    // after this.
    adapter.spare(|_| adapter.paused.store(true, Ordering::SeqCst));
    // The device completes sends as soon as it takes them; wait for the
    // ones it holds, at most a second.
    for _ in 0..1000 {
        let busy = adapter.sending(|sending| {
            Adapter::reap(sending);
            sending.transmit.in_flight() > 0
        });
        if busy != Some(true) {
            break;
        }
        // SAFETY: Pause runs at PASSIVE_LEVEL.
        unsafe { NdisMSleep(1000) };
    }
    // Received frames the stack still holds complete the pause as the last
    // comes back.
    let idle = adapter.spare(|spare| {
        spare.pausing = spare.held > 0;
        !spare.pausing
    });
    match idle {
        true => THUFUR_SUCCESS,
        false => THUFUR_PENDING,
    }
}

unsafe extern "C" fn restart(
    context: NDIS_HANDLE,
    _: PNDIS_MINIPORT_RESTART_PARAMETERS,
) -> NDIS_STATUS {
    // SAFETY: NDIS passes the context [`start`] registered.
    let adapter = unsafe { &*context.cast::<Adapter>() };
    adapter.paused.store(false, Ordering::SeqCst);
    THUFUR_SUCCESS
}

/// The device masked its interrupt as it raised it; the DPC unmasks it.
unsafe extern "C" fn isr(context: NDIS_HANDLE, queue: PBOOLEAN, _: PULONG) -> BOOLEAN {
    // SAFETY: NDIS passes the interrupt context [`start`] registered and a
    // writable flag.
    unsafe {
        let ours = Device::acknowledge(&(*context.cast::<Adapter>()).mmio);
        *queue = u8::from(ours);
        u8::from(ours)
    }
}

unsafe extern "C" fn disable(context: NDIS_HANDLE) {
    // SAFETY: NDIS passes the interrupt context [`start`] registered.
    unsafe { Device::mask(&(*context.cast::<Adapter>()).mmio, true) }
}

unsafe extern "C" fn enable(context: NDIS_HANDLE) {
    // SAFETY: As for disable.
    unsafe { Device::mask(&(*context.cast::<Adapter>()).mmio, false) }
}

const BATCH: usize = 64;

/// Chains `frames`' buffers for one indication.
///
/// # Safety
/// The lists are the adapter's and NDIS holds none of them.
unsafe fn chain(adapter: &Adapter, frames: &[(u16, u32)]) -> *mut NET_BUFFER_LIST {
    let lists = &adapter.buffers().lists;
    let mut head: *mut NET_BUFFER_LIST = null_mut();
    // SAFETY: Each list and its first buffer are the adapter's own.
    unsafe {
        for &(number, length) in frames.iter().rev() {
            let list = lists[usize::from(number)];
            let first = (*list).__bindgen_anon_1.__bindgen_anon_1.FirstNetBuffer;
            (*first)
                .__bindgen_anon_1
                .__bindgen_anon_1
                .__bindgen_anon_1
                .DataLength = length;
            (*list).__bindgen_anon_1.__bindgen_anon_1.Next = head;
            (*list).SourceHandle = adapter.handle;
            (*list).__bindgen_anon_2.Status = THUFUR_SUCCESS;
            head = list;
        }
    }
    head
}

/// Reaps sends, then indicates received frames in their own buffers, which
/// the stack returns later, swapping a spare into each one's ring slot. With
/// no spare left, the rest of a pass goes up with its resources held and its
/// buffers stay in the ring. Unmasks the interrupt last.
unsafe extern "C" fn dpc(context: NDIS_HANDLE, _: PVOID, _: PVOID, _: PVOID) {
    // SAFETY: NDIS runs one DPC per interrupt at a time, which makes it the
    // only user of the receive state and the ring's buffers.
    unsafe {
        let adapter = &*context.cast::<Adapter>();
        adapter.sending(Adapter::reap);
        if Device::link_changed(&adapter.mmio) {
            oid::indicate_link(adapter);
        }
        let Some(receive) = (*adapter.receive.get()).as_mut() else {
            return;
        };
        let slots = &mut *adapter.buffers().slots.get();
        let mut control = adapter.control;
        let rx_base = adapter.rx.physical;
        loop {
            let mut frames = [(0u16, 0u32); BATCH];
            let mut found = 0;
            let taken = receive.receive(&control, BATCH, |slot, length| {
                frames[found] = (slot as u16, length as u32);
                found += 1;
            });
            if taken == 0 {
                break;
            }
            // A spare for each frame while any are left; while pausing, no
            // frame goes up.
            let mut spares = [0u16; BATCH];
            let lent = adapter.spare(|spare| {
                if adapter.paused.load(Ordering::SeqCst) {
                    found = 0;
                }
                let lent = found.min(spare.count);
                for number in &mut spares[..lent] {
                    spare.count -= 1;
                    *number = spare.free[spare.count];
                }
                spare.held += found as u32;
                lent
            });
            // Each frame becomes its buffer's number, and a lent buffer's
            // slot takes its spare.
            let mut bytes = 0;
            for (index, frame) in frames[..found].iter_mut().enumerate() {
                let slot = &mut slots[usize::from(frame.0)];
                frame.0 = *slot;
                bytes += u64::from(frame.1);
                if index < lent {
                    *slot = spares[index];
                }
            }
            if lent > 0 {
                let head = chain(adapter, &frames[..lent]);
                let flags = NDIS_RECEIVE_FLAGS_DISPATCH_LEVEL;
                NdisMIndicateReceiveNetBufferLists(adapter.handle, head, 0, lent as u32, flags);
            }
            if found > lent {
                let count = (found - lent) as u32;
                let head = chain(adapter, &frames[lent..found]);
                let flags = NDIS_RECEIVE_FLAGS_DISPATCH_LEVEL | NDIS_RECEIVE_FLAGS_RESOURCES;
                NdisMIndicateReceiveNetBufferLists(adapter.handle, head, 0, count, flags);
                adapter.release(|_| count);
            }
            let statistics = &adapter.statistics;
            statistics
                .received
                .fetch_add(found as u64, Ordering::Relaxed);
            statistics
                .received_bytes
                .fetch_add(bytes, Ordering::Relaxed);
            let buffer = |slot: u32| {
                rx_base + u64::from(slots[slot as usize]) * u64::from(device::RX_BUFFER)
            };
            receive.repost(&mut control, buffer, taken);
            receive.refill(&adapter.mmio);
        }
        Device::mask(&adapter.mmio, false);
    }
}

fn offload(list: &NET_BUFFER_LIST, frame: &[u8]) -> Result<(Offload, bool), NDIS_STATUS> {
    let large = list.NetBufferListInfo[THUFUR_LARGE_SEND as usize] as usize;
    let mss = (large & 0xf_ffff) as u16;
    if mss != 0 {
        return device::segmentation(frame, mss)
            .map(|offload| (offload, true))
            .ok_or(THUFUR_INVALID_DATA);
    }
    let checksum = list.NetBufferListInfo[THUFUR_TCPIP_CHECKSUM as usize] as usize;
    if checksum & 0b1100 != 0 {
        return Ok((device::checksum(frame).unwrap_or(Offload::None), false));
    }
    Ok((Offload::None, false))
}

/// Copies each of a list's buffers into a bounce buffer and hands it to the
/// device, so the list completes at once.
///
/// # Safety
/// `list` is a send list NDIS lent this call.
unsafe fn send_list(adapter: &Adapter, list: *mut NET_BUFFER_LIST) -> NDIS_STATUS {
    // SAFETY: NDIS owns the list and its buffers until they complete; the
    // bounce buffers are the adapter's and are free while their bit is set.
    unsafe {
        let mut buffer = (*list).__bindgen_anon_1.__bindgen_anon_1.FirstNetBuffer;
        let mut large = false;
        while !buffer.is_null() {
            let length = (*buffer)
                .__bindgen_anon_1
                .__bindgen_anon_1
                .__bindgen_anon_1
                .DataLength;
            let status = adapter.sending(|sending| {
                Adapter::reap(sending);
                if length == 0 || length > TX_BUFFER {
                    return THUFUR_INVALID_LENGTH;
                }
                if sending.free == 0 {
                    // The device takes what it was handed at the doorbell.
                    sending.transmit.kick(&adapter.mmio);
                    Adapter::reap(sending);
                }
                if sending.free == 0 {
                    return THUFUR_RESOURCES;
                }
                let index = sending.free.trailing_zeros() as usize;
                let bounce = adapter.tx[index];
                let data = NdisGetDataBuffer(buffer, length, bounce.virtual_address.cast(), 1, 0);
                if data.is_null() {
                    return THUFUR_FAILURE;
                }
                if data.cast::<u8>() != bounce.virtual_address {
                    ptr::copy_nonoverlapping(
                        data.cast::<u8>(),
                        bounce.virtual_address,
                        length as usize,
                    );
                }
                let frame =
                    core::slice::from_raw_parts_mut(bounce.virtual_address, length as usize);
                let (offload, segmented) = match offload(&*list, frame) {
                    Ok(chosen) => chosen,
                    Err(status) => return status,
                };
                large |= segmented;
                let packet = Packet {
                    physical: bounce.physical,
                    length: length as usize,
                    offload,
                };
                if !sending
                    .transmit
                    .send(&mut sending.control, packet, index as u32)
                {
                    return THUFUR_RESOURCES;
                }
                sending.free &= !(1 << index);
                THUFUR_SUCCESS
            });
            match status {
                Some(status) if status_ok(status) => {
                    adapter.statistics.sent.fetch_add(1, Ordering::Relaxed);
                    adapter
                        .statistics
                        .sent_bytes
                        .fetch_add(u64::from(length), Ordering::Relaxed);
                }
                Some(status) => return status,
                None => return THUFUR_FAILURE,
            }
            buffer = (*buffer).__bindgen_anon_1.__bindgen_anon_1.Next;
        }
        if large {
            // LSOv2 completion: its type, with nothing reserved.
            let complete = (NDIS_TCP_LARGE_SEND_OFFLOAD_V2_TYPE as usize) << 30;
            (*list).NetBufferListInfo[THUFUR_LARGE_SEND as usize] = complete as PVOID;
        }
        THUFUR_SUCCESS
    }
}

unsafe extern "C" fn send(
    context: NDIS_HANDLE,
    lists: PNET_BUFFER_LIST,
    _: NDIS_PORT_NUMBER,
    flags: ULONG,
) {
    // SAFETY: NDIS lends the chain until it completes, which happens here.
    unsafe {
        let adapter = &*context.cast::<Adapter>();
        let paused = adapter.paused.load(Ordering::SeqCst);
        let mut list = lists;
        while !list.is_null() {
            let status = match paused {
                true => THUFUR_PAUSED,
                false => send_list(adapter, list),
            };
            if !status_ok(status) {
                adapter.statistics.dropped.fetch_add(1, Ordering::Relaxed);
            }
            (*list).__bindgen_anon_2.Status = status;
            list = (*list).__bindgen_anon_1.__bindgen_anon_1.Next;
        }
        // One doorbell for the whole chain.
        adapter.sending(|sending| {
            sending.transmit.kick(&adapter.mmio);
            Adapter::reap(sending);
        });
        let complete = match flags & NDIS_SEND_FLAGS_DISPATCH_LEVEL {
            0 => 0,
            _ => NDIS_SEND_COMPLETE_FLAGS_DISPATCH_LEVEL,
        };
        NdisMSendNetBufferListsComplete(adapter.handle, lists, complete);
    }
}

/// Takes back received buffers the stack held, as spares.
unsafe extern "C" fn return_lists(context: NDIS_HANDLE, lists: PNET_BUFFER_LIST, _: ULONG) {
    // SAFETY: NDIS returns lists this adapter indicated, which stay its own.
    unsafe {
        let adapter = &*context.cast::<Adapter>();
        adapter.release(|spare| {
            let (mut list, mut count) = (lists, 0);
            while !list.is_null() {
                spare.free[spare.count] = (*list).MiniportReserved[0] as u16;
                spare.count += 1;
                count += 1;
                list = (*list).__bindgen_anon_1.__bindgen_anon_1.Next;
            }
            count
        });
    }
}

/// Sends complete before [`send`] returns, so nothing is left to cancel.
unsafe extern "C" fn cancel_send(_: NDIS_HANDLE, _: PVOID) {}

unsafe extern "C" fn cancel_oid(_: NDIS_HANDLE, _: PVOID) {}

unsafe extern "C" fn pnp_event(_: NDIS_HANDLE, _: PNET_DEVICE_PNP_EVENT) {}

unsafe extern "C" fn unload(_: PDRIVER_OBJECT) {
    let driver = DRIVER.load(Ordering::Acquire);
    if !driver.is_null() {
        // SAFETY: NDIS calls unload once, after every adapter halted.
        unsafe { NdisMDeregisterMiniportDriver(driver) };
    }
}

/// # Safety
/// The kernel supplies valid driver-object and registry-path pointers, at
/// PASSIVE_LEVEL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn DriverEntry(
    driver: PDRIVER_OBJECT,
    registry: PUNICODE_STRING,
) -> NTSTATUS {
    // SAFETY: The characteristics are read during the call; the handlers
    // are static functions.
    unsafe {
        let mut characteristics: NDIS_MINIPORT_DRIVER_CHARACTERISTICS = zeroed();
        characteristics.Header = header(
            NDIS_OBJECT_TYPE_MINIPORT_DRIVER_CHARACTERISTICS,
            THUFUR_CHARACTERISTICS_REVISION,
            THUFUR_CHARACTERISTICS_SIZE,
        );
        characteristics.MajorNdisVersion = THUFUR_MAJOR;
        characteristics.MinorNdisVersion = THUFUR_MINOR;
        characteristics.MajorDriverVersion = DRIVER_MAJOR;
        characteristics.MinorDriverVersion = DRIVER_MINOR;
        characteristics.InitializeHandlerEx = Some(initialize);
        characteristics.HaltHandlerEx = Some(halt);
        characteristics.UnloadHandler = Some(unload);
        characteristics.PauseHandler = Some(pause);
        characteristics.RestartHandler = Some(restart);
        characteristics.OidRequestHandler = Some(oid::request);
        characteristics.SendNetBufferListsHandler = Some(send);
        characteristics.ReturnNetBufferListsHandler = Some(return_lists);
        characteristics.CancelSendHandler = Some(cancel_send);
        characteristics.DevicePnPEventNotifyHandler = Some(pnp_event);
        characteristics.ShutdownHandlerEx = Some(shutdown);
        characteristics.CancelOidRequestHandler = Some(cancel_oid);
        let mut handle = null_mut();
        let status = NdisMRegisterMiniportDriver(
            driver,
            registry,
            null_mut(),
            &mut characteristics,
            &mut handle,
        );
        match status_ok(status) {
            true => DRIVER.store(handle, Ordering::Release),
            false => log_driver_failure(driver, status),
        }
        status
    }
}

/// Records a failed registration in the system log, where no adapter
/// exists yet to log through NDIS.
///
/// # Safety
/// `driver` is the driver object DriverEntry received.
unsafe fn log_driver_failure(driver: PDRIVER_OBJECT, status: NTSTATUS) {
    // SAFETY: The I/O manager sizes and owns the entry until it is written.
    unsafe {
        let size = size_of::<IO_ERROR_LOG_PACKET>() as u8;
        let entry = IoAllocateErrorLogEntry(driver.cast(), size).cast::<IO_ERROR_LOG_PACKET>();
        if entry.is_null() {
            return;
        }
        ptr::write_bytes(entry.cast::<u8>(), 0, size.into());
        (*entry).ErrorCode = status;
        (*entry).FinalStatus = status;
        IoWriteErrorLogEntry(entry.cast());
    }
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo<'_>) -> ! {
    fail_fast(0)
}

fn fail_fast(reason: usize) -> ! {
    // SAFETY: A kernel panic cannot unwind across NDIS; bugcheck terminates.
    unsafe { KeBugCheckEx(0xe2, 0x4e45_5400, reason as u64, 0, 0) }
}

// Rust's prebuilt Windows core keeps C++ personality references even with
// panic=abort (rust-lang/rust#101134); fail fast if one is ever reached.
#[cfg(panic = "abort")]
#[unsafe(export_name = "__CxxFrameHandler3")]
extern "C" fn unexpected_exception() -> ! {
    fail_fast(1)
}

/// The receive filter NDIS asks for, as the device's bits.
fn filter(packet_types: u32) -> u32 {
    let mut mode = 0;
    for (ndis, bits) in [
        (NDIS_PACKET_TYPE_DIRECTED, device::RX_UNICAST),
        (NDIS_PACKET_TYPE_MULTICAST, device::RX_MULTICAST),
        (NDIS_PACKET_TYPE_ALL_MULTICAST, device::RX_ALL_MULTICAST),
        (NDIS_PACKET_TYPE_BROADCAST, device::RX_BROADCAST),
        (NDIS_PACKET_TYPE_PROMISCUOUS, device::RX_PROMISCUOUS),
    ] {
        if packet_types & ndis != 0 {
            mode |= bits;
        }
    }
    mode
}

fn adapter<'a>(context: NDIS_HANDLE) -> &'a Adapter {
    // SAFETY: NDIS passes the context [`start`] registered, live until halt.
    unsafe { &*context.cast::<Adapter>() }
}

const _: () = assert!(TX_BUFFERS <= 32);
