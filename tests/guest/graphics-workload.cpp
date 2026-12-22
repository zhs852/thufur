// Native D3D9/10/11 API workloads. Clear colors identify presented frames.
#include <Windows.h>
#include <d3d9.h>
#include <d3d11.h>
#include <d3dcompiler.h>
#include <dxgi1_4.h>
#include <shellapi.h>

extern "C" int _fltused = 0;
extern "C" void *memset(void *p, int c, size_t n)
{
    auto *bytes = static_cast<unsigned char *>(p);
    while (n--) {
        *bytes++ = static_cast<unsigned char>(c);
    }
    return p;
}
extern "C" void *memcpy(void *dst, const void *src, size_t n)
{
    auto *out = static_cast<unsigned char *>(dst);
    auto *in = static_cast<const unsigned char *>(src);
    while (n--) {
        *out++ = *in++;
    }
    return dst;
}

static void record(const char *kind, unsigned frame, long long before,
                   long long after, HRESULT result)
{
    char text[192];
    int count = wsprintfA(text, "%s,%u,%I64d,%I64d,%08x\r\n", kind, frame,
                          before, after, static_cast<unsigned>(result));
    DWORD written;
    WriteFile(GetStdHandle(STD_OUTPUT_HANDLE), text, count, &written, nullptr);
}
static void require_at(HRESULT result, const char *file, unsigned line)
{
    if (FAILED(result)) {
        record("error", line, 0, 0, result);
        DWORD written;
        WriteFile(GetStdHandle(STD_OUTPUT_HANDLE), file, lstrlenA(file),
                  &written, nullptr);
        WriteFile(GetStdHandle(STD_OUTPUT_HANDLE), "\r\n", 2, &written,
                  nullptr);
        ExitProcess(1);
    }
}
#define require(result) require_at((result), __FILE__, __LINE__)

static HRESULT create_device11(bool warp, D3D_FEATURE_LEVEL level,
                               ID3D11Device **device,
                               ID3D11DeviceContext **context,
                               D3D_FEATURE_LEVEL *actual = nullptr)
{
    return D3D11CreateDevice(
        nullptr, warp ? D3D_DRIVER_TYPE_WARP : D3D_DRIVER_TYPE_HARDWARE,
        nullptr, 0, &level, 1, D3D11_SDK_VERSION, device, actual, context);
}

struct ReadbackTarget {
    ID3D11Texture2D *texture;
    ID3D11RenderTargetView *view;
    ID3D11Texture2D *staging;
};

static ReadbackTarget readback_target(ID3D11Device *device, UINT width,
                                      UINT height, DXGI_FORMAT format)
{
    D3D11_TEXTURE2D_DESC desc = {};
    desc.Width = width;
    desc.Height = height;
    desc.MipLevels = desc.ArraySize = desc.SampleDesc.Count = 1;
    desc.Format = format;
    desc.BindFlags = D3D11_BIND_RENDER_TARGET;
    ReadbackTarget target = {};
    require(device->CreateTexture2D(&desc, nullptr, &target.texture));
    require(
        device->CreateRenderTargetView(target.texture, nullptr, &target.view));
    desc.Usage = D3D11_USAGE_STAGING;
    desc.BindFlags = 0;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    require(device->CreateTexture2D(&desc, nullptr, &target.staging));
    return target;
}

static ID3DBlob *compile_shader(const char *source, SIZE_T bytes,
                                const char *entry, const char *profile,
                                UINT flags = 0)
{
    ID3DBlob *code = nullptr, *errors = nullptr;
    HRESULT result = D3DCompile(source, bytes, nullptr, nullptr, nullptr, entry,
                                profile, flags, 0, &code, &errors);
    if (FAILED(result) && errors) {
        DWORD written;
        WriteFile(GetStdHandle(STD_ERROR_HANDLE), errors->GetBufferPointer(),
                  static_cast<DWORD>(errors->GetBufferSize()), &written,
                  nullptr);
    }
    if (errors) {
        errors->Release();
    }
    require(result);
    return code;
}

static ID3D11VertexShader *vertex_shader(ID3D11Device *device,
                                         const char *source, SIZE_T bytes,
                                         const char *entry, const char *profile)
{
    ID3DBlob *code = compile_shader(source, bytes, entry, profile);
    ID3D11VertexShader *shader = nullptr;
    require(device->CreateVertexShader(
        code->GetBufferPointer(), code->GetBufferSize(), nullptr, &shader));
    code->Release();
    return shader;
}

static ID3D11PixelShader *pixel_shader(ID3D11Device *device, const char *source,
                                       SIZE_T bytes, const char *entry,
                                       const char *profile, UINT flags = 0)
{
    ID3DBlob *code = compile_shader(source, bytes, entry, profile, flags);
    ID3D11PixelShader *shader = nullptr;
    require(device->CreatePixelShader(code->GetBufferPointer(),
                                      code->GetBufferSize(), nullptr, &shader));
    code->Release();
    return shader;
}

