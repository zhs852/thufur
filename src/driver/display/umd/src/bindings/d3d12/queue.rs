use super::super::{
    device::{self as d3d11, execute},
    raw::*,
};
use super::device::{Device, device};
use super::list::List;
use super::preparation::Preparation;
use super::resource::{Heap, Resource};
use crate::protocol::{dx12::Tile, registers as ext};

pub(super) struct Queue {
    pub legacy: d3d11::Device,
    cursor: u64,
    space: u64,
    owner: *const Device,
    runtime: D3D12DDI_HRTCOMMANDQUEUE,
    preparation: Preparation,
}

impl Queue {
    pub fn handle(&mut self) -> D3D10DDI_HDEVICE {
        D3D10DDI_HDEVICE {
            pDrvPrivate: (&raw mut self.legacy).cast(),
        }
    }

    fn catch_up(&mut self) -> Result<(), HRESULT> {
        // SAFETY: The runtime retains the device through its queues.
        let owner = unsafe { &*self.owner };
        let serial = owner.publish_space()?;
        let mut definitions = owner.definitions.lock().map_err(|_| THUFUR_FAIL)?;
        // Each catch-up's batch went out before the next one began.
        let (dropped, free) = definitions.submitted(self as *const Self as usize);
        let handle = self.handle();
        let (cursor, seen) = (self.cursor, self.space);
        // SAFETY: This queue has one thread at a time, as D3D12 requires.
        unsafe {
            execute(handle, |kernel, execution| {
                // Retiring a batch must not evict a handle freeing closes.
                for &allocation in &dropped {
                    execution.forget_allocation(allocation);
                }
                for &allocation in &free {
                    // SAFETY: No queue's batches name the destroyed object's
                    // allocation any more.
                    let _ = owner.services().free_allocation(allocation, false);
                }
                if serial > seen {
                    kernel.wait_gpu(owner.space_fence, serial)?;
                }
                for (kind, &count) in definitions.high.iter().enumerate() {
                    if count != 0 {
                        execution.object_reserve(handle, kernel, kind, count)?;
                    }
                }
                let context = execution.context_id();
                for (_, entry) in definitions.log.range(cursor..) {
                    if entry.since.is_some_and(|since| since >= cursor) {
                        continue;
                    }
                    let mut words = entry.framed[2..].to_vec();
                    // A shader binds in the context that runs it.
                    if entry.framed[0] == 1203 {
                        words[0] = context;
                    }
                    execution.append(kernel, entry.framed[0], &words, &entry.allocations)?;
                }
                Ok(())
            })?;
        }
        self.space = serial;
        self.cursor = definitions.next;
        definitions.advance(self as *const Self as usize);
        Ok(())
    }
}

pub(super) fn context_of(queue: D3D12DDI_HCOMMANDQUEUE) -> HANDLE {
    // SAFETY: The runtime retains the queue it names.
    unsafe { (*queue.pDrvPrivate.cast::<Queue>()).legacy.context() }
}

pub(super) extern "system" fn calc_size(
    _device: D3D12DDI_HDEVICE,
    _args: *const D3D12DDIARG_CREATECOMMANDQUEUE_0050,
) -> u64 {
    size_of::<Queue>() as u64
}

extern "system" fn no_error(_core: D3D10DDI_HRTCORELAYER, _result: HRESULT) {}

/// A queue's context goes back through the core layer as the queue dies.
extern "system" fn keep_context(_device: HANDLE, _args: *const D3DDDICB_DESTROYCONTEXT) -> HRESULT {
    THUFUR_OK
}

/// A queue shares its device's paging queue, which the device destroys.
extern "system" fn keep_paging_queue(
    _device: HANDLE,
    _args: *const D3DDDI_DESTROYPAGINGQUEUE,
) -> HRESULT {
    THUFUR_OK
}

pub(super) unsafe extern "system" fn create(
    hdevice: D3D12DDI_HDEVICE,
    _args: *const D3D12DDIARG_CREATECOMMANDQUEUE_0050,
    queue: D3D12DDI_HCOMMANDQUEUE,
    runtime: D3D12DDI_HRTCOMMANDQUEUE,
) -> HRESULT {
    // SAFETY: The runtime passes a live device.
    let d = unsafe { device(hdevice) };
    // SAFETY: The runtime owns the private storage and its callback tables.
    unsafe {
        // Through the core layer, so the runtime signals and waits on this
        // queue's context itself.
        let Some(create_context) = (*d.core).pfnCreateContextVirtualCb else {
            return THUFUR_NOTIMPL;
        };
        let mut context: D3DDDICB_CREATECONTEXTVIRTUAL = core::mem::zeroed();
        context.EngineAffinity = 1;
        let result = create_context(runtime, &mut context);
        if result < 0 {
            return result;
        }
        let storage = queue.pDrvPrivate.cast::<Queue>();
        storage.write(Queue {
            legacy: d3d11::Device::for_d3d12(
                d.adapter,
                d.runtime,
                &raw const *d.kernel,
                no_error,
                keep_context,
                keep_paging_queue,
                context.hContext,
                d.paging_queue,
                d.paging_fence,
            ),
            cursor: 0,
            space: 0,
            owner: d,
            runtime,
            preparation: Preparation::default(),
        });
        if let Ok(mut definitions) = d.definitions.lock() {
            definitions.register(storage as usize);
        }
    }
    THUFUR_OK
}

