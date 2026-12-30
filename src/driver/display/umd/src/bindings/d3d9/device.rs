use super::super::{
    device::{self as d3d11, Device as Legacy},
    execution::{Execution, Kernel},
    raw::*,
};
use super::{Adapter, draw, present, query, resource, shader, state};
use core::ptr;

#[derive(Default)]
pub(super) struct Bound {
    pub(super) targets: [Option<*const resource::Resource>; 4],
    pub(super) depth: Option<*const resource::Resource>,
    /// Pixel samplers 0–15, then the four vertex samplers.
    pub(super) textures: [Option<*const resource::Resource>; 20],
    pub(super) streams: [draw::Stream; 16],
    pub(super) index: Option<(draw::IndexSource, u32)>,
    pub(super) declaration: Option<*const draw::Declaration>,
    pub(super) viewport: [u32; 4],
    pub(super) scissor: [u32; 4],
    pub(super) scissor_test: bool,
    pub(super) fog: state::Fog,
}

pub(super) struct Device {
    legacy: Legacy,
    pub(super) runtime: HANDLE,
    /// The runtime passes its callback table on its stack, so the device
    /// keeps a copy; the shared execution points at it.
    pub(super) callbacks: Box<D3DDDI_DEVICECALLBACKS>,
    pub(super) context: u32,
    pub(super) bound: Bound,
    pub(super) shaders: shader::Ids,
    pub(super) ring: Option<draw::Ring>,
    started: core::cell::Cell<bool>,
}

impl Device {
    pub(super) fn handle(&self) -> D3D10DDI_HDEVICE {
        D3D10DDI_HDEVICE {
            pDrvPrivate: (&raw const self.legacy).cast_mut().cast(),
        }
    }

    pub(super) fn wddm_context(&self) -> HANDLE {
        self.legacy.context()
    }

    /// # Safety
    /// The runtime serializes this device's DDIs.
    pub(super) unsafe fn execute<T>(
        &self,
        action: impl FnOnce(Kernel, &mut Execution) -> Result<T, HRESULT>,
    ) -> Result<T, HRESULT> {
        // SAFETY: The legacy device lives in this pinned D3D9 device.
        unsafe { d3d11::execute(self.handle(), action) }
    }

    /// # Safety
    /// The runtime retains every referenced allocation through this DDI.
    pub(super) unsafe fn emit(
        &self,
        packets: &[(u32, &[u32])],
        allocations: &[u32],
    ) -> Result<(), HRESULT> {
        // SAFETY: As for execute; the allocations are the caller's promise.
        unsafe {
            self.execute(|kernel, execution| {
                let mut sorted: Vec<u32> =
                    allocations.iter().copied().filter(|&a| a != 0).collect();
                sorted.sort_unstable();
                sorted.dedup();
                // A new traditional context takes D3D9's clockwise front faces
                // before its first command; CreateDevice itself submits nothing.
                if !self.started.replace(true) {
                    execution.append(kernel, 1049, &[self.context, 43, 1], &[])?;
                }
                execution.append_many(kernel, packets, &sorted)
            })
        }
    }

    /// # Safety
    /// The runtime passes the handle CreateDevice returned, until DestroyDevice.
    pub(super) unsafe fn of<'a>(device: HANDLE) -> Result<&'a mut Self, HRESULT> {
        // SAFETY: The handle is this module's boxed device.
        unsafe { device.cast::<Self>().as_mut().ok_or(THUFUR_INVALIDARG) }
    }
}

extern "system" fn no_error(_core: D3D10DDI_HRTCORELAYER, _result: HRESULT) {}

const TRADITIONAL: u32 = crate::protocol::context::TRADITIONAL_ID;

