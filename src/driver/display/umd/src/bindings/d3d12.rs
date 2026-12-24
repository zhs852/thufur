//! D3D12: the adapter's entry point and what the runtime negotiates.
use super::raw::*;
use crate::protocol::registers::{
    D3D12_ATOMIC64_TYPED, D3D12_COMPUTE_DERIVATIVES, D3D12_LANES_SHIFT, D3D12_MIN_MAX_FILTERING,
    D3D12_VULKAN_COMPAT, D3D12_WAVE_OPS, FORMAT_SPARSE, FORMAT_STORAGE,
};
use core::ffi::c_void;

mod descriptors;
mod device;
mod list;
mod pipeline;
mod preparation;
mod queue;
mod resource;

struct Adapter {
    runtime: HANDLE,
    window_bits: u32,
    binding_tier: u32,
    features: u64,
    formats: [u8; crate::protocol::D3D12_FORMATS],
    /// Whether relaxed format casting is reported; see [`runtime_sdk`].
    casting: bool,
    /// Whether DDI 0102 is the version offered, with the Vulkan-compatibility
    /// features of 0095 to 0102 that come with it.
    vulkan: bool,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleHandleW(name: *const u16) -> *mut c_void;
    fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
}

/// The `D3D12SDKVersion` the process's D3D12 runtime exports, zero for none.
///
/// Those of SDK 614 and later take a castable format for a render target view
/// of another numeric kind, as Mesa's OpenGL renders an R16_FLOAT texture
/// through an R16_UINT view, while Windows 11 23H2's own (602) refuses the
/// view and removes the device. Below 614, relaxed format casting and the
/// binding tier 3 that would take OpenGL past 4.2 without it stay unreported.
/// 614 and later also know DDI 0102, which SDK 611 introduced.
fn runtime_sdk() -> u32 {
    let name: Vec<u16> = "D3D12Core.dll\0".encode_utf16().collect();
    // SAFETY: Both names are terminated, and the export, where present, is
    // the runtime's constant UINT.
    unsafe {
        let module = GetModuleHandleW(name.as_ptr());
        let version = if module.is_null() {
            core::ptr::null_mut()
        } else {
            GetProcAddress(module, c"D3D12SDKVersion".as_ptr().cast())
        };
        if version.is_null() {
            0
        } else {
            *version.cast::<u32>()
        }
    }
}

unsafe extern "system" fn close_adapter(adapter: D3D12DDI_HADAPTER) -> HRESULT {
    // SAFETY: CloseAdapter returns the allocation published by OpenAdapter once.
    drop(unsafe { Box::from_raw(adapter.pDrvPrivate.cast::<Adapter>()) });
    THUFUR_OK
}

/// DDI 0094, the first whose enhanced barriers runtimes of SDK 614 and later
/// report to applications, and 0089 for a runtime that predates it. Both share
/// 0089's tables but for 0094's barrier, which the list table's size tells.
/// 0075 is the newest that Windows 10's own runtime knows.
const DDI_VERSIONS: [u64; 3] = [
    (12 << 16 | 80) << 32 | 94 << 16,
    (12 << 16 | 80) << 32 | 9 << 16,
    (12 << 16 | 70) << 32 | 5 << 16,
];
/// DDI 0102 alone, offered only to a runtime that knows it: its device table
/// is 0089's size with other arguments, so the table cannot tell a
/// negotiation of 0102 from one of 0094.
const DDI_0102: [u64; 1] = [(12 << 16 | 80) << 32 | 102 << 16];

unsafe extern "system" fn versions(
    adapter: D3D12DDI_HADAPTER,
    entries: *mut u32,
    supported: *mut u64,
) -> HRESULT {
    if entries.is_null() {
        return THUFUR_INVALIDARG;
    }
    // SAFETY: The runtime supplies the in/out count and optional capacity,
    // and passes the adapter it opened.
    unsafe {
        let offered: &[u64] = if (*adapter.pDrvPrivate.cast::<Adapter>()).vulkan {
            &DDI_0102
        } else {
            &DDI_VERSIONS
        };
        let capacity = *entries;
        *entries = offered.len() as u32;
        if !supported.is_null() {
            if (capacity as usize) < offered.len() {
                return THUFUR_INVALIDARG;
            }
            core::ptr::copy_nonoverlapping(offered.as_ptr(), supported, offered.len());
        }
    }
    THUFUR_OK
}

