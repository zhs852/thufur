#include "kmt-workload.h"
#include <shellapi.h>

static HMODULE gdi;
#define KMT(name) load<decltype(&D3DKMT##name)>(gdi, "D3DKMT" #name)
static constexpr UINT64 chunk = 64ull << 20;

static void wait_paging(D3DKMT_HANDLE device, D3DKMT_HANDLE object,
                        UINT64 value)
{
    D3DKMT_WAITFORSYNCHRONIZATIONOBJECTFROMCPU wait = {};
    wait.hDevice = device;
    wait.ObjectCount = 1;
    wait.ObjectHandleArray = &object;
    wait.FenceValueArray = &value;
    wait.hAsyncEvent = CreateEventW(nullptr, TRUE, FALSE, nullptr);
    check(wait.hAsyncEvent != nullptr);
    status("wait-submit", KMT(WaitForSynchronizationObjectFromCpu)(&wait));
    DWORD result = WaitForSingleObject(wait.hAsyncEvent, 30000);
    CloseHandle(wait.hAsyncEvent);
    check(result == WAIT_OBJECT_0);
    record("paging-fence", value);
}

static void contents(D3DKMT_HANDLE device, D3DKMT_HANDLE allocation, UINT index,
                     UINT64 bytes, bool write)
{
    D3DKMT_LOCK2 lock = {};
    lock.hDevice = device;
    lock.hAllocation = allocation;
    status("lock", KMT(Lock2)(&lock));
    auto *words = static_cast<volatile UINT *>(lock.pData);
    // Distinct markers at both ends of every system page catch lost pages,
    // swapped allocations and partial paging transfers without a large shader.
    for (UINT page = 0; page < bytes / 4096; page++) {
        UINT first = 0x5a000000u ^ (index << 16) ^ page;
        UINT last = ~first;
        if (write) {
            words[page * 1024] = first;
            words[page * 1024 + 1023] = last;
        } else if (words[page * 1024] != first ||
                   words[page * 1024 + 1023] != last) {
            record("bad-allocation", index);
            record("bad-page", page);
            ExitProcess(1);
        }
    }
    D3DKMT_UNLOCK2 unlock = {device, allocation};
    status("unlock", KMT(Unlock2)(&unlock));
}

