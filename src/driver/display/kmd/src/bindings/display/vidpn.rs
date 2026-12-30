use super::*;
use crate::protocol::{
    display::{MAX_MODE_SIDE, Mode, SourceMode},
    registers::DISPLAY_MODE_BYTES,
};
use core::mem::zeroed;
mod constrain;
mod sets;
pub(in crate::bindings) use constrain::enumerate;
use sets::{SourceSet, TargetSet};

fn checked(status: NTSTATUS) -> Result<(), NTSTATUS> {
    if status < 0 { Err(status) } else { Ok(()) }
}

struct VidPn<'a> {
    handle: D3DKMDT_HVIDPN,
    interface: &'a DXGK_VIDPN_INTERFACE,
}

impl VidPn<'_> {
    /// # Safety
    /// Dxgkrnl retains this VidPN and its interfaces through the DDI.
    unsafe fn open(runtime: &Runtime, handle: D3DKMDT_HVIDPN) -> Result<Self, NTSTATUS> {
        if handle.is_null() {
            return Err(THUFUR_INVALID);
        }
        // SAFETY: The startup-owned callback returns a borrowed OS interface.
        unsafe {
            let mut interface = ptr::null();
            checked((runtime.display_state().callbacks.query)(
                handle,
                _DXGK_VIDPN_INTERFACE_VERSION_DXGK_VIDPN_INTERFACE_VERSION_V1,
                &mut interface,
            ))?;
            Ok(Self {
                handle,
                interface: interface.as_ref().ok_or(THUFUR_UNSUCCESSFUL)?,
            })
        }
    }

    fn paths(
        &self,
        count: u32,
        mut visit: impl FnMut(
            &D3DKMDT_VIDPN_PRESENT_PATH,
            &DXGK_VIDPNTOPOLOGY_INTERFACE,
            D3DKMDT_HVIDPNTOPOLOGY,
        ) -> Result<(), NTSTATUS>,
    ) -> Result<(), NTSTATUS> {
        // SAFETY: The DDI retains the VidPN. Every acquired path is released
        // before propagating validation or callback errors; traversal is bounded.
        unsafe {
            let mut handle = ptr::null_mut();
            let mut interface = ptr::null();
            checked(self.interface.pfnGetTopology.ok_or(THUFUR_INVALID)?(
                self.handle,
                &mut handle,
                &mut interface,
            ))?;
            let interface = interface.as_ref().ok_or(THUFUR_UNSUCCESSFUL)?;
            let mut number = 0;
            checked(interface.pfnGetNumPaths.ok_or(THUFUR_INVALID)?(
                handle,
                &mut number,
            ))?;
            if number > u64::from(count) {
                return Err(THUFUR_TOPOLOGY);
            }
            let from_target = interface.pfnGetPathSourceFromTarget.ok_or(THUFUR_INVALID)?;
            let acquire = interface.pfnAcquirePathInfo.ok_or(THUFUR_INVALID)?;
            let release = interface.pfnReleasePathInfo.ok_or(THUFUR_INVALID)?;
            let mut visited = 0;
            for target in 0..count {
                let mut source = 0;
                let status = from_target(handle, target, &mut source);
                if status == THUFUR_TARGET_ABSENT {
                    continue;
                }
                checked(status)?;
                // An inactive target can return SUCCESS with no source ID.
                // The final path count still rejects an incomplete traversal.
                if source == THUFUR_UNINITIALIZED_ID {
                    continue;
                }
                if source != target {
                    return Err(THUFUR_TOPOLOGY);
                }
                let mut path = ptr::null();
                checked(acquire(handle, source, target, &mut path))?;
                let path = path.as_ref().ok_or(THUFUR_UNSUCCESSFUL)?;
                let result = visit(path, interface, handle);
                checked(release(handle, path))?;
                result?;
                visited += 1;
            }
            if visited != number {
                return Err(THUFUR_TOPOLOGY);
            }
            Ok(())
        }
    }
}

fn path_supported(path: &D3DKMDT_VIDPN_PRESENT_PATH, pinned: bool) -> bool {
    let transform = &path.ContentTransformation;
    (transform.Scaling == _D3DKMDT_VIDPN_PRESENT_PATH_SCALING_D3DKMDT_VPPS_IDENTITY
        || (!pinned
            && transform.Scaling == _D3DKMDT_VIDPN_PRESENT_PATH_SCALING_D3DKMDT_VPPS_UNPINNED))
        && (transform.Rotation == _D3DKMDT_VIDPN_PRESENT_PATH_ROTATION_D3DKMDT_VPPR_IDENTITY
            || (!pinned
                && transform.Rotation
                    == _D3DKMDT_VIDPN_PRESENT_PATH_ROTATION_D3DKMDT_VPPR_UNPINNED))
        && path.VisibleFromActiveTLOffset.cx == 0
        && path.VisibleFromActiveTLOffset.cy == 0
        && path.VisibleFromActiveBROffset.cx == 0
        && path.VisibleFromActiveBROffset.cy == 0
        && (path.VidPnTargetColorBasis == _D3DKMDT_COLOR_BASIS_D3DKMDT_CB_SRGB
            || path.VidPnTargetColorBasis == _D3DKMDT_COLOR_BASIS_D3DKMDT_CB_UNINITIALIZED)
        && path.GammaRamp.Type == _D3DDDI_GAMMARAMP_TYPE_D3DDDI_GAMMARAMP_DEFAULT
}

