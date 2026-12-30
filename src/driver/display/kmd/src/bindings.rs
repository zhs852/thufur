//! WDK-owned pointers and callback ABI are confined to this module.
// Bindgen owns the generated SDK bitfield accessors; handwritten ABI code
// below retains the workspace unsafe-block documentation requirement.
mod raw {
    #![allow(
        non_camel_case_types,
        non_snake_case,
        non_upper_case_globals,
        dead_code,
        clippy::all,
        clippy::undocumented_unsafe_blocks
    )]
    include!(concat!(env!("OUT_DIR"), "/bindings.rs"));
}
use crate::protocol;
use core::{
    ffi::c_void,
    mem::{size_of, zeroed},
    ptr::{self, null_mut},
    sync::atomic::{AtomicPtr, Ordering},
};
use raw::*;
mod adapter;
mod allocations;
mod caps;
mod context;
mod debug;
mod display;
mod execution;
mod interrupts;
mod notifications;
mod objects;
mod paging;
mod reclaim;
mod recovery;
mod scheduling;
const TAG: u32 = u32::from_le_bytes(*b"Thuf");

struct AdapterContext {
    execution: Option<execution::Owner>,
    interrupt: AtomicPtr<execution::Runtime>,
}

/// The adapter's execution, once StartDevice has made it.
///
/// # Safety
/// `adapter` is the context AddDevice returned, as Dxgkrnl passes it to a
/// PASSIVE callback, and outlives the borrow.
unsafe fn execution<'a>(adapter: *const c_void) -> Option<&'a execution::Owner> {
    // SAFETY: The caller passes the live adapter context.
    unsafe { (*adapter.cast::<AdapterContext>()).execution.as_ref() }
}

/// The runtime attached to the adapter's interrupt, at any IRQL.
///
/// # Safety
/// `adapter` is the live context AddDevice returned. Only its atomic slot is
/// borrowed, never the PASSIVE execution, and an attached runtime stays pinned
/// until its interrupt and DPC callers are flushed.
unsafe fn attached<'a>(adapter: *const c_void) -> Option<&'a execution::Runtime> {
    // SAFETY: The caller passes the live adapter context; the slot publishes
    // a runtime it retains for every callback that loads it.
    unsafe {
        let slot = &*ptr::addr_of!((*adapter.cast::<AdapterContext>()).interrupt);
        slot.load(Ordering::Acquire).as_ref()
    }
}

fn allocate<T>(value: T) -> Result<*mut T, NTSTATUS> {
    // SAFETY: Every caller uses a nonempty, owned nonpaged context value.
    unsafe {
        let p = ExAllocatePool2(THUFUR_NONPAGED, size_of::<T>() as u64, TAG).cast::<T>();
        if p.is_null() {
            return Err(THUFUR_NO_MEMORY);
        }
        p.write(value);
        Ok(p)
    }
}

/// # Safety
/// The pointer is a unique live allocation returned by allocate, with no users.
unsafe fn free<T>(p: *mut T) {
    // SAFETY: The caller returns this typed allocation exactly once.
    unsafe {
        ptr::drop_in_place(p);
        ExFreePoolWithTag(p.cast(), TAG);
    }
}

fn record(name: &'static str, value: u32) {
    #[cfg(feature = "diagnostics")]
    crate::diagnostics::note(name, value);
    #[cfg(not(feature = "diagnostics"))]
    let _ = (name, value);
}

