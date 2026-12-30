//! PASSIVE WDDM allocation transactions. VidMm owns backing and residency;
//! these nonpaged handles contain only validated metadata and references.
use super::{AdapterContext, TAG, allocate, execution, free, raw::*};
use crate::protocol::node::Node;
use crate::{
    allocation::{Error, Lifetime},
    protocol::allocation::{self, Description},
};
use core::{
    cell::UnsafeCell,
    mem::{size_of, zeroed},
    ptr::{self, NonNull},
};

mod residency;
mod sharing;
mod standard;
mod surfaces;
pub(super) use residency::discard;
pub(super) use residency::notify;
pub(super) use sharing::present_description;
pub(super) use sharing::{close, device_surface, open};
pub(super) use standard::standard;
pub(super) use surfaces::{restore, restore_permissions};

struct Resource {
    adapter: *mut AdapterContext,
    life: UnsafeCell<Lifetime>,
}
pub(super) struct Allocation {
    adapter: *mut AdapterContext,
    description: Description,
    placed_bytes: u64,
    resource: *mut Resource,
    life: UnsafeCell<Lifetime>,
    mob: Mob,
    surface: Option<Surface>,
    next: UnsafeCell<*mut Allocation>,
    owner: UnsafeCell<Option<u32>>,
    opens: UnsafeCell<*mut sharing::Open>,
}

impl Allocation {
    fn size(&self, segment: u64) -> Option<u64> {
        let aligned = self
            .placed_bytes
            .next_multiple_of(crate::protocol::registers::PAGE_BYTES);
        Some(self.description.size(segment)?.max(aligned)).filter(|&bytes| bytes <= segment)
    }
}

struct Surface {
    adapter: *mut AdapterContext,
    id: u32,
    definition: allocation::resource::Surface,
    /// Whether its bytes stay in the allocation, as the device lays them out.
    placed: bool,
}
impl Drop for Surface {
    fn drop(&mut self) {
        // SAFETY: Publication retains the adapter; native destruction or a
        // stopped adapter precedes returning this device-global surface ID.
        unsafe {
            (&*self.adapter)
                .execution
                .as_ref()
                .unwrap()
                .release_surface_id(self.id)
        };
    }
}

struct Mob {
    adapter: *mut AdapterContext,
    id: u32,
}
impl Drop for Mob {
    fn drop(&mut self) {
        // SAFETY: The allocation callback retains the adapter. Successful
        // destruction retires all device users before releasing this ID;
        // an unpublished allocation has never supplied it to the device.
        unsafe {
            (&*self.adapter)
                .execution
                .as_ref()
                .expect("live allocation adapter")
                .release_mob_id(self.id);
        }
    }
}

fn status(error: Error) -> NTSTATUS {
    match error {
        Error::Invalid => THUFUR_INVALID_HANDLE,
        Error::InUse => THUFUR_BUSY,
        Error::Exhausted => THUFUR_NO_MEMORY,
    }
}

/// # Safety
/// VidMm retains this typed allocation through the paging callback.
pub(super) unsafe fn validate_handle(adapter: HANDLE, handle: HANDLE) -> Result<(), NTSTATUS> {
    // SAFETY: A nonnull allocation is a live OS-retained KMD handle.
    unsafe {
        let allocation = handle.cast::<Allocation>();
        if allocation.is_null() || (*allocation).adapter != adapter.cast() {
            return Err(THUFUR_INVALID_HANDLE);
        }
        Ok(())
    }
}

/// # Safety
/// A nonnull handle is OS-retained through the callback.
pub(super) unsafe fn system(adapter: HANDLE, handle: HANDLE) -> Result<(), NTSTATUS> {
    // SAFETY: validate_handle proves a live allocation of this adapter.
    unsafe {
        validate_handle(adapter, handle)?;
        if (*handle.cast::<Allocation>()).description.flags & allocation::SYSTEM == 0 {
            return Err(THUFUR_INVALID);
        }
        Ok(())
    }
}

/// # Safety
/// The OS retains a readable array for the duration of the callback.
unsafe fn input<'a, T>(p: *const T, count: u32) -> Result<&'a [T], NTSTATUS> {
    if count == 0 {
        return Ok(&[]);
    }
    if p.is_null() || !p.is_aligned() {
        return Err(THUFUR_INVALID);
    }
    // SAFETY: Checked alignment; the WDK provides exactly count live elements.
    unsafe { Ok(core::slice::from_raw_parts(p, count as usize)) }
}

