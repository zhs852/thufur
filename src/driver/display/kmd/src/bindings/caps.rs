use super::{execution, raw::*};
use crate::mmu::{LEAF_BITS, TABLE_BYTES, VA_BITS, root_bytes};
use crate::protocol::{node::Node, registers::*};
use core::{
    mem::{offset_of, size_of},
    ptr,
};

/// # Safety
/// data is uniquely writable WDK plain-data storage for the returned lifetime.
unsafe fn output<'a, T>(data: *mut core::ffi::c_void, bytes: u32) -> Result<&'a mut T, NTSTATUS> {
    let p = data.cast::<T>();
    if p.is_null() || !p.is_aligned() || (bytes as usize) < size_of::<T>() {
        return Err(THUFUR_INVALID);
    }
    // SAFETY: The checked buffer is a WDK plain-data output, containing only
    // integer/union/pointer storage, and is uniquely writable for this call.
    unsafe { Ok(&mut *p) }
}

/// # Safety
/// Dxgkrnl supplies readable query input of InputDataSize bytes.
unsafe fn input<T: Copy>(args: &DXGKARG_QUERYADAPTERINFO) -> Result<T, NTSTATUS> {
    let p = args.pInputData.cast::<T>();
    if p.is_null() || !p.is_aligned() || (args.InputDataSize as usize) < size_of::<T>() {
        return Err(THUFUR_INVALID);
    }
    // SAFETY: The checked OS-owned input remains live during this copy.
    unsafe { Ok(p.read()) }
}