unsafe extern "C" fn add_device(_pdo: PDEVICE_OBJECT, out: *mut *mut c_void) -> NTSTATUS {
    record("AddDevice", 1);
    // SAFETY: Dxgkrnl supplies writable context output; this nonpaged allocation
    // is retained until RemoveDevice and contains no borrowed OS storage.
    unsafe {
        match allocate(AdapterContext {
            execution: None,
            interrupt: AtomicPtr::new(null_mut()),
        }) {
            Ok(context) => *out = context.cast(),
            Err(e) => return e,
        }
    }
    THUFUR_SUCCESS
}
unsafe extern "C" fn start_device(
    context: *mut c_void,
    info: *mut DXGK_START_INFO,
    interface: *mut DXGKRNL_INTERFACE,
    sources: *mut u32,
    children: *mut u32,
) -> NTSTATUS {
    record("StartDevice", 1);
    record("FaultAbi", notifications::self_test() as u32);
    // SAFETY: Dxgkrnl supplies a live versioned interface and writable counts.
    // Only the WDDM 2.0 prefix is read, and its callback copies the PCI word.
    unsafe {
        *sources = 0;
        *children = 0;
        record("Interface", (*interface).Version);
        if let Some(read) = (*interface).DxgkCbReadDeviceSpace {
            let mut pci = 0u32;
            let mut bytes = 0;
            let status = read(
                (*interface).DeviceHandle,
                THUFUR_PCI_CONFIG,
                ptr::from_mut(&mut pci).cast(),
                0,
                4,
                &mut bytes,
            );
            record("PciReadStatus", status as u32);
            if status >= 0 && bytes == 4 {
                record("PciId", pci);
            }
        }
        let root = context.cast::<AdapterContext>();
        if (*root).execution.is_some() {
            return THUFUR_UNSUCCESSFUL;
        }
        match adapter::Adapter::start(interface, (*info).RequiredDmaQueueEntry)
            .and_then(execution::Owner::new)
        {
            Ok(adapter) => {
                record("AdapterProbeStatus", 0);
                (*root).execution = Some(adapter);
                let attached = (*root)
                    .execution
                    .as_ref()
                    .unwrap()
                    .attach(&(*root).interrupt);
                record("InterruptAttachStatus", attached.err().unwrap_or(0) as u32);
                if attached.is_err() {
                    let _ = release_execution(root, None);
                    return THUFUR_UNSUCCESSFUL;
                }
                let adapter = (*root).execution.as_ref().unwrap();
                let status = adapter.initialize_resources();
                record("ResourceInitStatus", status.err().unwrap_or(0) as u32);
                if let Err(error) = status {
                    let _ = release_execution(root, None);
                    return error;
                }
                *sources = adapter.display_sources();
                *children = *sources;
                record("RunningAdapter", 1);
                THUFUR_SUCCESS
            }
            Err(status) => {
                record("AdapterProbeStatus", status as u32);
                THUFUR_UNSUCCESSFUL
            }
        }
    }
}
unsafe extern "C" fn stop_device(context: *mut c_void) -> NTSTATUS {
    // SAFETY: PASSIVE StopDevice retains this AddDevice context. Failed
    // synchronization retains ownership so no ISR/DPC can use freed storage.
    unsafe { release_execution(context.cast(), None).map_or_else(|e| e, |()| THUFUR_SUCCESS) }
}

/// Stops the device and leaves the legacy framebuffer for Basic Display; on
/// failure Dxgkrnl falls back to StopDevice.
unsafe extern "C" fn release_post_display(
    context: *mut c_void,
    target: D3DDDI_VIDEO_PRESENT_TARGET_ID,
    info: PDXGK_DISPLAY_INFORMATION,
) -> NTSTATUS {
    record("ReleasePostDisplay", target);
    // SAFETY: PASSIVE PnP stop retains this AddDevice context and supplies
    // writable output for the call.
    unsafe {
        let root = context.cast::<AdapterContext>();
        let Some(execution) = (*root).execution.as_ref() else {
            return THUFUR_UNSUCCESSFUL;
        };
        if info.is_null() {
            return THUFUR_INVALID;
        }
        let (width, height) = match execution.post_display(target) {
            Ok(mode) => mode,
            Err(error) => return error,
        };
        let physical = execution.adapter().framebuffer_port().physical();
        if let Err(error) = release_execution(root, Some((width, height))) {
            return error;
        }
        // The released device scans the framebuffer out on source 0, with
        // PitchLock cleared to tight rows.
        info.write(_DXGK_DISPLAY_INFORMATION {
            Width: width,
            Height: height,
            Pitch: width * 4,
            ColorFormat: _D3DDDIFORMAT_D3DDDIFMT_X8R8G8B8,
            PhysicAddress: PHYSICAL_ADDRESS {
                QuadPart: physical as i64,
            },
            TargetId: 0,
            AcpiId: 0,
        });
        record("PostDisplayMode", width << 16 | height);
    }
    THUFUR_SUCCESS
}