pub(super) unsafe extern "system" fn create(
    adapter: HANDLE,
    args: *mut D3DDDIARG_CREATEDEVICE,
) -> HRESULT {
    // SAFETY: The runtime supplies its callbacks and function table storage.
    // Nothing is published until every kernel object exists.
    unsafe {
        let (Some(adapter), Some(args)) = (adapter.cast::<Adapter>().as_ref(), args.as_mut())
        else {
            return THUFUR_INVALIDARG;
        };
        let Some(callbacks) = args.pCallbacks.as_ref() else {
            return THUFUR_INVALIDARG;
        };
        if args.pDeviceFuncs.is_null() {
            return THUFUR_INVALIDARG;
        }
        let (Some(create_queue), Some(create_context), Some(destroy_context), Some(destroy_queue)) = (
            callbacks.pfnCreatePagingQueueCb,
            callbacks.pfnCreateContextVirtualCb,
            callbacks.pfnDestroyContextCb,
            callbacks.pfnDestroyPagingQueueCb,
        ) else {
            return THUFUR_NOTIMPL;
        };
        let runtime = args.hDevice;
        let mut paging: D3DDDICB_CREATEPAGINGQUEUE = core::mem::zeroed();
        paging.Priority = D3DDDI_PAGINGQUEUE_PRIORITY_D3DDDI_PAGINGQUEUE_PRIORITY_NORMAL;
        let result = create_queue(runtime, &mut paging);
        if result < 0 {
            return result;
        }
        let mut private = TRADITIONAL;
        let mut context: D3DDDICB_CREATECONTEXTVIRTUAL = core::mem::zeroed();
        context.EngineAffinity = 1;
        context.pPrivateDriverData = (&raw mut private).cast();
        context.PrivateDriverDataSize = size_of::<u32>() as u32;
        let result = create_context(runtime, &mut context);
        if result < 0 {
            destroy_queue(
                runtime,
                &D3DDDI_DESTROYPAGINGQUEUE {
                    hPagingQueue: paging.hPagingQueue,
                },
            );
            return result;
        }
        let callbacks = Box::new(*callbacks);
        let device = Box::new(Device {
            legacy: Legacy::for_d3d12(
                adapter.runtime,
                runtime,
                &raw const *callbacks,
                no_error,
                destroy_context,
                destroy_queue,
                context.hContext,
                paging.hPagingQueue,
                paging.hSyncObject,
            ),
            runtime,
            callbacks,
            context: 0,
            bound: Bound::default(),
            shaders: shader::Ids::default(),
            ring: None,
            started: core::cell::Cell::new(false),
        });
        let device = Box::into_raw(device);
        let native = (*device).execute(|kernel, _| kernel.native_context());
        match native {
            Ok(id) => (*device).context = id,
            Err(error) => {
                drop(Box::from_raw(device));
                return error;
            }
        }
        let functions = table();
        // WDDM 2.1's table ends with the resource token entries.
        args.pDeviceFuncs.write_unaligned(functions);
        args.hDevice = device.cast();
        args.pAllocationList = ptr::null_mut();
        args.pPatchLocationList = ptr::null_mut();
        args.CommandBuffer = 0;
    }
    THUFUR_OK
}

unsafe extern "system" fn destroy(device: HANDLE) -> HRESULT {
    // SAFETY: The runtime destroys every object before its device.
    unsafe {
        if device.is_null() {
            return THUFUR_INVALIDARG;
        }
        let device = Box::from_raw(device.cast::<Device>());
        if let Some(ring) = device.ring.as_ref() {
            ring.release(&device);
        }
        drop(device);
    }
    THUFUR_OK
}

unsafe extern "system" fn flush(device: HANDLE) -> HRESULT {
    // SAFETY: The runtime retains the device through this DDI.
    unsafe {
        match Device::of(device)
            .and_then(|d| d.execute(|kernel, execution| execution.flush(kernel)))
        {
            Ok(()) => THUFUR_OK,
            Err(error) => error,
        }
    }
}

unsafe extern "system" fn flush1(device: HANDLE, _flags: UINT) -> HRESULT {
    // SAFETY: As for Flush.
    unsafe { flush(device) }
}

unsafe extern "system" fn validate(
    _device: HANDLE,
    args: *mut D3DDDIARG_VALIDATETEXTURESTAGESTATE,
) -> HRESULT {
    // SAFETY: The runtime owns the output.
    unsafe {
        if let Some(args) = args.as_mut() {
            args.NumPasses = 1;
        }
    }
    THUFUR_OK
}

extern "system" fn info(
    _device: HANDLE,
    _id: UINT,
    _data: *mut core::ffi::c_void,
    _size: UINT,
) -> HRESULT {
    THUFUR_NOTIMPL
}

extern "system" fn residency(
    _device: HANDLE,
    _args: *const D3DDDIARG_QUERYRESOURCERESIDENCY,
) -> HRESULT {
    THUFUR_OK
}