/// PASSIVE callback input may be pageable; state-lock users need an owned copy.
struct Handles {
    pointers: NonNull<HANDLE>,
    count: usize,
}
impl Handles {
    unsafe fn copy(p: *const HANDLE, count: u32) -> Result<Self, NTSTATUS> {
        // SAFETY: The callback retains its input at PASSIVE_LEVEL throughout
        // this copy, before any state lock raises IRQL.
        unsafe {
            let source = input(p, count)?;
            if source.is_empty() {
                return Ok(Self {
                    pointers: NonNull::dangling(),
                    count: 0,
                });
            }
            let bytes = source
                .len()
                .checked_mul(size_of::<HANDLE>())
                .ok_or(THUFUR_NO_MEMORY)?;
            let pointers = NonNull::new(ExAllocatePool2(THUFUR_NONPAGED, bytes as u64, TAG).cast())
                .ok_or(THUFUR_NO_MEMORY)?;
            ptr::copy_nonoverlapping(source.as_ptr(), pointers.as_ptr(), source.len());
            Ok(Self {
                pointers,
                count: source.len(),
            })
        }
    }
    fn items(&self) -> &[HANDLE] {
        // SAFETY: The initialized nonpaged array remains owned through self.
        unsafe { core::slice::from_raw_parts(self.pointers.as_ptr(), self.count) }
    }
}
impl Drop for Handles {
    fn drop(&mut self) {
        if self.count != 0 {
            // SAFETY: The PASSIVE callback owns this array and has left locks.
            unsafe { ExFreePoolWithTag(self.pointers.as_ptr().cast(), TAG) };
        }
    }
}

/// # Safety
/// The OS owns this bounded immutable private-data range through the call.
unsafe fn metadata(
    p: *const core::ffi::c_void,
    bytes: u32,
    segment: u64,
) -> Result<(Description, Option<allocation::resource::Resource>), NTSTATUS> {
    // SAFETY: Byte arrays need no additional alignment and are copied before publication.
    let bytes = unsafe { input(p.cast::<u8>(), bytes)? };
    if bytes.len() == allocation::BYTES {
        Description::decode(bytes, segment)
            .map(|d| (d, None))
            .ok_or(THUFUR_INVALID)
    } else {
        allocation::resource::Resource::decode(bytes, segment)
            .map(|r| (r.description, Some(r)))
            .ok_or(THUFUR_INVALID)
    }
}

/// Temporary pointer storage owns only objects not yet published to the OS.
struct Pending<T> {
    pointers: NonNull<*mut T>,
    capacity: usize,
    made: usize,
}
impl<T> Pending<T> {
    fn new(count: u32) -> Result<Self, NTSTATUS> {
        if count == 0 {
            return Ok(Self {
                pointers: NonNull::dangling(),
                capacity: 0,
                made: 0,
            });
        }
        let bytes = (count as usize)
            .checked_mul(size_of::<*mut T>())
            .ok_or(THUFUR_NO_MEMORY)?;
        // SAFETY: PASSIVE allocation of pointer storage, initialized by push.
        let p = unsafe { ExAllocatePool2(THUFUR_NONPAGED, bytes as u64, TAG) };
        Ok(Self {
            pointers: NonNull::new(p.cast()).ok_or(THUFUR_NO_MEMORY)?,
            capacity: count as usize,
            made: 0,
        })
    }
    fn push(&mut self, value: T) -> Result<(), NTSTATUS> {
        assert!(self.made < self.capacity);
        let object = allocate(value)?;
        // SAFETY: This unused pointer slot lies inside the owned allocation.
        unsafe {
            self.pointers.as_ptr().add(self.made).write(object);
        }
        self.made += 1;
        Ok(())
    }
    fn items(&self) -> &[*mut T] {
        // SAFETY: Only the prefix initialized by push is exposed.
        unsafe { core::slice::from_raw_parts(self.pointers.as_ptr(), self.made) }
    }
    fn commit(&mut self) {
        self.made = 0;
    }
}
impl<T> Drop for Pending<T> {
    fn drop(&mut self) {
        // SAFETY: Unpublished objects belong solely to this transaction.
        unsafe {
            for p in self.items() {
                free(*p);
            }
            if self.capacity != 0 {
                ExFreePoolWithTag(self.pointers.as_ptr().cast(), TAG);
            }
        }
    }
}