pub(super) unsafe extern "system" fn destroy(
    hdevice: D3D12DDI_HDEVICE,
    queue: D3D12DDI_HCOMMANDQUEUE,
) {
    // SAFETY: The runtime passes a live device.
    let d = unsafe { device(hdevice) };
    // SAFETY: The runtime destroys each queue once, after its work.
    unsafe {
        let queue = queue.pDrvPrivate.cast::<Queue>();
        let handle = (*queue).handle();
        let _ = execute(handle, |kernel, execution| execution.finish(kernel));
        if let Ok(mut definitions) = d.definitions.lock() {
            for allocation in definitions.forget(queue as usize) {
                let _ = d.services().free_allocation(allocation, false);
            }
        }
        let (runtime, context) = ((*queue).runtime, (*queue).legacy.context());
        core::ptr::drop_in_place(queue);
        if let Some(destroy) = (*d.core).pfnDestroyContextCb {
            let _ = destroy(runtime, &D3DDDICB_DESTROYCONTEXT { hContext: context });
        }
    }
}

pub(super) unsafe extern "system" fn execute_lists(
    queue: D3D12DDI_HCOMMANDQUEUE,
    count: u32,
    lists: *const D3D12DDI_HCOMMANDLIST,
) {
    // SAFETY: The runtime retains the queue and lists through the call.
    unsafe {
        let queue = &mut *queue.pDrvPrivate.cast::<Queue>();
        let result = queue.catch_up().and_then(|()| {
            let handle = queue.handle();
            let owner = &*queue.owner;
            let preparation = &mut queue.preparation;
            let commands = (0..count as usize).flat_map(|at| {
                let list = &*(*lists.add(at)).pDrvPrivate.cast::<List>();
                let mut words = &list.commands[..];
                core::iter::from_fn(move || {
                    let [opcode, bytes, rest @ ..] = words else {
                        return None;
                    };
                    let (payload, next) = rest.split_at(*bytes as usize / 4);
                    words = next;
                    Some((*opcode, payload))
                })
            });
            let scan = preparation.ahead(commands);
            execute(handle, |kernel, execution| {
                if !scan.is_empty() {
                    execution.send_scan(kernel, &scan, || owner.pipelines_building())?;
                }
                // A submission's lists see all it follows.
                execution.append(kernel, ext::D12_BARRIER, &[], &[])?;
                for at in 0..count as usize {
                    let list = &*(*lists.add(at)).pDrvPrivate.cast::<List>();
                    let mut words = &list.commands[..];
                    while let [opcode, bytes, rest @ ..] = words {
                        let (payload, next) = rest.split_at(*bytes as usize / 4);
                        if let Some(kind) = preparation.observe(*opcode, payload) {
                            execution.need_pipeline(kernel, 0, kind)?;
                        }
                        execution.append(kernel, *opcode, payload, &[])?;
                        words = next;
                    }
                }
                execution.flush(kernel)
            })
        });
        if let Err(error) = result {
            (*queue.owner).fail(error);
        }
    }
}

/// # Safety
/// Each pointer holds `count` entries, or is null where D3D12 allows it.
pub(super) unsafe fn region_pages(
    resource: &Resource,
    count: u32,
    starts: *const D3D12DDI_TILED_RESOURCE_COORDINATE,
    sizes: *const D3D12DDI_TILE_REGION_SIZE,
) -> Vec<u64> {
    let page = |subresource: u32, x: u32, y: u32| {
        if resource.is_buffer() {
            u64::from(x)
        } else {
            let (level, slice, _) = resource.subresource(subresource);
            resource.tiling.page(Tile { level, slice, x, y })
        }
    };
    let mut pages = Vec::new();
    for at in 0..count as usize {
        // SAFETY: The caller holds `count` entries.
        let (start, size) = unsafe { (&*starts.add(at), sizes.add(at).as_ref()) };
        let first = page(start.Subresource, start.X, start.Y);
        match size {
            Some(size) if size.UseBox != 0 => {
                for y in 0..u32::from(size.Height) {
                    for x in 0..size.Width {
                        pages.push(page(start.Subresource, start.X + x, start.Y + y));
                    }
                }
            }
            Some(size) => pages.extend((0..u64::from(size.NumTiles)).map(|n| first + n)),
            None => pages.push(first),
        }
    }
    pages
}

