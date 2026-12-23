//! GPUVA services supplied by the runtime; no KMT handles escape this boundary.
use super::super::raw::*;
use crate::protocol::{allocation, registers::PAGE_BYTES};
use core::{
    ptr,
    sync::atomic::{AtomicU64, Ordering},
};
const _: () = assert!(crate::batch::PRIMARY_LIMIT == THUFUR_UMD_PRIMARY_LIMIT as usize);

#[derive(Clone, Copy)]
pub(in crate::bindings) struct Kernel {
    pub adapter: HANDLE,
    pub runtime: HANDLE,
    pub callbacks: *const D3DDDI_DEVICECALLBACKS,
    pub context: HANDLE,
    pub queue: D3DKMT_HANDLE,
    pub paging: D3DKMT_HANDLE,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::bindings) enum MappingAccess {
    Read,
    Write,
    Command,
}

fn success(result: HRESULT) -> Result<(), HRESULT> {
    if result < 0 { Err(result) } else { Ok(()) }
}

impl Kernel {
    /// # Safety
    /// Retained allocations and optional BOOL capacity cover the handle list.
    pub(in crate::bindings) unsafe fn reclaim(
        &self,
        allocations: &[u32],
        discarded: *mut BOOL,
    ) -> Result<HRESULT, HRESULT> {
        // SAFETY: WDDM 2.0 returns residency work on this device's paging queue;
        // the context must wait for it before any subsequent GPU reference.
        unsafe {
            let callback = (*self.callbacks)
                .pfnReclaimAllocations2Cb
                .ok_or(THUFUR_NOTIMPL)?;
            let mut args: D3DDDICB_RECLAIMALLOCATIONS2 = core::mem::zeroed();
            args.PagingQueue = self.queue;
            args.NumAllocations = allocations.len() as u32;
            args.HandleList = allocations.as_ptr();
            args.pDiscarded = discarded;
            let result = callback(self.runtime, &mut args);
            if result != THUFUR_PENDING {
                success(result)?;
            }
            if args.PagingFenceValue != 0 {
                self.wait_gpu(self.paging, args.PagingFenceValue)?;
            }
            Ok(if result == THUFUR_PENDING {
                THUFUR_OK
            } else {
                result
            })
        }
    }
    /// # Safety
    /// The runtime retains this adapter and context through its Escape callback.
    pub(in crate::bindings) unsafe fn native_context(&self) -> Result<u32, HRESULT> {
        // SAFETY: The existing query accepts only OS-retained handles; no
        // caller-supplied native ID is sent to the KMD.
        unsafe {
            let callback = (*self.callbacks).pfnEscapeCb.ok_or(THUFUR_NOTIMPL)?;
            let mut query = [crate::protocol::context::QUERY_ID, u32::MAX];
            let mut args: D3DDDICB_ESCAPE = core::mem::zeroed();
            args.hDevice = self.runtime;
            args.hContext = self.context;
            args.pPrivateDriverData = query.as_mut_ptr().cast();
            args.PrivateDriverDataSize = core::mem::size_of_val(&query) as u32;
            success(callback(self.adapter, &args))?;
            if query[1] >= crate::protocol::registers::MAX_CONTEXTS {
                return Err(THUFUR_FAIL);
            }
            Ok(query[1])
        }
    }
    /// # Safety
    /// The runtime retains this device and the caller owns the result.
    pub(in crate::bindings) unsafe fn allocate(
        &self,
        bytes: u64,
        resource: HANDLE,
    ) -> Result<D3DKMT_HANDLE, HRESULT> {
        // SAFETY: Only stack-owned SDK arguments cross the callback.
        unsafe {
            let callback = (*self.callbacks).pfnAllocateCb.ok_or(THUFUR_NOTIMPL)?;
            let mut metadata = allocation::Description {
                flags: allocation::CPU_VISIBLE,
                bytes: bytes.div_ceil(PAGE_BYTES) * PAGE_BYTES,
                ..allocation::Description::default()
            }
            .encode();
            let mut info: D3DDDI_ALLOCATIONINFO2 = core::mem::zeroed();
            info.pPrivateDriverData = metadata.as_mut_ptr().cast();
            info.PrivateDriverDataSize = metadata.len() as u32;
            let mut args: D3DDDICB_ALLOCATE = core::mem::zeroed();
            args.hResource = resource;
            args.NumAllocations = 1;
            args.__bindgen_anon_1.pAllocationInfo2 = &mut info;
            success(callback(self.runtime, &mut args))?;
            if info.hAllocation == 0 {
                return Err(THUFUR_FAIL);
            }
            Ok(info.hAllocation)
        }
    }
    /// Maps a whole allocation inside one VA window, so no resource crosses
    /// the boundary a shader's translation has.
    ///
    /// # Safety
    /// The caller retains the allocation through its GPU references.
    #[cfg(target_pointer_width = "64")]
    pub(in crate::bindings) unsafe fn map_in_window(
        &self,
        allocation: u32,
        bytes: u64,
        window_bits: u32,
    ) -> Result<(u64, u64), HRESULT> {
        // SAFETY: The caller retains this allocation and its whole range.
        unsafe {
            let callback = (*self.callbacks)
                .pfnMapGpuVirtualAddressCb
                .ok_or(THUFUR_NOTIMPL)?;
            let window = 1u64 << window_bits;
            for index in 1..(1u64 << (40 - window_bits)) {
                let mut args: D3DDDI_MAPGPUVIRTUALADDRESS = core::mem::zeroed();
                args.MinimumAddress = index * window;
                args.MaximumAddress = (index + 1) * window - 1;
                args.hPagingQueue = self.queue;
                args.hAllocation = allocation;
                args.SizeInPages = bytes.div_ceil(PAGE_BYTES) * (PAGE_BYTES / 4096);
                args.Protection
                    .__bindgen_anon_1
                    .__bindgen_anon_1
                    .set_Write(1);
                let result = callback(self.runtime, &mut args);
                if result == THUFUR_PENDING || result >= 0 {
                    let fence = if result == THUFUR_PENDING {
                        args.PagingFenceValue
                    } else {
                        0
                    };
                    return Ok((args.VirtualAddress, fence));
                }
                // A full window refuses with E_FAIL rather than E_OUTOFMEMORY.
                if result != THUFUR_OUTOFMEMORY && result != THUFUR_FAIL {
                    return Err(result);
                }
            }
            Err(THUFUR_OUTOFMEMORY)
        }
    }
    /// Reserves a VA range inside one window, with nothing mapped.
    ///
    /// # Safety
    /// The runtime retains this device through the call.
    #[cfg(target_pointer_width = "64")]
    pub(in crate::bindings) unsafe fn reserve_in_window(
        &self,
        bytes: u64,
        window_bits: u32,
    ) -> Result<u64, HRESULT> {
        // SAFETY: The arguments live through this synchronous callback.
        unsafe {
            let callback = (*self.callbacks)
                .pfnReserveGpuVirtualAddressCb
                .ok_or(THUFUR_NOTIMPL)?;
            let window = 1u64 << window_bits;
            let mut result = THUFUR_OUTOFMEMORY;
            for index in 1..(1u64 << (40 - window_bits)) {
                let mut args: D3DDDI_RESERVEGPUVIRTUALADDRESS = core::mem::zeroed();
                args.MinimumAddress = index * window;
                args.MaximumAddress = (index + 1) * window - 1;
                args.Size = bytes.next_multiple_of(PAGE_BYTES);
                result = callback(self.runtime, &mut args);
                if result >= 0 {
                    return Ok(args.VirtualAddress);
                }
            }
            Err(result)
        }
    }

