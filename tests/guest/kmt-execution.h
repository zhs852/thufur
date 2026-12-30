#pragma once
#include "kmt-workload.h"
#include "thufur/protocol-registers.h"
#include <intsafe.h>

static HMODULE gdi;
#define KMT(name) load<decltype(&D3DKMT##name)>(gdi, "D3DKMT" #name)

static void wait_cpu(D3DKMT_HANDLE device, D3DKMT_HANDLE object, UINT64 value)
{
    D3DKMT_WAITFORSYNCHRONIZATIONOBJECTFROMCPU args = {};
    args.hDevice = device;
    args.ObjectCount = 1;
    args.ObjectHandleArray = &object;
    args.FenceValueArray = &value;
    args.hAsyncEvent = CreateEventW(nullptr, TRUE, FALSE, nullptr);
    check(args.hAsyncEvent != nullptr);
    status("wait-cpu", KMT(WaitForSynchronizationObjectFromCpu)(&args));
    DWORD result = WaitForSingleObject(args.hAsyncEvent, 10000);
    CloseHandle(args.hAsyncEvent);
    record("wait-result", result);
    check(result == WAIT_OBJECT_0);
}

struct Device {
    D3DKMT_HANDLE adapter, device, context, queue, paging, allocation, fence;
    D3DGPU_VIRTUAL_ADDRESS address;
    volatile UINT64 *value;

    void create(D3DKMT_HANDLE selected)
    {
        adapter = selected;
        D3DKMT_CREATEDEVICE d = {};
        d.hAdapter = adapter;
        status("device", KMT(CreateDevice)(&d));
        device = d.hDevice;
        D3DKMT_CREATECONTEXTVIRTUAL c = {};
        c.hDevice = device;
        c.EngineAffinity = 1;
        status("context", KMT(CreateContextVirtual)(&c));
        context = c.hContext;
        D3DKMT_CREATEPAGINGQUEUE q = {};
        q.hDevice = device;
        q.Priority = D3DDDI_PAGINGQUEUE_PRIORITY_NORMAL;
        status("paging-queue", KMT(CreatePagingQueue)(&q));
        queue = q.hPagingQueue;
        paging = q.hSyncObject;
        Description description = {1, 65536, 0, 0, 0, 0, 0, 0};
        D3DDDI_ALLOCATIONINFO2 info = {};
        info.pPrivateDriverData = &description;
        info.PrivateDriverDataSize = sizeof(description);
        D3DKMT_CREATEALLOCATION a = {};
        a.hDevice = device;
        a.NumAllocations = 1;
        a.pAllocationInfo2 = &info;
        status("allocation", KMT(CreateAllocation2)(&a));
        allocation = info.hAllocation;
        D3DDDI_MAKERESIDENT resident = {};
        resident.hPagingQueue = queue;
        resident.NumAllocations = 1;
        resident.AllocationList = &allocation;
        status("resident", KMT(MakeResident)(&resident));
        wait_cpu(device, paging, resident.PagingFenceValue);
        D3DDDI_MAPGPUVIRTUALADDRESS map = {};
        map.hPagingQueue = queue;
        map.hAllocation = allocation;
        map.SizeInPages = 16;
        map.Protection.Write = 1;
        map.Protection.Execute = 1;
        status("map", KMT(MapGpuVirtualAddress)(&map));
        address = map.VirtualAddress;
        record("gpu-address", address);
        wait_cpu(device, paging, map.PagingFenceValue);
        D3DKMT_CREATESYNCHRONIZATIONOBJECT2 sync = {};
        sync.hDevice = device;
        sync.Info.Type = D3DDDI_MONITORED_FENCE;
        sync.Info.MonitoredFence.EngineAffinity = 1;
        status("monitored-fence", KMT(CreateSynchronizationObject2)(&sync));
        fence = sync.hSyncObject;
        value = static_cast<volatile UINT64 *>(
            sync.Info.MonitoredFence.FenceValueCPUVirtualAddress);
        check(value != nullptr && (reinterpret_cast<UINT_PTR>(value) & 7) == 0);
        check(*value == 0);
    }