impl Adapter {
    fn tiled(&self) -> bool {
        self.formats
            .iter()
            .any(|&f| u64::from(f) & FORMAT_SPARSE != 0)
    }

    /// The three 128-bit formats have no packed fallback. The remaining
    /// required formats can use the integer view of their size in `device::packed`.
    fn additional_loads(&self) -> bool {
        [
            DXGI_FORMAT_DXGI_FORMAT_R32G32B32A32_FLOAT,
            DXGI_FORMAT_DXGI_FORMAT_R32G32B32A32_UINT,
            DXGI_FORMAT_DXGI_FORMAT_R32G32B32A32_SINT,
            DXGI_FORMAT_DXGI_FORMAT_R16G16B16A16_UINT,
            DXGI_FORMAT_DXGI_FORMAT_R32_UINT,
            DXGI_FORMAT_DXGI_FORMAT_R16_UINT,
            DXGI_FORMAT_DXGI_FORMAT_R8_UINT,
        ]
        .into_iter()
        .all(|f| {
            super::format::native(f)
                .is_ok_and(|i| u64::from(self.formats[i as usize]) & FORMAT_STORAGE != 0)
        })
    }

    fn feature_level(&self) -> D3D12DDI_3DPIPELINELEVEL {
        if self.tiled() && self.features & D3D12_MIN_MAX_FILTERING != 0 && self.additional_loads() {
            D3D12DDI_3DPIPELINELEVEL_D3D12DDI_3DPIPELINELEVEL_12_0
        } else {
            D3D12DDI_3DPIPELINELEVEL_D3D12DDI_3DPIPELINELEVEL_11_1
        }
    }
}