#[derive(Clone, Copy, PartialEq)]
enum Source {
    Skip,
    Unmapped,
    Tile(u64),
    Repeated(u64),
}

fn operations(
    resource: &Resource,
    pool: Option<&Heap>,
    sources: &[(u64, Source)],
) -> (
    Vec<D3DDDI_UPDATEGPUVIRTUALADDRESS_OPERATION>,
    Vec<(u64, Option<u64>)>,
) {
    let allocation = pool.map_or(0, |pool| pool.allocation);
    let pool_va = pool.map_or(0, |pool| pool.va);
    let mut out = Vec::new();
    let mut settled = Vec::new();
    let mut at = 0;
    while at < sources.len() {
        let (page, source) = sources[at];
        let mut run = 1;
        while let Some(&(next, then)) = sources.get(at + run) {
            let step = run as u64;
            let follows = next == page + step
                && match (source, then) {
                    (Source::Unmapped, Source::Unmapped) => true,
                    (Source::Tile(a), Source::Tile(b)) => b == a + step,
                    (Source::Repeated(a), Source::Repeated(b)) => a == b,
                    _ => false,
                };
            if !follows {
                break;
            }
            run += 1;
        }
        let base = resource.va + page * ext::PAGE_BYTES;
        let size = run as u64 * ext::PAGE_BYTES;
        // SAFETY: Every field of this WDK record is an integer or a union of them.
        let mut operation: D3DDDI_UPDATEGPUVIRTUALADDRESS_OPERATION =
            unsafe { core::mem::zeroed() };
        match source {
            Source::Skip => {
                at += run;
                continue;
            }
            Source::Unmapped => {
                operation.OperationType =
                    _D3DDDI_UPDATEGPUVIRTUALADDRESS_OPERATION_TYPE_D3DDDI_UPDATEGPUVIRTUALADDRESS_UNMAP;
                // SAFETY: This selects the union's unmap arm.
                unsafe {
                    let unmap = &mut operation.__bindgen_anon_1.Unmap;
                    unmap.BaseAddress = base;
                    unmap.SizeInBytes = size;
                }
                settled.push((base + size - ext::PAGE_BYTES, None));
            }
            Source::Tile(tile) | Source::Repeated(tile) => {
                operation.OperationType =
                    _D3DDDI_UPDATEGPUVIRTUALADDRESS_OPERATION_TYPE_D3DDDI_UPDATEGPUVIRTUALADDRESS_MAP;
                // SAFETY: This selects the union's map arm.
                unsafe {
                    let map = &mut operation.__bindgen_anon_1.Map;
                    map.BaseAddress = base;
                    map.SizeInBytes = size;
                    map.hAllocation = allocation;
                    map.AllocationOffsetInBytes = tile * ext::PAGE_BYTES;
                    // A range longer than its allocation run repeats that run.
                    map.AllocationSizeInBytes = if matches!(source, Source::Repeated(_)) {
                        ext::PAGE_BYTES
                    } else {
                        size
                    };
                }
                let last = if matches!(source, Source::Repeated(_)) {
                    tile
                } else {
                    tile + run as u64 - 1
                };
                settled.push((
                    base + size - ext::PAGE_BYTES,
                    Some(pool_va + last * ext::PAGE_BYTES),
                ));
            }
        }
        out.push(operation);
        at += run;
    }
    (out, settled)
}

