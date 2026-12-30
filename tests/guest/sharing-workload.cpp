#include "kmt-sampling.h"
#include <winternl.h>

struct Shared {
    HANDLE share, readOnly;
    ResourceDescription description;
    DWORD parent;
};

static void close_resource(const Device &device, D3DKMT_HANDLE resource)
{
    D3DKMT_DESTROYALLOCATION2 args = {};
    args.hDevice = device.device;
    args.hResource = resource;
    status("close-resource", KMT(DestroyAllocation2)(&args));
}

static void access(Device &device, const Shared &shared, bool granted)
{
    // FENCE_GB_MOB writes one independently expected word. UPDATE_GB_SURFACE
    // additionally checks the surface permission, including cached realization.
    const UINT fence[] = {1133, 12, 0x55667788, shared.description.mob, 0};
    const UINT update[] = {1102, 4, shared.description.surface};
    device.packet(fence, sizeof(fence));
    if (granted) {
        device.signal(1);
        device.wait(1);
        device.packet(update, sizeof(update));
        device.signal(2);
        device.wait(2);
    } else {
        device.expect_fault(THUFUR_EXT_FAULT_MEMORY);
    }
}

static void read_only(D3DKMT_HANDLE adapter, const Shared &shared, UINT first)
{
    Device reader = {};
    reader.create(adapter);
    ResourceDescription staging = shared.description;
    staging.allocation.flags = 1;
    staging.mob = staging.surface = UINT_MAX;
    D3DDDI_ALLOCATIONINFO2 info = {};
    info.pPrivateDriverData = &staging;
    info.PrivateDriverDataSize = sizeof(staging);
    D3DKMT_CREATEALLOCATION create = {};
    create.hDevice = reader.device;
    create.NumAllocations = 1;
    create.pAllocationInfo2 = &info;
    status("create-peer-staging", KMT(CreateAllocation2)(&create));
    D3DDDI_MAKERESIDENT resident = {};
    resident.hPagingQueue = reader.queue;
    resident.NumAllocations = 1;
    resident.AllocationList = &info.hAllocation;
    status("resident-peer-staging", KMT(MakeResident)(&resident));
    wait_cpu(reader.device, reader.paging, resident.PagingFenceValue);
    Sampling sampling;
    sampling.draw(reader, shared.description.surface, staging.surface, 13, 3);
    D3DKMT_LOCK2 lock = {};
    lock.hDevice = reader.device;
    lock.hAllocation = info.hAllocation;
    status("read-sampled-staging", KMT(Lock2)(&lock));
    auto *words = static_cast<const UINT *>(lock.pData);
    for (UINT i = 0; i < 39; i++) {
        if (words[i] != first) {
            record("sample-mismatch", i);
            record("sample-actual", words[i]);
            record("sample-expected", first);
            ExitProcess(1);
        }
    }
    D3DKMT_UNLOCK2 unlock = {reader.device, info.hAllocation};
    status("unlock-sampled-staging", KMT(Unlock2)(&unlock));
    record("read-only-sampled-bytes", 1);
    const UINT copy[] = {
        1244,           8, shared.description.surface, staging.surface, 1104, 4,
        staging.surface};
    reader.packet(copy, sizeof(copy));
    reader.signal(2);
    reader.wait(2);
    status("read-peer-staging", KMT(Lock2)(&lock));
    words = static_cast<const UINT *>(lock.pData);
    for (UINT i = 0; i < 39; i++) {
        check(words[i] == (i == 0 ? first : 0x12340000 + i));
    }
    status("unlock-peer-staging", KMT(Unlock2)(&unlock));
    sampling.reject_clear(reader, shared.description.surface);
    sampling.destroy(reader);
    D3DKMT_DESTROYALLOCATION2 destroy = {};
    destroy.hDevice = reader.device;
    destroy.phAllocationList = &info.hAllocation;
    destroy.AllocationCount = 1;
    status("destroy-peer-staging", KMT(DestroyAllocation2)(&destroy));
    reader.destroy();
    record("read-only-copy-bytes", 1);
}