unsafe extern "system" fn caps(
    adapter: D3D12DDI_HADAPTER,
    args: *const D3D12DDIARG_GETCAPS,
) -> HRESULT {
    // SAFETY: The runtime owns the query and its output of DataSize bytes.
    unsafe {
        let a = &*args;
        let adapter = &*adapter.pDrvPrivate.cast::<Adapter>();
        let waves = adapter.features & D3D12_WAVE_OPS != 0;
        let sm66 = waves && adapter.features & D3D12_COMPUTE_DERIVATIVES != 0;
        // The shader model query holds pointers the driver answers through.
        if a.Type as u32 != 1012 {
            core::ptr::write_bytes(a.pData.cast::<u8>(), 0, a.DataSize as usize);
        }
        match a.Type as u32 {
            1006 => {
                let o = &mut *a.pData.cast::<D3D12DDI_D3D12_OPTIONS_DATA_0003>();
                o.ResourceBindingTier = match adapter.binding_tier {
                    3.. => D3D12DDI_RESOURCE_BINDING_TIER_D3D12DDI_RESOURCE_BINDING_TIER_3,
                    2 => D3D12DDI_RESOURCE_BINDING_TIER_D3D12DDI_RESOURCE_BINDING_TIER_2,
                    _ => D3D12DDI_RESOURCE_BINDING_TIER_D3D12DDI_RESOURCE_BINDING_TIER_1,
                };
                o.ResourceHeapTier = D3D12DDI_RESOURCE_HEAP_TIER_D3D12DDI_RESOURCE_HEAP_TIER_1;
                o.OutputMergerLogicOp = 1;
                if adapter.tiled() {
                    o.TiledResourcesTier =
                        D3D12DDI_TILED_RESOURCES_TIER_D3D12DDI_TILED_RESOURCES_TIER_2;
                }
                // The structure grew with the DDI, and the runtime asks for
                // the size its version reads.
                if a.DataSize as usize >= size_of::<D3D12DDI_D3D12_OPTIONS_DATA_0033>() {
                    let o = &mut *a.pData.cast::<D3D12DDI_D3D12_OPTIONS_DATA_0033>();
                    o.WriteBufferImmediateQueueFlags = 7 as _;
                    // View instancing needs SV_ViewID (SM 6.1). Without wave
                    // operations we expose only SM 5.1.
                    if waves {
                        o.ViewInstancingTier =
                            D3D12DDI_VIEW_INSTANCING_TIER_D3D12DDI_VIEW_INSTANCING_TIER_1;
                    }
                }
                if a.DataSize as usize >= size_of::<D3D12DDI_D3D12_OPTIONS_DATA_0089>() {
                    (*a.pData.cast::<D3D12DDI_D3D12_OPTIONS_DATA_0089>())
                        .EnhancedBarriersSupported = 1;
                }
            }
            1078 => {
                // The host's buffer and texture copies take any
                // texel-aligned offset and pitch. Dozen otherwise copies a
                // row at a time, which a depth or multisampled texture
                // refuses.
                (*a.pData.cast::<D3D12DDI_OPTIONS_DATA_0091>())
                    .UnrestrictedBufferTextureCopyPitchSupported = 1;
            }
            1082 => {
                let o = &mut *a.pData.cast::<D3D12DDI_OPTIONS_DATA_0102>();
                // Bit n for 2^n samples: 1, 4, 8 and 16, which the device
                // rasterizes without targets as it does UAV-only draws.
                o.SupportedSampleCountsWithNoOutputs = 0b11101;
                // Heap and static samplers share the device's 4096 unique
                // ones.
                o.MaxSamplerDescriptorHeapSize = 4000;
                o.MaxSamplerDescriptorHeapSizeWithStaticSamplers = 2048;
                o.MaxViewDescriptorHeapSize = crate::protocol::dx12::VIEW_HEAP_SIZE;
            }
            1077 => {
                // A view takes any color format of its texture's size.
                (*a.pData.cast::<D3D12DDI_OPTIONS_DATA_0090>()).RelaxedFormatCastingSupported =
                    adapter.casting.into();
            }
            1074 => {
                *a.pData.cast::<u32>() = adapter.feature_level() as u32;
                *a.pData.cast::<u32>().add(1) = adapter.feature_level() as u32;
            }
            1007 => {
                *a.pData.cast::<u32>() = adapter.feature_level() as u32;
            }
            1009 => {
                let v = &mut *a.pData.cast::<D3D12DDI_GPUVA_CAPS_0004>();
                v.MaxGPUVirtualAddressBitsPerResource = adapter.window_bits;
            }
            1012 => {
                // Every shader model supported, not only the highest.
                // Of 6.1 to 6.6's optional features, view instancing and
                // native 16-bit types are reported; barycentrics, variable
                // rate shading, mesh shaders, sampler feedback and raytracing
                // are not.
                // `ResourceDescriptorHeap` needs resource binding tier 3.
                const MODELS: [D3D12DDI_SHADER_MODEL; 8] = [
                    D3D12DDI_SHADER_MODEL_D3D12DDI_SHADER_MODEL_5_1_RELEASE_0011,
                    D3D12DDI_SHADER_MODEL_D3D12DDI_SHADER_MODEL_6_0_RELEASE_0011,
                    D3D12DDI_SHADER_MODEL_D3D12DDI_SHADER_MODEL_6_1_RELEASE_0033,
                    D3D12DDI_SHADER_MODEL_D3D12DDI_SHADER_MODEL_6_2_RELEASE_0042,
                    D3D12DDI_SHADER_MODEL_D3D12DDI_SHADER_MODEL_6_3_RELEASE_0054,
                    D3D12DDI_SHADER_MODEL_D3D12DDI_SHADER_MODEL_6_4_RELEASE_0062,
                    D3D12DDI_SHADER_MODEL_D3D12DDI_SHADER_MODEL_6_5_RELEASE_0071,
                    D3D12DDI_SHADER_MODEL_D3D12DDI_SHADER_MODEL_6_6_RELEASE_0082,
                ];
                let models = if !waves {
                    &MODELS[..1]
                } else if !sm66 {
                    &MODELS[..MODELS.len() - 1]
                } else {
                    &MODELS[..]
                };
                let m = &mut *a.pData.cast::<D3D12DDI_D3D12_SHADER_MODELS_DATA_0011>();
                *m.pNumShaderModelsSupported = models.len() as u32;
                if !m.pShaderModelsSupported.is_null() {
                    core::ptr::copy_nonoverlapping(
                        models.as_ptr(),
                        m.pShaderModelsSupported,
                        models.len(),
                    );
                }
            }
            1002 => {
                // The device reads and writes guest memory coherently with the
                // CPU, so nothing flushes CPU caches around GPU work. An x64
                // process's runtime requires it, as it would of PCIe; ARM64's
                // does not ask. Memory stays non-UMA: the KMD offers a
                // dedicated segment.
                (*a.pData.cast::<D3D12DDI_MEMORY_ARCHITECTURE_CAPS>()).IOCoherent = 1;
            }
            1060 => {
                (*a.pData.cast::<D3D12DDI_TEXTURE_LAYOUT_CAPS_0026>()).DeviceDependentLayoutCount =
                    1;
            }
            1003 => {
                // Row-major copies follow D3D12's pitch and placement rules.
                let c = &mut *a.pData.cast::<D3D12DDI_ROW_MAJOR_LAYOUT_CAPS>();
                c.SubCaps.fill(D3D12DDI_ROW_MAJOR_LAYOUT_SUB_CAPS {
                    MaxElementSize: 16,
                    BaseOffsetAlignment: 512,
                    PitchAlignment: 256,
                    DepthPitchAlignment: 256,
                });
                c.Flags = D3D12DDI_ROW_MAJOR_LAYOUT_FLAGS_D3D12DDI_ROW_MAJOR_LAYOUT_FLAG_FLEXIBLE_DEPTH_PITCH;
            }
            1004 => {
                let s = &mut *a.pData.cast::<D3D12DDI_SHADER_CAPS_0042>();
                s.TypedUAVLoadAdditionalFormats = adapter.additional_loads().into();
                // The runtime validates the SIMD width even for SM 5.1,
                // independently of whether shaders can use wave operations.
                let lanes = if waves {
                    32
                } else {
                    u32::from((adapter.features >> D3D12_LANES_SHIFT) as u8)
                };
                s.WaveLaneCountMin = lanes;
                s.WaveLaneCountMax = lanes;
                s.TotalLaneCount = lanes;
                if !waves {
                    return THUFUR_OK;
                }
                // The UMD lowers wave operations and 64-bit atomics to the
                // device's private instructions and 64-bit integers to pairs
                // of words.
                s.WaveOps = 1;
                s.Int64Ops = 1;
                // Native 16-bit values live in 32-bit lanes, each f16 result
                // rounded to f16 and each i16 one truncated where the UMD
                // lowers DXIL.
                s.Native16BitOps = 1;
                // A typed UAV is bound only through a descriptor table, which
                // the runtime counts as a descriptor heap resource.
                if sm66 && a.DataSize as usize >= size_of::<D3D12DDI_SHADER_CAPS_0084>() {
                    let s = &mut *a.pData.cast::<D3D12DDI_SHADER_CAPS_0084>();
                    s.AtomicInt64OnTypedResource =
                        (adapter.features & D3D12_ATOMIC64_TYPED != 0).into();
                    s.AtomicInt64OnGroupShared = 1;
                    s.AtomicInt64OnDescriptorHeapResource = 1;
                }
            }
            _ => {}
        }
    }
    THUFUR_OK
}