pub(super) unsafe extern "C" fn query(
    adapter: HANDLE,
    args: *const DXGKARG_QUERYADAPTERINFO,
) -> NTSTATUS {
    // SAFETY: The OS retains this adapter and its bounded query buffers. Every
    // selected union/output layout comes from the pinned WDDM 2.0 WDK headers.
    unsafe {
        let result = (|| -> Result<(), NTSTATUS> {
            let args = &*args;
            let execution = execution(adapter).ok_or(THUFUR_UNSUCCESSFUL)?;
            match args.Type {
                _DXGK_QUERYADAPTERINFOTYPE_DXGKQAITYPE_UMDRIVERPRIVATE => {
                    let (capabilities, d3d12_formats) = execution.with(Node::Render, |_| {
                        let adapter = execution.adapter();
                        (adapter.capabilities(), adapter.d3d12_formats())
                    });
                    *output::<crate::protocol::AdapterInfo>(
                        args.pOutputData,
                        args.OutputDataSize,
                    )? = crate::protocol::AdapterInfo {
                        device_fences: execution.adapter().device_fences()?,
                        fl11_formats: execution.adapter().fl11_formats()?,
                        window_bits: execution.adapter().window_bits(),
                        binding_tier: execution.adapter().binding_tier(),
                        d3d12_features: execution.adapter().d3d12_features(),
                        capabilities,
                        d3d12_formats,
                    };
                }
                _DXGK_QUERYADAPTERINFOTYPE_DXGKQAITYPE_DRIVERCAPS => {
                    let out = output::<DXGK_DRIVERCAPS>(args.pOutputData, args.OutputDataSize)?;
                    ptr::write_bytes(out, 0, 1);
                    out.HighestAcceptableAddress = PHYSICAL_ADDRESS { QuadPart: i64::MAX };
                    out.WDDMVersion = _DXGK_WDDMVERSION_DXGKDDI_WDDMv2;
                    out.MaxPointerWidth = CURSOR_DIMENSION;
                    out.MaxPointerHeight = CURSOR_DIMENSION;
                    out.PointerCaps.__bindgen_anon_1.Value = 7;
                    let s = &mut out.SchedulingCaps.__bindgen_anon_1.__bindgen_anon_1;
                    s.set_MultiEngineAware(1);
                    s.set_PreemptionAware(1);
                    s.set_NoDmaPatching(1);
                    s.set_LowIrqlPreemptCommand(1);
                    let m = &mut out.MemoryManagementCaps.__bindgen_anon_1.__bindgen_anon_1;
                    m.set_VirtualAddressingSupported(1);
                    m.set_GpuMmuSupported(1);
                    out.GpuEngineTopology.NbAsymetricProcessingNodes = NODE_COUNT;
                    out.PreemptionCaps.GraphicsPreemptionGranularity = _D3DKMDT_GRAPHICS_PREEMPTION_GRANULARITY_D3DKMDT_GRAPHICS_PREEMPTION_DMA_BUFFER_BOUNDARY;
                    out.PreemptionCaps.ComputePreemptionGranularity = _D3DKMDT_COMPUTE_PREEMPTION_GRANULARITY_D3DKMDT_COMPUTE_PREEMPTION_DMA_BUFFER_BOUNDARY;
                    out.SupportNonVGA = 1;
                    out.SupportPerEngineTDR = 1;
                    out.FlipCaps
                        .__bindgen_anon_1
                        .__bindgen_anon_1
                        .set_FlipOnVSyncWithNoWait(1);
                    out.FlipCaps
                        .__bindgen_anon_1
                        .__bindgen_anon_1
                        .set_FlipOnVSyncMmIo(1);
                    out.FlipCaps
                        .__bindgen_anon_1
                        .__bindgen_anon_1
                        .set_FlipImmediateMmIo(1);
                }
                _DXGK_QUERYADAPTERINFOTYPE_DXGKQAITYPE_QUERYSEGMENT4 => {
                    if input::<u32>(args)? != 0 {
                        return Err(THUFUR_INVALID);
                    }
                    let out =
                        output::<DXGK_QUERYSEGMENTOUT4>(args.pOutputData, args.OutputDataSize)?;
                    if !out.pSegmentDescriptor.is_null() {
                        if out.NbSegment < 2
                            || out.SegmentDescriptorStride
                                < size_of::<DXGK_SEGMENTDESCRIPTOR4>() as u64
                            || out.SegmentDescriptorStride
                                % core::mem::align_of::<DXGK_SEGMENTDESCRIPTOR4>() as u64
                                != 0
                            || !out
                                .pSegmentDescriptor
                                .cast::<DXGK_SEGMENTDESCRIPTOR4>()
                                .is_aligned()
                        {
                            return Err(THUFUR_INVALID);
                        }
                        let descriptor =
                            &mut *out.pSegmentDescriptor.cast::<DXGK_SEGMENTDESCRIPTOR4>();
                        ptr::write_bytes(descriptor, 0, 1);
                        let (physical, bytes) = execution.adapter().segment();
                        descriptor.Size = bytes;
                        descriptor.__bindgen_anon_1.CpuTranslatedAddress = physical;
                        let flags = &mut descriptor.Flags.__bindgen_anon_1.__bindgen_anon_1;
                        flags.set_CpuVisible(1);
                        flags.set_Use64KBPages(1);
                        flags.set_LocalBudgetGroup(1);
                        let aperture = &mut *out
                            .pSegmentDescriptor
                            .cast::<u8>()
                            .add(out.SegmentDescriptorStride as usize)
                            .cast::<DXGK_SEGMENTDESCRIPTOR4>();
                        ptr::write_bytes(aperture, 0, 1);
                        let bytes = execution.aperture().bytes();
                        aperture.Size = bytes;
                        aperture.CommitLimit = bytes;
                        let flags = &mut aperture.Flags.__bindgen_anon_1.__bindgen_anon_1;
                        flags.set_Aperture(1);
                        flags.set_CacheCoherent(1);
                        out.PagingBufferSegmentId = crate::aperture::SEGMENT;
                        out.PagingBufferSize = MAX_DMA_BYTES;
                        out.PagingBufferPrivateDataSize = 0;
                    }
                    out.NbSegment = 2;
                }
                _DXGK_QUERYADAPTERINFOTYPE_DXGKQAITYPE_GPUMMUCAPS => {
                    if input::<u32>(args)? != 0 {
                        return Err(THUFUR_INVALID);
                    }
                    let out = output::<DXGK_GPUMMUCAPS>(args.pOutputData, args.OutputDataSize)?;
                    ptr::write_bytes(out, 0, 1);
                    out.VirtualAddressBitCount = VA_BITS;
                    out.PageTableLevelCount = 2;
                    out.LeafPageTableSizeFor64KPagesInBytes = PAGE_BYTES as u32;
                    out.PageTableUpdateMode =
                        _DXGK_PAGETABLEUPDATEMODE_DXGK_PAGETABLEUPDATE_GPU_PHYSICAL;
                    let flags = &mut out.__bindgen_anon_1.__bindgen_anon_1;
                    flags.set_ReadOnlyMemorySupported(1);
                    flags.set_ExplicitPageTableInvalidation(1);
                    flags.set_PageTableUpdateRequireAddressSpaceIdle(1);
                }
                _DXGK_QUERYADAPTERINFOTYPE_DXGKQAITYPE_PAGETABLELEVELDESC => {
                    let input = input::<DXGK_QUERYPAGETABLELEVELDESCIN>(args)?;
                    let level = input.LevelIndex;
                    if input.PhysicalAdapterIndex != 0 || level > 1 {
                        return Err(THUFUR_INVALID);
                    }
                    let out = output::<DXGK_PAGE_TABLE_LEVEL_DESC>(
                        args.pOutputData,
                        args.OutputDataSize,
                    )?;
                    *out = DXGK_PAGE_TABLE_LEVEL_DESC {
                        PageTableIndexBitCount: if level == 0 { LEAF_BITS } else { 0 },
                        PageTableSegmentId: 1,
                        PagingProcessPageTableSegmentId: 1,
                        PageTableSizeInBytes: if level == 0 {
                            TABLE_BYTES
                        } else {
                            PAGE_BYTES as u32
                        },
                        PageTableAlignmentInBytes: PAGE_BYTES as u32,
                    };
                }
                _DXGK_QUERYADAPTERINFOTYPE_DXGKQAITYPE_PHYSICALADAPTERCAPS => {
                    if input::<u32>(args)? != 0 {
                        return Err(THUFUR_INVALID);
                    }
                    // WDDM 2.0 passes the 20-byte field prefix, excluding the
                    // C structure's trailing alignment. Form field pointers
                    // only, never a reference requiring sizeof(struct) bytes.
                    let bytes = offset_of!(DXGK_PHYSICALADAPTERCAPS, Flags)
                        + size_of::<DXGK_PHYSICALADAPTERFLAGS>();
                    let out = args.pOutputData.cast::<DXGK_PHYSICALADAPTERCAPS>();
                    if out.is_null() || !out.is_aligned() || (args.OutputDataSize as usize) < bytes
                    {
                        return Err(THUFUR_INVALID);
                    }
                    ptr::write_bytes(out.cast::<u8>(), 0, bytes);
                    ptr::addr_of_mut!((*out).NumExecutionNodes).write(NODE_COUNT as u16);
                    ptr::addr_of_mut!((*out).PagingNodeIndex).write(Node::Copy.ordinal() as u16);
                    ptr::addr_of_mut!((*out).DxgkPhysicalAdapterHandle)
                        .write(execution.adapter().interrupts().1.device);
                    let mut flags: DXGK_PHYSICALADAPTERFLAGS = core::mem::zeroed();
                    flags
                        .__bindgen_anon_1
                        .__bindgen_anon_1
                        .set_GpuMmuSupported(1);
                    ptr::addr_of_mut!((*out).Flags).write(flags);
                }
                _DXGK_QUERYADAPTERINFOTYPE_DXGKQAITYPE_NUMPOWERCOMPONENTS => {
                    *output::<u32>(args.pOutputData, args.OutputDataSize)? = 0;
                }
                _DXGK_QUERYADAPTERINFOTYPE_DXGKQAITYPE_HISTORYBUFFERPRECISION => {
                    // GPU timing history is optional and has no device clock
                    // implementation yet. WDDM expects NOT_IMPLEMENTED here.
                    return Err(THUFUR_NOT_IMPLEMENTED);
                }
                _DXGK_QUERYADAPTERINFOTYPE_DXGKQAITYPE_DISPLAY_DRIVERCAPS_EXTENSION => {
                    let out = output::<THUFUR_DISPLAY_CAPS>(args.pOutputData, args.OutputDataSize)?;
                    ptr::write_bytes(out, 0, 1);
                }
                _ => return Err(THUFUR_NOT_SUPPORTED),
            }
            Ok(())
        })();
        let status = result.err().unwrap_or(THUFUR_SUCCESS);
        super::record("AdapterLastQueryType", (*args).Type as u32);
        super::record("AdapterLastQueryStatus", status as u32);
        if status < 0 {
            super::record("AdapterQueryType", (*args).Type as u32);
            super::record("AdapterQueryStatus", status as u32);
            super::record("AdapterQueryInputBytes", (*args).InputDataSize);
            super::record("AdapterQueryOutputBytes", (*args).OutputDataSize);
            if (*args).InputDataSize >= 4
                && !(*args).pInputData.is_null()
                && (*args).pInputData.cast::<u32>().is_aligned()
            {
                super::record(
                    "AdapterQueryInputWord",
                    (*args).pInputData.cast::<u32>().read(),
                );
            }
            super::record(
                "PhysicalCapsBytes",
                size_of::<DXGK_PHYSICALADAPTERCAPS>() as u32,
            );
        }
        status
    }
}