static void child(const Shared &shared)
{
    check(GetCurrentProcessId() != shared.parent);
    record("peer-process", GetCurrentProcessId());
    D3DKMT_HANDLE adapter = open_adapter(gdi);
    Device denied = {};
    denied.create(adapter);
    access(denied, shared, false);
    denied.destroy();
    Device devices[3] = {};
    D3DKMT_HANDLE resources[3] = {};
    D3DKMT_HANDLE allocations[3] = {};
    for (UINT i = 0; i < 3; i++) {
        devices[i].create(adapter);
        D3DKMT_QUERYRESOURCEINFOFROMNTHANDLE query = {};
        query.hDevice = devices[i].device;
        query.hNtHandle = shared.share;
        status("query-resource", KMT(QueryResourceInfoFromNtHandle)(&query));
        check(query.NumAllocations == 1 && query.PrivateRuntimeDataSize == 0 &&
              query.ResourcePrivateDriverDataSize == 0 &&
              query.TotalPrivateDriverDataSize == sizeof(ResourceDescription));
        ResourceDescription description = {};
        D3DDDI_OPENALLOCATIONINFO2 allocation = {};
        D3DKMT_OPENRESOURCEFROMNTHANDLE open = {};
        open.hDevice = devices[i].device;
        open.hNtHandle = i == 0 ? shared.readOnly : shared.share;
        open.NumAllocations = 1;
        open.pOpenAllocationInfo2 = &allocation;
        open.pTotalPrivateDriverDataBuffer = &description;
        open.TotalPrivateDriverDataBufferSize = sizeof(description);
        status("open-resource", KMT(OpenResourceFromNtHandle)(&open));
        check(description.mob == shared.description.mob &&
              description.surface == shared.description.surface);
        resources[i] = open.hResource;
        allocations[i] = allocation.hAllocation;
        D3DDDI_MAKERESIDENT resident = {};
        resident.hPagingQueue = devices[i].queue;
        resident.NumAllocations = 1;
        resident.AllocationList = &allocations[i];
        status("resident-shared", KMT(MakeResident)(&resident));
        wait_cpu(devices[i].device, devices[i].paging,
                 resident.PagingFenceValue);
        if (i == 0) {
            read_only(adapter, shared, 0x12340000);
        }
    }
    access(devices[1], shared, true);
    close_resource(devices[1], resources[1]);
    devices[1].destroy();
    access(devices[2], shared, true);
    close_resource(devices[2], resources[2]);
    devices[2].destroy();
    read_only(adapter, shared, 0x55667788);
    record("read-only-downgrade", 1);
    close_resource(devices[0], resources[0]);
    access(devices[0], shared, false);
    devices[0].destroy();
    D3DKMT_CLOSEADAPTER close = {adapter};
    status("close-peer-adapter", KMT(CloseAdapter)(&close));
    record("cross-process-grants", 1);
}