unsafe extern "system" fn extended_features(
    _a: *mut c_void,
    count: *mut u32,
    _features: *mut c_void,
) -> HRESULT {
    // SAFETY: The runtime supplies the count.
    unsafe {
        if !count.is_null() {
            *count = 0
        }
    };
    THUFUR_OK
}

/// DDI 0096's form, which first names the highest feature the runtime knows.
unsafe extern "system" fn extended_features_0096(
    device: *mut c_void,
    _highest: u32,
    count: *mut u32,
    features: *mut c_void,
) -> HRESULT {
    // SAFETY: As for the earlier form.
    unsafe { extended_features(device, count, features) }
}

unsafe extern "system" fn optional_tables(
    _adapter: D3D12DDI_HADAPTER,
    entries: *mut u32,
    _requests: *mut D3D12DDI_TABLE_REQUEST,
) -> HRESULT {
    // SAFETY: The runtime supplies the in/out count.
    unsafe { *entries = 0 };
    THUFUR_OK
}

/// An entry for a feature the caps do not report; the runtime never asks for
/// it, and it would read as success with nothing done.
extern "system" fn absent() -> usize {
    0
}

unsafe extern "system" fn fill_table(
    adapter: D3D12DDI_HADAPTER,
    kind: D3D12DDI_TABLE_TYPE,
    table: *mut c_void,
    bytes: u64,
    version: u32,
    runtime: D3D12DDI_HRTTABLE,
) -> HRESULT {
    if kind as u32 == 1 && version == 0 {
        list::TABLE.store(runtime.handle, core::sync::atomic::Ordering::Relaxed);
    }
    // SAFETY: The runtime owns the table of `bytes` bytes.
    unsafe {
        let slots = table.cast::<unsafe extern "system" fn() -> usize>();
        for at in 0..bytes as usize / size_of::<usize>() {
            slots.add(at).write(absent);
        }
    };
    // SAFETY: The runtime gives each table at the negotiated version's size,
    // and passes the adapter it opened.
    unsafe {
        let vulkan = (*adapter.pDrvPrivate.cast::<Adapter>()).vulkan;
        match kind as u32 {
            0 => {
                fill_device(&mut *table.cast());
                if bytes as usize >= size_of::<D3D12DDI_DEVICE_FUNCS_CORE_0088>() {
                    fill_device_0088(&mut *table.cast());
                }
                if vulkan {
                    fill_device_0102(&mut *table.cast());
                }
            }
            1 => {
                fill_list(&mut *table.cast());
                if bytes as usize >= size_of::<D3D12DDI_COMMAND_LIST_FUNCS_3D_0088>() {
                    (*table.cast::<D3D12DDI_COMMAND_LIST_FUNCS_3D_0088>()).pfnBarrier =
                        Some(list::enhanced_barrier);
                }
                if bytes as usize >= size_of::<D3D12DDI_COMMAND_LIST_FUNCS_3D_0094>() {
                    (*table.cast::<D3D12DDI_COMMAND_LIST_FUNCS_3D_0094>()).pfnBarrier =
                        Some(list::enhanced_barrier_0094);
                }
                if vulkan {
                    let t = &mut *table.cast::<D3D12DDI_COMMAND_LIST_FUNCS_3D_0099>();
                    t.pfnOmSetFrontAndBackStencilRef = Some(list::set_stencil_refs);
                    t.pfnRSSetDepthBias = Some(list::set_depth_bias);
                    t.pfnIASetIndexBufferStripCutValue = Some(list::set_strip_cut);
                }
            }
            2 => fill_queue(&mut *table.cast()),
            // The first entry of the extended feature table.
            8 => *table.cast::<*const ()>() = extended_features as *const (),
            27 => *table.cast::<*const ()>() = extended_features_0096 as *const (),
            _ => {}
        }
    }
    THUFUR_OK
}