pub(super) unsafe extern "C" fn calibrate_clock(
    adapter: HANDLE,
    node: u32,
    engine: u32,
    output: *mut DXGKARG_CALIBRATEGPUCLOCK,
) -> NTSTATUS {
    if node >= NODE_COUNT || engine != 0 || output.is_null() {
        return THUFUR_INVALID;
    }
    // SAFETY: The OS retains the adapter and owns the output. A timestamp query
    // counts the same host nanoseconds that this register reads.
    unsafe {
        let Some(execution) = execution(adapter) else {
            return THUFUR_UNSUCCESSFUL;
        };
        let out = &mut *output;
        out.GpuFrequency = 1_000_000_000;
        out.GpuClockCounter = execution.adapter().gpu_clock();
        out.CpuClockCounter = KeQueryPerformanceCounter(core::ptr::null_mut()).QuadPart as u64;
    }
    THUFUR_SUCCESS
}

pub(super) unsafe extern "C" fn stable_power(
    _adapter: HANDLE,
    _args: *const DXGKARG_SETSTABLEPOWERSTATE,
) {
    // Host GPU frequency controls are outside this virtual adapter's contract.
}

pub(super) unsafe extern "C" fn root_size(
    _adapter: HANDLE,
    args: *mut DXGKARG_GETROOTPAGETABLESIZE,
) -> u64 {
    // SAFETY: The OS supplies a writable WDDM 2.0 size request at PASSIVE_LEVEL.
    unsafe {
        if (*args).PhysicalAdapterIndex != 0 {
            return 0;
        }
        let Some(bytes) = root_bytes((*args).NumberOfPte) else {
            return 0;
        };
        (*args).NumberOfPte = (bytes / 8) as u32;
        bytes
    }
}

pub(super) unsafe extern "C" fn node_metadata(
    adapter: HANDLE,
    node_and_adapter: UINT,
    args: *mut DXGKARG_GETNODEMETADATA,
) -> NTSTATUS {
    // WDDM 2.0 packs the physical adapter in the high word and node in the low.
    if adapter.is_null() || args.is_null() {
        return THUFUR_INVALID;
    }
    let Some(node) = Node::from_ordinal(node_and_adapter) else {
        return THUFUR_INVALID;
    };
    // SAFETY: Dxgkrnl retains this adapter and writable packed WDK output.
    // Standard engine types have no dynamic or unsupported metadata flags.
    unsafe {
        args.write(DXGKARG_GETNODEMETADATA {
            EngineType: match node {
                Node::Render => DXGK_ENGINE_TYPE_DXGK_ENGINE_TYPE_3D,
                Node::Copy => DXGK_ENGINE_TYPE_DXGK_ENGINE_TYPE_COPY,
            },
            // Standard engine types use an empty name.
            FriendlyName: [0; 32],
            Reserved: 0,
            GpuMmuSupported: 1,
            IoMmuSupported: 0,
        });
    }
    THUFUR_SUCCESS
}
