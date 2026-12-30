use super::{
    caps, compute, device, draw, dxgi, execution, format, hazard, query, raw::*, resource, sampler,
    shader, stage, state, stream, vertex, view,
};

macro_rules! reject {
    ($name:ident $(, $arg:ident)*) => {
        unsafe extern "system" fn $name<$($arg,)*>(device: D3D10DDI_HDEVICE, $(_: $arg,)*) {
            // SAFETY: The runtime retains the initialized device for the DDI.
            unsafe { device::error(device, THUFUR_NOTIMPL) };
        }
    };
}
reject!(void0);
reject!(void1, A);
reject!(void2, A, B);
reject!(void3, A, B, C);
reject!(void9, A, B, C, D, E, F, G, H, I);

unsafe extern "system" fn size1<A>(device: D3D10DDI_HDEVICE, _: A) -> SIZE_T {
    // SAFETY: The runtime retains the initialized device for the DDI.
    unsafe { device::error(device, THUFUR_NOTIMPL) };
    0
}
unsafe extern "system" fn size2<A, B>(device: D3D10DDI_HDEVICE, _: A, _: B) -> SIZE_T {
    // SAFETY: The runtime retains the initialized device for the DDI.
    unsafe { device::error(device, THUFUR_NOTIMPL) };
    0
}
unsafe extern "system" fn hr1<A>(device: D3D10DDI_HDEVICE, _: A) -> HRESULT {
    // SAFETY: The runtime retains the initialized device for the DDI.
    unsafe { device::error(device, THUFUR_NOTIMPL) };
    THUFUR_NOTIMPL
}
unsafe extern "system" fn hr3<A, B, C>(device: D3D10DDI_HDEVICE, _: A, _: B, _: C) -> HRESULT {
    // SAFETY: The runtime retains the initialized device for the DDI.
    unsafe { device::error(device, THUFUR_NOTIMPL) };
    THUFUR_NOTIMPL
}
extern "system" fn dxgi_reject<A>(_: A) -> HRESULT {
    THUFUR_NOTIMPL
}