/// # Safety
/// The D3D12 runtime owns a writable D3D12DDIARG_OPENADAPTER.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn OpenAdapter12(args: *mut D3D12DDIARG_OPENADAPTER) -> HRESULT {
    // SAFETY: Validated non-null OS-owned outputs use the generated WDK ABI.
    unsafe {
        if args.is_null() || (*args).pAdapterFuncs.is_null() {
            return THUFUR_INVALIDARG;
        }
        let query = (*args)
            .pAdapterCallbacks
            .as_ref()
            .and_then(|callbacks| callbacks.pfnQueryAdapterInfoCb);
        let mut info = match super::adapter_info(query, (*args).hRTAdapter.handle) {
            Ok(info) => info,
            Err(error) => return error,
        };
        if info.device_fences != 1
            || info.fl11_formats != 1
            || !(24..=31).contains(&info.window_bits)
            || !(1..=3).contains(&info.binding_tier)
        {
            return THUFUR_NOTIMPL;
        }
        let sdk = runtime_sdk();
        let casting = sdk >= 614;
        let features = u64::from(info.d3d12_features);
        // Reserved textures need tier 2 samplers. Per-format queries must
        // agree with the device's tiled resources tier.
        if info.binding_tier < 2 {
            for format in &mut info.d3d12_formats {
                *format &= !FORMAT_SPARSE as u8;
            }
        }
        let adapter = Box::new(Adapter {
            runtime: (*args).hRTAdapter.handle,
            window_bits: info.window_bits,
            features,
            binding_tier: if casting {
                info.binding_tier
            } else {
                info.binding_tier.min(2)
            },
            formats: info.d3d12_formats,
            casting,
            vulkan: sdk >= 614 && features & D3D12_VULKAN_COMPAT != 0,
        });
        *(*args).pAdapterFuncs = D3D12DDI_ADAPTERFUNCS {
            pfnCalcPrivateDeviceSize: Some(device::calc_size),
            pfnCreateDevice: Some(device::create),
            pfnCloseAdapter: Some(close_adapter),
            pfnGetSupportedVersions: Some(versions),
            pfnGetCaps: Some(caps),
            pfnGetOptionalDDITables: Some(optional_tables),
            pfnFillDDITable: Some(fill_table),
            pfnDestroyDevice: Some(device::destroy),
        };
        (*args).hAdapter.pDrvPrivate = Box::into_raw(adapter).cast();
    }
    THUFUR_OK
}

