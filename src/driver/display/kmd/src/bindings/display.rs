//! Display callbacks borrow only the independently pinned MMIO capability.
use super::{
    adapter::{DisplayPort, InterruptCallbacks},
    execution,
    execution::Runtime,
    raw::*,
};
use crate::protocol::registers::MAX_DISPLAYS;
use core::{
    cell::UnsafeCell,
    ptr,
    sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
};
mod system;
pub(super) use system::{SystemDisplay, system_enable, system_write};
pub(super) mod monitor;
mod pointer;
mod present;
pub(super) use pointer::{pointer_position, pointer_shape};
pub(super) mod vidpn;
pub(super) use present::present;

#[derive(Clone, Copy)]
pub(super) struct Callbacks {
    pub device: HANDLE,
    pub query: unsafe extern "C" fn(
        D3DKMDT_HVIDPN,
        DXGK_VIDPN_INTERFACE_VERSION,
        *mut *const DXGK_VIDPN_INTERFACE,
    ) -> NTSTATUS,
    pub child: unsafe extern "C" fn(HANDLE, PDXGK_CHILD_STATUS) -> NTSTATUS,
}

pub(super) struct State {
    cursor: UnsafeCell<super::adapter::Memory>,
    port: DisplayPort,
    callbacks: Callbacks,
    hotplug: AtomicBool,
    preferred: [AtomicU64; MAX_DISPLAYS as usize],
    /// Heads not given a mode since the driver started, which take only the
    /// host's size while the guest follows it, so Windows cannot restore a
    /// mode it kept from before.
    unsettled: AtomicU32,
    enabled: AtomicBool,
    last: UnsafeCell<[u16; MAX_DISPLAYS as usize]>,
}

impl State {
    pub fn new(port: DisplayPort, callbacks: Callbacks, cursor: super::adapter::Memory) -> Self {
        Self {
            cursor: UnsafeCell::new(cursor),
            port,
            callbacks,
            hotplug: AtomicBool::new(false),
            preferred: core::array::from_fn(|source| {
                let mode = if source < port.sources() as usize {
                    // SAFETY: Startup retains the mapping and validated source count.
                    unsafe { port.preferred(source as u32).unwrap() }
                } else {
                    None
                };
                AtomicU64::new(mode.map_or(0, crate::protocol::display::Mode::encode))
            }),
            // SAFETY: Startup retains the mapping.
            unsettled: AtomicU32::new(if unsafe { port.auto_resize() } {
                (1 << port.sources()) - 1
            } else {
                0
            }),
            enabled: AtomicBool::new(false),
            last: UnsafeCell::new([0; MAX_DISPLAYS as usize]),
        }
    }

    /// # Safety
    /// The D0 owner excludes pointer/ISR callbacks until reconstruction ends.
    pub unsafe fn restore(&self) -> Result<(), NTSTATUS> {
        // SAFETY: The power transition retains and exclusively borrows this RAM.
        unsafe {
            let cursor = &*self.cursor.get();
            if cursor.word(0) != 0 {
                self.port.cursor_shape(cursor.physical)?;
            }
            self.port.vsync(self.enabled.load(Ordering::Acquire));
            *self.last.get() = [0; MAX_DISPLAYS as usize];
        }
        Ok(())
    }

    pub fn port(&self) -> DisplayPort {
        self.port
    }

    pub fn unsettled(&self, target: u32) -> bool {
        self.unsettled.load(Ordering::Acquire) & (1 << target) != 0
    }

    pub fn settle(&self, mask: u32) {
        self.unsettled.fetch_and(!mask, Ordering::AcqRel);
    }

    pub fn request_hotplug(&self) {
        self.hotplug.store(true, Ordering::Release);
    }

