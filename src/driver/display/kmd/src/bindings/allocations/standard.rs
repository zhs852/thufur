//! CDD's shadow and staging surfaces are CPU images in cached system pages.
use super::*;

pub(in crate::bindings) unsafe extern "C" fn standard(
    adapter: HANDLE,
    args: *mut DXGKARG_GETSTANDARDALLOCATIONDRIVERDATA,
) -> NTSTATUS {
    // SAFETY: WDDM selects the union view and retains its typed description;
    // query-only calls never modify that description or its pitch sentinel.
    unsafe {
        let result = (|| -> Result<(), NTSTATUS> {
            let args = &mut *args;
            let execution = execution(adapter).ok_or(THUFUR_UNSUCCESSFUL)?;
            let (width, height, format, flags, refresh, pitch) = match args.StandardAllocationType {
                _D3DKMDT_STANDARDALLOCATION_TYPE_D3DKMDT_STANDARDALLOCATION_SHAREDPRIMARYSURFACE => {
                    let p = args.__bindgen_anon_1.pCreateSharedPrimarySurfaceData;
                    if p.is_null()
                        || !p.is_aligned()
                        || (*p).VidPnSourceId >= execution.display_sources()
                    {
                        return Err(THUFUR_INVALID);
                    }
                    (
                        (*p).Width,
                        (*p).Height,
                        (*p).Format,
                        allocation::CPU_VISIBLE | allocation::PRIMARY,
                        ((*p).RefreshRate.Numerator, (*p).RefreshRate.Denominator),
                        ptr::null_mut(),
                    )
                }
                _D3DKMDT_STANDARDALLOCATION_TYPE_D3DKMDT_STANDARDALLOCATION_SHADOWSURFACE => {
                    let p = args.__bindgen_anon_1.pCreateShadowSurfaceData;
                    if p.is_null() || !p.is_aligned() {
                        return Err(THUFUR_INVALID);
                    }
                    (
                        (*p).Width,
                        (*p).Height,
                        (*p).Format,
                        allocation::CPU_VISIBLE | allocation::SYSTEM,
                        (0, 0),
                        ptr::addr_of_mut!((*p).Pitch),
                    )
                }
                _D3DKMDT_STANDARDALLOCATION_TYPE_D3DKMDT_STANDARDALLOCATION_STAGINGSURFACE => {
                    let p = args.__bindgen_anon_1.pCreateStagingSurfaceData;
                    if p.is_null() || !p.is_aligned() {
                        return Err(THUFUR_INVALID);
                    }
                    (
                        (*p).Width,
                        (*p).Height,
                        _D3DDDIFORMAT_D3DDDIFMT_X8R8G8B8,
                        allocation::CPU_VISIBLE | allocation::SYSTEM,
                        (0, 0),
                        ptr::addr_of_mut!((*p).Pitch),
                    )
                }
                _D3DKMDT_STANDARDALLOCATION_TYPE_D3DKMDT_STANDARDALLOCATION_GDISURFACE => {
                    let p = args.__bindgen_anon_1.pCreateGdiSurfaceData;
                    if p.is_null() || !p.is_aligned() || (*p).Flags.__bindgen_anon_1.Value != 0 {
                        return Err(THUFUR_INVALID);
                    }
                    let cpu = match (*p).Type {
                        _D3DKMDT_GDISURFACETYPE_D3DKMDT_GDISURFACE_TEXTURE
                        | _D3DKMDT_GDISURFACETYPE_D3DKMDT_GDISURFACE_STAGING => false,
                        _D3DKMDT_GDISURFACETYPE_D3DKMDT_GDISURFACE_STAGING_CPUVISIBLE
                        | _D3DKMDT_GDISURFACETYPE_D3DKMDT_GDISURFACE_TEXTURE_CPUVISIBLE
                        | _D3DKMDT_GDISURFACETYPE_D3DKMDT_GDISURFACE_LOOKUPTABLE => true,
                        _ => return Err(THUFUR_NOT_SUPPORTED),
                    };
                    (
                        (*p).Width,
                        (*p).Height,
                        (*p).Format,
                        if cpu { allocation::CPU_VISIBLE } else { 0 },
                        (0, 0),
                        ptr::addr_of_mut!((*p).Pitch),
                    )
                }
                _ => return Err(THUFUR_NOT_SUPPORTED),
            };
            let mut d =
                Description::surface(width, height, format as u32, flags).ok_or(THUFUR_INVALID)?;
            d.refresh_numerator = refresh.0;
            d.refresh_denominator = refresh.1;
            let segment = execution.adapter().segment().1;
            d.size(segment).ok_or(THUFUR_INVALID)?;
            let capacity = args.AllocationPrivateDriverDataSize;
            args.AllocationPrivateDriverDataSize = allocation::BYTES as u32;
            args.ResourcePrivateDriverDataSize = 0;
            if args.pAllocationPrivateDriverData.is_null() {
                return Ok(());
            }
            if capacity < allocation::BYTES as u32 {
                return Err(THUFUR_INVALID);
            }
            ptr::copy_nonoverlapping(
                d.encode().as_ptr(),
                args.pAllocationPrivateDriverData.cast(),
                allocation::BYTES,
            );
            if !pitch.is_null() {
                pitch.write(d.pitch);
            }
            Ok(())
        })();
        result.err().unwrap_or(THUFUR_SUCCESS)
    }
}