fn fill_device(t: &mut D3D12DDI_DEVICE_FUNCS_CORE_0075) {
    t.pfnGetImplicitPhysicalAdapterMask = Some(device::adapter_mask);
    t.pfnQueryNodeMap = Some(device::node_map);
    t.pfnCheckFormatSupport = Some(device::format_support);
    t.pfnCheckMultisampleQualityLevels = Some(device::quality_levels);
    t.pfnCalcPrivateCommandQueueSize = Some(queue::calc_size);
    t.pfnCreateCommandQueue = Some(queue::create);
    t.pfnDestroyCommandQueue = Some(queue::destroy);
    t.pfnCalcPrivateCommandPoolSize = Some(list::pool_size);
    t.pfnCreateCommandPool = Some(list::pool_create);
    t.pfnDestroyCommandPool = Some(list::pool_destroy);
    t.pfnResetCommandPool = Some(list::pool_reset);
    t.pfnCalcPrivateCommandListSize = Some(list::calc_size);
    t.pfnCreateCommandList = Some(list::create);
    t.pfnDestroyCommandList = Some(list::destroy);
    t.pfnCalcPrivateCommandRecorderSize = Some(list::recorder_size);
    t.pfnCreateCommandRecorder = Some(list::recorder_create);
    t.pfnDestroyCommandRecorder = Some(list::recorder_destroy);
    t.pfnCommandRecorderSetCommandPoolAsTarget = Some(list::recorder_target);
    t.pfnCalcPrivateDescriptorHeapSize = Some(descriptors::calc_size);
    t.pfnCreateDescriptorHeap = Some(descriptors::create);
    t.pfnDestroyDescriptorHeap = Some(descriptors::destroy);
    t.pfnGetDescriptorSizeInBytes = Some(descriptors::increment);
    t.pfnGetCPUDescriptorHandleForHeapStart = Some(descriptors::cpu_start);
    t.pfnGetGPUDescriptorHandleForHeapStart = Some(descriptors::gpu_start);
    t.pfnCreateRenderTargetView = Some(descriptors::create_rtv);
    t.pfnCreateDepthStencilView = Some(descriptors::create_dsv);
    t.pfnCreateShaderResourceView = Some(descriptors::create_srv);
    t.pfnCreateConstantBufferView = Some(descriptors::create_cbv);
    t.pfnCreateUnorderedAccessView = Some(descriptors::create_uav);
    t.pfnCreateSampler = Some(descriptors::create_sampler);
    t.pfnCopyDescriptors = Some(descriptors::copy_descriptors);
    t.pfnCopyDescriptorsSimple = Some(descriptors::copy_descriptors_simple);
    t.pfnCalcPrivateHeapAndResourceSizes = Some(resource::calc_sizes);
    t.pfnCreateHeapAndResource = Some(resource::create_0075);
    t.pfnDestroyHeapAndResource = Some(resource::destroy);
    t.pfnMapHeap = Some(resource::map);
    t.pfnUnmapHeap = Some(resource::unmap);
    t.pfnCheckResourceVirtualAddress = Some(resource::virtual_address);
    t.pfnCheckResourceAllocationInfo = Some(resource::allocation_info_0075);
    t.pfnCheckExistingResourceAllocationInfo = Some(resource::existing_allocation_info);
    t.pfnCheckSubresourceInfo = Some(resource::subresource_info);
    t.pfnGetMipPacking = Some(resource::mip_packing);
    t.pfnCheckResourceAllocationHandle = Some(resource::allocation_handle);
    t.pfnMakeResident = Some(resource::make_resident);
    t.pfnEvict = Some(resource::evict);
    t.pfnCalcPrivateBlendStateSize = Some(pipeline::blend_size);
    t.pfnCreateBlendState = Some(pipeline::create_blend);
    t.pfnDestroyBlendState = Some(pipeline::destroy_blend);
    t.pfnCalcPrivateDepthStencilStateSize = Some(pipeline::depth_size);
    t.pfnCreateDepthStencilState = Some(pipeline::create_depth);
    t.pfnDestroyDepthStencilState = Some(pipeline::destroy_depth);
    t.pfnCalcPrivateRasterizerStateSize = Some(pipeline::raster_size);
    t.pfnCreateRasterizerState = Some(pipeline::create_raster);
    t.pfnDestroyRasterizerState = Some(pipeline::destroy_raster);
    t.pfnCalcPrivateElementLayoutSize = Some(pipeline::layout_size);
    t.pfnCreateElementLayout = Some(pipeline::create_layout);
    t.pfnDestroyElementLayout = Some(pipeline::destroy_layout);
    t.pfnCalcPrivateShaderSize = Some(pipeline::shader_size);
    t.pfnCalcPrivateTessellationShaderSize = Some(pipeline::shader_size);
    t.pfnCreateVertexShader = Some(pipeline::create_vertex);
    t.pfnCreatePixelShader = Some(pipeline::create_pixel);
    t.pfnCreateGeometryShader = Some(pipeline::create_geometry);
    t.pfnCalcPrivateGeometryShaderWithStreamOutput = Some(pipeline::stream_shader_size);
    t.pfnCreateGeometryShaderWithStreamOutput = Some(pipeline::create_stream_shader);
    t.pfnCreateHullShader = Some(pipeline::create_hull);
    t.pfnCreateDomainShader = Some(pipeline::create_domain);
    t.pfnCreateComputeShader = Some(pipeline::create_compute);
    t.pfnDestroyShader = Some(pipeline::destroy_shader);
    t.pfnReclaimResources = Some(resource::reclaim);
    t.pfnOpenHeapAndResource = Some(resource::open);
    t.pfnCalcPrivateRootSignatureSize = Some(pipeline::root_size);
    t.pfnCreateRootSignature = Some(pipeline::create_root);
    t.pfnDestroyRootSignature = Some(pipeline::destroy_root);
    t.pfnCalcPrivatePipelineStateSize = Some(pipeline::pipeline_size);
    t.pfnCreatePipelineState = Some(pipeline::create_pipeline);
    t.pfnDestroyPipelineState = Some(pipeline::destroy_pipeline);
    t.pfnCalcPrivateQueryHeapSize = Some(pipeline::query_heap_size);
    t.pfnCreateQueryHeap = Some(pipeline::create_query_heap);
    t.pfnDestroyQueryHeap = Some(pipeline::destroy_query_heap);
    t.pfnCalcPrivateCommandSignatureSize = Some(pipeline::signature_size);
    t.pfnCreateCommandSignature = Some(pipeline::create_signature);
    t.pfnDestroyCommandSignature = Some(pipeline::destroy_signature);
}