    /// Changes VA mappings in this context's order, after a fence value.
    ///
    /// # Safety
    /// The runtime retains this context and fence, and every allocation named.
    #[cfg(target_pointer_width = "64")]
    pub(in crate::bindings) unsafe fn update_addresses(
        &self,
        fence: u32,
        value: u64,
        operations: &mut [D3DDDI_UPDATEGPUVIRTUALADDRESS_OPERATION],
    ) -> Result<(), HRESULT> {
        // SAFETY: The operations live through this synchronous callback.
        unsafe {
            let callback = (*self.callbacks)
                .pfnUpdateGpuVirtualAddressCb
                .ok_or(THUFUR_NOTIMPL)?;
            let mut args: D3DDDICB_UPDATEGPUVIRTUALADDRESS = core::mem::zeroed();
            args.hContext = self.context;
            args.hFenceObject = fence;
            args.FenceValue = value;
            args.NumOperations = operations.len() as u32;
            args.Operations = operations.as_mut_ptr();
            success(callback(self.runtime, &args))
        }
    }

    /// # Safety
    /// The allocation remains live, and UMD fences protect all CPU writes.
    pub(in crate::bindings) unsafe fn lock(&self, allocation: u32) -> Result<*mut u8, HRESULT> {
        // SAFETY: The SDK callback returns an allocation-sized CPU mapping.
        unsafe {
            let callback = (*self.callbacks).pfnLock2Cb.ok_or(THUFUR_NOTIMPL)?;
            let mut args: D3DDDICB_LOCK2 = core::mem::zeroed();
            args.hAllocation = allocation;
            success(callback(self.runtime, &mut args))?;
            if args.pData.is_null() {
                self.unlock(allocation)?;
                return Err(THUFUR_FAIL);
            }
            Ok(args.pData.cast())
        }
    }
    /// # Safety
    /// The caller has ended all accesses through this allocation's CPU mapping.
    pub(in crate::bindings) unsafe fn unlock(&self, allocation: u32) -> Result<(), HRESULT> {
        // SAFETY: The handle was previously locked through this device.
        unsafe {
            let callback = (*self.callbacks).pfnUnlock2Cb.ok_or(THUFUR_NOTIMPL)?;
            success(callback(
                self.runtime,
                &D3DDDICB_UNLOCK2 {
                    hAllocation: allocation,
                },
            ))
        }
    }
    /// # Safety
    /// The device paging queue and allocation list remain live for the callback.
    pub(in crate::bindings) unsafe fn resident(
        &self,
        allocations: &[u32],
        final_attempt: bool,
    ) -> Result<u64, HRESULT> {
        if allocations.is_empty() {
            return Ok(0);
        }
        // SAFETY: A pending paging result is a successful residency request.
        // The caller records ownership before ordering its paging fence.
        unsafe {
            let callback = (*self.callbacks).pfnMakeResidentCb.ok_or(THUFUR_NOTIMPL)?;
            let mut args: D3DDDI_MAKERESIDENT = core::mem::zeroed();
            args.hPagingQueue = self.queue;
            args.NumAllocations = allocations.len() as u32;
            args.AllocationList = allocations.as_ptr();
            args.Flags
                .__bindgen_anon_1
                .__bindgen_anon_1
                .set_CantTrimFurther(u32::from(final_attempt));
            let result = callback(self.runtime, &mut args);
            if result == THUFUR_PENDING {
                Ok(args.PagingFenceValue)
            } else {
                success(result)?;
                Ok(0)
            }
        }
    }
    /// # Safety
    /// The allocation covers bytes rounded to 64 KiB and remains live through
    /// its GPU references. VidMm releases its mappings on allocation destruction.
    pub(in crate::bindings) unsafe fn map(
        &self,
        allocation: u32,
        bytes: u64,
        address: u64,
        access: MappingAccess,
    ) -> Result<(u64, u64), HRESULT> {
        // SAFETY: The caller retains this allocation and its complete range.
        unsafe {
            let callback = (*self.callbacks)
                .pfnMapGpuVirtualAddressCb
                .ok_or(THUFUR_NOTIMPL)?;
            let mut args: D3DDDI_MAPGPUVIRTUALADDRESS = core::mem::zeroed();
            args.BaseAddress = address;
            args.hPagingQueue = self.queue;
            args.hAllocation = allocation;
            args.SizeInPages = bytes.div_ceil(PAGE_BYTES) * (PAGE_BYTES / 4096);
            args.Protection
                .__bindgen_anon_1
                .__bindgen_anon_1
                .set_Write(u64::from(access != MappingAccess::Read));
            args.Protection
                .__bindgen_anon_1
                .__bindgen_anon_1
                .set_Execute(u64::from(access == MappingAccess::Command));
            let result = callback(self.runtime, &mut args);
            if result != THUFUR_PENDING {
                success(result)?;
            }
            // Return the address before the caller queues its paging wait;
            // allocation destruction still owns the range if that wait fails.
            if args.VirtualAddress == 0 {
                return Err(THUFUR_FAIL);
            }
            Ok((
                args.VirtualAddress,
                if result == THUFUR_PENDING {
                    args.PagingFenceValue
                } else {
                    0
                },
            ))
        }
    }
    /// # Safety
    /// The sync object and the render context belong to this runtime device.
    pub(in crate::bindings) unsafe fn wait_gpu(
        &self,
        object: u32,
        value: u64,
    ) -> Result<(), HRESULT> {
        // SAFETY: The callback copies the one-object wait before returning.
        unsafe {
            let callback = (*self.callbacks)
                .pfnWaitForSynchronizationObjectFromGpuCb
                .ok_or(THUFUR_NOTIMPL)?;
            let mut args: D3DDDICB_WAITFORSYNCHRONIZATIONOBJECTFROMGPU = core::mem::zeroed();
            args.hContext = self.context;
            args.ObjectCount = 1;
            args.ObjectHandleArray = &object;
            args.__bindgen_anon_1.MonitoredFenceValueArray = &value;
            success(callback(self.runtime, &args))
        }
    }
    /// # Safety
    /// The monitored fence remains live and belongs to this device.
    pub(in crate::bindings) unsafe fn wait_cpu(
        &self,
        object: u32,
        value: u64,
    ) -> Result<(), HRESULT> {
        // SAFETY: A null event requests the OS's blocking, nonpolling wait.
        unsafe {
            let callback = (*self.callbacks)
                .pfnWaitForSynchronizationObjectFromCpuCb
                .ok_or(THUFUR_NOTIMPL)?;
            let mut args: D3DDDICB_WAITFORSYNCHRONIZATIONOBJECTFROMCPU = core::mem::zeroed();
            args.ObjectCount = 1;
            args.ObjectHandleArray = &object;
            args.FenceValueArray = &value;
            success(callback(self.runtime, &args))
        }
    }
    /// # Safety
    /// The runtime retains this device through destruction of the sync object.
    pub(in crate::bindings) unsafe fn create_fence(
        &self,
    ) -> Result<(u32, *mut AtomicU64), HRESULT> {
        // SAFETY: Monitored fence mappings are aligned 64-bit OS atomic values.
        unsafe {
            let callback = (*self.callbacks)
                .pfnCreateSynchronizationObject2Cb
                .ok_or(THUFUR_NOTIMPL)?;
            let mut args: D3DDDICB_CREATESYNCHRONIZATIONOBJECT2 = core::mem::zeroed();
            args.Info.Type = _D3DDDI_SYNCHRONIZATIONOBJECT_TYPE_D3DDDI_MONITORED_FENCE;
            // Signals and waits use software packets; this fence needs no GPU VA.
            args.Info
                .Flags
                .__bindgen_anon_1
                .__bindgen_anon_1
                .set_NoGPUAccess(1);
            args.Info.__bindgen_anon_1.MonitoredFence.EngineAffinity = 1;
            success(callback(self.runtime, &mut args))?;
            let address = args
                .Info
                .__bindgen_anon_1
                .MonitoredFence
                .FenceValueCPUVirtualAddress
                .cast::<AtomicU64>();
            if args.hSyncObject == 0
                || address.is_null()
                || !address.is_aligned()
                || (*address).load(Ordering::Acquire) != 0
            {
                if args.hSyncObject != 0 {
                    self.destroy_fence(args.hSyncObject)?;
                }
                return Err(THUFUR_FAIL);
            }
            Ok((args.hSyncObject, address))
        }
    }
    /// # Safety
    /// The command allocation is resident and immutable through the new fence.
    pub(super) unsafe fn submit(
        &self,
        address: u64,
        bytes: usize,
        primaries: &[u32],
        object: u32,
        value: u64,
    ) -> Result<(), HRESULT> {
        // SAFETY: The runtime copies both submissions; software fence signaling
        // is ordered after the DMA completion by the WDDM scheduler.
        unsafe {
            let submit = (*self.callbacks).pfnSubmitCommandCb.ok_or(THUFUR_NOTIMPL)?;
            if (*self.callbacks)
                .pfnSignalSynchronizationObjectFromGpuCb
                .is_none()
            {
                return Err(THUFUR_NOTIMPL);
            }
            let mut args: D3DDDICB_SUBMITCOMMAND = core::mem::zeroed();
            args.Commands = address;
            args.CommandLength = bytes as u32;
            args.BroadcastContextCount = 1;
            args.BroadcastContext[0] = self.context;
            if primaries.len() > args.WrittenPrimaries.len() {
                return Err(THUFUR_INVALIDARG);
            }
            args.NumPrimaries = primaries.len() as u32;
            args.WrittenPrimaries[..primaries.len()].copy_from_slice(primaries);
            core::sync::atomic::fence(Ordering::Release);
            success(submit(self.runtime, &args))?;
            self.signal(object, value)
        }
    }
    /// # Safety
    /// This context and monitored fence remain live until scheduler retirement.
    pub(in crate::bindings) unsafe fn signal(
        &self,
        object: u32,
        value: u64,
    ) -> Result<(), HRESULT> {
        // SAFETY: A signal orders after earlier DMA, paging waits and presents
        // on this context, including when there is no new command allocation.
        unsafe {
            let signal = (*self.callbacks)
                .pfnSignalSynchronizationObjectFromGpuCb
                .ok_or(THUFUR_NOTIMPL)?;
            let mut args: D3DDDICB_SIGNALSYNCHRONIZATIONOBJECTFROMGPU = core::mem::zeroed();
            args.hContext = self.context;
            args.ObjectCount = 1;
            args.ObjectHandleArray = &object;
            args.__bindgen_anon_1.MonitoredFenceValueArray = &value;
            success(signal(self.runtime, &args))
        }
    }
    /// # Safety
    /// All uses of these allocations have retired before dropping residency.
    pub(in crate::bindings) unsafe fn evict(&self, allocations: &[u32]) -> Result<(), HRESULT> {
        if allocations.is_empty() {
            return Ok(());
        }
        // SAFETY: The callback copies this live list before returning.
        unsafe {
            let callback = (*self.callbacks).pfnEvictCb.ok_or(THUFUR_NOTIMPL)?;
            let mut args: D3DDDICB_EVICT = core::mem::zeroed();
            args.NumAllocations = allocations.len() as u32;
            args.AllocationList = allocations.as_ptr();
            // Retire the lease while letting VidMm keep reusable contents in
            // the segment until pressure requires their actual eviction.
            args.Flags
                .__bindgen_anon_1
                .__bindgen_anon_1
                .set_EvictOnlyIfNecessary(1);
            success(callback(self.runtime, &mut args))
        }
    }
    /// # Safety
    /// No context can access this address range after the free request.
    pub(in crate::bindings) unsafe fn free_address(
        &self,
        address: u64,
        bytes: u64,
    ) -> Result<(), HRESULT> {
        // SAFETY: This exact range was obtained from MapGpuVirtualAddressCb.
        unsafe {
            let callback = (*self.callbacks)
                .pfnFreeGpuVirtualAddressCb
                .ok_or(THUFUR_NOTIMPL)?;
            success(callback(
                self.runtime,
                &D3DDDICB_FREEGPUVIRTUALADDRESS {
                    BaseAddress: address,
                    Size: bytes,
                },
            ))
        }
    }
    /// # Safety
    /// The resource's allocations have no outstanding CPU or GPU access.
    #[cfg(target_pointer_width = "64")]
    pub(in crate::bindings) unsafe fn free_resource(
        &self,
        resource: HANDLE,
    ) -> Result<(), HRESULT> {
        // SAFETY: OS ownership outlives this deallocation callback.
        unsafe {
            let deallocate = (*self.callbacks).pfnDeallocate2Cb.ok_or(THUFUR_NOTIMPL)?;
            let mut args: D3DDDICB_DEALLOCATE2 = core::mem::zeroed();
            args.hResource = resource;
            success(deallocate(self.runtime, &args))
        }
    }
    /// # Safety
    /// The allocation has no outstanding CPU or GPU access.
    pub(in crate::bindings) unsafe fn free_allocation(
        &self,
        allocation: u32,
        locked: bool,
    ) -> Result<(), HRESULT> {
        // SAFETY: OS ownership outlives these unlock/deallocation callbacks.
        unsafe {
            if locked {
                self.unlock(allocation)?;
            }
            let deallocate = (*self.callbacks).pfnDeallocateCb.ok_or(THUFUR_NOTIMPL)?;
            success(deallocate(
                self.runtime,
                &D3DDDICB_DEALLOCATE {
                    hResource: ptr::null_mut(),
                    NumAllocations: 1,
                    HandleList: &allocation,
                },
            ))
        }
    }
    /// # Safety
    /// The render context has retired all waits/signals referencing this object.
    pub(in crate::bindings) unsafe fn destroy_fence(&self, object: u32) -> Result<(), HRESULT> {
        // SAFETY: The handle was returned by this device's creation callback.
        unsafe {
            let callback = (*self.callbacks)
                .pfnDestroySynchronizationObjectCb
                .ok_or(THUFUR_NOTIMPL)?;
            success(callback(
                self.runtime,
                &D3DDDICB_DESTROYSYNCHRONIZATIONOBJECT {
                    hSyncObject: object,
                },
            ))
        }
    }
}