/// Detaches and drops the execution, handing the legacy framebuffer in
/// `post` to Basic Display when given.
///
/// # Safety
/// This is the live, exclusively owned PnP context at PASSIVE_LEVEL.
unsafe fn release_execution(
    root: *mut AdapterContext,
    post: Option<(u32, u32)>,
) -> Result<(), NTSTATUS> {
    // SAFETY: Detach revokes IRQ publication under ISR synchronization. Owner
    // then cancels its timer and flushes every queued callback before freeing.
    unsafe {
        if let Some(execution) = (*root).execution.as_ref() {
            let result = execution.detach(&(*root).interrupt);
            record("InterruptDetachStatus", result.err().unwrap_or(0) as u32);
            result?;
            let context = root.cast();
            let rejected = interrupts::interrupt(context, 0) == 0
                && interrupts::interrupt(context, 1) == 0
                && (*root).interrupt.load(Ordering::Acquire).is_null();
            interrupts::dpc(context);
            record("InterruptDetachedProbe", u32::from(rejected));
        }
        match ((*root).execution.take(), post) {
            (Some(execution), Some(mode)) => execution.hand_off(mode),
            (execution, _) => drop(execution),
        }
        Ok(())
    }
}
// DxgkInitialize requires these legacy entries even when unused.
unsafe extern "C" fn dispatch_io(
    _context: IN_CONST_PVOID,
    _source: IN_ULONG,
    _request: IN_PVIDEO_REQUEST_PACKET,
) -> NTSTATUS {
    THUFUR_UNSUCCESSFUL
}
unsafe extern "C" fn reset_device(_context: IN_CONST_PVOID) {}
unsafe extern "C" fn power_state(
    context: IN_CONST_PVOID,
    device: IN_ULONG,
    state: IN_DEVICE_POWER_STATE,
    _action: IN_POWER_ACTION,
) -> NTSTATUS {
    let on = if state == _DEVICE_POWER_STATE_PowerDeviceD0 {
        true
    } else if [
        _DEVICE_POWER_STATE_PowerDeviceD1,
        _DEVICE_POWER_STATE_PowerDeviceD2,
        _DEVICE_POWER_STATE_PowerDeviceD3,
    ]
    .contains(&state)
    {
        false
    } else {
        return THUFUR_INVALID;
    };
    // SAFETY: WDDM retains the adapter and serializes PASSIVE power changes
    // with its normal DDI lifecycle. Before start there is no device ownership.
    unsafe {
        let Some(execution) = execution(context) else {
            return THUFUR_SUCCESS;
        };
        if device == THUFUR_ADAPTER_UID {
            execution.power(on).err().unwrap_or(THUFUR_SUCCESS)
        } else if device < execution.display_sources() {
            let mut args: DXGKARG_SETVIDPNSOURCEVISIBILITY = zeroed();
            args.VidPnSourceId = device;
            args.Visible = u8::from(on);
            display::visibility(context, &args)
        } else {
            THUFUR_INVALID
        }
    }
}
unsafe extern "C" fn remove_device(context: *mut c_void) -> NTSTATUS {
    record("RemoveDevice", 1);
    // SAFETY: The miniport owns this exact nonpaged AddDevice allocation.
    unsafe {
        if let Err(error) = release_execution(context.cast(), None) {
            return error;
        }
        free(context.cast::<AdapterContext>());
    }
    THUFUR_SUCCESS
}
unsafe extern "C" fn unload() {
    record("Unload", 1);
}