pub(super) fn device() -> D3D11_1DDI_DEVICEFUNCS {
    D3D11_1DDI_DEVICEFUNCS {
        pfnDefaultConstantBufferUpdateSubresourceUP: Some(resource::update),
        pfnVsSetConstantBuffers: Some(stage::constants::<1>),
        pfnPsSetShaderResources: Some(stage::resources::<2>),
        pfnPsSetShader: Some(shader::set::<2>),
        pfnPsSetSamplers: Some(sampler::set::<2>),
        pfnVsSetShader: Some(shader::set::<1>),
        pfnDrawIndexed: Some(draw::indexed),
        pfnDraw: Some(draw::draw),
        pfnDynamicIABufferMapNoOverwrite: Some(resource::map),
        pfnDynamicIABufferUnmap: Some(resource::unmap),
        pfnDynamicConstantBufferMapDiscard: Some(resource::map),
        pfnDynamicIABufferMapDiscard: Some(resource::map),
        pfnDynamicConstantBufferUnmap: Some(resource::unmap),
        pfnPsSetConstantBuffers: Some(stage::constants::<2>),
        pfnIaSetInputLayout: Some(vertex::set_layout),
        pfnIaSetVertexBuffers: Some(vertex::buffers),
        pfnIaSetIndexBuffer: Some(vertex::index),
        pfnDrawIndexedInstanced: Some(draw::indexed_instanced),
        pfnDrawInstanced: Some(draw::instanced),
        pfnDynamicResourceMapDiscard: Some(resource::map),
        pfnDynamicResourceUnmap: Some(resource::unmap),
        pfnGsSetConstantBuffers: Some(stage::constants::<3>),
        pfnGsSetShader: Some(shader::set::<3>),
        pfnIaSetTopology: Some(draw::topology),
        pfnStagingResourceMap: Some(resource::map),
        pfnStagingResourceUnmap: Some(resource::unmap),
        pfnVsSetShaderResources: Some(stage::resources::<1>),
        pfnVsSetSamplers: Some(sampler::set::<1>),
        pfnGsSetShaderResources: Some(stage::resources::<3>),
        pfnGsSetSamplers: Some(sampler::set::<3>),
        pfnSetRenderTargets: Some(draw::targets),
        pfnShaderResourceViewReadAfterWriteHazard: Some(hazard::shader_view),
        pfnResourceReadAfterWriteHazard: Some(hazard::resource),
        pfnSetBlendState: Some(state::set_blend),
        pfnSetDepthStencilState: Some(state::set_depth),
        pfnSetRasterizerState: Some(state::set_raster),
        pfnQueryEnd: Some(query::end),
        pfnQueryBegin: Some(query::begin),
        pfnResourceCopyRegion: Some(resource::copy_region),
        pfnResourceUpdateSubresourceUP: Some(resource::update),
        pfnSoSetTargets: Some(stream::targets),
        pfnDrawAuto: Some(draw::automatic),
        pfnSetViewports: Some(draw::viewports),
        pfnSetScissorRects: Some(state::scissors),
        pfnClearRenderTargetView: Some(view::clear_render),
        pfnClearDepthStencilView: Some(view::clear_depth),
        pfnSetPredication: Some(query::predicate),
        pfnQueryGetData: Some(query::data),
        pfnFlush: Some(execution::flush),
        pfnGenMips: Some(view::generate_mips),
        pfnResourceCopy: Some(resource::copy),
        pfnResourceResolveSubresource: Some(resource::resolve),
        pfnResourceMap: Some(resource::map),
        pfnResourceUnmap: Some(resource::unmap),
        pfnResourceIsStagingBusy: Some(resource::busy),
        pfnRelocateDeviceFuncs: Some(device::relocate),
        pfnCalcPrivateResourceSize: Some(resource::private_size),
        pfnCalcPrivateOpenedResourceSize: Some(resource::opened_size),
        pfnCreateResource: Some(resource::create),
        pfnOpenResource: Some(resource::open),
        pfnDestroyResource: Some(resource::destroy),
        pfnCalcPrivateShaderResourceViewSize: Some(view::shader_size),
        pfnCreateShaderResourceView: Some(view::create_shader),
        pfnDestroyShaderResourceView: Some(view::destroy_shader),
        pfnCalcPrivateRenderTargetViewSize: Some(view::render_size),
        pfnCreateRenderTargetView: Some(view::create_render),
        pfnDestroyRenderTargetView: Some(view::destroy_render),
        pfnCalcPrivateDepthStencilViewSize: Some(view::depth_size),
        pfnCreateDepthStencilView: Some(view::create_depth),
        pfnDestroyDepthStencilView: Some(view::destroy_depth),
        pfnCalcPrivateElementLayoutSize: Some(vertex::private_size),
        pfnCreateElementLayout: Some(vertex::create),
        pfnDestroyElementLayout: Some(vertex::destroy),
        pfnCalcPrivateBlendStateSize: Some(state::private_size),
        pfnCreateBlendState: Some(state::create_blend),
        pfnDestroyBlendState: Some(state::destroy_blend),
        pfnCalcPrivateDepthStencilStateSize: Some(state::private_size),
        pfnCreateDepthStencilState: Some(state::create_depth),
        pfnDestroyDepthStencilState: Some(state::destroy_depth),
        pfnCalcPrivateRasterizerStateSize: Some(state::private_size),
        pfnCreateRasterizerState: Some(state::create_raster),
        pfnDestroyRasterizerState: Some(state::destroy_raster),
        pfnCalcPrivateShaderSize: Some(shader::private_size),
        pfnCreateVertexShader: Some(shader::create::<1>),
        pfnCreateGeometryShader: Some(shader::create::<3>),
        pfnCreatePixelShader: Some(shader::create::<2>),
        pfnCalcPrivateGeometryShaderWithStreamOutput: Some(stream::private_size),
        pfnCreateGeometryShaderWithStreamOutput: Some(stream::create),
        pfnDestroyShader: Some(shader::destroy),
        pfnCalcPrivateSamplerSize: Some(sampler::private_size),
        pfnCreateSampler: Some(sampler::create),
        pfnDestroySampler: Some(sampler::destroy),
        pfnCalcPrivateQuerySize: Some(query::private_size),
        pfnCreateQuery: Some(query::create),
        pfnDestroyQuery: Some(query::destroy),
        pfnCheckFormatSupport: Some(format::support),
        pfnCheckMultisampleQualityLevels: Some(format::quality),
        pfnCheckCounterInfo: Some(caps::counter_info),
        pfnCheckCounter: Some(void9),
        pfnDestroyDevice: Some(device::destroy),
        pfnSetTextFilterSize: Some(void2),
        pfnResourceConvert: Some(resource::copy),
        pfnResourceConvertRegion: Some(resource::copy_region),
        pfnDrawIndexedInstancedIndirect: Some(draw::indirect::<true>),
        pfnDrawInstancedIndirect: Some(draw::indirect::<false>),
        pfnCommandListExecute: Some(void1),
        pfnHsSetShaderResources: Some(stage::resources::<4>),
        pfnHsSetShader: Some(shader::set::<4>),
        pfnHsSetSamplers: Some(sampler::set::<4>),
        pfnHsSetConstantBuffers: Some(stage::constants::<4>),
        pfnDsSetShaderResources: Some(stage::resources::<5>),
        pfnDsSetShader: Some(shader::set::<5>),
        pfnDsSetSamplers: Some(sampler::set::<5>),
        pfnDsSetConstantBuffers: Some(stage::constants::<5>),
        pfnCreateHullShader: Some(shader::create_tessellation::<4>),
        pfnCreateDomainShader: Some(shader::create_tessellation::<5>),
        pfnCheckDeferredContextHandleSizes: Some(void2),
        pfnCalcDeferredContextHandleSize: Some(size2),
        pfnCalcPrivateDeferredContextSize: Some(size1),
        pfnCreateDeferredContext: Some(void1),
        pfnAbandonCommandList: Some(void0),
        pfnCalcPrivateCommandListSize: Some(size1),
        pfnCreateCommandList: Some(void3),
        pfnDestroyCommandList: Some(void1),
        pfnCalcPrivateTessellationShaderSize: Some(shader::tessellation_size),
        pfnPsSetShaderWithIfaces: Some(shader::set_interfaces::<2>),
        pfnVsSetShaderWithIfaces: Some(shader::set_interfaces::<1>),
        pfnGsSetShaderWithIfaces: Some(shader::set_interfaces::<3>),
        pfnHsSetShaderWithIfaces: Some(shader::set_interfaces::<4>),
        pfnDsSetShaderWithIfaces: Some(shader::set_interfaces::<5>),
        pfnCsSetShaderWithIfaces: Some(shader::set_interfaces::<6>),
        pfnCreateComputeShader: Some(shader::create_compute),
        pfnCsSetShader: Some(shader::set::<6>),
        pfnCsSetShaderResources: Some(stage::resources::<6>),
        pfnCsSetSamplers: Some(sampler::set::<6>),
        pfnCsSetConstantBuffers: Some(stage::constants::<6>),
        pfnCalcPrivateUnorderedAccessViewSize: Some(view::unordered_size),
        pfnCreateUnorderedAccessView: Some(view::create_unordered),
        pfnDestroyUnorderedAccessView: Some(view::destroy_unordered),
        pfnClearUnorderedAccessViewUint: Some(view::clear_unordered_uint),
        pfnClearUnorderedAccessViewFloat: Some(view::clear_unordered_float),
        pfnCsSetUnorderedAccessViews: Some(view::set_compute_unordered),
        pfnDispatch: Some(compute::dispatch),
        pfnDispatchIndirect: Some(compute::indirect),
        pfnSetResourceMinLOD: Some(void2),
        pfnCopyStructureCount: Some(view::copy_structure_count),
        pfnRecycleCommandList: Some(void1),
        pfnRecycleCreateCommandList: Some(hr3),
        pfnRecycleCreateDeferredContext: Some(hr1),
        pfnRecycleDestroyCommandList: Some(void1),
        pfnDiscard: Some(view::discard),
        pfnAssignDebugBinary: Some(void3),
        pfnDynamicConstantBufferMapNoOverwrite: Some(resource::map),
        pfnCheckDirectFlipSupport: Some(caps::direct_flip),
        pfnClearView: Some(view::clear_view),
    }
}

pub(super) fn dxgi() -> DXGI1_2_DDI_BASE_FUNCTIONS {
    DXGI1_2_DDI_BASE_FUNCTIONS {
        pfnPresent: Some(dxgi::present),
        pfnGetGammaCaps: Some(dxgi_reject),
        pfnSetDisplayMode: Some(dxgi::display_mode),
        pfnSetResourcePriority: Some(dxgi::priority),
        pfnQueryResourceResidency: Some(dxgi::residency),
        pfnRotateResourceIdentities: Some(dxgi::rotate),
        pfnBlt: Some(dxgi::blt),
        pfnResolveSharedResource: Some(dxgi::resolve_shared),
        pfnBlt1: Some(dxgi::blt1),
        pfnOfferResources: Some(dxgi::offer),
        pfnReclaimResources: Some(dxgi::reclaim),
        pfnGetMultiplaneOverlayCaps: Some(dxgi_reject),
        pfnGetMultiplaneOverlayFilterRange: Some(dxgi_reject),
        pfnCheckMultiplaneOverlaySupport: Some(dxgi_reject),
        pfnPresentMultiplaneOverlay: Some(dxgi_reject),
    }
}
