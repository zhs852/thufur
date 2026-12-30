//! DX objects live in a context's tables, so each queue runs what it has not
//! seen before its lists. A space's surfaces, views and samplers are shared by
//! its contexts, so the device's own context runs them once and queues wait.
use super::super::{device as d3d11, execution::Kernel, raw::*};
use crate::protocol::registers::{D3D12_ARRAY_VIEWS, FORMAT_SPARSE, FORMAT_STORAGE};
use core::ptr;
use core::sync::atomic::{AtomicPtr, Ordering};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Mutex;

pub(super) const RTV: usize = 0;
pub(super) const DSV: usize = 1;
pub(super) const LAYOUT: usize = 3;
pub(super) const BLEND: usize = 4;
pub(super) const DEPTH: usize = 5;
pub(super) const RASTER: usize = 6;
pub(super) const STREAM: usize = 8;
pub(super) const QUERY: usize = 9;
pub(super) const UAV: usize = 11;
pub(super) const SHADER: usize = 10;
const KINDS: usize = 12;

const PLACED_BASE: u32 = 0x4000_0000;
const PLACED_PER_DEVICE: u32 = 0x30_0000;

pub(super) struct Entry {
    pub framed: Vec<u32>,
    pub allocations: Vec<u32>,
    /// A destruction runs only where its object's definition, at this
    /// position, had run; a queue that skipped both never knew the object.
    pub since: Option<u64>,
}

struct Cursor {
    queue: usize,
    caught: u64,
}

/// An allocation that is free once each queue named has dropped it from the
/// batches it submitted.
struct Release {
    allocation: u32,
    holders: Vec<usize>,
}

#[derive(Default)]
struct Ids {
    next: u32,
    free: Vec<u32>,
}