/// # Safety
/// The kernel supplies valid DRIVER_OBJECT and service-key UNICODE_STRING
/// pointers for the duration of DriverEntry, at PASSIVE_LEVEL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn DriverEntry(
    driver: PDRIVER_OBJECT,
    registry: *mut UNICODE_STRING,
) -> NTSTATUS {
    // SAFETY: The loader retains the driver object, and the initialized
    // callback table remains live through synchronous WDK initialization.
    unsafe {
        record("DriverEntry", 1);
        record("ProtocolVersion", protocol::registers::VERSION as u32);
        let mut init: DRIVER_INITIALIZATION_DATA = zeroed();
        init.Version = DXGKDDI_INTERFACE_VERSION_WDDM2_0;
        init.DxgkDdiAddDevice = Some(add_device);
        init.DxgkDdiStartDevice = Some(start_device);
        init.DxgkDdiStopDevice = Some(stop_device);
        init.DxgkDdiRemoveDevice = Some(remove_device);
        init.DxgkDdiUnload = Some(unload);
        init.DxgkDdiDispatchIoRequest = Some(dispatch_io);
        init.DxgkDdiInterruptRoutine = Some(interrupts::interrupt);
        init.DxgkDdiDpcRoutine = Some(interrupts::dpc);
        init.DxgkDdiQueryChildRelations = Some(display::monitor::relations);
        init.DxgkDdiQueryChildStatus = Some(display::monitor::status);
        init.DxgkDdiQueryDeviceDescriptor = Some(display::monitor::descriptor);
        init.DxgkDdiRecommendMonitorModes = Some(display::monitor::recommend);
        init.DxgkDdiIsSupportedVidPn = Some(display::vidpn::supported);
        init.DxgkDdiEnumVidPnCofuncModality = Some(display::vidpn::enumerate);
        init.DxgkDdiCommitVidPn = Some(display::vidpn::commit);
        init.DxgkDdiUpdateActiveVidPnPresentPath = Some(display::vidpn::update);
        init.DxgkDdiQueryVidPnHWCapability = Some(display::vidpn::hardware);
        init.DxgkDdiRecommendFunctionalVidPn = Some(display::vidpn::recommend);
        init.DxgkDdiSetPowerState = Some(power_state);
        init.DxgkDdiResetDevice = Some(reset_device);
        init.DxgkDdiQueryAdapterInfo = Some(caps::query);
        init.DxgkDdiEscape = Some(context::escape);
        init.DxgkDdiSetVidPnSourceAddress = Some(display::address);
        init.DxgkDdiPresent = Some(display::present);
        init.DxgkDdiSetPointerPosition = Some(display::pointer_position);
        init.DxgkDdiSetPointerShape = Some(display::pointer_shape);
        init.DxgkDdiSetVidPnSourceVisibility = Some(display::visibility);
        init.DxgkDdiGetScanLine = Some(display::scanline);
        init.DxgkDdiControlInterrupt = Some(display::control);
        init.DxgkDdiControlInterrupt2 = Some(display::control2);
        init.DxgkDdiSystemDisplayEnable = Some(display::system_enable);
        init.DxgkDdiSystemDisplayWrite = Some(display::system_write);
        init.DxgkDdiStopDeviceAndReleasePostDisplayOwnership = Some(release_post_display);
        init.DxgkDdiGetNodeMetadata = Some(caps::node_metadata);
        init.DxgkDdiCalibrateGpuClock = Some(caps::calibrate_clock);
        init.DxgkDdiSetStablePowerState = Some(caps::stable_power);
        init.DxgkDdiQueryDependentEngineGroup = Some(recovery::dependent_group);
        init.DxgkDdiQueryEngineStatus = Some(recovery::engine_status);
        init.DxgkDdiQueryCurrentFence = Some(recovery::current_fence);
        init.DxgkDdiSubmitCommandVirtual = Some(scheduling::submit_virtual);
        init.DxgkDdiRender = Some(scheduling::render_physical);
        init.DxgkDdiPatch = Some(scheduling::patch_physical);
        init.DxgkDdiSubmitCommand = Some(scheduling::submit_physical);
        init.DxgkDdiPreemptCommand = Some(scheduling::preempt);
        init.DxgkDdiResetEngine = Some(recovery::reset_engine);
        init.DxgkDdiResetFromTimeout = Some(recovery::reset_from_timeout);
        init.DxgkDdiRestartFromTimeout = Some(recovery::restart_from_timeout);
        init.DxgkDdiCollectDbgInfo = Some(debug::collect);
        init.DxgkDdiGetRootPageTableSize = Some(caps::root_size);
        init.DxgkDdiSetRootPageTable = Some(objects::set_root);
        init.DxgkDdiBuildPagingBuffer = Some(paging::build);
        init.DxgkDdiCreateProcess = Some(objects::create_process);
        init.DxgkDdiDestroyProcess = Some(objects::destroy_process);
        init.DxgkDdiCreateDevice = Some(objects::create_device);
        init.DxgkDdiDestroyDevice = Some(objects::destroy_device);
        init.DxgkDdiCreateContext = Some(objects::create_context);
        init.DxgkDdiDestroyContext = Some(objects::destroy_context);
        init.DxgkDdiCreateAllocation = Some(allocations::create);
        init.DxgkDdiDestroyAllocation = Some(allocations::destroy);
        init.DxgkDdiDescribeAllocation = Some(allocations::describe);
        init.DxgkDdiGetStandardAllocationDriverData = Some(allocations::standard);
        init.DxgkDdiOpenAllocation = Some(allocations::open);
        init.DxgkDdiCloseAllocation = Some(allocations::close);
        let status = DxgkInitialize(driver, registry, &mut init);
        record("InitializeStatus", status as u32);
        if status < 0 {
            unload();
        }
        status
    }
}
#[panic_handler]
fn panic(_info: &core::panic::PanicInfo<'_>) -> ! {
    fail_fast(0)
}

fn fail_fast(reason: usize) -> ! {
    // SAFETY: A kernel panic cannot unwind across a DDI; bugcheck terminates.
    unsafe { KeBugCheckEx(0xe2, protocol::registers::VERSION, reason as u64, 0, 0) }
}

// Rust's prebuilt Windows core retains C++ personality references even with
// panic=abort (rust-lang/rust#101134). Keep stack-unwind metadata, but fail
// fast if an exception ever tries to unwind through this no-unwind driver.
#[cfg(panic = "abort")]
#[unsafe(export_name = "__CxxFrameHandler3")]
extern "C" fn unexpected_exception() -> ! {
    fail_fast(1)
}
