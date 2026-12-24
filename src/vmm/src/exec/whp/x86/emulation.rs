use crate::{
    Error, Result,
    bus::{Io, View},
    exec::whp::{Partition, check, ffi, vcpu::Processor},
    memory::{Bytes, GuestAddress},
};
use std::{ffi::c_void, ptr};
use vm_memory::{GuestMemoryBackend, GuestMemoryRegion};
use windows_sys::Win32::{
    Foundation::{E_FAIL, E_INVALIDARG, S_OK},
    System::Hypervisor::*,
};

pub(super) struct Emulator {
    api: &'static ffi::Emulation,
    raw: ffi::Handle,
}

/// The status bit for an instruction emulated whole.
const SUCCESSFUL: u32 = 1;

struct Context<'a> {
    vm: &'a Partition,
    index: u32,
    io: &'a mut Io,
}

impl Emulator {
    pub fn new() -> Result<Self> {
        let api = ffi::emulation()
            .ok_or_else(|| Error::Config("WHP instruction emulation is unavailable".into()))?;
        let callbacks = WHV_EMULATOR_CALLBACKS {
            Size: size_of::<WHV_EMULATOR_CALLBACKS>() as u32,
            Reserved: 0,
            WHvEmulatorIoPortCallback: Some(port),
            WHvEmulatorMemoryCallback: Some(memory),
            WHvEmulatorGetVirtualProcessorRegisters: Some(get),
            WHvEmulatorSetVirtualProcessorRegisters: Some(set),
            WHvEmulatorTranslateGvaPage: Some(translate),
        };
        let mut raw = ptr::null_mut();
        // SAFETY: WHP copies the table and the callback functions live for the process.
        check("WHvEmulatorCreateEmulator", unsafe {
            (api.WHvEmulatorCreateEmulator)(&callbacks, &mut raw)
        })?;
        Ok(Self { api, raw })
    }

    pub fn run(
        &self,
        cpu: &Processor<'_>,
        io: &mut Io,
        exit: &WHV_RUN_VP_EXIT_CONTEXT,
    ) -> Result<()> {
        let mut context = Context {
            vm: &cpu.vm.partition,
            index: cpu.index,
            io,
        };
        let raw = (&raw mut context).cast();
        let vp = &exit.VpContext;
        let mut status = 0;
        // SAFETY: The exit selects the context member and all callbacks complete before return.
        unsafe {
            if exit.ExitReason == WHvRunVpExitReasonX64IoPortAccess {
                check(
                    "WHvEmulatorTryIoEmulation",
                    (self.api.WHvEmulatorTryIoEmulation)(
                        self.raw,
                        raw,
                        vp,
                        &exit.Anonymous.IoPortAccess,
                        &mut status,
                    ),
                )?;
            } else {
                check(
                    "WHvEmulatorTryMmioEmulation",
                    (self.api.WHvEmulatorTryMmioEmulation)(
                        self.raw,
                        raw,
                        vp,
                        &exit.Anonymous.MemoryAccess,
                        &mut status,
                    ),
                )?;
            }
        }
        if status & SUCCESSFUL == 0 {
            return Err(Error::Guest(format!(
                "WHP instruction emulation failed at {:#x} with status {status:#x}",
                vp.Rip
            )));
        }
        Ok(())
    }
}

impl Drop for Emulator {
    fn drop(&mut self) {
        // SAFETY: The emulator belongs to this vCPU and no callback is running.
        unsafe { (self.api.WHvEmulatorDestroyEmulator)(self.raw) };
    }
}

fn access(bus: &mut View, address: u64, direction: u8, data: &mut [u8]) -> i32 {
    match direction {
        0 => {
            if !bus.read(address, data) {
                data.fill(0xff);
            }
        }
        1 => {
            bus.write(address, data);
        }
        _ => return E_INVALIDARG,
    }
    S_OK
}

unsafe extern "system" fn port(raw: *const c_void, info: *mut WHV_EMULATOR_IO_ACCESS_INFO) -> i32 {
    // SAFETY: WHP lends this callback exclusive access to the request and its context.
    let (ctx, info) = unsafe { (&mut *raw.cast_mut().cast::<Context>(), &mut *info) };
    if !matches!(info.AccessSize, 1 | 2 | 4) {
        return E_INVALIDARG;
    }
    let mut data = info.Data.to_le_bytes();
    let status = access(
        &mut ctx.io.pio,
        info.Port.into(),
        info.Direction,
        &mut data[..usize::from(info.AccessSize)],
    );
    info.Data = u32::from_le_bytes(data);
    status
}

unsafe extern "system" fn memory(
    raw: *const c_void,
    info: *mut WHV_EMULATOR_MEMORY_ACCESS_INFO,
) -> i32 {
    // SAFETY: WHP lends this callback exclusive access to the request and its context.
    let (ctx, info) = unsafe { (&mut *raw.cast_mut().cast::<Context>(), &mut *info) };
    let size = usize::from(info.AccessSize);
    if !(1..=info.Data.len()).contains(&size) {
        return E_INVALIDARG;
    }
    let data = &mut info.Data[..size];
    let address = GuestAddress(info.GpaAddress);
    // String I/O also reaches RAM. A write to a ROM alias goes to the board's shadow window.
    {
        let mappings = ctx.vm.mappings.lock().unwrap();
        for m in mappings.iter() {
            if let Some(region) = m.memory.find_region(address) {
                let result = match info.Direction {
                    0 => m.memory.read(data, address),
                    1 if !m.writable => break,
                    1 => m.memory.write(data, address).inspect(|&written| {
                        if let Some(log) = &m.log {
                            log.mark(address.0 - region.start_addr().0, written as u64);
                        }
                    }),
                    _ => return E_INVALIDARG,
                };
                return if result.is_ok_and(|n| n == size) {
                    S_OK
                } else {
                    E_FAIL
                };
            }
        }
    }
    access(&mut ctx.io.mmio, address.0, info.Direction, data)
}

unsafe extern "system" fn get(
    raw: *const c_void,
    names: *const i32,
    count: u32,
    values: *mut WHV_REGISTER_VALUE,
) -> i32 {
    // SAFETY: The emulator provides one WHP output slot per register.
    unsafe {
        let ctx = &*raw.cast::<Context>();
        (ctx.vm.api.WHvGetVirtualProcessorRegisters)(
            ctx.vm.raw,
            ctx.index,
            names,
            count,
            values.cast(),
        )
    }
}

unsafe extern "system" fn set(
    raw: *const c_void,
    names: *const i32,
    count: u32,
    values: *const WHV_REGISTER_VALUE,
) -> i32 {
    // SAFETY: The emulator provides one WHP input slot per register.
    unsafe {
        let ctx = &*raw.cast::<Context>();
        (ctx.vm.api.WHvSetVirtualProcessorRegisters)(
            ctx.vm.raw,
            ctx.index,
            names,
            count,
            values.cast(),
        )
    }
}

unsafe extern "system" fn translate(
    raw: *const c_void,
    gva: u64,
    flags: i32,
    code: *mut i32,
    gpa: *mut u64,
) -> i32 {
    let mut result = WHV_TRANSLATE_GVA_RESULT::default();
    // SAFETY: WHP provides both outputs for this translation on the current vCPU.
    unsafe {
        let ctx = &*raw.cast::<Context>();
        let hr = (ctx.vm.api.WHvTranslateGva)(ctx.vm.raw, ctx.index, gva, flags, &mut result, gpa);
        *code = result.ResultCode;
        hr
    }
}
