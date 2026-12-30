use super::{device, entry, resource};
use crate::bindings::{
    raw::*,
    resource::{Resource, copy_box, present_box},
};
use crate::protocol::allocation::resource::display_format;

const CONVERT: u32 = 2;
const STRETCH: u32 = 4;
const PRESENT: u32 = 8;

/// # Safety
/// DXGI retains both resource handles and this device through the DDI.
unsafe fn copy(args: DXGI_DDI_ARG_BLT1, source: Resource) -> Result<(), HRESULT> {
    // SAFETY: Snapshot all private storage before submission can call the runtime.
    unsafe {
        let device = device(args.hDevice)?;
        let destination = resource(args.hDstResource)?;
        if args.SrcSubresource != 0 || args.DstSubresource != 0 {
            return Err(THUFUR_INVALIDARG);
        }
        let flags = args.Flags.__bindgen_anon_1.Value;
        if flags & !(CONVERT | STRETCH | PRESENT) != 0
            || args.Rotate != DXGI_DDI_MODE_ROTATION_DXGI_DDI_MODE_ROTATION_IDENTITY
            || display_format(source.metadata.surface.format).is_none()
            || display_format(destination.metadata.surface.format).is_none()
            || destination.metadata.surface.flags & (1 << 24) == 0
        {
            return Err(THUFUR_NOTIMPL);
        }
        let width = args
            .SrcRight
            .checked_sub(args.SrcLeft)
            .ok_or(THUFUR_INVALIDARG)?;
        let height = args
            .SrcBottom
            .checked_sub(args.SrcTop)
            .ok_or(THUFUR_INVALIDARG)?;
        let to_width = args
            .DstRight
            .checked_sub(args.DstLeft)
            .ok_or(THUFUR_INVALIDARG)?;
        let to_height = args
            .DstBottom
            .checked_sub(args.DstTop)
            .ok_or(THUFUR_INVALIDARG)?;
        if width != to_width
            || height != to_height
            || source.metadata.surface.format != destination.metadata.surface.format
        {
            return present_box(
                device,
                destination,
                [args.DstLeft, args.DstTop, to_width, to_height],
                source,
                [args.SrcLeft, args.SrcTop, width, height],
            );
        }
        copy_box(
            device,
            (destination, 0),
            [args.DstLeft, args.DstTop, 0],
            (source, 0),
            [args.SrcLeft, args.SrcTop, 0, width, height, 1],
            false,
        )
    }
}

pub(in crate::bindings) unsafe extern "system" fn blt(args: *mut DXGI_DDI_ARG_BLT) -> HRESULT {
    // SAFETY: The runtime supplies a live typed argument and retained resources.
    unsafe {
        entry(args, |args| {
            let source = resource(args.hSrcResource)?;
            let [width, height, _] = source.metadata.surface.dimensions;
            copy(
                DXGI_DDI_ARG_BLT1 {
                    hDevice: args.hDevice,
                    hDstResource: args.hDstResource,
                    DstSubresource: args.DstSubresource,
                    DstLeft: args.DstLeft,
                    DstTop: args.DstTop,
                    DstRight: args.DstRight,
                    DstBottom: args.DstBottom,
                    hSrcResource: args.hSrcResource,
                    SrcSubresource: args.SrcSubresource,
                    SrcLeft: 0,
                    SrcTop: 0,
                    SrcRight: width,
                    SrcBottom: height,
                    Flags: args.Flags,
                    Rotate: args.Rotate,
                },
                source,
            )?;
            Ok(THUFUR_OK)
        })
    }
}

pub(in crate::bindings) unsafe extern "system" fn blt1(args: *mut DXGI_DDI_ARG_BLT1) -> HRESULT {
    // SAFETY: The runtime supplies a live typed argument and retained resources.
    unsafe {
        entry(args, |args| {
            copy(args, resource(args.hSrcResource)?)?;
            Ok(THUFUR_OK)
        })
    }
}