fn source_mode(source: &D3DKMDT_VIDPN_SOURCE_MODE) -> Result<(u32, u32, u64), NTSTATUS> {
    if source.Type != _D3DKMDT_VIDPN_SOURCE_MODE_TYPE_D3DKMDT_RMT_GRAPHICS {
        return Err(THUFUR_TOPOLOGY);
    }
    // SAFETY: The graphics type selects this initialized WDK union member.
    let graphics = unsafe { source.Format.Graphics };
    let size = graphics.PrimSurfSize;
    if size.cx == 0
        || size.cy == 0
        || size.cx > MAX_MODE_SIDE
        || size.cy > MAX_MODE_SIDE
        || size.cx != graphics.VisibleRegionSize.cx
        || size.cy != graphics.VisibleRegionSize.cy
        || graphics.Stride & 255 != 0
        || graphics.Stride < size.cx * 4
        || !matches!(
            graphics.PixelFormat,
            _D3DDDIFORMAT_D3DDDIFMT_A8R8G8B8
                | _D3DDDIFORMAT_D3DDDIFMT_X8R8G8B8
                | _D3DDDIFORMAT_D3DDDIFMT_A8B8G8R8
        )
        || graphics.ColorBasis != _D3DKMDT_COLOR_BASIS_D3DKMDT_CB_SRGB
        || graphics.PixelValueAccessMode != _D3DKMDT_PIXEL_VALUE_ACCESS_MODE_D3DKMDT_PVAM_DIRECT
    {
        return Err(THUFUR_TOPOLOGY);
    }
    Ok((size.cx, size.cy, u64::from(graphics.Stride)))
}

fn target_mode(target: &D3DKMDT_VIDPN_TARGET_MODE) -> Result<Mode, NTSTATUS> {
    let signal = &target.VideoSignalInfo;
    if signal.VSyncFreq.Denominator == 0 {
        return Err(THUFUR_TOPOLOGY);
    }
    let refresh = (u64::from(signal.VSyncFreq.Numerator) * 1000
        + u64::from(signal.VSyncFreq.Denominator) / 2)
        / u64::from(signal.VSyncFreq.Denominator);
    let mode = Mode {
        width: signal.ActiveSize.cx,
        height: signal.ActiveSize.cy,
        refresh: u32::try_from(refresh).map_err(|_| THUFUR_TOPOLOGY)?,
    };
    // SAFETY: ScanLineOrdering is the documented union view for this signal.
    let ordering = unsafe { signal.__bindgen_anon_1.ScanLineOrdering };
    if Mode::decode(mode.encode()) != Some(mode)
        || ordering != _D3DDDI_VIDEO_SIGNAL_SCANLINE_ORDERING_D3DDDI_VSSLO_PROGRESSIVE
        || signal.TotalSize.cx != mode.width
        || signal.TotalSize.cy != mode.total_height()
    {
        return Err(THUFUR_TOPOLOGY);
    }
    Ok(mode)
}

pub(in crate::bindings) unsafe extern "C" fn supported(
    adapter: HANDLE,
    args: *mut DXGKARG_ISSUPPORTEDVIDPN,
) -> NTSTATUS {
    // SAFETY: The OS retains the adapter and complete VidPN during this call.
    unsafe {
        let result = (|| -> Result<(), NTSTATUS> {
            let args = args.as_mut().ok_or(THUFUR_INVALID)?;
            args.IsVidPnSupported = 0;
            if args.hDesiredVidPn.is_null() {
                args.IsVidPnSupported = 1;
                return Ok(());
            }
            let runtime = runtime(adapter)?;
            let vidpn = VidPn::open(runtime, args.hDesiredVidPn)?;
            let result = vidpn.paths(runtime.display_port().sources(), |path, _, _| {
                if !path_supported(path, false) {
                    return Err(THUFUR_TOPOLOGY);
                }
                let source = SourceSet::acquire(&vidpn, path.VidPnSourceId)?.pinned()?;
                let target = TargetSet::acquire(&vidpn, path.VidPnTargetId)?.pinned()?;
                let source = source.as_ref().map(source_mode).transpose()?;
                let target = target.as_ref().map(target_mode).transpose()?;
                if let (Some((width, height, _)), Some(mode)) = (source, target)
                    && (width != mode.width || height != mode.height)
                {
                    return Err(THUFUR_TOPOLOGY);
                }
                let size = source
                    .map(|(width, height, _)| (width, height))
                    .or(target.map(|mode| (mode.width, mode.height)));
                if let Some(size) = size
                    && runtime.display_state().unsettled(path.VidPnTargetId)
                    && runtime
                        .display_port()
                        .preferred(path.VidPnTargetId)?
                        .is_some_and(|mode| (mode.width, mode.height) != size)
                {
                    return Err(THUFUR_TOPOLOGY);
                }
                Ok(())
            });
            if result == Err(THUFUR_TOPOLOGY) {
                return Ok(());
            }
            result?;
            args.IsVidPnSupported = 1;
            Ok(())
        })();
        result.err().unwrap_or(THUFUR_SUCCESS)
    }
}