extern "C" void mainCRTStartup()
{
    gdi = LoadLibraryW(L"gdi32.dll");
    check(gdi != nullptr);
    D3DKMT_HANDLE adapter = open_adapter(gdi);
    D3DKMT_SEGMENTSIZEINFO sizes = {};
    D3DKMT_QUERYADAPTERINFO query = {};
    query.hAdapter = adapter;
    query.Type = KMTQAITYPE_GETSEGMENTSIZE;
    query.pPrivateDriverData = &sizes;
    query.PrivateDriverDataSize = sizeof(sizes);
    status("segment-size", KMT(QueryAdapterInfo)(&query));
    UINT64 segment =
        sizes.DedicatedVideoMemorySize + sizes.DedicatedSystemMemorySize;
    record("segment-bytes", segment);
    // This focused workload runs in the documented 3 GiB graphics test VM.
    check(segment >= 1ull << 30 && segment <= 4ull << 30);
    HMODULE shell = LoadLibraryW(L"shell32.dll");
    check(shell != nullptr);
    auto parse =
        load<decltype(&CommandLineToArgvW)>(shell, "CommandLineToArgvW");
    int argumentsCount = 0;
    wchar_t **arguments = parse(GetCommandLineW(), &argumentsCount);
    check(arguments != nullptr && argumentsCount >= 1 && argumentsCount <= 2);
    const bool mixed = argumentsCount == 2 && lstrcmpW(arguments[1], L"m") == 0;
    const bool explicitEviction =
        argumentsCount == 2 && lstrcmpW(arguments[1], L"s") == 0;
    check(argumentsCount == 1 || mixed || explicitEviction);
    LocalFree(arguments);
    FreeLibrary(shell);
    const UINT64 pattern[] = {4096,  65536,        1ull << 20, 8ull << 20,
                              chunk, 256ull << 20, chunk};
    UINT64 bytes[128] = {}, committed = 0;
    const UINT64 target =
        explicitEviction ? 8 * 65536
                         : (segment + segment * 15 / 100 + 65535) & ~65535ull;
    UINT count = 0;
    while (committed < target) {
        check(count < ARRAYSIZE(bytes));
        UINT64 size = explicitEviction ? 65536
                      : mixed          ? pattern[count % ARRAYSIZE(pattern)]
                                       : chunk;
        if (mixed && ((size + 65535) & ~65535ull) > target - committed) {
            size = target - committed;
        }
        bytes[count++] = size;
        committed += (size + 65535) & ~65535ull;
    }
    check(count >= 8);
    record("mixed-sizes", mixed);
    record("explicit-eviction", explicitEviction);
    record("committed-bytes", committed);
    D3DKMT_QUERYVIDEOMEMORYINFO budget = {};
    budget.hAdapter = adapter;
    budget.MemorySegmentGroup = D3DKMT_MEMORY_SEGMENT_GROUP_LOCAL;
    status("budget", KMT(QueryVideoMemoryInfo)(&budget));
    record("budget-bytes", budget.Budget);
    D3DKMT_CREATEDEVICE d = {};
    d.hAdapter = adapter;
    status("device", KMT(CreateDevice)(&d));
    D3DKMT_CREATEPAGINGQUEUE queue = {};
    queue.hDevice = d.hDevice;
    queue.Priority = D3DDDI_PAGINGQUEUE_PRIORITY_NORMAL;
    status("paging-queue", KMT(CreatePagingQueue)(&queue));
    D3DKMT_HANDLE allocations[ARRAYSIZE(bytes)] = {};
    D3DGPU_VIRTUAL_ADDRESS addresses[8] = {};
    const UINT held = explicitEviction ? 4 : 8;
    for (UINT pass = 0; pass < 2; pass++) {
        if (pass == 1) {
            // Keep the newest allocations resident while the oldest return.
            // Their reused physical ranges force earlier victims to relocate.
            D3DDDI_MAKERESIDENT blockers = {};
            blockers.hPagingQueue = queue.hPagingQueue;
            blockers.NumAllocations = held;
            blockers.AllocationList = allocations + count - held;
            status("hold-newest", KMT(MakeResident)(&blockers));
            wait_paging(d.hDevice, queue.hSyncObject,
                        blockers.PagingFenceValue);
        }
        for (UINT n = 0; n < count; n++) {
            UINT index = n;
            record("allocation-index", index);
            record("allocation-bytes", bytes[index]);
            if (pass == 0) {
                Description description = {1, bytes[index], 0, 0, 0, 0, 0, 0};
                D3DDDI_ALLOCATIONINFO2 info = {};
                info.pPrivateDriverData = &description;
                info.PrivateDriverDataSize = sizeof(description);
                D3DKMT_CREATEALLOCATION a = {};
                a.hDevice = d.hDevice;
                a.NumAllocations = 1;
                a.pAllocationInfo2 = &info;
                status("allocation", KMT(CreateAllocation2)(&a));
                allocations[index] = info.hAllocation;
            }
            D3DDDI_MAKERESIDENT resident = {};
            resident.hPagingQueue = queue.hPagingQueue;
            resident.NumAllocations = 1;
            resident.AllocationList = &allocations[index];
            status("resident", KMT(MakeResident)(&resident));
            wait_paging(d.hDevice, queue.hSyncObject,
                        resident.PagingFenceValue);
            contents(d.hDevice, allocations[index], index, bytes[index],
                     pass == 0);
            if (explicitEviction) {
                if (pass == 0) {
                    D3DDDI_MAPGPUVIRTUALADDRESS map = {};
                    map.hPagingQueue = queue.hPagingQueue;
                    map.hAllocation = allocations[index];
                    map.SizeInPages = bytes[index] / 4096;
                    map.Protection.Write = 1;
                    status("map-address", KMT(MapGpuVirtualAddress)(&map));
                    wait_paging(d.hDevice, queue.hSyncObject,
                                map.PagingFenceValue);
                    check(map.VirtualAddress != 0);
                    addresses[index] = map.VirtualAddress;
                } else {
                    D3DKMT_FREEGPUVIRTUALADDRESS address = {
                        adapter, addresses[index], bytes[index]};
                    status("free-address",
                           KMT(FreeGpuVirtualAddress)(&address));
                }
            }
            D3DKMT_EVICT evict = {};
            evict.hDevice = d.hDevice;
            evict.NumAllocations = 1;
            evict.AllocationList = &allocations[index];
            // The small case requests eviction without exhausting the segment;
            // the overcommit cases let later allocations reclaim the space.
            evict.Flags.EvictOnlyIfNecessary = !explicitEviction;
            status("evict", KMT(Evict)(&evict));
        }
        status("usage", KMT(QueryVideoMemoryInfo)(&budget));
        record("local-usage", budget.CurrentUsage);
        record("pass-complete", pass);
    }
    D3DKMT_EVICT release = {};
    release.hDevice = d.hDevice;
    release.NumAllocations = held;
    release.AllocationList = allocations + count - held;
    status("release-newest", KMT(Evict)(&release));
    D3DKMT_DESTROYALLOCATION2 a = {};
    a.hDevice = d.hDevice;
    a.phAllocationList = allocations;
    a.AllocationCount = count;
    status("destroy-allocations", KMT(DestroyAllocation2)(&a));
    D3DDDI_DESTROYPAGINGQUEUE q = {queue.hPagingQueue};
    status("destroy-queue", KMT(DestroyPagingQueue)(&q));
    D3DKMT_DESTROYDEVICE device = {d.hDevice};
    status("destroy-device", KMT(DestroyDevice)(&device));
    D3DKMT_CLOSEADAPTER close = {adapter};
    status("close", KMT(CloseAdapter)(&close));
    FreeLibrary(gdi);
    record(explicitEviction ? "eviction-preserved" : "overcommit-preserved", 1);
    ExitProcess(0);
}