#include "graphics-regions.h"
static long long now()
{
    LARGE_INTEGER value;
    QueryPerformanceCounter(&value);
    return value.QuadPart;
}
static void messages();
static void wait_external_event(HANDLE event)
{
    ULONGLONG deadline = GetTickCount64() + 3600000;
    for (;;) {
        DWORD ready =
            MsgWaitForMultipleObjects(1, &event, FALSE, 1000, QS_ALLINPUT);
        if (ready == WAIT_OBJECT_0) {
            return;
        }
        require(ready == WAIT_TIMEOUT || ready == WAIT_OBJECT_0 + 1 ? S_OK
                                                                    : E_FAIL);
        messages();
        require(GetTickCount64() < deadline ? S_OK : E_FAIL);
    }
}
#include "graphics-buffers.h"
#include "graphics-bindings.h"
#include "graphics-execution.h"
#include "graphics-depth.h"
#include "graphics-mips.h"
#include "graphics-clear.h"
#include "graphics-buffer-targets.h"
#include "graphics-typed-buffers.h"
#include "graphics-paired-rgb.h"
#include "graphics-subresources.h"
#include "graphics-d3d10.h"
#include "graphics-sm41.h"
#include "graphics-sm5.h"
#include "graphics-fl11-1.h"
#include "graphics-removal.h"
static LRESULT CALLBACK window(HWND hwnd, UINT msg, WPARAM w, LPARAM l)
{
    return DefWindowProcW(hwnd, msg, w, l);
}
static void messages()
{
    MSG msg;
    while (PeekMessageW(&msg, nullptr, 0, 0, PM_REMOVE)) {
        TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
}
// The back buffer read through GetRenderTargetData holds the green triangle
// and the blue indexed one over the frame's clear color.
static void check9(IDirect3DDevice9 *device, DWORD clear)
{
    IDirect3DSurface9 *back = nullptr, *copy = nullptr;
    require(device->GetBackBuffer(0, 0, D3DBACKBUFFER_TYPE_MONO, &back));
    require(device->CreateOffscreenPlainSurface(
        1920, 1080, D3DFMT_X8R8G8B8, D3DPOOL_SYSTEMMEM, &copy, nullptr));
    require(device->GetRenderTargetData(back, copy));
    D3DLOCKED_RECT locked;
    require(copy->LockRect(&locked, nullptr, D3DLOCK_READONLY));
    auto pixel = [&](unsigned x, unsigned y) {
        auto row = static_cast<const BYTE *>(locked.pBits) + y * locked.Pitch;
        return reinterpret_cast<const DWORD *>(row)[x] & 0xffffff;
    };
    bool drawn = pixel(960, 600) == 0x00ff00 && pixel(120, 1000) == 0x0000ff &&
                 pixel(8, 8) == clear;
    require(copy->UnlockRect());
    copy->Release();
    back->Release();
    require(drawn ? S_OK : E_FAIL);
}
// A D3D9Ex render target shared with a second device, as WPF's D3DImage
// shares one: the opener copies it into its back buffer and reads it back.
static void share9(HWND hwnd)
{
    IDirect3D9Ex *api = nullptr;
    require(Direct3DCreate9Ex(D3D_SDK_VERSION, &api));
    D3DPRESENT_PARAMETERS pp = {};
    pp.BackBufferWidth = 64;
    pp.BackBufferHeight = 64;
    pp.BackBufferFormat = D3DFMT_X8R8G8B8;
    pp.BackBufferCount = 1;
    pp.SwapEffect = D3DSWAPEFFECT_DISCARD;
    pp.hDeviceWindow = hwnd;
    pp.Windowed = TRUE;
    IDirect3DDevice9Ex *devices[2] = {};
    for (auto &device : devices) {
        require(api->CreateDeviceEx(0, D3DDEVTYPE_HAL, hwnd,
                                    D3DCREATE_HARDWARE_VERTEXPROCESSING, &pp,
                                    nullptr, &device));
    }
    IDirect3DTexture9 *shared = nullptr, *opened = nullptr;
    HANDLE handle = nullptr;
    require(devices[0]->CreateTexture(64, 64, 1, D3DUSAGE_RENDERTARGET,
                                      D3DFMT_A8R8G8B8, D3DPOOL_DEFAULT, &shared,
                                      &handle));
    IDirect3DSurface9 *level = nullptr, *source = nullptr, *back = nullptr,
                      *copy = nullptr;
    require(shared->GetSurfaceLevel(0, &level));
    require(devices[0]->ColorFill(level, nullptr, 0xff0080ff));
    IDirect3DQuery9 *query = nullptr;
    require(devices[0]->CreateQuery(D3DQUERYTYPE_EVENT, &query));
    require(query->Issue(D3DISSUE_END));
    while (query->GetData(nullptr, 0, D3DGETDATA_FLUSH) == S_FALSE) {
    }
    require(devices[1]->CreateTexture(64, 64, 1, D3DUSAGE_RENDERTARGET,
                                      D3DFMT_A8R8G8B8, D3DPOOL_DEFAULT, &opened,
                                      &handle));
    require(opened->GetSurfaceLevel(0, &source));
    require(devices[1]->GetBackBuffer(0, 0, D3DBACKBUFFER_TYPE_MONO, &back));
    require(
        devices[1]->StretchRect(source, nullptr, back, nullptr, D3DTEXF_NONE));
    require(devices[1]->CreateOffscreenPlainSurface(
        64, 64, D3DFMT_X8R8G8B8, D3DPOOL_SYSTEMMEM, &copy, nullptr));
    require(devices[1]->GetRenderTargetData(back, copy));
    D3DLOCKED_RECT locked;
    require(copy->LockRect(&locked, nullptr, D3DLOCK_READONLY));
    DWORD pixel = static_cast<const DWORD *>(locked.pBits)[8] & 0xffffff;
    require(copy->UnlockRect());
    IUnknown *objects[] = {copy,  back,   source,     opened,     query,
                           level, shared, devices[1], devices[0], api};
    for (IUnknown *object : objects) {
        object->Release();
    }
    require(pixel == 0x0080ff ? S_OK : E_FAIL);
}
// A windowed D3D9Ex flip-model swap chain, which Windows presents through
// shared back buffers DWM composes; the last frame reads back through a
// GPU-only shared buffer.
static void flip9(HWND hwnd)
{
    IDirect3D9Ex *api = nullptr;
    require(Direct3DCreate9Ex(D3D_SDK_VERSION, &api));
    D3DPRESENT_PARAMETERS pp = {};
    pp.BackBufferWidth = 256;
    pp.BackBufferHeight = 256;
    pp.BackBufferFormat = D3DFMT_X8R8G8B8;
    pp.BackBufferCount = 2;
    pp.SwapEffect = D3DSWAPEFFECT_FLIPEX;
    pp.hDeviceWindow = hwnd;
    pp.Windowed = TRUE;
    pp.PresentationInterval = D3DPRESENT_INTERVAL_ONE;
    IDirect3DDevice9Ex *device = nullptr;
    require(api->CreateDeviceEx(0, D3DDEVTYPE_HAL, hwnd,
                                D3DCREATE_HARDWARE_VERTEXPROCESSING, &pp,
                                nullptr, &device));
    for (unsigned frame = 1; frame <= 120; frame++) {
        messages();
        require(device->Clear(0, nullptr, D3DCLEAR_TARGET, 0xff204080 | frame,
                              1, 0));
        require(device->PresentEx(nullptr, nullptr, nullptr, nullptr, 0));
    }
    require(device->Clear(0, nullptr, D3DCLEAR_TARGET, 0xff208040, 1, 0));
    IDirect3DSurface9 *back = nullptr, *copy = nullptr;
    require(device->GetBackBuffer(0, 0, D3DBACKBUFFER_TYPE_MONO, &back));
    require(device->CreateOffscreenPlainSurface(
        256, 256, D3DFMT_X8R8G8B8, D3DPOOL_SYSTEMMEM, &copy, nullptr));
    require(device->GetRenderTargetData(back, copy));
    D3DLOCKED_RECT locked;
    require(copy->LockRect(&locked, nullptr, D3DLOCK_READONLY));
    DWORD pixel = static_cast<const DWORD *>(locked.pBits)[8] & 0xffffff;
    require(copy->UnlockRect());
    copy->Release();
    back->Release();
    device->Release();
    api->Release();
    require(pixel == 0x208040 ? S_OK : E_FAIL);
}
static void run9(HWND hwnd)
{
    share9(hwnd);
    flip9(hwnd);
    IDirect3D9 *api = Direct3DCreate9(D3D_SDK_VERSION);
    if (!api) {
        require(E_FAIL);
    }
    D3DPRESENT_PARAMETERS pp = {};
    pp.BackBufferWidth = 1920;
    pp.BackBufferHeight = 1080;
    pp.BackBufferFormat = D3DFMT_X8R8G8B8;
    pp.BackBufferCount = 1;
    pp.SwapEffect = D3DSWAPEFFECT_DISCARD;
    pp.hDeviceWindow = hwnd;
    pp.Windowed = TRUE;
    pp.PresentationInterval = D3DPRESENT_INTERVAL_IMMEDIATE;
    IDirect3DDevice9 *device = nullptr;
    require(api->CreateDevice(0, D3DDEVTYPE_HAL, hwnd,
                              D3DCREATE_HARDWARE_VERTEXPROCESSING, &pp,
                              &device));
    struct Vertex {
        float x, y, z, w;
        DWORD color;
    };
    const Vertex vertices[] = {{480, 810, .5f, 1, 0xff00ff00},
                               {960, 270, .5f, 1, 0xff00ff00},
                               {1440, 810, .5f, 1, 0xff00ff00}};
    // Without asynchronous locks the runtime passes user indices through
    // SetIndicesUm before DrawIndexedPrimitive.
    const Vertex indexed[] = {{40, 1040, .5f, 1, 0xff0000ff},
                              {120, 900, .5f, 1, 0xff0000ff},
                              {200, 1040, .5f, 1, 0xff0000ff}};
    const WORD order[] = {0, 1, 2};
    require(device->SetFVF(D3DFVF_XYZRHW | D3DFVF_DIFFUSE));
    require(device->SetRenderState(D3DRS_LIGHTING, FALSE));
    require(device->SetRenderState(D3DRS_CULLMODE, D3DCULL_NONE));
    for (unsigned frame = 1; frame <= 900; frame++) {
        messages();
        require(device->Clear(0, nullptr, D3DCLEAR_TARGET, 0xff400000 | frame,
                              1, 0));
        require(device->BeginScene());
        require(device->DrawPrimitiveUP(D3DPT_TRIANGLELIST, 1, vertices,
                                        sizeof(Vertex)));
        require(device->DrawIndexedPrimitiveUP(D3DPT_TRIANGLELIST, 0, 3, 1,
                                               order, D3DFMT_INDEX16, indexed,
                                               sizeof(Vertex)));
        require(device->EndScene());
        if (frame == 900) {
            // DISCARD leaves the back buffer undefined after Present.
            check9(device, 0x400000 | frame);
        }
        long long begin = now();
        HRESULT result = device->Present(nullptr, nullptr, nullptr, nullptr);
        record("present", frame, begin, now(), result);
        require(result);
        Sleep(16);
    }
    device->Release();
    api->Release();
}
// Native D3D depth views exercise derived sampling and current GPU contents.
static void memory_views(ID3D11Device *device, ID3D11DeviceContext *context)
{
    const char source[] =
        "Texture2D<float> depth:register(t0);"
        "float4 vs(uint id:SV_VertexID):SV_Position {"
        "float2 p[3]={float2(-1,-1),float2(-1,3),float2(3,-1)};"
        "return float4(p[id],0,1);}"
        "float4 ps():SV_Target{return float4(depth.Load(int3(0,0,0)),0,0,1);}";
    ID3D11VertexShader *vertex =
        vertex_shader(device, source, sizeof(source) - 1, "vs", "vs_4_0");
    ID3D11PixelShader *pixel =
        pixel_shader(device, source, sizeof(source) - 1, "ps", "ps_4_0");
    auto [target, view, readback] =
        readback_target(device, 16, 16, DXGI_FORMAT_R32G32B32A32_FLOAT);
    context->VSSetShader(vertex, nullptr, 0);
    context->PSSetShader(pixel, nullptr, 0);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    D3D11_VIEWPORT viewport = {0, 0, 16, 16, 0, 1};
    context->RSSetViewports(1, &viewport);
    const DXGI_FORMAT resources[] = {DXGI_FORMAT_R16_TYPELESS,
                                     DXGI_FORMAT_R24G8_TYPELESS,
                                     DXGI_FORMAT_R32_TYPELESS};
    const DXGI_FORMAT depths[] = {DXGI_FORMAT_D16_UNORM,
                                  DXGI_FORMAT_D24_UNORM_S8_UINT,
                                  DXGI_FORMAT_D32_FLOAT};
    const DXGI_FORMAT samples[] = {DXGI_FORMAT_R16_UNORM,
                                   DXGI_FORMAT_R24_UNORM_X8_TYPELESS,
                                   DXGI_FORMAT_R32_FLOAT};
    for (unsigned format = 0; format < 3; format++) {
        D3D11_TEXTURE2D_DESC desc = {};
        desc.Width = desc.Height = 1024;
        desc.MipLevels = desc.ArraySize = desc.SampleDesc.Count = 1;
        desc.Format = resources[format];
        desc.BindFlags = D3D11_BIND_DEPTH_STENCIL | D3D11_BIND_SHADER_RESOURCE;
        ID3D11Texture2D *image = nullptr;
        require(device->CreateTexture2D(&desc, nullptr, &image));
        D3D11_DEPTH_STENCIL_VIEW_DESC dd = {};
        dd.Format = depths[format];
        dd.ViewDimension = D3D11_DSV_DIMENSION_TEXTURE2D;
        ID3D11DepthStencilView *dsv = nullptr;
        require(device->CreateDepthStencilView(image, &dd, &dsv));
        D3D11_SHADER_RESOURCE_VIEW_DESC sd = {};
        sd.Format = samples[format];
        sd.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE2D;
        sd.Texture2D.MipLevels = 1;
        ID3D11ShaderResourceView *srv = nullptr;
        require(device->CreateShaderResourceView(image, &sd, &srv));
        for (unsigned pass = 1; pass <= 3; pass++) {
            float expected = pass * .25f;
            ID3D11ShaderResourceView *empty = nullptr;
            context->PSSetShaderResources(0, 1, &empty);
            context->ClearDepthStencilView(dsv, D3D11_CLEAR_DEPTH, expected, 0);
            context->OMSetRenderTargets(1, &view, nullptr);
            context->PSSetShaderResources(0, 1, &srv);
            context->Draw(3, 0);
            context->CopyResource(readback, target);
            D3D11_MAPPED_SUBRESOURCE mapped = {};
            require(context->Map(readback, 0, D3D11_MAP_READ, 0, &mapped));
            for (unsigned y = 0; y < 16; y++) {
                auto *row = reinterpret_cast<const float *>(
                    static_cast<const char *>(mapped.pData) +
                    y * mapped.RowPitch);
                for (unsigned x = 0; x < 16; x++) {
                    float difference = row[x * 4] - expected;
                    if (difference < -.00002f || difference > .00002f ||
                        row[x * 4 + 1] != 0 || row[x * 4 + 2] != 0 ||
                        row[x * 4 + 3] != 1) {
                        require(E_FAIL);
                    }
                }
            }
            context->Unmap(readback, 0);
            record("memory", format, pass, 16 * 16, S_OK);
        }
        ID3D11ShaderResourceView *empty = nullptr;
        context->PSSetShaderResources(0, 1, &empty);
        srv->Release();
        dsv->Release();
        image->Release();
    }
    context->ClearState();
    readback->Release();
    view->Release();
    target->Release();
    vertex->Release();
    pixel->Release();
}

static void pressure_pixel(ID3D11DeviceContext *context, ID3D11Texture2D *image,
                           ID3D11Texture2D *readback, UINT expected)
{
    D3D11_BOX box = {0, 0, 0, 1, 1, 1};
    context->CopySubresourceRegion(readback, 0, 0, 0, 0, image, 0, &box);
    D3D11_MAPPED_SUBRESOURCE mapped = {};
    require(context->Map(readback, 0, D3D11_MAP_READ, 0, &mapped));
    require(*static_cast<const UINT *>(mapped.pData) == expected ? S_OK
                                                                 : E_FAIL);
    context->Unmap(readback, 0);
}

static void offer_pressure(bool fl11 = false)
{
    ID3D11Device *device = nullptr;
    ID3D11DeviceContext *context = nullptr;
    D3D_FEATURE_LEVEL level =
        fl11 ? D3D_FEATURE_LEVEL_11_0 : D3D_FEATURE_LEVEL_10_0;
    require(D3D11CreateDevice(nullptr, D3D_DRIVER_TYPE_HARDWARE, nullptr, 0,
                              &level, 1, D3D11_SDK_VERSION, &device, nullptr,
                              &context));
    IDXGIDevice2 *policy = nullptr;
    require(device->QueryInterface(__uuidof(IDXGIDevice2),
                                   reinterpret_cast<void **>(&policy)));
    IDXGIAdapter *base = nullptr;
    require(policy->GetAdapter(&base));
    DXGI_ADAPTER_DESC adapter = {};
    require(base->GetDesc(&adapter));
    IDXGIAdapter3 *information = nullptr;
    require(base->QueryInterface(__uuidof(IDXGIAdapter3),
                                 reinterpret_cast<void **>(&information)));
    base->Release();
    UINT64 segment =
        adapter.DedicatedVideoMemory + adapter.DedicatedSystemMemory;
    DXGI_QUERY_VIDEO_MEMORY_INFO memory = {};
    require(information->QueryVideoMemoryInfo(
        0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &memory));
    record("offer-memory", 0, memory.Budget, segment, S_OK);
    // Explicit pressure mode uses a small configured segment, never the game
    // budget.
    require(segment >= (64ull << 20) && segment <= (512ull << 20) &&
                    memory.Budget != 0
                ? S_OK
                : E_INVALIDARG);
    D3D11_TEXTURE2D_DESC image = {};
    image.Width = 4096;
    image.Height = 2048;
    image.MipLevels = image.ArraySize = image.SampleDesc.Count = 1;
    image.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    image.BindFlags = D3D11_BIND_RENDER_TARGET;
    ID3D11Texture2D *offered[2] = {};
    ID3D11RenderTargetView *views[2] = {};
    IDXGIResource *resources[2] = {};
    for (UINT i = 0; i < ARRAYSIZE(offered); i++) {
        require(device->CreateTexture2D(&image, nullptr, &offered[i]));
        require(device->CreateRenderTargetView(offered[i], nullptr, &views[i]));
        require(offered[i]->QueryInterface(
            __uuidof(IDXGIResource), reinterpret_cast<void **>(&resources[i])));
        const float color[4] = {i ? 0.f : 1.f, i ? 1.f : 0.f, 0, 1};
        context->ClearRenderTargetView(views[i], color);
    }
    image.Width = image.Height = 4;
    ID3D11Texture2D *control = nullptr, *readback = nullptr;
    ID3D11RenderTargetView *controlView = nullptr;
    require(device->CreateTexture2D(&image, nullptr, &control));
    require(device->CreateRenderTargetView(control, nullptr, &controlView));
    const float blue[4] = {0, 0, 1, 1};
    context->ClearRenderTargetView(controlView, blue);
    image.Width = image.Height = 1;
    image.Usage = D3D11_USAGE_STAGING;
    image.BindFlags = 0;
    image.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    require(device->CreateTexture2D(&image, nullptr, &readback));
    for (UINT i = 0; i < ARRAYSIZE(offered); i++) {
        pressure_pixel(context, offered[i], readback,
                       i ? 0xff00ff00 : 0xff0000ff);
    }
    // Offer outstanding GPU writes, without a readback that retires their
    // leases.
    for (UINT i = 0; i < ARRAYSIZE(offered); i++) {
        const float color[4] = {i ? 0.f : 1.f, i ? 1.f : 0.f, 0, 1};
        context->ClearRenderTargetView(views[i], color);
    }
    require(policy->OfferResources(ARRAYSIZE(resources), resources,
                                   DXGI_OFFER_RESOURCE_PRIORITY_LOW));
    context->Flush();
    image.Width = image.Height = 2048;
    image.Usage = D3D11_USAGE_DEFAULT;
    image.BindFlags = D3D11_BIND_RENDER_TARGET;
    image.CPUAccessFlags = 0;
    const UINT chunk = 2048u * 2048 * 4;
    ID3D11Texture2D *pressure[40] = {};
    UINT colors[ARRAYSIZE(pressure)] = {};
    UINT count = 0;
    for (UINT64 bytes = 0; bytes < segment + 4 * chunk; bytes += chunk) {
        require(count < ARRAYSIZE(pressure) ? S_OK : E_FAIL);
        require(device->CreateTexture2D(&image, nullptr, &pressure[count]));
        ID3D11RenderTargetView *view = nullptr;
        require(
            device->CreateRenderTargetView(pressure[count], nullptr, &view));
        UINT red = (count * 17 + 13) & 255;
        UINT green = (count * 37 + 31) & 255;
        UINT blue = (count * 61 + 47) & 255;
        colors[count] = 0xff000000u | (blue << 16) | (green << 8) | red;
        const float color[] = {red / 255.f, green / 255.f, blue / 255.f, 1};
        context->ClearRenderTargetView(view, color);
        pressure_pixel(context, pressure[count], readback, colors[count]);
        view->Release();
        count++;
        require(information->QueryVideoMemoryInfo(
            0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &memory));
        record("offer-pressure", count, bytes + chunk, memory.CurrentUsage,
               S_OK);
    }
    struct {
        BOOL values[2];
        UINT canary;
    } discarded = {{FALSE, FALSE}, 0xa5a5a5a5};
    require(policy->ReclaimResources(ARRAYSIZE(resources), resources,
                                     discarded.values));
    require(discarded.canary == 0xa5a5a5a5 ? S_OK : E_FAIL);
    UINT lost = 0;
    for (UINT i = 0; i < ARRAYSIZE(resources); i++) {
        require(discarded.values[i] == FALSE || discarded.values[i] == TRUE
                    ? S_OK
                    : E_FAIL);
        lost += discarded.values[i] != FALSE;
        record("offer-discarded", i, discarded.values[i], 0, S_OK);
    }
    const UINT retained[] = {0u, count / 2, count - 1};
    for (UINT i : retained) {
        pressure_pixel(context, pressure[i], readback, colors[i]);
    }
    for (UINT i = 0; i < count; i++) {
        pressure[i]->Release();
    }
    pressure_pixel(context, control, readback, 0xffff0000);
    for (UINT i = 0; i < ARRAYSIZE(offered); i++) {
        if (!discarded.values[i]) {
            pressure_pixel(context, offered[i], readback,
                           i ? 0xff00ff00 : 0xff0000ff);
        }
        context->ClearRenderTargetView(views[i], blue);
        pressure_pixel(context, offered[i], readback, 0xffff0000);
        resources[i]->Release();
        views[i]->Release();
        offered[i]->Release();
    }
    require(device->GetDeviceRemovedReason());
    record("offer-pressure-recovered", lost, count, 0, S_OK);
    controlView->Release();
    control->Release();
    readback->Release();
    information->Release();
    policy->Release();
    context->Release();
    device->Release();
    // A retained-content result is legal, but does not close discard
    // acceptance.
    require(lost != 0 ? S_OK : E_FAIL);
}

enum class Check10 {
    Fixed,
    Queries,
    Memory,
    Regions,
    Colors,
    Buffers,
    Statistics,
    Bindings
};

static void run10(HWND hwnd, Check10 test, bool warp, UINT frames = 900,
                  HANDLE visible = nullptr)
{
    bool regions = test == Check10::Regions || test == Check10::Colors;
    bool buffers = test == Check10::Buffers || test == Check10::Statistics;
    bool queries = test == Check10::Queries;
    if (test == Check10::Colors) {
        ShowWindow(hwnd, SW_HIDE);
    }
    DXGI_SWAP_CHAIN_DESC desc = {};
    desc.BufferDesc.Width = 1920;
    desc.BufferDesc.Height = 1080;
    desc.BufferDesc.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    desc.SampleDesc.Count = 1;
    desc.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT;
    desc.BufferCount = 1;
    desc.OutputWindow = hwnd;
    desc.Windowed = TRUE;
    desc.SwapEffect = DXGI_SWAP_EFFECT_DISCARD;
    D3D_FEATURE_LEVEL level = D3D_FEATURE_LEVEL_10_0, actual;
    ID3D11Device *device = nullptr;
    ID3D11DeviceContext *context = nullptr;
    IDXGISwapChain *swap = nullptr;
    D3D_DRIVER_TYPE driver =
        warp ? D3D_DRIVER_TYPE_WARP : D3D_DRIVER_TYPE_HARDWARE;
    require(
        regions || buffers || test == Check10::Bindings
            ? D3D11CreateDevice(nullptr, driver, nullptr, 0, &level, 1,
                                D3D11_SDK_VERSION, &device, &actual, &context)
            : D3D11CreateDeviceAndSwapChain(nullptr, driver, nullptr, 0, &level,
                                            1, D3D11_SDK_VERSION, &desc, &swap,
                                            &device, &actual, &context));
    if (actual != level) {
        require(E_FAIL);
    }
    record("feature-level", 0, actual, warp, S_OK);
    if (test == Check10::Bindings) {
        binding_limits(device, context);
        binding_limits(device, context, BindingWorkload::Arrays);
        binding_limits(device, context, BindingWorkload::Constants);
        context->Release();
        device->Release();
        return;
    }
    if (buffers) {
        buffer_updates(device, context, test == Check10::Statistics);
        context->Release();
        device->Release();
        return;
    }
    if (regions) {
        if (test == Check10::Regions) {
            region_optional_formats(device);
            region_arrays(device, context);
            region_volume(device, context);
            region_color_views(device, context, warp);
        }
        region_colors(device, context);
        if (test == Check10::Regions) {
            region_opaque(device, context);
            region_compressed(device, context);
        }
        context->Release();
        device->Release();
        return;
    }
    if (test == Check10::Memory) {
        memory_views(device, context);
    }
    ID3D11Texture2D *buffer = nullptr;
    require(swap->GetBuffer(0, __uuidof(ID3D11Texture2D),
                            reinterpret_cast<void **>(&buffer)));
    ID3D11RenderTargetView *target = nullptr;
    require(device->CreateRenderTargetView(buffer, nullptr, &target));
    const char source[] =
        "float4 vs(uint id:SV_VertexID):SV_Position {"
        "float2 p[3]={float2(-.5,-.5),float2(0,.5),float2(.5,-.5)};"
        "return float4(p[id],.5,1);} float4 ps():SV_Target{return float4(0,1,0,1);}";
    ID3D11VertexShader *vertex =
        vertex_shader(device, source, sizeof(source) - 1, "vs", "vs_4_0");
    ID3D11PixelShader *pixel =
        pixel_shader(device, source, sizeof(source) - 1, "ps", "ps_4_0");
    context->VSSetShader(vertex, nullptr, 0);
    context->PSSetShader(pixel, nullptr, 0);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    context->OMSetRenderTargets(1, &target, nullptr);
    D3D11_VIEWPORT viewport = {0, 0, 1920, 1080, 0, 1};
    context->RSSetViewports(1, &viewport);
    ID3D11Query *query[2] = {};
    if (queries) {
        D3D11_QUERY_DESC queryDesc = {D3D11_QUERY_OCCLUSION, 0};
        for (auto &q : query) {
            require(device->CreateQuery(&queryDesc, &q));
        }
    }
    for (unsigned frame = 1; frame <= frames; frame++) {
        messages();
        UINT marker = visible ? GetCurrentProcessId() & 65535 : frame;
        float color[] = {64.0f / 255,
                         static_cast<float>((marker >> 8) & 255) / 255,
                         static_cast<float>(marker & 255) / 255, 1};
        context->ClearRenderTargetView(target, color);
        if (queries) {
            context->Begin(query[0]);
        }
        context->Draw(3, 0);
        if (queries) {
            context->Begin(query[1]);
            context->Draw(3, 0);
            context->End(query[0]);
            context->Draw(3, 0);
            context->End(query[1]);
            context->Flush();
            UINT64 counts[2] = {};
            ULONGLONG deadline = GetTickCount64() + 5000;
            for (unsigned i = 0; i < 2; i++) {
                HRESULT result;
                while ((result = context->GetData(
                            query[i], &counts[i], sizeof(counts[i]),
                            D3D11_ASYNC_GETDATA_DONOTFLUSH)) == S_FALSE) {
                    if (GetTickCount64() >= deadline) {
                        require(E_FAIL);
                    }
                    Sleep(1);
                }
                require(result);
                // Each interval contains two copies of a 960 x 540 triangle.
                if (counts[i] != 518400) {
                    record("query", frame, counts[0], counts[1], E_FAIL);
                    require(E_FAIL);
                }
            }
            record("query", frame, counts[0], counts[1], S_OK);
        }
        long long begin = now();
        HRESULT result = swap->Present(0, 0);
        record("present", frame, begin, now(), result);
        require(result == S_OK ? S_OK : E_FAIL);
        Sleep(16);
    }
    if (visible) {
        record("replacement-presented", GetCurrentProcessId(), frames, 0, S_OK);
        wait_external_event(visible);
    }
    context->ClearState();
    for (auto *q : query) {
        if (q) {
            q->Release();
        }
    }
    vertex->Release();
    pixel->Release();
    target->Release();
    buffer->Release();
    swap->Release();
    context->Release();
    device->Release();
}
#include "graphics-present.h"
#include "graphics-direct2d.h"
#ifndef THUFUR_D3D9_ONLY
static void replacement_workload(HWND hwnd, bool)
{
    ShowWindow(hwnd, SW_HIDE);
    removal_workload();
    require(SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0,
                         SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW)
                ? S_OK
                : E_FAIL);
    SetForegroundWindow(hwnd);
    wchar_t name[96];
    wsprintfW(name, L"Global\\ThufurGraphicsReplacementVisible-%u",
              GetCurrentProcessId());
    HANDLE visible = CreateEventW(nullptr, TRUE, FALSE, name);
    require(visible ? S_OK : E_FAIL);
    run10(hwnd, Check10::Fixed, false, 3, visible);
    require(CloseHandle(visible) ? S_OK : E_FAIL);
}