fn table() -> D3DDDI_DEVICEFUNCS {
    // SAFETY: Zero is null for every entry; each is filled below.
    let mut f: D3DDDI_DEVICEFUNCS = unsafe { core::mem::zeroed() };
    f.pfnSetRenderState = Some(state::render_state);
    f.pfnValidateDevice = Some(validate);
    f.pfnSetTextureStageState = Some(state::texture_stage_state);
    f.pfnSetTexture = Some(state::texture);
    f.pfnSetPixelShader = Some(shader::set_pixel);
    f.pfnSetPixelShaderConst = Some(shader::pixel_constants);
    f.pfnSetStreamSourceUm = Some(draw::stream_user);
    f.pfnSetIndices = Some(draw::indices);
    f.pfnSetIndicesUm = Some(draw::indices_user);
    f.pfnDrawPrimitive = Some(draw::draw);
    f.pfnDrawIndexedPrimitive = Some(draw::draw_indexed);
    f.pfnDrawPrimitive2 = Some(draw::draw2);
    f.pfnDrawIndexedPrimitive2 = Some(draw::draw_indexed2);
    f.pfnTexBlt = Some(resource::texture_blt);
    f.pfnClear = Some(present::clear);
    f.pfnSetVertexShaderConst = Some(shader::vertex_constants);
    f.pfnSetTransform = Some(state::transform);
    f.pfnSetViewport = Some(state::viewport);
    f.pfnSetZRange = Some(state::depth_range);
    f.pfnSetMaterial = Some(state::material);
    f.pfnSetLight = Some(state::light);
    f.pfnCreateLight = Some(state::create_light);
    f.pfnDestroyLight = Some(state::destroy_light);
    f.pfnSetClipPlane = Some(state::clip_plane);
    f.pfnGetInfo = Some(info);
    f.pfnLock = Some(resource::lock);
    f.pfnUnlock = Some(resource::unlock);
    f.pfnCreateResource = Some(resource::create);
    f.pfnDestroyResource = Some(resource::destroy);
    f.pfnSetDisplayMode = Some(present::display_mode);
    f.pfnPresent = Some(present::present);
    f.pfnFlush = Some(flush);
    f.pfnCreateVertexShaderFunc = Some(shader::create_vertex);
    f.pfnDeleteVertexShaderFunc = Some(shader::delete_vertex);
    f.pfnSetVertexShaderFunc = Some(shader::set_vertex);
    f.pfnCreateVertexShaderDecl = Some(draw::create_declaration);
    f.pfnDeleteVertexShaderDecl = Some(draw::delete_declaration);
    f.pfnSetVertexShaderDecl = Some(draw::set_declaration);
    f.pfnSetVertexShaderConstI = Some(shader::vertex_integers);
    f.pfnSetVertexShaderConstB = Some(shader::vertex_booleans);
    f.pfnSetScissorRect = Some(state::scissor);
    f.pfnSetStreamSource = Some(draw::stream);
    f.pfnSetStreamSourceFreq = Some(draw::frequency);
    f.pfnBlt = Some(present::blt);
    f.pfnColorFill = Some(present::color_fill);
    f.pfnDepthFill = Some(present::depth_fill);
    f.pfnCreateQuery = Some(query::create);
    f.pfnDestroyQuery = Some(query::destroy);
    f.pfnIssueQuery = Some(query::issue);
    f.pfnGetQueryData = Some(query::data);
    f.pfnSetRenderTarget = Some(state::render_target);
    f.pfnSetDepthStencil = Some(state::depth_stencil);
    f.pfnGenerateMipSubLevels = Some(resource::generate_mips);
    f.pfnSetPixelShaderConstI = Some(shader::pixel_integers);
    f.pfnSetPixelShaderConstB = Some(shader::pixel_booleans);
    f.pfnCreatePixelShader = Some(shader::create_pixel);
    f.pfnDeletePixelShader = Some(shader::delete_pixel);
    f.pfnDestroyDevice = Some(destroy);
    f.pfnQueryResourceResidency = Some(residency);
    f.pfnCreateResource2 = Some(resource::create2);
    f.pfnOpenResource = Some(resource::open);
    f.pfnFlush1 = Some(flush1);
    f.pfnTexBlt1 = Some(resource::texture_blt1);
    f.pfnBufBlt1 = Some(resource::buffer_blt1);
    f.pfnPresent1 = Some(present::present1);
    f.pfnAcquireResource = Some(present::acquire);
    f.pfnReleaseResource = Some(present::release);
    super::unsupported::fill(&mut f);
    // From the Windows 8 interface on, the runtime requires the original
    // blits, CreateResource, Present and Flush to be null beside their
    // successors. A null TrimResidencySet leaves residency to the execution.
    f.pfnVolBlt = None;
    f.pfnBufBlt = None;
    f.pfnTexBlt = None;
    f.pfnCreateResource = None;
    f.pfnPresent = None;
    f.pfnFlush = None;
    f.pfnTrimResidencySet = None;
    f
}