    pub fn notify_children(&self) {
        if !self.hotplug.swap(false, Ordering::AcqRel) {
            return;
        }
        for source in 0..self.port.sources() {
            // SAFETY: The service token retains the mapping and serializes DPC
            // retries. Each configured source has one immutable child identity.
            unsafe {
                let mode = self
                    .port
                    .preferred(source)
                    .unwrap()
                    .map_or(0, crate::protocol::display::Mode::encode);
                let old = self.preferred[source as usize].load(Ordering::Acquire);
                if mode == old {
                    continue;
                }
                let mut status: _DXGK_CHILD_STATUS = core::mem::zeroed();
                status.Type = _DXGK_CHILD_STATUS_TYPE_StatusConnection;
                status.ChildUid = source;
                // A changed virtual monitor reconnects so Windows asks for
                // its recommended modes again, including a new refresh.
                if old != 0 && mode != 0 {
                    status.__bindgen_anon_1.HotPlug.Connected = 0;
                    if (self.callbacks.child)(self.callbacks.device, &mut status) < 0 {
                        self.hotplug.store(true, Ordering::Release);
                        continue;
                    }
                }
                status.__bindgen_anon_1.HotPlug.Connected = u8::from(mode != 0);
                if (self.callbacks.child)(self.callbacks.device, &mut status) < 0 {
                    self.hotplug.store(true, Ordering::Release);
                    continue;
                }
                self.preferred[source as usize].store(mode, Ordering::Release);
            }
        }
    }

    /// # Safety
    /// Runs under ISR synchronization while the owning mapping is pinned.
    pub unsafe fn control(&self, enabled: bool) {
        if self.enabled.load(Ordering::Acquire) == enabled {
            return;
        }
        // SAFETY: Synchronization excludes both the ISR and other controls.
        unsafe {
            if enabled {
                for source in 0..self.port.sources() {
                    (*self.last.get())[source as usize] =
                        self.port.effective(source).unwrap() as u16;
                }
            }
            self.enabled.store(enabled, Ordering::Release);
            self.port.vsync(enabled);
        }
    }

    /// # Safety
    /// The registered ISR exclusively owns last and retains the callbacks/BAR.
    pub unsafe fn interrupt(&self, callbacks: InterruptCallbacks) -> bool {
        if !self.enabled.load(Ordering::Acquire) {
            return false;
        }
        let mut changed = false;
        // SAFETY: This ISR excludes control updates; each source is bounded by
        // the immutable count validated when the adapter mapped its BAR.
        unsafe {
            for source in 0..self.port.sources() {
                let effective = self.port.effective(source).unwrap();
                let sequence = effective as u16;
                let last = &mut (*self.last.get())[source as usize];
                if sequence == *last {
                    continue;
                }
                *last = sequence;
                let mut data: DXGKARGCB_NOTIFY_INTERRUPT_DATA = core::mem::zeroed();
                data.InterruptType = _DXGK_INTERRUPT_TYPE_DXGK_INTERRUPT_CRTC_VSYNC;
                data.__bindgen_anon_1.CrtcVsync.VidPnTargetId = source;
                data.__bindgen_anon_1.CrtcVsync.PhysicalAddress.QuadPart =
                    (effective & !65535) as i64;
                data.__bindgen_anon_1.CrtcVsync.PhysicalAdapterMask = 1;
                #[cfg(feature = "diagnostics")]
                crate::diagnostics::record(
                    crate::diagnostics::Event::Report,
                    effective,
                    3 << 32 | u64::from(source),
                );
                (callbacks.notify_interrupt)(callbacks.device, &mut data);
                #[cfg(feature = "diagnostics")]
                crate::diagnostics::record(
                    crate::diagnostics::Event::Reported,
                    effective,
                    3 << 32 | u64::from(source),
                );
                changed = true;
            }
        }
        changed
    }
}

/// # Safety
/// WDDM retains this adapter and its attached runtime through the callback.
pub(super) unsafe fn runtime<'a>(adapter: HANDLE) -> Result<&'a Runtime, NTSTATUS> {
    if adapter.is_null() {
        return Err(THUFUR_INVALID);
    }
    // SAFETY: WDDM passes the live adapter context; its attached runtime owns
    // the BAR and remains pinned until all callers disconnect.
    unsafe { super::attached(adapter) }.ok_or(THUFUR_UNSUCCESSFUL)
}