/// Runs VA updates after everything this queue has been given, and before
/// anything it gets next. VidMm takes them in its own time on the paging node,
/// and may need this context idle first, so the wait for them to show is here,
/// not in the context. Each entry names the last page of an update and the page
/// it should match, if any.
fn update(
    queue: &mut Queue,
    mut operations: Vec<D3DDDI_UPDATEGPUVIRTUALADDRESS_OPERATION>,
    settled: &[(u64, Option<u64>)],
) -> Result<(), HRESULT> {
    if operations.is_empty() {
        return Ok(());
    }
    queue.catch_up()?;
    // SAFETY: The runtime retains the device through its queues.
    let owner = unsafe { &*queue.owner };
    let handle = queue.handle();
    let serial = owner
        .tile_serial
        .fetch_add(1, core::sync::atomic::Ordering::Relaxed)
        + 1;
    // SAFETY: This queue has one thread at a time, as D3D12 requires.
    unsafe {
        execute(handle, |kernel, execution| {
            execution.flush(kernel)?;
            kernel.signal(owner.tile_fence, serial)?;
            kernel.update_addresses(owner.tile_fence, serial, &mut operations)
        })?;
    }
    let start = std::time::Instant::now();
    for &(page, source) in settled {
        loop {
            let wanted = source.map_or(Ok(0), |source| owner.mapped(source))?;
            if owner.mapped(page)? == wanted {
                break;
            }
            if start.elapsed().as_secs() >= 5 {
                return Err(THUFUR_FAIL);
            }
            std::thread::yield_now();
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) unsafe extern "system" fn update_tile_mappings(
    queue: D3D12DDI_HCOMMANDQUEUE,
    resource: D3D12DDI_HRESOURCE,
    regions: u32,
    starts: *const D3D12DDI_TILED_RESOURCE_COORDINATE,
    sizes: *const D3D12DDI_TILE_REGION_SIZE,
    heap: D3D12DDI_HHEAP,
    ranges: u32,
    flags: *const D3D12DDI_TILE_RANGE_FLAGS,
    offsets: *const u32,
    counts: *const u32,
    _mapping: D3D12DDI_TILE_MAPPING_FLAGS,
) {
    // SAFETY: The runtime retains what this names, with the arrays it counts.
    unsafe {
        let queue = &mut *queue.pDrvPrivate.cast::<Queue>();
        let resource = &*resource.pDrvPrivate.cast::<Resource>();
        let pool = heap.pDrvPrivate.cast::<Heap>().as_ref();
        let pages = region_pages(resource, regions, starts, sizes);
        let mut sources = Vec::with_capacity(pages.len());
        let mut walked = pages.iter().copied();
        for range in 0..ranges as usize {
            let flag = if flags.is_null() {
                D3D12DDI_TILE_RANGE_FLAGS_D3D12DDI_TILE_RANGE_FLAG_NONE
            } else {
                *flags.add(range)
            };
            let count = if counts.is_null() {
                pages.len()
            } else {
                *counts.add(range) as usize
            };
            let first = if offsets.is_null() {
                0
            } else {
                u64::from(*offsets.add(range))
            };
            for n in 0..count as u64 {
                let Some(page) = walked.next() else {
                    break;
                };
                let source = if flag & D3D12DDI_TILE_RANGE_FLAGS_D3D12DDI_TILE_RANGE_FLAG_NULL != 0
                {
                    Source::Unmapped
                } else if flag & D3D12DDI_TILE_RANGE_FLAGS_D3D12DDI_TILE_RANGE_FLAG_SKIP != 0 {
                    Source::Skip
                } else if flag
                    & D3D12DDI_TILE_RANGE_FLAGS_D3D12DDI_TILE_RANGE_FLAG_REUSE_SINGLE_TILE
                    != 0
                {
                    Source::Repeated(first)
                } else {
                    Source::Tile(first + n)
                };
                sources.push((page, source));
            }
        }
        let (operations, settled) = operations(resource, pool, &sources);
        let result = update(queue, operations, &settled);
        if let Err(error) = result {
            (*queue.owner).fail(error);
        }
    }
}

pub(super) unsafe extern "system" fn copy_tile_mappings(
    queue: D3D12DDI_HCOMMANDQUEUE,
    to: D3D12DDI_HRESOURCE,
    to_start: *const D3D12DDI_TILED_RESOURCE_COORDINATE,
    from: D3D12DDI_HRESOURCE,
    from_start: *const D3D12DDI_TILED_RESOURCE_COORDINATE,
    size: *const D3D12DDI_TILE_REGION_SIZE,
    _mapping: D3D12DDI_TILE_MAPPING_FLAGS,
) {
    // SAFETY: The runtime retains what this names.
    unsafe {
        let queue = &mut *queue.pDrvPrivate.cast::<Queue>();
        let to = &*to.pDrvPrivate.cast::<Resource>();
        let from = &*from.pDrvPrivate.cast::<Resource>();
        let targets = region_pages(to, 1, to_start, size);
        let sources = region_pages(from, 1, from_start, size);
        let mut operations = Vec::with_capacity(targets.len());
        let mut settled = Vec::with_capacity(targets.len());
        for (&target, &source) in targets.iter().zip(&sources) {
            let (to_va, from_va) = (
                to.va + target * ext::PAGE_BYTES,
                from.va + source * ext::PAGE_BYTES,
            );
            let mut operation: D3DDDI_UPDATEGPUVIRTUALADDRESS_OPERATION = core::mem::zeroed();
            operation.OperationType =
                _D3DDDI_UPDATEGPUVIRTUALADDRESS_OPERATION_TYPE_D3DDDI_UPDATEGPUVIRTUALADDRESS_COPY;
            let copy = &mut operation.__bindgen_anon_1.Copy;
            copy.SourceAddress = from_va;
            copy.DestAddress = to_va;
            copy.SizeInBytes = ext::PAGE_BYTES;
            operations.push(operation);
            settled.push((to_va, Some(from_va)));
        }
        if let Err(error) = update(queue, operations, &settled) {
            (*queue.owner).fail(error);
        }
    }
}