/// The entries that read the resource description, which DDI 0088 changed.
fn fill_device_0088(t: &mut D3D12DDI_DEVICE_FUNCS_CORE_0088) {
    t.pfnCreateHeapAndResource = Some(resource::create);
    t.pfnCheckResourceAllocationInfo = Some(resource::allocation_info);
}

/// The entries whose arguments DDI 0095 to 0102 changed.
fn fill_device_0102(t: &mut D3D12DDI_DEVICE_FUNCS_CORE_0102) {
    t.pfnCalcPrivateDepthStencilStateSize = Some(pipeline::depth_size_0095);
    t.pfnCreateDepthStencilState = Some(pipeline::create_depth_0095);
    t.pfnCreateSampler = Some(descriptors::create_sampler_0096);
    t.pfnCalcPrivateRasterizerStateSize = Some(pipeline::raster_size_0102);
    t.pfnCreateRasterizerState = Some(pipeline::create_raster_0102);
    t.pfnCalcPrivatePipelineStateSize = Some(pipeline::pipeline_size_0099);
    t.pfnCreatePipelineState = Some(pipeline::create_pipeline_0099);
    t.pfnCalcPrivateRootSignatureSize = Some(pipeline::root_size_0100);
    t.pfnCreateRootSignature = Some(pipeline::create_root_0100);
}

