use super::*;
use crate::protocol::display::{EDID_BYTES, Mode, edid};
use core::mem::{size_of, zeroed};

/// The host's size first, as Windows' preferred mode, then the standard modes a
/// program or the user may choose. Thufur Tools set the preferred mode when
/// the host's window changes, so Windows keeps a full list either way. Below
/// 1024x768 Windows prefers the smallest larger mode listed instead, so a
/// smaller host size lists only the modes inside it.
pub(super) fn modes(preferred: Mode) -> impl Iterator<Item = Mode> {
    let small = preferred.width < 1024 || preferred.height < 768;
    core::iter::once(preferred).chain(
        [
            (800, 600),
            (1024, 768),
            (1280, 720),
            (1280, 800),
            (1366, 768),
            (1440, 900),
            (1600, 900),
            (1680, 1050),
            (1920, 1080),
            (1920, 1200),
            (2560, 1440),
            (2560, 1600),
            (3840, 2160),
        ]
        .into_iter()
        .map(move |(width, height)| Mode {
            width,
            height,
            refresh: preferred.refresh,
        })
        .filter(move |mode| {
            *mode != preferred
                && (!small || mode.width <= preferred.width && mode.height <= preferred.height)
        }),
    )
}

pub(in crate::bindings) fn signal(mode: Mode) -> Result<D3DKMDT_VIDEO_SIGNAL_INFO, NTSTATUS> {
    // SAFETY: This WDK output contains plain integer/union storage only.
    let mut info: D3DKMDT_VIDEO_SIGNAL_INFO = unsafe { zeroed() };
    info.VideoStandard = _D3DKMDT_VIDEO_SIGNAL_STANDARD_D3DKMDT_VSS_OTHER;
    info.TotalSize.cx = mode.width;
    info.TotalSize.cy = mode.total_height();
    info.ActiveSize.cx = mode.width;
    info.ActiveSize.cy = mode.height;
    info.VSyncFreq.Numerator = mode.refresh;
    info.VSyncFreq.Denominator = 1000;
    info.HSyncFreq.Numerator = mode
        .total_height()
        .checked_mul(mode.refresh)
        .ok_or(THUFUR_INVALID)?;
    info.HSyncFreq.Denominator = 1000;
    info.PixelRate = u64::from(mode.width) * u64::from(info.HSyncFreq.Numerator) / 1000;
    info.__bindgen_anon_1.ScanLineOrdering =
        _D3DDDI_VIDEO_SIGNAL_SCANLINE_ORDERING_D3DDDI_VSSLO_PROGRESSIVE;
    Ok(info)
}

pub(in crate::bindings) unsafe extern "C" fn relations(
    adapter: IN_CONST_PVOID,
    children: PDXGK_CHILD_DESCRIPTOR,
    bytes: ULONG,
) -> NTSTATUS {
    // SAFETY: Dxgkrnl retains the adapter and writable descriptor array. The
    // extra terminator and complete configured count are checked first.
    unsafe {
        let result = (|| -> Result<(), NTSTATUS> {
            let count = runtime(adapter)?.display_port().sources() as usize;
            if children.is_null()
                || !children.is_aligned()
                || (bytes as usize) < (count + 1) * size_of::<_DXGK_CHILD_DESCRIPTOR>()
            {
                return Err(THUFUR_INVALID);
            }
            ptr::write_bytes(children, 0, count + 1);
            for source in 0..count {
                let child = &mut *children.add(source);
                child.ChildDeviceType = _DXGK_CHILD_DEVICE_TYPE_TypeVideoOutput;
                child.ChildUid = source as u32;
                child.ChildCapabilities.HpdAwareness =
                    _DXGK_CHILD_DEVICE_HPD_AWARENESS_HpdAwarenessInterruptible;
                let output = &mut child.ChildCapabilities.Type.VideoOutput;
                output.InterfaceTechnology = _D3DKMDT_VIDEO_OUTPUT_TECHNOLOGY_D3DKMDT_VOT_OTHER;
                output.MonitorOrientationAwareness =
                    _D3DKMDT_MONITOR_ORIENTATION_AWARENESS_D3DKMDT_MOA_NONE;
            }
            Ok(())
        })();
        result.err().unwrap_or(THUFUR_SUCCESS)
    }
}