pub(super) unsafe extern "C" fn create(
    adapter: HANDLE,
    args: *mut DXGKARG_CREATEALLOCATION,
) -> NTSTATUS {
    // SAFETY: The OS retains all arguments and any existing resource. Outputs
    // are published together only after validation, allocation and refcounts.
    unsafe {
        let result = (|| -> Result<(), NTSTATUS> {
            let args = &mut *args;
            super::record("CreateAllocationFlags", args.Flags.__bindgen_anon_1.Value);
            let execution = execution(adapter).ok_or(THUFUR_UNSUCCESSFUL)?;
            let _transaction = execution.transaction(Node::Render)?;
            if !execution.with(Node::Render, |s| s.running()) {
                return Err(THUFUR_UNSUCCESSFUL);
            }
            if args.PrivateDriverDataSize != 0
                || args.Flags.__bindgen_anon_1.__bindgen_anon_1.Reserved() != 0
            {
                return Err(THUFUR_INVALID);
            }
            let resource_requested = args.Flags.__bindgen_anon_1.__bindgen_anon_1.Resource() != 0;
            if !resource_requested && (!args.hResource.is_null() || args.NumAllocations == 0) {
                return Err(THUFUR_INVALID);
            }
            let count = args.NumAllocations;
            let rows = input(args.pAllocationInfo, count)?;
            let segment = execution.adapter().segment().1;
            for row in rows {
                let (_, r) = metadata(row.pPrivateDriverData, row.PrivateDriverDataSize, segment)?;
                if r.is_some_and(|r| {
                    r.mob != allocation::resource::UNASSIGNED
                        || r.id != allocation::resource::UNASSIGNED
                }) {
                    return Err(THUFUR_INVALID);
                }
            }
            let fresh = resource_requested && args.hResource.is_null();
            let resource = if fresh {
                allocate(Resource {
                    adapter: adapter.cast(),
                    life: UnsafeCell::new(Lifetime::new()),
                })?
            } else {
                args.hResource.cast::<Resource>()
            };
            if !resource.is_null() && (*resource).adapter != adapter.cast() {
                return Err(THUFUR_INVALID_HANDLE);
            }
            let result = (|| -> Result<(), NTSTATUS> {
                let mut pending = Pending::new(count)?;
                for row in rows {
                    let (description, resource_data) =
                        metadata(row.pPrivateDriverData, row.PrivateDriverDataSize, segment)?;
                    let placed = resource_data
                        .filter(|_| description.flags & allocation::PLACEABLE != 0)
                        .and_then(|r| r.surface.placement())
                        .map_or(0, |p| {
                            execution.with(Node::Render, |_| {
                                execution.adapter().placed_bytes(p.encode())
                            })
                        });
                    let surface = resource_data
                        .map(|r| -> Result<Surface, NTSTATUS> {
                            Ok(Surface {
                                adapter: adapter.cast(),
                                id: execution.surface_id()?,
                                definition: r.surface,
                                placed: placed != 0,
                            })
                        })
                        .transpose()?;
                    pending.push(Allocation {
                        adapter: adapter.cast(),
                        resource,
                        description,
                        placed_bytes: placed,
                        life: UnsafeCell::new(Lifetime::new()),
                        mob: Mob {
                            adapter: adapter.cast(),
                            id: execution.mob_id()?,
                        },
                        surface,
                        next: UnsafeCell::new(ptr::null_mut()),
                        owner: UnsafeCell::new(if resource_data.is_some() {
                            None
                        } else {
                            Some(execution.kernel_process_tag())
                        }),
                        opens: UnsafeCell::new(ptr::null_mut()),
                    })?;
                }
                if !resource.is_null() {
                    execution.with(Node::Render, |_| {
                        (&mut *(*resource).life.get()).retain(count).map_err(status)
                    })?;
                }
                if let Err(error) = surfaces::define(execution, pending.items(), false) {
                    if !resource.is_null() {
                        execution
                            .with(Node::Render, |_| {
                                (&mut *(*resource).life.get()).release(count)
                            })
                            .expect("unpublished resource children");
                    }
                    return Err(error);
                }
                for (i, p) in pending.items().iter().enumerate() {
                    let out = &mut *args.pAllocationInfo.add(i);
                    let d = (**p).description;
                    // System allocations live only in the aperture.
                    let system = d.flags & allocation::SYSTEM != 0;
                    let (id, set) = if system {
                        (crate::aperture::SEGMENT, crate::aperture::SEGMENT_SET)
                    } else {
                        (1, 1)
                    };
                    out.Size = (**p).size(segment).unwrap();
                    out.PitchAlignedSize = 0;
                    out.__bindgen_anon_1.Alignment = crate::protocol::registers::PAGE_BYTES as u32;
                    out.HintedBank = zeroed();
                    out.PreferredSegment = zeroed();
                    out.PreferredSegment
                        .__bindgen_anon_1
                        .__bindgen_anon_1
                        .set_SegmentId0(id);
                    out.__bindgen_anon_2.SupportedReadSegmentSet = set;
                    out.SupportedWriteSegmentSet = set;
                    out.EvictionSegmentSet = 0;
                    out.__bindgen_anon_3.PhysicalAdapterIndex = 0;
                    // Preserve every reserved bit owned by Dxgkrnl.
                    let mut f = out
                        .__bindgen_anon_4
                        .FlagsWddm2
                        .__bindgen_anon_1
                        .__bindgen_anon_1;
                    f.set_CpuVisible(u32::from(d.flags & allocation::CPU_VISIBLE != 0));
                    // VidMm sends MOB residency notifications only for
                    // explicitly physically accessed allocations.
                    f.set_AccessedPhysically(u32::from(!system));
                    // Windows requires aperture placement support for cached
                    // CPU locks, which only system images have.
                    f.set_Cached(u32::from(system));
                    f.set_PermanentSysMem(0);
                    f.set_Protected(0);
                    f.set_ExistingSysMem(0);
                    f.set_ExistingKernelSysMem(0);
                    f.set_FromEndOfSegment(0);
                    f.set_DisableLargePageMapping(0);
                    f.set_Overlay(0);
                    f.set_Capture(0);
                    f.set_HistoryBuffer(0);
                    f.set_ExplicitResidencyNotification(u32::from(!system));
                    f.set_HardwareProtected(0);
                    f.set_CpuVisibleOnDemand(0);
                    out.__bindgen_anon_4
                        .FlagsWddm2
                        .__bindgen_anon_1
                        .__bindgen_anon_1 = f;
                    out.pAllocationUsageHint = ptr::null_mut();
                    out.AllocationPriority = THUFUR_ALLOCATION_PRIORITY;
                    out.hAllocation = (*p).cast();
                    execution.with(Node::Render, |s| {
                        *(**p).next.get() = s.shared.allocations;
                        s.shared.allocations = *p;
                    });
                }
                args.hResource = resource.cast();
                pending.commit();
                Ok(())
            })();
            if fresh && result.is_err() {
                free(resource);
            }
            result
        })();
        let result = result.err().unwrap_or(THUFUR_SUCCESS);
        super::record("CreateAllocationStatus", result as u32);
        result
    }
}

