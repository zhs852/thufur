#pragma once
#include <Windows.h>
typedef LONG NTSTATUS;
#include <d3dkmthk.h>

extern "C" int _fltused = 0;
extern "C" void *memset(void *p, int value, size_t bytes)
{
    auto *data = static_cast<unsigned char *>(p);
    while (bytes--) {
        *data++ = static_cast<unsigned char>(value);
    }
    return p;
}
extern "C" void *memcpy(void *out, const void *in, size_t bytes)
{
    auto *dst = static_cast<unsigned char *>(out);
    auto *src = static_cast<const unsigned char *>(in);
    while (bytes--) {
        *dst++ = *src++;
    }
    return out;
}
static void check(bool valid, const char *file = __builtin_FILE(),
                  unsigned line = __builtin_LINE())
{
    if (!valid) {
        char text[256];
        DWORD written;
        int count = wsprintfA(text, "Check failed: %s:%u\r\n", file, line);
        WriteFile(GetStdHandle(STD_ERROR_HANDLE), text, count, &written,
                  nullptr);
        ExitProcess(1);
    }
}
static void record(const char *name, unsigned long long value)
{
    char text[128];
    DWORD written;
    int count = wsprintfA(text, "%s,%I64u\r\n", name, value);
    WriteFile(GetStdHandle(STD_OUTPUT_HANDLE), text, count, &written, nullptr);
}
static void status(const char *name, NTSTATUS result)
{
    record(name, static_cast<ULONG>(result));
    check(result >= 0);
}
template <typename T> static T load(HMODULE module, const char *name)
{
    auto address = GetProcAddress(module, name);
    check(address != nullptr);
    return reinterpret_cast<T>(address);
}

// Driver-private metadata from protocol/src/allocation.rs, not a device packet.
#pragma pack(push, 1)
struct Description {
    UINT flags;
    UINT64 bytes;
    UINT width, height, format, pitch, numerator, denominator;
};
struct ResourceDescription {
    Description allocation;
    UINT mob, surface, flags, format, levels;
    UINT width, height, depth, layers, pitch;
    UINT samples = 1;
    UINT samplePattern = 0;
    UINT flagsHigh = 0;
    UINT bufferStride = 0;
};
#pragma pack(pop)
static_assert(sizeof(Description) == 36, "allocation metadata layout");
static_assert(sizeof(ResourceDescription) == 92,
              "UMD resource metadata layout");

static D3DKMT_HANDLE open_adapter(HMODULE gdi,
                                  D3DKMT_ADAPTERINFO *selectedInfo = nullptr)
{
    auto enumerate =
        load<decltype(&D3DKMTEnumAdapters2)>(gdi, "D3DKMTEnumAdapters2");
    auto query =
        load<decltype(&D3DKMTQueryAdapterInfo)>(gdi, "D3DKMTQueryAdapterInfo");
    auto close = load<decltype(&D3DKMTCloseAdapter)>(gdi, "D3DKMTCloseAdapter");
    D3DKMT_ADAPTERINFO adapters[16] = {};
    D3DKMT_ENUMADAPTERS2 enumeration = {16, adapters};
    status("enumerate", enumerate(&enumeration));
    D3DKMT_HANDLE selected = 0;
    for (UINT i = 0; i < enumeration.NumAdapters; i++) {
        D3DKMT_QUERY_DEVICE_IDS ids = {};
        D3DKMT_QUERYADAPTERINFO info = {};
        info.hAdapter = adapters[i].hAdapter;
        info.Type = KMTQAITYPE_PHYSICALADAPTERDEVICEIDS;
        info.pPrivateDriverData = &ids;
        info.PrivateDriverDataSize = sizeof(ids);
        D3DKMT_DRIVERVERSION version = {};
        bool match = query(&info) >= 0 && ids.DeviceIds.VendorID == 0x5448 &&
                     ids.DeviceIds.DeviceID == 0x0406;
        if (match) {
            info.Type = KMTQAITYPE_DRIVERVERSION;
            info.pPrivateDriverData = &version;
            info.PrivateDriverDataSize = sizeof(version);
            status("driver-version", query(&info));
            match = version == KMT_DRIVERVERSION_WDDM_2_0;
        }
        if (match) {
            check(selected == 0);
            selected = info.hAdapter;
            if (selectedInfo != nullptr) {
                *selectedInfo = adapters[i];
            }
            record("sources", adapters[i].NumOfSources);
        } else {
            D3DKMT_CLOSEADAPTER args = {info.hAdapter};
            status("close", close(&args));
        }
    }
    check(selected != 0);
    return selected;
}