extern "C" void mainCRTStartup()
{
    gdi = LoadLibraryW(L"gdi32.dll");
    check(gdi != nullptr);
    const wchar_t *command = GetCommandLineW();
    const wchar_t *last = command + lstrlenW(command);
    while (last != command && last[-1] != L' ') {
        last--;
    }
    if (*last >= L'0' && *last <= L'9') {
        UINT_PTR value = 0;
        while (*last >= L'0' && *last <= L'9') {
            value = value * 10 + static_cast<UINT>(*last++ - L'0');
        }
        HANDLE mapping = reinterpret_cast<HANDLE>(value);
        auto *shared = static_cast<Shared *>(
            MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, 0));
        check(shared != nullptr);
        child(*shared);
        UnmapViewOfFile(shared);
        CloseHandle(mapping);
        ExitProcess(0);
    }
    D3DKMT_HANDLE adapter = open_adapter(gdi);
    Device owner = {};
    owner.create(adapter);
    ResourceDescription description = {{0, 156, 13, 3, 21, 52, 0, 0},
                                       UINT_MAX,
                                       UINT_MAX,
                                       64 | (1 << 12),
                                       2,
                                       1,
                                       13,
                                       3,
                                       1,
                                       0,
                                       52};
    D3DDDI_ALLOCATIONINFO2 info = {};
    info.pPrivateDriverData = &description;
    info.PrivateDriverDataSize = sizeof(description);
    D3DKMT_CREATEALLOCATION create = {};
    create.hDevice = owner.device;
    create.NumAllocations = 1;
    create.pAllocationInfo2 = &info;
    create.Flags.CreateResource = 1;
    create.Flags.CreateShared = 1;
    create.Flags.NtSecuritySharing = 1;
    create.hPrivateRuntimeResourceHandle = &description;
    status("shared-allocation", KMT(CreateAllocation2)(&create));
    check(create.hResource != 0 && description.mob != UINT_MAX &&
          description.surface != UINT_MAX);
    HANDLE sharedHandle = nullptr, readOnly = nullptr;
    OBJECT_ATTRIBUTES attributes = {};
    attributes.Length = sizeof(attributes);
    attributes.Attributes = 2; // OBJ_INHERIT for the peer process.
    status("share-write",
           KMT(ShareObjects)(1, &create.hResource, &attributes,
                             SHARED_ALLOCATION_ALL_ACCESS, &sharedHandle));
    status("share-read", KMT(ShareObjects)(1, &create.hResource, &attributes,
                                           STANDARD_RIGHTS_READ, &readOnly));
    // Shared DEFAULT resources are not CPU-lockable. Check bytes through a
    // separate staging resource, as a D3D client would.
    ResourceDescription staging = description;
    staging.allocation.flags = 1;
    staging.mob = staging.surface = UINT_MAX;
    D3DDDI_ALLOCATIONINFO2 stagingInfo = {};
    stagingInfo.pPrivateDriverData = &staging;
    stagingInfo.PrivateDriverDataSize = sizeof(staging);
    D3DKMT_CREATEALLOCATION stagingCreate = {};
    stagingCreate.hDevice = owner.device;
    stagingCreate.NumAllocations = 1;
    stagingCreate.pAllocationInfo2 = &stagingInfo;
    status("staging-allocation", KMT(CreateAllocation2)(&stagingCreate));
    D3DKMT_LOCK2 lock = {};
    lock.hDevice = owner.device;
    lock.hAllocation = stagingInfo.hAllocation;
    status("initialize-shared", KMT(Lock2)(&lock));
    auto *words = static_cast<volatile UINT *>(lock.pData);
    for (UINT i = 0; i < 39; i++) {
        words[i] = 0x12340000 + i;
    }
    D3DKMT_UNLOCK2 unlock = {owner.device, stagingInfo.hAllocation};
    status("unlock-shared", KMT(Unlock2)(&unlock));
    D3DDDI_MAKERESIDENT resident = {};
    resident.hPagingQueue = owner.queue;
    D3DKMT_HANDLE residentAllocations[] = {info.hAllocation,
                                           stagingInfo.hAllocation};
    resident.NumAllocations = 2;
    resident.AllocationList = residentAllocations;
    status("resident-owner", KMT(MakeResident)(&resident));
    wait_cpu(owner.device, owner.paging, resident.PagingFenceValue);
    const UINT initialize[] = {1102,
                               4,
                               staging.surface,
                               1244,
                               8,
                               staging.surface,
                               description.surface,
                               1104,
                               4,
                               description.surface};
    owner.packet(initialize, sizeof(initialize));
    owner.signal(1);
    owner.wait(1);
    SECURITY_ATTRIBUTES security = {sizeof(security), nullptr, TRUE};
    HANDLE mapping =
        CreateFileMappingW(INVALID_HANDLE_VALUE, &security, PAGE_READWRITE, 0,
                           sizeof(Shared), nullptr);
    check(mapping != nullptr);
    auto *shared =
        static_cast<Shared *>(MapViewOfFile(mapping, FILE_MAP_WRITE, 0, 0, 0));
    check(shared != nullptr);
    *shared = {sharedHandle, readOnly, description, GetCurrentProcessId()};
    wchar_t executable[MAX_PATH], arguments[MAX_PATH + 32];
    check(GetModuleFileNameW(nullptr, executable, MAX_PATH) != 0);
    wsprintfW(arguments, L"\"%s\" %I64u", executable,
              static_cast<UINT64>(reinterpret_cast<UINT_PTR>(mapping)));
    STARTUPINFOW startup = {};
    startup.cb = sizeof(startup);
    startup.dwFlags = STARTF_USESTDHANDLES;
    startup.hStdOutput = GetStdHandle(STD_OUTPUT_HANDLE);
    startup.hStdError = GetStdHandle(STD_ERROR_HANDLE);
    startup.hStdInput = GetStdHandle(STD_INPUT_HANDLE);
    PROCESS_INFORMATION process = {};
    check(CreateProcessW(executable, arguments, nullptr, nullptr, TRUE,
                         CREATE_NO_WINDOW, nullptr, nullptr, &startup,
                         &process));
    DWORD waited = WaitForSingleObject(process.hProcess, 30000);
    DWORD result = 1;
    check(GetExitCodeProcess(process.hProcess, &result));
    record("peer-wait", waited);
    record("peer-exit", result);
    check(waited == WAIT_OBJECT_0 && result == 0);
    CloseHandle(process.hThread);
    CloseHandle(process.hProcess);
    const UINT readback[] = {1244, 8, description.surface, staging.surface,
                             1104, 4, staging.surface};
    owner.packet(readback, sizeof(readback));
    owner.signal(2);
    owner.wait(2);
    status("read-shared", KMT(Lock2)(&lock));
    words = static_cast<volatile UINT *>(lock.pData);
    for (UINT i = 0; i < 39; i++) {
        UINT expected = i == 0 ? 0x55667788 : 0x12340000 + i;
        if (words[i] != expected) {
            record("mismatch-word", i);
            record("actual-word", words[i]);
            record("expected-word", expected);
            ExitProcess(1);
        }
    }
    status("unlock-verified", KMT(Unlock2)(&unlock));
    D3DKMT_DESTROYALLOCATION2 destroyStaging = {};
    destroyStaging.hDevice = owner.device;
    destroyStaging.phAllocationList = &stagingInfo.hAllocation;
    destroyStaging.AllocationCount = 1;
    status("destroy-staging", KMT(DestroyAllocation2)(&destroyStaging));
    close_resource(owner, create.hResource);
    owner.destroy();
    D3DKMT_CLOSEADAPTER close = {adapter};
    status("close", KMT(CloseAdapter)(&close));
    UnmapViewOfFile(shared);
    CloseHandle(mapping);
    CloseHandle(sharedHandle);
    CloseHandle(readOnly);
    record("shared-bytes", 1);
    ExitProcess(0);
}