pub(in crate::bindings) unsafe extern "C" fn commit(
    adapter: HANDLE,
    args: *const DXGKARG_COMMITVIDPN,
) -> NTSTATUS {
    // SAFETY: All OS mode handles remain borrowed only through this PASSIVE
    // DDI. Device table storage survives the synchronous atomic MMIO command.
    unsafe {
        let result = (|| -> Result<(), NTSTATUS> {
            let args = args.as_ref().ok_or(THUFUR_INVALID)?;
            let runtime = runtime(adapter)?;
            let count = runtime.display_port().sources();
            let mask = if args.AffectedVidPnSourceId == THUFUR_ALL_SOURCES {
                (1 << count) - 1
            } else if args.AffectedVidPnSourceId < count {
                1 << args.AffectedVidPnSourceId
            } else {
                return Err(THUFUR_INVALID);
            };
            let vidpn = VidPn::open(runtime, args.hFunctionalVidPn)?;
            let mut modes = [SourceMode::default(); MAX_DISPLAYS as usize];
            vidpn.paths(count, |path, _, _| {
                if mask & (1 << path.VidPnSourceId) == 0 {
                    return Ok(());
                }
                if !path_supported(path, true) {
                    return Err(THUFUR_TOPOLOGY);
                }
                if args.MonitorConnectivityChecks
                    == _D3DKMDT_MONITOR_CONNECTIVITY_CHECKS_D3DKMDT_MCC_ENFORCE
                    && runtime
                        .display_port()
                        .preferred(path.VidPnTargetId)?
                        .is_none()
                {
                    return Err(THUFUR_TOPOLOGY);
                }
                let source = SourceSet::acquire(&vidpn, path.VidPnSourceId)?
                    .pinned()?
                    .ok_or(THUFUR_TOPOLOGY)?;
                let target = TargetSet::acquire(&vidpn, path.VidPnTargetId)?
                    .pinned()?
                    .ok_or(THUFUR_TOPOLOGY)?;
                let (width, height, pitch) = source_mode(&source)?;
                let mode = target_mode(&target)?;
                if width != mode.width || height != mode.height {
                    return Err(THUFUR_TOPOLOGY);
                }
                modes[path.VidPnSourceId as usize] = SourceMode {
                    mode: Some(mode),
                    pitch,
                };
                Ok(())
            })?;
            let execution = execution(adapter).ok_or(THUFUR_UNSUCCESSFUL)?;
            let mut table = execution.memory(4096)?;
            for (i, mode) in modes[..count as usize].iter().enumerate() {
                table.write(i * DISPLAY_MODE_BYTES, &mode.encode());
            }
            execution.display_control(|port| port.set_modes(mask, table.physical))?;
            let given = (0..count)
                .filter(|&i| modes[i as usize].mode.is_some())
                .fold(0, |given, i| given | 1 << i);
            runtime.display_state().settle(given);
            Ok(())
        })();
        result.err().unwrap_or(THUFUR_SUCCESS)
    }
}

pub(in crate::bindings) unsafe extern "C" fn hardware(
    adapter: HANDLE,
    args: *mut DXGKARG_QUERYVIDPNHWCAPABILITY,
) -> NTSTATUS {
    // SAFETY: The OS retains the writable capabilities buffer and adapter.
    unsafe {
        let result = (|| -> Result<(), NTSTATUS> {
            let args = args.as_mut().ok_or(THUFUR_INVALID)?;
            if args.SourceId != args.TargetId
                || args.SourceId >= runtime(adapter)?.display_port().sources()
            {
                return Err(THUFUR_INVALID);
            }
            args.VidPnHWCaps = zeroed();
            Ok(())
        })();
        result.err().unwrap_or(THUFUR_SUCCESS)
    }
}

pub(in crate::bindings) unsafe extern "C" fn update(
    adapter: HANDLE,
    args: *const DXGKARG_UPDATEACTIVEVIDPNPRESENTPATH,
) -> NTSTATUS {
    // SAFETY: Only immutable path metadata and the independent port are read.
    unsafe {
        let result = (|| -> Result<(), NTSTATUS> {
            let path = &args.as_ref().ok_or(THUFUR_INVALID)?.VidPnPresentPathInfo;
            if path.VidPnSourceId != path.VidPnTargetId
                || path.VidPnSourceId >= runtime(adapter)?.display_port().sources()
                || !path_supported(path, true)
            {
                return Err(THUFUR_TOPOLOGY);
            }
            Ok(())
        })();
        result.err().unwrap_or(THUFUR_SUCCESS)
    }
}

pub(in crate::bindings) unsafe extern "C" fn recommend(
    _adapter: HANDLE,
    _args: *const DXGKARG_RECOMMENDFUNCTIONALVIDPN,
) -> NTSTATUS {
    THUFUR_NO_VIDPN
}