pub(super) unsafe extern "C" fn address(
    adapter: HANDLE,
    args: *const DXGKARG_SETVIDPNSOURCEADDRESS,
) -> NTSTATUS {
    // SAFETY: WDDM retains the input and adapter through this DIRQL callback.
    unsafe {
        let result = (|| {
            let args = args.as_ref().ok_or(THUFUR_INVALID)?;
            if args.PrimarySegment != 1 || args.Flags.__bindgen_anon_1.Value & !7 != 0 {
                return Err(THUFUR_NOT_SUPPORTED);
            }
            runtime(adapter)?
                .display_port()
                .flip(args.VidPnSourceId, args.PrimaryAddress.QuadPart as u64)
        })();
        result.err().unwrap_or(THUFUR_SUCCESS)
    }
}

pub(super) unsafe extern "C" fn scanline(
    adapter: HANDLE,
    args: *mut DXGKARG_GETSCANLINE,
) -> NTSTATUS {
    // SAFETY: WDDM retains writable input/output and the attached adapter.
    unsafe {
        let result = (|| {
            let args = args.as_mut().ok_or(THUFUR_INVALID)?;
            let (line, blank) = runtime(adapter)?
                .display_port()
                .scanline(args.VidPnTargetId)?;
            args.ScanLine = line;
            args.InVerticalBlank = u8::from(blank);
            Ok::<_, NTSTATUS>(())
        })();
        result.err().unwrap_or(THUFUR_SUCCESS)
    }
}

pub(super) unsafe extern "C" fn visibility(
    adapter: HANDLE,
    args: *const DXGKARG_SETVIDPNSOURCEVISIBILITY,
) -> NTSTATUS {
    // SAFETY: The OS retains this adapter and source request at PASSIVE_LEVEL.
    // The service lease retains the port through synchronous visibility MMIO.
    unsafe {
        let result = (|| -> Result<(), NTSTATUS> {
            let args = args.as_ref().ok_or(THUFUR_INVALID)?;
            let count = runtime(adapter)?.display_port().sources();
            let mask = if args.VidPnSourceId == THUFUR_ALL_SOURCES {
                (1 << count) - 1
            } else if args.VidPnSourceId < count {
                1 << args.VidPnSourceId
            } else {
                return Err(THUFUR_INVALID);
            };
            let execution = execution(adapter).ok_or(THUFUR_UNSUCCESSFUL)?;
            execution.display_control(|port| port.visibility(mask, args.Visible != 0))
        })();
        result.err().unwrap_or(THUFUR_SUCCESS)
    }
}

pub(super) unsafe extern "C" fn control(
    adapter: HANDLE,
    kind: DXGK_INTERRUPT_TYPE,
    enabled: BOOLEAN,
) -> NTSTATUS {
    if kind != _DXGK_INTERRUPT_TYPE_DXGK_INTERRUPT_CRTC_VSYNC {
        return THUFUR_NOT_SUPPORTED;
    }
    // SAFETY: WDDM retains this attached adapter at PASSIVE_LEVEL. The helper
    // synchronizes mask changes with the ISR without taking the state lock.
    unsafe {
        runtime(adapter)
            .and_then(|runtime| runtime.control_vsync(enabled != 0))
            .err()
            .unwrap_or(THUFUR_SUCCESS)
    }
}

pub(super) unsafe extern "C" fn control2(
    adapter: HANDLE,
    args: DXGKARG_CONTROLINTERRUPT2,
) -> NTSTATUS {
    if args.InterruptType != _DXGK_INTERRUPT_TYPE_DXGK_INTERRUPT_CRTC_VSYNC {
        return THUFUR_NOT_SUPPORTED;
    }
    // SAFETY: The interrupt kind selects the WDK's CRTC state union member.
    unsafe {
        let state = args.__bindgen_anon_1.CrtcVsyncState;
        match state {
            _DXGK_CRTC_VSYNC_STATE_DXGK_VSYNC_ENABLE => control(adapter, args.InterruptType, 1),
            _DXGK_CRTC_VSYNC_STATE_DXGK_VSYNC_DISABLE_KEEP_PHASE
            | _DXGK_CRTC_VSYNC_STATE_DXGK_VSYNC_DISABLE_NO_PHASE => {
                control(adapter, args.InterruptType, 0)
            }
            _ => THUFUR_INVALID,
        }
    }
}