impl Ids {
    fn take(&mut self) -> u32 {
        self.free.pop().unwrap_or_else(|| {
            self.next += 1;
            self.next - 1
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct Target {
    pub surface: u32,
    pub words: [u32; 5],
    pub kind: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct Image {
    pub surface: u32,
    pub words: [u32; 9],
}

#[derive(Default)]
pub(super) struct Definitions {
    ids: [Ids; KINDS],
    pub high: [u32; KINDS],
    pub log: BTreeMap<u64, Entry>,
    pub next: u64,
    positions: HashMap<(usize, u32), Vec<u64>>,
    destructions: VecDeque<u64>,
    cursors: Vec<Cursor>,
    /// Allocations of destroyed objects that queues may still hold in
    /// unsubmitted batches.
    releases: Vec<Release>,
    pub space: Vec<u32>,
    pub space_serial: u64,
    surfaces: Ids,
    pub features: u64,
    views: Ids,
    samplers: Ids,
    targets: HashMap<Target, u32>,
    images: HashMap<Image, u32>,
    pub image_views: HashMap<u32, Image>,
    interned_samplers: HashMap<[u32; 11], u32>,
    surface_targets: HashMap<u32, Vec<Target>>,
    surface_images: HashMap<u32, Vec<Image>>,
}

impl Definitions {
    #[allow(non_snake_case)]
    const fn TARGET_OPCODES(kind: usize) -> (u32, u32) {
        match kind {
            RTV => (1187, 1188),
            DSV => (1189, 1190),
            _ => (1245, 1246),
        }
    }

    pub fn object(&mut self, kind: usize) -> u32 {
        let id = self.ids[kind].take();
        self.high[kind] = self.high[kind].max(id + 1);
        id
    }

    pub fn define(
        &mut self,
        kind: usize,
        id: u32,
        opcode: u32,
        words: &[u32],
        allocations: &[u32],
    ) {
        let mut framed = Vec::with_capacity(words.len() + 2);
        framed.extend([opcode, words.len() as u32 * 4]);
        framed.extend_from_slice(words);
        self.log.insert(
            self.next,
            Entry {
                framed,
                allocations: allocations.to_vec(),
                since: None,
            },
        );
        self.positions
            .entry((kind, id))
            .or_default()
            .push(self.next);
        self.next += 1;
    }

    pub fn destroy(&mut self, kind: usize, id: u32, opcode: u32) -> Option<u64> {
        let positions = self.positions.remove(&(kind, id))?;
        for position in &positions {
            self.log.remove(position);
        }
        self.log.insert(
            self.next,
            Entry {
                framed: vec![opcode, 4, id],
                allocations: Vec::new(),
                since: positions.first().copied(),
            },
        );
        self.destructions.push_back(self.next);
        self.next += 1;
        self.ids[kind].free.push(id);
        positions.first().copied()
    }

    /// The allocation of an object defined at `defined`, if no queue ran that
    /// definition. Otherwise each queue that did holds it in a batch, pending
    /// or submitted, and it waits until they have dropped it.
    pub fn release(&mut self, defined: Option<u64>, allocation: u32) -> Option<u32> {
        let holders: Vec<_> = self
            .cursors
            .iter()
            .filter(|c| defined.is_some_and(|at| c.caught > at))
            .map(|c| c.queue)
            .collect();
        if holders.is_empty() {
            return Some(allocation);
        }
        self.releases.push(Release {
            allocation,
            holders,
        });
        None
    }

    /// For a queue that has submitted all it appended: the allocations it must
    /// drop from its batches, since freeing closes their handles, and those no
    /// queue holds once it has.
    pub fn submitted(&mut self, queue: usize) -> (Vec<u32>, Vec<u32>) {
        let (mut dropped, mut free) = (Vec::new(), Vec::new());
        self.releases.retain_mut(|r| {
            if let Some(at) = r.holders.iter().position(|&q| q == queue) {
                r.holders.swap_remove(at);
                dropped.push(r.allocation);
            }
            if r.holders.is_empty() {
                free.push(r.allocation);
            }
            !r.holders.is_empty()
        });
        (dropped, free)
    }

    pub fn drain_releases(&mut self) -> Vec<u32> {
        self.releases.drain(..).map(|r| r.allocation).collect()
    }

    pub fn register(&mut self, queue: usize) {
        self.cursors.push(Cursor { queue, caught: 0 });
    }

    pub fn forget(&mut self, queue: usize) -> Vec<u32> {
        self.cursors.retain(|c| c.queue != queue);
        self.trim();
        self.submitted(queue).1
    }

    pub fn advance(&mut self, queue: usize) {
        let next = self.next;
        if let Some(cursor) = self.cursors.iter_mut().find(|c| c.queue == queue) {
            cursor.caught = next;
        }
        self.trim();
    }

    fn trim(&mut self) {
        let first = self
            .cursors
            .iter()
            .map(|c| c.caught)
            .min()
            .unwrap_or(self.next);
        while self.destructions.front().is_some_and(|&d| d < first) {
            let position = self.destructions.pop_front().unwrap();
            self.log.remove(&position);
        }
    }

    pub fn space(&mut self, opcode: u32, words: &[u32]) {
        self.space.extend([opcode, words.len() as u32 * 4]);
        self.space.extend_from_slice(words);
    }

    pub fn target(&mut self, target: Target, words: &[u32]) -> u32 {
        if let Some(&id) = self.targets.get(&target) {
            return id;
        }
        let kind = target.kind as usize;
        let id = self.object(kind);
        let mut defined = vec![id];
        defined.extend_from_slice(words);
        self.define(kind, id, Self::TARGET_OPCODES(kind).0, &defined, &[]);
        self.targets.insert(target, id);
        self.surface_targets
            .entry(target.surface)
            .or_default()
            .push(target);
        id
    }

    fn view_stride(&self) -> u32 {
        if self.features & D3D12_ARRAY_VIEWS != 0 {
            1
        } else {
            2
        }
    }

    /// A single layer needs a second slot on backends with different
    /// texture types for a plane and an array of one.
    pub fn image(&mut self, image: Image) -> Option<u32> {
        use crate::protocol::dx12::{VIEW_TABLE, view_class};
        if let Some(&index) = self.images.get(&image) {
            return Some(index);
        }
        let stride = self.view_stride();
        if self.views.free.is_empty() && self.views.next >= VIEW_TABLE / stride {
            return None;
        }
        let index = self.views.take() * stride;
        let shapes = match image.words[1] {
            view_class::SINGLE => [Some(view_class::PLANE), Some(view_class::ARRAY)],
            view_class::MULTISAMPLE_SINGLE => [
                Some(view_class::MULTISAMPLE),
                Some(view_class::MULTISAMPLE_ARRAY),
            ],
            shape => [Some(shape), None],
        };
        let mut words = [0; 11];
        words[1] = image.surface;
        words[2..].copy_from_slice(&image.words);
        for (slot, dimension) in (index..index + stride).zip(shapes.into_iter().flatten()) {
            words[0] = slot;
            words[3] = dimension;
            self.space(crate::protocol::registers::D12_VIEW, &words);
        }
        self.images.insert(image, index);
        self.image_views.insert(index, image);
        self.surface_images
            .entry(image.surface)
            .or_default()
            .push(image);
        Some(index)
    }

    pub fn surface_gone(&mut self, surface: u32) {
        for target in self.surface_targets.remove(&surface).unwrap_or_default() {
            if let Some(id) = self.targets.remove(&target) {
                let kind = target.kind as usize;
                self.destroy(kind, id, Self::TARGET_OPCODES(kind).1);
            }
        }
        for image in self.surface_images.remove(&surface).unwrap_or_default() {
            if let Some(index) = self.images.remove(&image) {
                self.image_views.remove(&index);
                self.views.free.push(index / self.view_stride());
            }
        }
    }

    pub fn surface_free(&mut self, surface: u32, first: u32) {
        self.surfaces.free.push(surface - first);
    }

    pub fn surface(&mut self, first: u32) -> Option<u32> {
        let n = self.surfaces.take();
        (n < PLACED_PER_DEVICE).then_some(first + n)
    }

    /// A sampler table index for these words, which never leaves the table.
    pub fn sampler(&mut self, words: [u32; 11]) -> Option<u32> {
        if let Some(&index) = self.interned_samplers.get(&words) {
            return Some(index);
        }
        let index = self.samplers.take();
        if index >= crate::protocol::dx12::SAMPLER_TABLE {
            return None;
        }
        let mut defined = vec![index];
        // Flags, the last word, go only to a device that takes them.
        let flagged = if words[10] == 0 { 10 } else { 11 };
        defined.extend_from_slice(&words[..flagged]);
        self.space(crate::protocol::registers::D12_SAMPLER, &defined);
        self.interned_samplers.insert(words, index);
        Some(index)
    }
}

pub(super) struct Device {
    /// The device's own context, with what the D3D11 helpers read. It owns the
    /// paging queue, and allocations and definitions go through it.
    pub legacy: Legacy,
    pub adapter: HANDLE,
    pub runtime: HANDLE,
    /// The runtime's kernel callbacks, with what D3D12 moves elsewhere filled.
    pub kernel: Box<D3DDDI_DEVICECALLBACKS>,
    pub core: *const D3D12DDI_CORELAYER_DEVICECALLBACKS_0062,
    pub definitions: Mutex<Definitions>,
    pub paging_queue: D3DKMT_HANDLE,
    pub paging_fence: D3DKMT_HANDLE,
    pub first_surface: u32,
    pub window_bits: u32,
    /// Whether DDI 0102 was negotiated: lists then send D12_DYNAMIC.
    pub vulkan: bool,
    pub space_fence: D3DKMT_HANDLE,
    pub tile_fence: D3DKMT_HANDLE,
    pub tile_serial: core::sync::atomic::AtomicU64,
}

/// # Safety
///
/// `device` is a live device the runtime handed over, and outlives the
/// result.
pub(super) unsafe fn device<'a>(device: D3D12DDI_HDEVICE) -> &'a Device {
    // SAFETY: As the caller promises.
    unsafe { &*device.pDrvPrivate.cast::<Device>() }
}

impl Device {
    pub fn services(&self) -> Kernel {
        Kernel {
            adapter: self.adapter,
            runtime: self.runtime,
            callbacks: &raw const *self.kernel,
            context: ptr::null_mut(),
            queue: self.paging_queue,
            paging: self.paging_fence,
        }
    }

    pub fn fail(&self, result: HRESULT) {
        // SAFETY: The runtime supplies the callback table for the device's life.
        unsafe {
            if let Some(set) = (*self.core).pfnSetErrorCb {
                set(
                    D3D10DDI_HRTDEVICE {
                        handle: self.runtime,
                    },
                    result,
                );
            }
        }
    }

    pub fn legacy_handle(&self) -> D3D10DDI_HDEVICE {
        D3D10DDI_HDEVICE {
            pDrvPrivate: (&raw const self.legacy).cast_mut().cast(),
        }
    }

    pub fn publish_space(&self) -> Result<u64, HRESULT> {
        let mut definitions = self.definitions.lock().map_err(|_| THUFUR_FAIL)?;
        if !definitions.space.is_empty() {
            let serial = definitions.space_serial + 1;
            let commands = core::mem::take(&mut definitions.space);
            // SAFETY: The lock gives this thread the device's context.
            unsafe {
                d3d11::execute(self.legacy_handle(), |kernel, execution| {
                    let mut words = &commands[..];
                    while let [opcode, bytes, rest @ ..] = words {
                        let (payload, next) = rest.split_at(*bytes as usize / 4);
                        execution.append(kernel, *opcode, payload, &[])?;
                        words = next;
                    }
                    execution.flush(kernel)?;
                    kernel.signal(self.space_fence, serial)
                })?;
            }
            definitions.space_serial = serial;
        }
        Ok(definitions.space_serial)
    }

    /// Where a page of this process's VA space maps: its segment offset plus
    /// one, or zero.
    pub fn mapped(&self, va: u64) -> Result<u64, HRESULT> {
        use crate::protocol::context::{MAPPED_ID, PLACED_BYTES};
        let mut data = [0u8; PLACED_BYTES];
        data[..4].copy_from_slice(&MAPPED_ID.to_le_bytes());
        data[8..16].copy_from_slice(&va.to_le_bytes());
        self.escape(&mut data)?;
        Ok(u64::from_le_bytes(data[16..].try_into().unwrap()))
    }

    pub fn pipelines_building(&self) -> Result<u64, HRESULT> {
        use crate::protocol::context::{BUILDING_BYTES, BUILDING_ID};
        let mut data = [0u8; BUILDING_BYTES];
        data[..4].copy_from_slice(&BUILDING_ID.to_le_bytes());
        self.escape(&mut data)?;
        Ok(u64::from_le_bytes(data[8..].try_into().unwrap()))
    }

    pub fn tiling(
        &self,
        placement: crate::protocol::dx12::Placement,
    ) -> Result<crate::protocol::dx12::Tiling, HRESULT> {
        let mut query = placement;
        query.tiling = true;
        let word = self.placed_bytes(query)?;
        Ok(crate::protocol::dx12::Tiling::decode(word, placement))
    }

    pub fn placed_bytes(
        &self,
        placement: crate::protocol::dx12::Placement,
    ) -> Result<u64, HRESULT> {
        use crate::protocol::context::{PLACED_BYTES, PLACED_ID};
        // The host sizes what it places: the format's storage, as a surface
        // names it, so a typeless depth format takes its depth planes.
        let mut placement = placement;
        placement.format = crate::protocol::allocation::resource::storage_format(placement.format);
        let mut data = [0u8; PLACED_BYTES];
        data[..4].copy_from_slice(&PLACED_ID.to_le_bytes());
        data[8..16].copy_from_slice(&placement.encode().to_le_bytes());
        // A restore between the query's two register accesses reads zero.
        for _ in 0..2 {
            self.escape(&mut data)?;
            let bytes = u64::from_le_bytes(data[16..].try_into().unwrap());
            if bytes != 0 {
                return Ok(bytes);
            }
        }
        Err(THUFUR_INVALIDARG)
    }

    fn escape(&self, data: &mut [u8]) -> Result<(), HRESULT> {
        // SAFETY: The runtime retains this device and its callback table; the
        // escape's buffer outlives the call.
        unsafe {
            let callback = self.kernel.pfnEscapeCb.ok_or(THUFUR_NOTIMPL)?;
            let mut args: D3DDDICB_ESCAPE = core::mem::zeroed();
            args.hDevice = self.runtime;
            args.pPrivateDriverData = data.as_mut_ptr().cast();
            args.PrivateDriverDataSize = data.len() as u32;
            let result = callback(self.adapter, &args);
            if result < 0 { Err(result) } else { Ok(()) }
        }
    }
}

pub(super) extern "system" fn calc_size(
    _adapter: D3D12DDI_HADAPTER,
    _args: *const D3D12DDIARG_CALCPRIVATEDEVICESIZE,
) -> u64 {
    size_of::<Device>() as u64
}

pub(super) unsafe extern "system" fn create(
    adapter: D3D12DDI_HADAPTER,
    args: *const D3D12DDIARG_CREATEDEVICE_0003,
) -> HRESULT {
    // SAFETY: The runtime supplies its callback tables and private storage of
    // the size reported above.
    unsafe {
        let args = &*args;
        let adapter = &*adapter.pDrvPrivate.cast::<super::Adapter>();
        let storage = args.hDrvDevice.pDrvPrivate.cast::<Device>();
        CORE.store(
            args.__bindgen_anon_1.p12UMCallbacks_0062.cast_mut(),
            Ordering::Relaxed,
        );
        let kernel = Box::new(D3DDDI_DEVICECALLBACKS {
            pfnAllocateCb: Some(allocate),
            pfnDeallocateCb: Some(deallocate),
            pfnDeallocate2Cb: Some(deallocate2),
            ..*args.pKTCallbacks
        });
        let (
            Some(create_queue),
            Some(create_context),
            Some(destroy_context),
            Some(destroy_queue),
            true,
        ) = (
            kernel.pfnCreatePagingQueueCb,
            kernel.pfnCreateContextVirtualCb,
            kernel.pfnDestroyContextCb,
            kernel.pfnDestroyPagingQueueCb,
            !storage.is_null(),
        )
        else {
            return THUFUR_INVALIDARG;
        };
        let mut paging: D3DDDICB_CREATEPAGINGQUEUE = core::mem::zeroed();
        paging.Priority = D3DDDI_PAGINGQUEUE_PRIORITY_D3DDDI_PAGINGQUEUE_PRIORITY_NORMAL;
        let result = create_queue(args.hRTDevice.handle, &mut paging);
        if result < 0 {
            return result;
        }
        let mut context: D3DDDICB_CREATECONTEXTVIRTUAL = core::mem::zeroed();
        context.EngineAffinity = 1;
        let result = create_context(args.hRTDevice.handle, &mut context);
        if result < 0 {
            return result;
        }
        let mut legacy = Legacy::for_d3d12(
            adapter.runtime,
            args.hRTDevice.handle,
            &raw const *kernel,
            no_error,
            destroy_context,
            destroy_queue,
            context.hContext,
            paging.hPagingQueue,
            paging.hSyncObject,
        );
        legacy.formats = adapter.formats;
        let handle = D3D10DDI_HDEVICE {
            pDrvPrivate: (&raw const legacy).cast_mut().cast(),
        };
        let identity = d3d11::execute(handle, |kernel, _| {
            Ok((
                kernel.native_context()?,
                kernel.create_fence()?.0,
                kernel.create_fence()?.0,
            ))
        });
        let (native, space_fence, tile_fence) = match identity {
            Ok(identity) => identity,
            Err(error) => return error,
        };
        storage.write(Device {
            legacy,
            adapter: adapter.runtime,
            runtime: args.hRTDevice.handle,
            kernel,
            core: args.__bindgen_anon_1.p12UMCallbacks_0062,
            definitions: Mutex::new(Definitions {
                features: adapter.features,
                ..Definitions::default()
            }),
            paging_queue: paging.hPagingQueue,
            paging_fence: paging.hSyncObject,
            first_surface: PLACED_BASE + native * PLACED_PER_DEVICE,
            window_bits: adapter.window_bits,
            vulkan: adapter.vulkan,
            space_fence,
            tile_fence,
            tile_serial: core::sync::atomic::AtomicU64::new(0),
        });
    }
    THUFUR_OK
}

pub(super) unsafe extern "system" fn destroy(device: D3D12DDI_HDEVICE) {
    // SAFETY: The runtime destroys every object before its device.
    unsafe {
        let d = device.pDrvPrivate.cast::<Device>();
        let handle = (*d).legacy_handle();
        let _ = d3d11::execute(handle, |kernel, execution| {
            execution.finish(kernel)?;
            kernel.destroy_fence((*d).space_fence)?;
            kernel.destroy_fence((*d).tile_fence)
        });
        let waiting = (*d)
            .definitions
            .lock()
            .map(|mut definitions| definitions.drain_releases())
            .unwrap_or_default();
        for allocation in waiting {
            let _ = (*d).services().free_allocation(allocation, false);
        }
        ptr::drop_in_place(d);
    }
}

extern "system" fn no_error(_core: D3D10DDI_HRTCORELAYER, _result: HRESULT) {}

unsafe extern "system" fn deallocate2(
    device: HANDLE,
    args: *const D3DDDICB_DEALLOCATE2,
) -> HRESULT {
    // SAFETY: The D3D11 helpers pass their handle list.
    unsafe {
        let args = &*args;
        deallocate_list(device, args.hResource, args.NumAllocations, args.HandleList)
    }
}

/// The runtime's allocation callbacks, which D3D12 moves out of the kernel
/// table the D3D11 helpers read, but which stay the same for every device.
static CORE: AtomicPtr<D3D12DDI_CORELAYER_DEVICECALLBACKS_0062> = AtomicPtr::new(ptr::null_mut());

unsafe extern "system" fn allocate(device: HANDLE, args: *mut D3DDDICB_ALLOCATE) -> HRESULT {
    // SAFETY: The D3D11 helpers pass one second-generation description.
    unsafe {
        let args = &mut *args;
        let info = &mut *args.__bindgen_anon_1.pAllocationInfo2;
        let mut one: D3D12DDI_ALLOCATION_INFO_0022 = core::mem::zeroed();
        one.pPrivateDriverData = info.pPrivateDriverData;
        one.PrivateDriverDataSize = info.PrivateDriverDataSize;
        let mut call: D3D12DDICB_ALLOCATE_0022 = core::mem::zeroed();
        call.hResource = args.hResource;
        call.NumAllocations = 1;
        call.pAllocationInfo = &mut one;
        let Some(callback) = (*CORE.load(Ordering::Relaxed)).pfnAllocateCb else {
            return THUFUR_NOTIMPL;
        };
        let result = callback(D3D12DDI_HRTDEVICE { handle: device }, &mut call);
        info.hAllocation = one.hAllocation;
        result
    }
}

unsafe extern "system" fn deallocate(device: HANDLE, args: *const D3DDDICB_DEALLOCATE) -> HRESULT {
    // SAFETY: The D3D11 helpers pass their handle list.
    unsafe {
        let args = &*args;
        deallocate_list(device, args.hResource, args.NumAllocations, args.HandleList)
    }
}

/// # Safety
/// `list` holds `count` handles the runtime allocated for `device`.
unsafe fn deallocate_list(
    device: HANDLE,
    resource: HANDLE,
    count: u32,
    list: *const D3DKMT_HANDLE,
) -> HRESULT {
    let call = D3D12DDICB_DEALLOCATE_0022 {
        hResource: resource,
        NumAllocations: count,
        HandleList: list,
        Flags: 0,
    };
    // SAFETY: The device's creation published the runtime's callbacks.
    unsafe {
        let Some(callback) = (*CORE.load(Ordering::Relaxed)).pfnDeallocateCb else {
            return THUFUR_NOTIMPL;
        };
        callback(D3D12DDI_HRTDEVICE { handle: device }, &call)
    }
}

pub(super) extern "system" fn adapter_mask(_device: D3D12DDI_HDEVICE) -> u32 {
    1
}

pub(super) unsafe extern "system" fn node_map(
    _device: D3D12DDI_HDEVICE,
    count: u32,
    map: *mut u32,
) {
    // SAFETY: The runtime owns `count` entries.
    unsafe { core::slice::from_raw_parts_mut(map, count as usize).fill(0) };
}

pub(super) unsafe extern "system" fn format_support(
    hdevice: D3D12DDI_HDEVICE,
    format: DXGI_FORMAT,
    output: *mut u32,
) {
    // SAFETY: The runtime passes a live device and owns the output.
    unsafe {
        // DDI 0102 requires A4B4G4R4 for sampling, loads and gathers alone.
        if format == DXGI_FORMAT_DXGI_FORMAT_A4B4G4R4_UNORM {
            *output = THUFUR_UMD_FORMAT_GATHER;
            return;
        }
        let d = device(hdevice);
        super::super::format::support(d.legacy_handle(), format, output);
        if typed_load(format) && (d.storage(format) || packed(d, format).is_some()) {
            *output |= THUFUR_UMD_FORMAT_TYPED_LOAD;
        }
        if d.format_features(format) & FORMAT_SPARSE != 0 {
            *output |= THUFUR_UMD_FORMAT_TILED;
        }
    }
}

impl Device {
    fn format_features(&self, format: DXGI_FORMAT) -> u64 {
        super::super::format::native(format)
            .ok()
            .and_then(|native| self.legacy.formats.get(native as usize))
            .map_or(0, |&features| features.into())
    }

    fn storage(&self, format: DXGI_FORMAT) -> bool {
        self.format_features(format) & FORMAT_STORAGE != 0
    }
}

fn typed_load(format: DXGI_FORMAT) -> bool {
    matches!(
        format,
        DXGI_FORMAT_DXGI_FORMAT_R32G32B32A32_FLOAT
            | DXGI_FORMAT_DXGI_FORMAT_R32G32B32A32_UINT
            | DXGI_FORMAT_DXGI_FORMAT_R32G32B32A32_SINT
            | DXGI_FORMAT_DXGI_FORMAT_R16G16B16A16_FLOAT
            | DXGI_FORMAT_DXGI_FORMAT_R16G16B16A16_UNORM
            | DXGI_FORMAT_DXGI_FORMAT_R16G16B16A16_UINT
            | DXGI_FORMAT_DXGI_FORMAT_R16G16B16A16_SNORM
            | DXGI_FORMAT_DXGI_FORMAT_R16G16B16A16_SINT
            | DXGI_FORMAT_DXGI_FORMAT_R32G32_FLOAT
            | DXGI_FORMAT_DXGI_FORMAT_R32G32_UINT
            | DXGI_FORMAT_DXGI_FORMAT_R32G32_SINT
            | DXGI_FORMAT_DXGI_FORMAT_R10G10B10A2_UNORM
            | DXGI_FORMAT_DXGI_FORMAT_R10G10B10A2_UINT
            | DXGI_FORMAT_DXGI_FORMAT_R11G11B10_FLOAT
            | DXGI_FORMAT_DXGI_FORMAT_R8G8B8A8_UNORM
            | DXGI_FORMAT_DXGI_FORMAT_R8G8B8A8_UINT
            | DXGI_FORMAT_DXGI_FORMAT_R8G8B8A8_SNORM
            | DXGI_FORMAT_DXGI_FORMAT_R8G8B8A8_SINT
            | DXGI_FORMAT_DXGI_FORMAT_R16G16_FLOAT
            | DXGI_FORMAT_DXGI_FORMAT_R16G16_UNORM
            | DXGI_FORMAT_DXGI_FORMAT_R16G16_UINT
            | DXGI_FORMAT_DXGI_FORMAT_R16G16_SNORM
            | DXGI_FORMAT_DXGI_FORMAT_R16G16_SINT
            | DXGI_FORMAT_DXGI_FORMAT_R32_FLOAT
            | DXGI_FORMAT_DXGI_FORMAT_R32_UINT
            | DXGI_FORMAT_DXGI_FORMAT_R32_SINT
            | DXGI_FORMAT_DXGI_FORMAT_R8G8_UNORM
            | DXGI_FORMAT_DXGI_FORMAT_R8G8_UINT
            | DXGI_FORMAT_DXGI_FORMAT_R8G8_SNORM
            | DXGI_FORMAT_DXGI_FORMAT_R8G8_SINT
            | DXGI_FORMAT_DXGI_FORMAT_R16_FLOAT
            | DXGI_FORMAT_DXGI_FORMAT_R16_UNORM
            | DXGI_FORMAT_DXGI_FORMAT_R16_UINT
            | DXGI_FORMAT_DXGI_FORMAT_R16_SNORM
            | DXGI_FORMAT_DXGI_FORMAT_R16_SINT
            | DXGI_FORMAT_DXGI_FORMAT_R8_UNORM
            | DXGI_FORMAT_DXGI_FORMAT_R8_UINT
            | DXGI_FORMAT_DXGI_FORMAT_R8_SNORM
            | DXGI_FORMAT_DXGI_FORMAT_R8_SINT
    )
}

/// For a format D3D12 may load from a typed UAV but the host cannot read and
/// write in place, the integer format of its size a UAV reads and writes it
/// through, if the host can.
pub(super) fn packed(d: &Device, format: DXGI_FORMAT) -> Option<DXGI_FORMAT> {
    if !typed_load(format) || d.storage(format) {
        return None;
    }
    let integer = match super::super::format::block_bytes(format)? {
        8 => DXGI_FORMAT_DXGI_FORMAT_R16G16B16A16_UINT,
        4 => DXGI_FORMAT_DXGI_FORMAT_R32_UINT,
        2 => DXGI_FORMAT_DXGI_FORMAT_R16_UINT,
        1 => DXGI_FORMAT_DXGI_FORMAT_R8_UINT,
        _ => return None,
    };
    d.storage(integer).then_some(integer)
}

pub(super) unsafe extern "system" fn quality_levels(
    hdevice: D3D12DDI_HDEVICE,
    format: DXGI_FORMAT,
    samples: u32,
    _flags: D3D12DDI_MULTISAMPLE_QUALITY_LEVEL_FLAGS,
    output: *mut u32,
) {
    // SAFETY: The runtime passes a live device and owns the output.
    unsafe {
        super::super::format::quality(device(hdevice).legacy_handle(), format, samples, output)
    };
}

pub(super) type Legacy = d3d11::Device;