fn fill_list(t: &mut D3D12DDI_COMMAND_LIST_FUNCS_3D_0074) {
    t.pfnCloseCommandList = Some(list::close);
    t.pfnResetCommandList = Some(list::reset);
    t.pfnDrawInstanced = Some(list::draw_instanced);
    t.pfnDrawIndexedInstanced = Some(list::draw_indexed);
    t.pfnDispatch = Some(list::dispatch);
    t.pfnClearRenderTargetView = Some(list::clear_rtv);
    t.pfnClearDepthStencilView = Some(list::clear_dsv);
    t.pfnResourceBarrier = Some(list::barrier);
    t.pfnIaSetTopology = Some(list::set_topology);
    t.pfnRsSetViewports = Some(list::set_viewports);
    t.pfnRsSetScissorRects = Some(list::set_scissors);
    t.pfnOmSetBlendFactor = Some(list::set_blend_factor);
    t.pfnOmSetStencilRef = Some(list::set_stencil_ref);
    t.pfnSetPipelineState = Some(list::set_pipeline);
    t.pfnSetViewInstanceMask = Some(list::set_view_mask);
    t.pfnSetDescriptorHeaps = Some(list::set_heaps);
    t.pfnSetComputeRootSignature = Some(list::set_compute_root);
    t.pfnSetGraphicsRootSignature = Some(list::set_graphics_root);
    t.pfnSetComputeRootDescriptorTable = Some(list::compute_table);
    t.pfnSetGraphicsRootDescriptorTable = Some(list::graphics_table);
    t.pfnSetComputeRoot32BitConstant = Some(list::compute_constant);
    t.pfnSetGraphicsRoot32BitConstant = Some(list::graphics_constant);
    t.pfnSetComputeRoot32BitConstants = Some(list::compute_constants);
    t.pfnSetGraphicsRoot32BitConstants = Some(list::graphics_constants);
    t.pfnSetComputeRootConstantBufferView = Some(list::compute_descriptor);
    t.pfnSetGraphicsRootConstantBufferView = Some(list::graphics_descriptor);
    t.pfnSetComputeRootShaderResourceView = Some(list::compute_descriptor);
    t.pfnSetGraphicsRootShaderResourceView = Some(list::graphics_descriptor);
    t.pfnSetComputeRootUnorderedAccessView = Some(list::compute_descriptor);
    t.pfnSetGraphicsRootUnorderedAccessView = Some(list::graphics_descriptor);
    t.pfnIASetIndexBuffer = Some(list::set_index_buffer);
    t.pfnIASetVertexBuffers = Some(list::set_vertex_buffers);
    t.pfnOMSetRenderTargets = Some(list::set_targets);
    t.pfnCopyBufferRegion = Some(list::copy_buffer);
    t.pfnAtomicCopyBufferRegion = Some(list::copy_buffer);
    t.pfnCopyTextureRegion = Some(list::copy_texture);
    t.pfnResourceCopy = Some(list::copy_resource);
    t.pfnResourceResolveSubresource = Some(list::resolve);
    t.pfnExecuteBundle = Some(list::execute_bundle);
    t.pfnSetPredication = Some(list::set_predication);
    t.pfnBeginQuery = Some(list::begin_query);
    t.pfnEndQuery = Some(list::end_query);
    t.pfnResolveQueryData = Some(list::resolve_query);
    t.pfnCopyTiles = Some(list::copy_tiles);
    t.pfnSOSetTargets = Some(list::set_stream_targets);
    t.pfnClearRootArguments = Some(list::clear_root_arguments);
    t.pfnSetMarker = Some(list::set_marker);
    t.pfnPresent = Some(list::present);
    t.pfnExecuteIndirect = Some(list::execute_indirect);
    t.pfnWriteBufferImmediate = Some(list::write_immediate);
    t.pfnClearUnorderedAccessViewUint = Some(list::clear_unordered_uint);
    t.pfnClearUnorderedAccessViewFloat = Some(list::clear_unordered_float);
    t.pfnDiscardResource = Some(list::discard);
}

fn fill_queue(t: &mut D3D12DDI_COMMAND_QUEUE_FUNCS_CORE_0001) {
    t.pfnExecuteCommandLists = Some(queue::execute_lists);
    t.pfnUpdateTileMappings = Some(queue::update_tile_mappings);
    t.pfnCopyTileMappings = Some(queue::copy_tile_mappings);
}