    void packet(const UINT *words, UINT bytes)
    {
        // Retire this submission before reusing the command allocation.
        check(bytes <= 65536 && (bytes & 3) == 0);
        D3DKMT_LOCK2 lock = {};
        lock.hDevice = device;
        lock.hAllocation = allocation;
        status("lock-dma", KMT(Lock2)(&lock));
        memcpy(lock.pData, words, bytes);
        D3DKMT_UNLOCK2 unlock = {device, allocation};
        status("unlock-dma", KMT(Unlock2)(&unlock));
        D3DDDI_MAKERESIDENT resident = {};
        resident.hPagingQueue = queue;
        resident.NumAllocations = 1;
        resident.AllocationList = &allocation;
        status("resident-dma", KMT(MakeResident)(&resident));
        wait_cpu(device, paging, resident.PagingFenceValue);
        D3DKMT_SUBMITCOMMAND args = {};
        args.Commands = address;
        args.CommandLength = bytes;
        args.BroadcastContextCount = 1;
        args.BroadcastContext[0] = context;
        status("submit-packet", KMT(SubmitCommand)(&args));
    }

    UINT native_context() const
    {
        UINT query[] = {'T' | 'h' << 8 | 'C' << 16 | 'x' << 24, UINT_MAX};
        D3DKMT_ESCAPE escape = {};
        escape.hAdapter = adapter;
        escape.hDevice = device;
        escape.hContext = context;
        escape.Type = D3DKMT_ESCAPE_DRIVERPRIVATE;
        escape.pPrivateDriverData = query;
        escape.PrivateDriverDataSize = sizeof(query);
        status("query-native-context", KMT(Escape)(&escape));
        check(query[1] != UINT_MAX);
        return query[1];
    }

    void expect_fault(UINT reason = THUFUR_EXT_FAULT_COMMAND)
    {
        D3DKMT_GETDEVICESTATE state = {};
        state.hDevice = device;
        state.StateType = D3DKMT_DEVICESTATE_EXECUTION;
        ULONGLONG deadline = GetTickCount64() + 10000;
        do {
            status("execution", KMT(GetDeviceState)(&state));
            if (state.ExecutionState != D3DKMT_DEVICEEXECUTION_ACTIVE) {
                break;
            }
            Sleep(10);
        } while (GetTickCount64() < deadline);
        record("failed-execution-state", state.ExecutionState);
        check(state.ExecutionState ==
              D3DKMT_DEVICEEXECUTION_ERROR_DMAPAGEFAULT);
        state.StateType = D3DKMT_DEVICESTATE_PAGE_FAULT;
        status("page-fault", KMT(GetDeviceState)(&state));
        check(state.PageFaultState.FaultErrorCode.IsDeviceSpecificCode &&
              state.PageFaultState.FaultErrorCode.DeviceSpecificCode == reason);
    }

    void signal(UINT64 next)
    {
        D3DKMT_SIGNALSYNCHRONIZATIONOBJECTFROMGPU args = {};
        args.hContext = context;
        args.ObjectCount = 1;
        args.ObjectHandleArray = &fence;
        args.MonitoredFenceValueArray = &next;
        status("signal-gpu", KMT(SignalSynchronizationObjectFromGpu)(&args));
    }

    void wait(UINT64 next)
    {
        wait_cpu(device, fence, next);
        record("fence-value", *value);
        check(*value == next);
    }

    void destroy_context()
    {
        if (context) {
            D3DKMT_DESTROYCONTEXT c = {context};
            status("destroy-context", KMT(DestroyContext)(&c));
            context = 0;
        }
    }

    void destroy()
    {
        destroy_context();
        D3DKMT_FREEGPUVIRTUALADDRESS va = {adapter, address, 65536};
        status("free-va", KMT(FreeGpuVirtualAddress)(&va));
        D3DKMT_DESTROYSYNCHRONIZATIONOBJECT sync = {fence};
        status("destroy-fence", KMT(DestroySynchronizationObject)(&sync));
        D3DKMT_DESTROYALLOCATION2 a = {};
        a.hDevice = device;
        a.phAllocationList = &allocation;
        a.AllocationCount = 1;
        status("destroy-allocation", KMT(DestroyAllocation2)(&a));
        D3DDDI_DESTROYPAGINGQUEUE q = {queue};
        status("destroy-queue", KMT(DestroyPagingQueue)(&q));
        D3DKMT_DESTROYDEVICE d = {device};
        status("destroy-device", KMT(DestroyDevice)(&d));
    }
};