template <Check10 test> static void check10(HWND hwnd, bool warp)
{
    run10(hwnd, test, warp);
}

template <SM5Workload group> static void compute(HWND hwnd, bool warp)
{
    ShowWindow(hwnd, SW_HIDE);
    sm5_compute(warp, group);
}

template <void (*test)(bool)> static void hidden(HWND hwnd, bool warp)
{
    ShowWindow(hwnd, SW_HIDE);
    test(warp);
}

struct Workload {
    const wchar_t *hardware;
    const wchar_t *software;
    void (*run)(HWND, bool);
};

static const Workload workloads[] = {
    {L"9", nullptr, [](HWND window, bool) { run9(window); }},
    {L"10", nullptr, check10<Check10::Fixed>},
    {L"10q", L"10w", check10<Check10::Queries>},
    {L"10m", nullptr, check10<Check10::Memory>},
    {L"10r", L"10s", check10<Check10::Regions>},
    {L"10k", L"10l", check10<Check10::Colors>},
    {L"10b", L"10c", check10<Check10::Buffers>},
    {L"10t", L"10u", check10<Check10::Statistics>},
    {L"10v", L"10x", check10<Check10::Bindings>},
    {L"10p", L"10o",
     [](HWND window, bool warp) {
         presentation_workload(
             window,
             warp ? PresentationCheck::Windowed : PresentationCheck::Both,
             warp ? D3D_DRIVER_TYPE_WARP : D3D_DRIVER_TYPE_HARDWARE);
     }},
    {L"10f", nullptr,
     [](HWND window, bool) {
         presentation_workload(window, PresentationCheck::Fullscreen,
                               D3D_DRIVER_TYPE_HARDWARE);
     }},
    {L"10d", L"10e", direct2d_workload},
    {L"10i", L"10j", hidden<vertex_formats>},
    {L"10h", nullptr, hidden<offer_pressure>},
    {L"10g", L"10z",
     [](HWND window, bool warp) {
         ShowWindow(window, SW_HIDE);
         execution_workload(warp);
     }},
    {L"10n", L"10y", hidden<depth_workload>},
    {L"10-mips", L"10-mips-warp", hidden<mip_workload>},
    {L"10-clear", L"10-clear-warp", hidden<clear_view_workload>},
    {L"10-buffer-targets", L"10-buffer-targets-warp",
     hidden<buffer_target_workload>},
    {L"10-typed-buffers", L"10-typed-buffers-warp",
     hidden<typed_buffer_workload>},
    {L"10-paired-rgb", L"10-paired-rgb-warp", hidden<paired_rgb_workload>},
    {L"10-copy-bits", L"10-copy-bits-warp", hidden<copy_bits_workload>},
    {L"10-states", L"10-states-warp", hidden<color_states_workload>},
    {L"10-compressed", L"10-compressed-warp", hidden<compressed_workload>},
    {L"10-subresources", L"10-subresources-warp", hidden<subresource_workload>},
    {L"10-inputs", L"10-inputs-warp", hidden<input_workload>},
    {L"10-constant-windows", L"10-constant-windows-warp",
     hidden<constant_windows_workload>},
    {L"11-sm5", L"11-sm5-warp", hidden<sm5_workload>},
    {L"11-layered", L"11-layered-warp", hidden<sm5_layered>},
    {L"11-1", L"11-1-warp", hidden<level111_workload>},
    {L"11-conditional-views", L"11-conditional-views-warp",
     hidden<conditional_views_workload>},
    {L"10-runtime", L"10-runtime-warp",
     [](HWND window, bool warp) {
         ShowWindow(window, SW_HIDE);
         d3d10_workload(warp);
     }},
    {L"10-msaa", L"10-msaa-warp",
     [](HWND window, bool warp) {
         ShowWindow(window, SW_HIDE);
         multisample_workload(warp);
     }},
    {L"10-sm41", L"10-sm41-warp",
     [](HWND window, bool warp) {
         ShowWindow(window, SW_HIDE);
         sm41_workload(warp, false);
     }},
    {L"10-sm41-samples", L"10-sm41-samples-warp",
     [](HWND window, bool warp) {
         ShowWindow(window, SW_HIDE);
         sm41_workload(warp, true);
     }},
    {L"11-admission", L"11-admission-warp", compute<SM5Workload::Admission>},
    {L"11-compute", L"11-compute-warp", compute<SM5Workload::All>},
    {L"11-compute-core", L"11-compute-core-warp",
     compute<SM5Workload::Compute>},
    {L"11-eval", L"11-eval-warp", compute<SM5Workload::Evaluation>},
    {L"11-linkage", L"11-linkage-warp", compute<SM5Workload::Linkage>},
    {L"11-formats", L"11-formats-warp", compute<SM5Workload::Formats>},
    {L"11-raster", L"11-raster-warp", compute<SM5Workload::Raster>},
    {L"11-tessellation", L"11-tessellation-warp",
     compute<SM5Workload::Tessellation>},
    {L"11-execution", L"11-execution-warp", compute<SM5Workload::Execution>},
    {L"11-limits", L"11-limits-warp", compute<SM5Workload::Limits>},
    {L"11-clears", L"11-clears-warp", compute<SM5Workload::Clears>},
    {L"11-staging-structured", L"11-staging-structured-warp",
     compute<SM5Workload::Staging>},
    {L"11-srgb-present", L"11-srgb-present-warp",
     [](HWND window, bool warp) {
         srgb_presentation_workload(window, warp, false);
     }},
    {L"11-srgb-present-full", nullptr,
     [](HWND window, bool) {
         srgb_presentation_workload(window, false, true);
     }},
    {L"11-stretch-present", nullptr,
     [](HWND window, bool) { stretched_presentation_workload(window); }},
    {L"10-replacement", nullptr, replacement_workload},
    {L"11-offer", nullptr,
     [](HWND window, bool) {
         ShowWindow(window, SW_HIDE);
         offer_pressure(true);
     }},
    {L"11-power", nullptr,
     [](HWND window, bool) {
         ShowWindow(window, SW_HIDE);
         execution_workload(false, true);
     }},
};
#endif