pub(in crate::bindings) unsafe extern "C" fn status(
    adapter: IN_CONST_PVOID,
    status: INOUT_PDXGK_CHILD_STATUS,
    _non_destructive: IN_BOOLEAN,
) -> NTSTATUS {
    // SAFETY: Connection queries only read the retained MMIO preferred mode;
    // they never disturb the current mode or reset monitor state.
    unsafe {
        let result = (|| -> Result<(), NTSTATUS> {
            let status = status.as_mut().ok_or(THUFUR_INVALID)?;
            if status.Type != _DXGK_CHILD_STATUS_TYPE_StatusConnection {
                return Err(THUFUR_NOT_SUPPORTED);
            }
            let mode = runtime(adapter)?
                .display_port()
                .preferred(status.ChildUid)?;
            status.__bindgen_anon_1.HotPlug.Connected = u8::from(mode.is_some());
            Ok(())
        })();
        result.err().unwrap_or(THUFUR_SUCCESS)
    }
}

pub(in crate::bindings) unsafe extern "C" fn descriptor(
    adapter: IN_CONST_PVOID,
    child: IN_ULONG,
    descriptor: INOUT_PDXGK_DEVICE_DESCRIPTOR,
) -> NTSTATUS {
    // SAFETY: The target lookup checks the immutable configured range, and
    // Dxgkrnl lends a writable buffer of the requested length. The EDID only
    // names the output; recommended modes describe its viewport.
    unsafe {
        let result = (|| -> Result<NTSTATUS, NTSTATUS> {
            let descriptor = descriptor.as_mut().ok_or(THUFUR_INVALID)?;
            runtime(adapter)?.display_port().preferred(child)?;
            let edid = edid(child);
            let offset = descriptor.DescriptorOffset as usize;
            if offset >= EDID_BYTES {
                return Ok(THUFUR_NO_MORE_DESCRIPTOR);
            }
            let bytes = (descriptor.DescriptorLength as usize).min(EDID_BYTES - offset);
            if descriptor.DescriptorBuffer.is_null() {
                return Err(THUFUR_INVALID);
            }
            let output = descriptor.DescriptorBuffer.cast::<u8>();
            ptr::copy_nonoverlapping(edid[offset..].as_ptr(), output, bytes);
            descriptor.DescriptorLength = bytes as u32;
            Ok(THUFUR_SUCCESS)
        })();
        result.unwrap_or_else(|error| error)
    }
}

pub(in crate::bindings) unsafe extern "C" fn recommend(
    adapter: HANDLE,
    args: *const DXGKARG_RECOMMENDMONITORMODES,
) -> NTSTATUS {
    // SAFETY: Dxgkrnl owns this mode-set interface and retains each returned
    // entry until AddMode takes ownership or ReleaseModeInfo returns it.
    unsafe {
        let result = (|| -> Result<(), NTSTATUS> {
            let args = args.as_ref().ok_or(THUFUR_INVALID)?;
            let port = runtime(adapter)?.display_port();
            let preferred = port
                .preferred(args.VideoPresentTargetId)?
                .ok_or(THUFUR_NOT_SUPPORTED)?;
            let interface = args
                .pMonitorSourceModeSetInterface
                .as_ref()
                .ok_or(THUFUR_INVALID)?;
            let create = interface.pfnCreateNewModeInfo.ok_or(THUFUR_INVALID)?;
            let add = interface.pfnAddMode.ok_or(THUFUR_INVALID)?;
            let release = interface.pfnReleaseModeInfo.ok_or(THUFUR_INVALID)?;
            for mode in modes(preferred) {
                let signal = signal(mode)?;
                let mut output = ptr::null_mut();
                let status = create(args.hMonitorSourceModeSet, &mut output);
                if status < 0 {
                    return Err(status);
                }
                let output = output.as_mut().ok_or(THUFUR_UNSUCCESSFUL)?;
                output.VideoSignalInfo = signal;
                output.ColorBasis = _D3DKMDT_COLOR_BASIS_D3DKMDT_CB_SRGB;
                output.ColorCoeffDynamicRanges.FirstChannel = 8;
                output.ColorCoeffDynamicRanges.SecondChannel = 8;
                output.ColorCoeffDynamicRanges.ThirdChannel = 8;
                output.ColorCoeffDynamicRanges.FourthChannel = 8;
                output.Origin = _D3DKMDT_MONITOR_CAPABILITIES_ORIGIN_D3DKMDT_MCO_DRIVER;
                output.Preference = if mode == preferred {
                    _D3DKMDT_MODE_PREFERENCE_D3DKMDT_MP_PREFERRED
                } else {
                    _D3DKMDT_MODE_PREFERENCE_D3DKMDT_MP_NOTPREFERRED
                };
                let status = add(args.hMonitorSourceModeSet, output);
                if status < 0 {
                    let cleanup = release(args.hMonitorSourceModeSet, output);
                    if cleanup < 0 {
                        return Err(cleanup);
                    }
                    if status != THUFUR_MODE_EXISTS {
                        return Err(status);
                    }
                }
            }
            Ok(())
        })();
        result.err().unwrap_or(THUFUR_SUCCESS)
    }
}