pub(super) unsafe extern "C" fn destroy(
    adapter: HANDLE,
    args: *const DXGKARG_DESTROYALLOCATION,
) -> NTSTATUS {
    // SAFETY: WDDM retains these driver handles through destruction. Marking
    // under the state lock rejects duplicates before anything is freed.
    unsafe {
        let result = (|| -> Result<(), NTSTATUS> {
            let args = &*args;
            if args.Flags.__bindgen_anon_1.__bindgen_anon_1.Reserved() != 0 {
                return Err(THUFUR_INVALID);
            }
            let release_resource = args
                .Flags
                .__bindgen_anon_1
                .__bindgen_anon_1
                .DestroyResource()
                != 0;
            let resource = args.hResource.cast::<Resource>();
            if release_resource && resource.is_null() {
                return Err(THUFUR_INVALID);
            }
            if !resource.is_null() && (*resource).adapter != adapter.cast() {
                return Err(THUFUR_INVALID_HANDLE);
            }
            let count = args.NumAllocations;
            let handles = Handles::copy(args.pAllocationList, count)?;
            let rows = handles.items();
            let execution = execution(adapter).ok_or(THUFUR_UNSUCCESSFUL)?;
            let _transaction = execution.transaction(Node::Render)?;
            execution.with(Node::Render, |_| -> Result<(), NTSTATUS> {
                if release_resource && (*(*resource).life.get()).count() != count {
                    return Err(THUFUR_BUSY);
                }
                for (i, handle) in rows.iter().enumerate() {
                    let result = (|| -> Result<(), NTSTATUS> {
                        let a = handle.cast::<Allocation>();
                        if a.is_null()
                            || (*a).adapter != adapter.cast()
                            || !resource.is_null() && (*a).resource != resource
                        {
                            return Err(THUFUR_INVALID_HANDLE);
                        }
                        (&mut *(*a).life.get()).retire().map_err(status)
                    })();
                    if result.is_err() {
                        for old in &rows[..i] {
                            (&mut *(*old.cast::<Allocation>()).life.get()).restore();
                        }
                        return result;
                    }
                }
                if release_resource
                    && let Err(error) = (&mut *(*resource).life.get()).retire_children(count)
                {
                    for handle in rows {
                        (&mut *(*handle.cast::<Allocation>()).life.get()).restore();
                    }
                    return Err(status(error));
                }
                Ok(())
            })?;
            // WDDM has quiesced these allocations. Keep handles and IDs until
            // ordered destruction retires, without holding the lock.
            if let Err(e) = surfaces::destroy(execution, rows) {
                execution.fail_global_objects();
                execution.with(Node::Render, |_| {
                    for handle in rows {
                        (&mut *(*handle.cast::<Allocation>()).life.get()).restore();
                    }
                    if release_resource {
                        (&mut *(*resource).life.get()).restore();
                    }
                });
                return Err(e);
            }
            execution.with(Node::Render, |_| {
                for handle in rows {
                    let r = (*handle.cast::<Allocation>()).resource;
                    if !r.is_null() && !release_resource {
                        (&mut *(*r).life.get())
                            .release(1)
                            .expect("live resource child");
                    }
                }
                if release_resource {
                    (&mut *(*resource).life.get()).finish_children(count);
                }
            });
            execution.with(Node::Render, |s| {
                for handle in rows {
                    let a = handle.cast::<Allocation>();
                    let mut link = ptr::from_mut(&mut s.shared.allocations);
                    while *link != a {
                        link = (*(*link)).next.get();
                    }
                    *link = *(*a).next.get();
                }
            });
            for handle in rows {
                free(handle.cast::<Allocation>());
            }
            if release_resource {
                free(resource);
            }
            Ok(())
        })();
        result.err().unwrap_or(THUFUR_SUCCESS)
    }
}

