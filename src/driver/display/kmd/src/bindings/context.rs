use super::{execution, objects, raw::*};
use crate::protocol::{
    context::*,
    node::Node,
    registers::{FIRST_WINDOW_HEAD, MAX_DISPLAYS, NO_WINDOW_SURFACE},
};
use core::slice;

/// # Safety
/// As for [`escape`], which checked the private buffer and its size.
unsafe fn window(adapter: HANDLE, args: &DXGKARG_ESCAPE) -> Result<(), NTSTATUS> {
    // SAFETY: Dxgkrnl retains the device and copied the buffer into the kernel.
    unsafe {
        if args.Flags.__bindgen_anon_1.Value != 0
            || objects::device_adapter(args.hDevice)? != adapter.cast()
        {
            return Err(THUFUR_INVALID_HANDLE);
        }
        let data = &*args.pPrivateDriverData.cast::<[u8; WINDOW_BYTES]>();
        let request = Window::decode(data).ok_or(THUFUR_INVALID)?;
        if !(FIRST_WINDOW_HEAD..MAX_DISPLAYS).contains(&request.head) {
            return Err(THUFUR_INVALID);
        }
        let execution = execution(adapter).ok_or(THUFUR_UNSUCCESSFUL)?;
        let port = super::display::runtime(adapter)?.display_port();
        let surface = match request.show {
            true => execution
                .with(Node::Render, |s| {
                    super::allocations::device_surface(s.shared.allocations, args.hDevice)
                })
                .ok_or(THUFUR_INVALID)?,
            false => NO_WINDOW_SURFACE,
        };
        port.window_surface(request.head, surface);
        Ok(())
    }
}

/// # Safety
/// As for [`escape`], which checked the private buffer and its size.
unsafe fn placed(adapter: HANDLE, args: &DXGKARG_ESCAPE) -> Result<(), NTSTATUS> {
    // SAFETY: Dxgkrnl retains the device and copied the buffer into the kernel.
    unsafe {
        if args.Flags.__bindgen_anon_1.Value != 0
            || objects::device_adapter(args.hDevice)? != adapter.cast()
        {
            return Err(THUFUR_INVALID_HANDLE);
        }
        let data = &mut *args.pPrivateDriverData.cast::<[u8; PLACED_BYTES]>();
        let id = u32::from_le_bytes(data[..4].try_into().unwrap());
        let query = if id == MAPPED_ID {
            let va = u64::from_le_bytes(data[8..16].try_into().unwrap());
            if va >> MAPPED_SPACE_SHIFT != 0 {
                return Err(THUFUR_INVALID);
            }
            let space = objects::device_space(adapter, args.hDevice)?;
            MAPPED_QUERY | u64::from(space) << MAPPED_SPACE_SHIFT | va
        } else {
            placed_query(data).ok_or(THUFUR_INVALID)?
        };
        let execution = execution(adapter).ok_or(THUFUR_UNSUCCESSFUL)?;
        let bytes = execution.with(Node::Render, |_| execution.adapter().placed_bytes(query));
        data[16..].copy_from_slice(&bytes.to_le_bytes());
        Ok(())
    }
}

/// # Safety
/// As for [`escape`], which checked the private buffer and its size.
unsafe fn building(adapter: HANDLE, args: &DXGKARG_ESCAPE) -> Result<(), NTSTATUS> {
    // SAFETY: Dxgkrnl retains the device and copied the buffer into the kernel.
    unsafe {
        if args.Flags.__bindgen_anon_1.Value != 0
            || objects::device_adapter(args.hDevice)? != adapter.cast()
        {
            return Err(THUFUR_INVALID_HANDLE);
        }
        let data = slice::from_raw_parts_mut(args.pPrivateDriverData.cast::<u8>(), BUILDING_BYTES);
        if u32::from_le_bytes(data[..4].try_into().unwrap()) != BUILDING_ID {
            return Err(THUFUR_INVALID);
        }
        let execution = execution(adapter).ok_or(THUFUR_UNSUCCESSFUL)?;
        let count = execution.with(Node::Render, |_| execution.adapter().pipelines_building());
        data[8..].copy_from_slice(&count.to_le_bytes());
        Ok(())
    }
}

pub(super) unsafe extern "C" fn escape(adapter: HANDLE, args: *const DXGKARG_ESCAPE) -> NTSTATUS {
    // SAFETY: Dxgkrnl retains the typed device/context and copies the private
    // buffer into kernel memory. No handle is accepted from the private bytes.
    unsafe {
        let result = (|| {
            let args = &*args;
            #[cfg(feature = "diagnostics")]
            if args.Flags.__bindgen_anon_1.Value == 0
                && args.hDevice.is_null()
                && args.hContext.is_null()
                && args.PrivateDriverDataSize as usize == crate::diagnostics::QUERY_BYTES
                && !args.pPrivateDriverData.is_null()
            {
                let data = slice::from_raw_parts_mut(
                    args.pPrivateDriverData.cast(),
                    crate::diagnostics::QUERY_BYTES,
                );
                if u64::from_le_bytes(data[..8].try_into().unwrap()) != crate::diagnostics::QUERY_ID
                {
                    return Err(THUFUR_INVALID);
                }
                crate::diagnostics::snapshot(data);
                return Ok(());
            }
            if args.pPrivateDriverData.is_null() {
                return Err(THUFUR_INVALID);
            }
            if args.hContext.is_null() && args.PrivateDriverDataSize as usize == WINDOW_BYTES {
                return window(adapter, args);
            }
            if args.hContext.is_null() && args.PrivateDriverDataSize as usize == PLACED_BYTES {
                return placed(adapter, args);
            }
            if args.hContext.is_null() && args.PrivateDriverDataSize as usize == BUILDING_BYTES {
                return building(adapter, args);
            }
            if objects::context_device(args.hContext)? != args.hDevice
                || objects::device_adapter(args.hDevice)? != adapter.cast()
            {
                return Err(THUFUR_INVALID_HANDLE);
            }
            let identity = objects::submission_identity(adapter, args.hContext)?;
            if args.Flags.__bindgen_anon_1.Value != 0
                || args.PrivateDriverDataSize as usize != QUERY_BYTES
            {
                return Err(THUFUR_INVALID);
            }
            let data = slice::from_raw_parts_mut(args.pPrivateDriverData.cast(), QUERY_BYTES);
            if u32::from_le_bytes(data[..4].try_into().unwrap()) != QUERY_ID
                || u32::from_le_bytes(data[4..].try_into().unwrap()) != UNASSIGNED
            {
                return Err(THUFUR_INVALID);
            }
            data[4..].copy_from_slice(&identity.context.to_le_bytes());
            Ok(())
        })();
        result.err().unwrap_or(THUFUR_SUCCESS)
    }
}