extern "C" void mainCRTStartup()
{
    WNDCLASSW cls = {};
    cls.lpfnWndProc = window;
    cls.hInstance = GetModuleHandleW(nullptr);
    cls.lpszClassName = L"ThufurMeasurement";
    if (!RegisterClassW(&cls)) {
        require(E_FAIL);
    }
    HWND hwnd = CreateWindowW(cls.lpszClassName, L"Thufur Graphics Measurement",
                              WS_POPUP | WS_VISIBLE, 0, 0, 1920, 1080, nullptr,
                              nullptr, cls.hInstance, nullptr);
    if (!hwnd) {
        require(E_FAIL);
    }
    SetForegroundWindow(hwnd);
    ShowCursor(FALSE);
    LARGE_INTEGER frequency;
    QueryPerformanceFrequency(&frequency);
    record("frequency", 0, frequency.QuadPart, now(), S_OK);
#ifdef THUFUR_D3D9_ONLY
    run9(hwnd);
#else
    HMODULE shell = LoadLibraryW(L"shell32.dll");
    require(shell ? S_OK : E_FAIL);
    auto parse = reinterpret_cast<decltype(&CommandLineToArgvW)>(
        GetProcAddress(shell, "CommandLineToArgvW"));
    require(parse ? S_OK : E_FAIL);
    int count = 0;
    wchar_t **arguments = parse(GetCommandLineW(), &count);
    require(arguments && count >= 1 && count <= 2 ? S_OK : E_INVALIDARG);
    const wchar_t *argument = count == 2 ? arguments[1] : L"10";
    const Workload *workload = nullptr;
    bool warp = false;
    for (const auto &test : workloads) {
        warp = test.software && lstrcmpW(argument, test.software) == 0;
        if (warp || lstrcmpW(argument, test.hardware) == 0) {
            workload = &test;
            break;
        }
    }
    LocalFree(arguments);
    FreeLibrary(shell);
    require(workload ? S_OK : E_INVALIDARG);
    workload->run(hwnd, warp);
#endif
    ShowCursor(TRUE);
    DestroyWindow(hwnd);
    ExitProcess(0);
}