pub(super) unsafe extern "C" fn describe(
    adapter: HANDLE,
    args: *mut DXGKARG_DESCRIBEALLOCATION,
) -> NTSTATUS {
    // SAFETY: WDDM supplies a live allocation and uniquely writable output.
    unsafe {
        let out = &mut *args;
        if out.Flags.__bindgen_anon_1.__bindgen_anon_1.Reserved() != 0 {
            return THUFUR_INVALID;
        }
        let a = out.hAllocation.cast::<Allocation>();
        if a.is_null() || (*a).adapter != adapter.cast() {
            return THUFUR_INVALID_HANDLE;
        }
        let d = (*a).description;
        if d.width == 0 {
            return THUFUR_NOT_SUPPORTED;
        }
        out.Width = d.width;
        out.Height = d.height;
        out.Format = d.format as D3DDDIFORMAT;
        out.MultisampleMethod.NumSamples = 1;
        out.MultisampleMethod.NumQualityLevels = 0;
        out.RefreshRate.Numerator = d.refresh_numerator;
        out.RefreshRate.Denominator = d.refresh_denominator;
        out.PrivateDriverFormatAttribute = 0;
        out.Rotation = _D3DDDI_ROTATION_D3DDDI_ROTATION_IDENTITY;
        super::record("DescribeAllocationFlags", out.Flags.__bindgen_anon_1.Value);
        super::record("DescribeAllocationRotation", out.Rotation as u32);
        THUFUR_SUCCESS
    }
}
