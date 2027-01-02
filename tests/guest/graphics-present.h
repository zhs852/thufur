#include <dxgi1_2.h>

static void focus_present_window(HWND hwnd);

// An sRGB back buffer scans out its encoded bytes in a UNORM display mode.
static void srgb_fullscreen_frames(HWND hwnd, ID3D11Device *device,
                                   ID3D11DeviceContext *context,
                                   IDXGISwapChain *swap, UINT width,
                                   UINT height, UINT flags)
{
    focus_present_window(hwnd);
    require(swap->SetFullscreenState(TRUE, nullptr));
    require(swap->ResizeBuffers(0, width, height, DXGI_FORMAT_UNKNOWN, flags));
    ID3D11Texture2D *buffer = nullptr;
    require(swap->GetBuffer(0, __uuidof(ID3D11Texture2D),
                            reinterpret_cast<void **>(&buffer)));
    ID3D11RenderTargetView *view = nullptr;
    require(device->CreateRenderTargetView(buffer, nullptr, &view));
    const float color[] = {0.f, .5f, 1.f, 1.f};
    for (UINT frame = 0; frame < 30; frame++) {
        messages();
        context->ClearRenderTargetView(view, color);
        require(swap->Present(1, 0));
    }
    // An unsynchronized Present is an immediate flip, unpaced by VSync.
    const float immediate[] = {1.f, .5f, 0.f, 1.f};
    long long start = now();
    for (UINT frame = 0; frame < 120; frame++) {
        messages();
        context->ClearRenderTargetView(view, immediate);
        require(swap->Present(0, 0));
    }
    record("srgb-fullscreen-immediate", 120, start, now(), S_OK);
    for (UINT i = 0; i < 300; i++) {
        messages();
        Sleep(10);
    }
    view->Release();
    buffer->Release();
    require(swap->SetFullscreenState(FALSE, nullptr));
    record("srgb-fullscreen-complete", 0, width, height, S_OK);
}

static void srgb_presentation_workload(HWND hwnd, bool warp, bool fullscreen)
{
    UINT width = GetSystemMetrics(SM_CXSCREEN);
    UINT height = GetSystemMetrics(SM_CYSCREEN);
    require(SetWindowPos(hwnd, HWND_TOP, 0, 0, width, height, SWP_SHOWWINDOW)
                ? S_OK
                : E_FAIL);
    ID3D11Device *device = nullptr;
    ID3D11DeviceContext *context = nullptr;
    D3D_FEATURE_LEVEL requested = D3D_FEATURE_LEVEL_11_0, actual;
    require(create_device11(warp, requested, &device, &context, &actual));
    require(actual == requested ? S_OK : E_FAIL);
    IDXGIDevice *dxgi = nullptr;
    require(device->QueryInterface(__uuidof(IDXGIDevice),
                                   reinterpret_cast<void **>(&dxgi)));
    IDXGIAdapter *adapter = nullptr;
    require(dxgi->GetAdapter(&adapter));
    IDXGIFactory *factory = nullptr;
    require(adapter->GetParent(__uuidof(IDXGIFactory),
                               reinterpret_cast<void **>(&factory)));
    DXGI_SWAP_CHAIN_DESC desc = {};
    desc.BufferDesc.Width = width;
    desc.BufferDesc.Height = height;
    desc.BufferDesc.Format = DXGI_FORMAT_R8G8B8A8_UNORM_SRGB;
    desc.SampleDesc.Count = 1;
    desc.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT;
    desc.BufferCount = fullscreen ? 2 : 1;
    desc.OutputWindow = hwnd;
    desc.Windowed = TRUE;
    desc.SwapEffect = DXGI_SWAP_EFFECT_DISCARD;
    desc.Flags = DXGI_SWAP_CHAIN_FLAG_ALLOW_MODE_SWITCH;
    IDXGISwapChain *swap = nullptr;
    require(factory->CreateSwapChain(device, &desc, &swap));
    ID3D11Texture2D *buffer = nullptr;
    require(swap->GetBuffer(0, __uuidof(ID3D11Texture2D),
                            reinterpret_cast<void **>(&buffer)));
    ID3D11RenderTargetView *view = nullptr;
    require(device->CreateRenderTargetView(buffer, nullptr, &view));
    D3D11_TEXTURE2D_DESC staging = {};
    buffer->GetDesc(&staging);
    require(staging.Format == desc.BufferDesc.Format ? S_OK : E_FAIL);
    staging.Usage = D3D11_USAGE_STAGING;
    staging.BindFlags = staging.MiscFlags = 0;
    staging.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    ID3D11Texture2D *readback = nullptr;
    require(device->CreateTexture2D(&staging, nullptr, &readback));
    const float color[] = {0.f, .5f, 1.f, 1.f};
    for (UINT frame = 0; frame < 3; frame++) {
        messages();
        context->ClearRenderTargetView(view, color);
        context->CopyResource(readback, buffer);
        D3D11_MAPPED_SUBRESOURCE mapped = {};
        require(context->Map(readback, 0, D3D11_MAP_READ, 0, &mapped));
        for (UINT y = 0; y < staging.Height; y++) {
            const auto *row = reinterpret_cast<const UINT *>(
                static_cast<const BYTE *>(mapped.pData) + y * mapped.RowPitch);
            for (UINT x = 0; x < staging.Width; x++) {
                require(row[x] == 0xffffbc00 ? S_OK : E_FAIL);
            }
        }
        context->Unmap(readback, 0);
        require(swap->Present(1, 0));
    }
    record("srgb-present-complete", warp, staging.Width, staging.Height,
           device->GetDeviceRemovedReason());
    require(device->GetDeviceRemovedReason());
    readback->Release();
    view->Release();
    buffer->Release();
    if (fullscreen) {
        srgb_fullscreen_frames(hwnd, device, context, swap, width, height,
                               desc.Flags);
    }
    swap->Release();
    factory->Release();
    adapter->Release();
    dxgi->Release();
    context->Release();
    device->Release();
}

// DPI-unaware child of a DPI-aware parent (like a browser's GPU window): at
// >100% display scale it is larger than it believes, so DWM scales its Present
// while the UMD stretches the 1/4-size back buffer.
static void stretched_pixels(HWND host, UINT dpi, UINT api)
{
    const struct {
        int x, y;
        COLORREF color;
    } probes[] = {{32, 16, 0x0000ff},  {224, 16, 0xff0000},
                  {32, 112, 0x0000ff}, {224, 112, 0x00ff00},
                  {120, 16, 0x0000ff}, {136, 16, 0xff0000},
                  {224, 56, 0xff0000}, {224, 72, 0x00ff00}};
    DPI_AWARENESS_CONTEXT unaware = SetThreadDpiAwarenessContext(
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    HDC dc = GetDC(host);
    require(dc ? S_OK : E_FAIL);
    bool stretched = true;
    for (const auto &probe : probes) {
        COLORREF actual = GetPixel(dc, probe.x * dpi / 96, probe.y * dpi / 96);
        record("stretch-present-pixel", api, probe.x | probe.y << 16, actual,
               actual == probe.color ? S_OK : E_FAIL);
        stretched &= actual == probe.color;
    }
    ReleaseDC(host, dc);
    SetThreadDpiAwarenessContext(unaware);
    require(stretched ? S_OK : E_FAIL);
}

static void stretched_presentation_workload(HWND measurement)
{
    const UINT width = 64, height = 32;
    ShowWindow(measurement, SW_HIDE);
    DPI_AWARENESS_CONTEXT unaware = SetThreadDpiAwarenessContext(
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    require(unaware ? S_OK : E_FAIL);
    SetThreadDpiHostingBehavior(DPI_HOSTING_BEHAVIOR_MIXED);
    HWND host = CreateWindowW(L"ThufurMeasurement", L"Thufur Stretch",
                              WS_POPUP | WS_VISIBLE, 64, 64, 16, 16, nullptr,
                              nullptr, GetModuleHandleW(nullptr), nullptr);
    require(host ? S_OK : E_FAIL);
    UINT dpi = GetDpiForWindow(host);
    require(SetWindowPos(host, HWND_TOP, 64, 64, width * 4 * dpi / 96,
                         height * 4 * dpi / 96, SWP_SHOWWINDOW)
                ? S_OK
                : E_FAIL);
    SetThreadDpiAwarenessContext(unaware);
    HWND hwnd = CreateWindowW(L"ThufurMeasurement", L"", WS_CHILD | WS_VISIBLE,
                              0, 0, width * 4, height * 4, host, nullptr,
                              GetModuleHandleW(nullptr), nullptr);
    require(hwnd ? S_OK : E_FAIL);
    record("stretch-present-dpi", 0, dpi, GetDpiForWindow(hwnd), S_OK);
    messages();
    {
        ID3D11Device *device = nullptr;
        ID3D11DeviceContext *context = nullptr;
        D3D_FEATURE_LEVEL requested = D3D_FEATURE_LEVEL_10_0, actual;
        require(D3D11CreateDevice(nullptr, D3D_DRIVER_TYPE_HARDWARE, nullptr, 0,
                                  &requested, 1, D3D11_SDK_VERSION, &device,
                                  &actual, &context));
        IDXGIDevice *dxgi = nullptr;
        require(device->QueryInterface(__uuidof(IDXGIDevice),
                                       reinterpret_cast<void **>(&dxgi)));
        IDXGIAdapter *adapter = nullptr;
        require(dxgi->GetAdapter(&adapter));
        IDXGIFactory *factory = nullptr;
        require(adapter->GetParent(__uuidof(IDXGIFactory),
                                   reinterpret_cast<void **>(&factory)));
        DXGI_SWAP_CHAIN_DESC desc = {};
        desc.BufferDesc.Width = width;
        desc.BufferDesc.Height = height;
        desc.BufferDesc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
        desc.SampleDesc.Count = 1;
        desc.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT;
        desc.BufferCount = 1;
        desc.OutputWindow = hwnd;
        desc.Windowed = TRUE;
        desc.SwapEffect = DXGI_SWAP_EFFECT_DISCARD;
        IDXGISwapChain *swap = nullptr;
        require(factory->CreateSwapChain(device, &desc, &swap));
        ID3D11Texture2D *buffer = nullptr;
        require(swap->GetBuffer(0, __uuidof(ID3D11Texture2D),
                                reinterpret_cast<void **>(&buffer)));
        static UINT pixels[width * height];
        for (UINT i = 0; i < width * height; i++) {
            pixels[i] = i % width < width / 2    ? 0xffff0000
                        : i / width < height / 2 ? 0xff0000ff
                                                 : 0xff00ff00;
        }
        for (UINT frame = 0; frame < 3; frame++) {
            messages();
            context->UpdateSubresource(buffer, 0, nullptr, pixels, width * 4,
                                       0);
            require(swap->Present(0, 0));
            Sleep(50);
        }
        stretched_pixels(host, dpi, 11);
        IUnknown *objects[] = {buffer, swap,    factory, adapter,
                               dxgi,   context, device};
        for (IUnknown *object : objects) {
            object->Release();
        }
    }
    {
        IDirect3D9 *api = Direct3DCreate9(D3D_SDK_VERSION);
        require(api ? S_OK : E_FAIL);
        D3DPRESENT_PARAMETERS pp = {};
        pp.BackBufferWidth = width;
        pp.BackBufferHeight = height;
        pp.BackBufferFormat = D3DFMT_X8R8G8B8;
        pp.BackBufferCount = 1;
        pp.SwapEffect = D3DSWAPEFFECT_COPY;
        pp.hDeviceWindow = hwnd;
        pp.Windowed = TRUE;
        pp.PresentationInterval = D3DPRESENT_INTERVAL_IMMEDIATE;
        IDirect3DDevice9 *device = nullptr;
        require(api->CreateDevice(0, D3DDEVTYPE_HAL, hwnd,
                                  D3DCREATE_HARDWARE_VERTEXPROCESSING, &pp,
                                  &device));
        IDirect3DSurface9 *back = nullptr;
        require(device->GetBackBuffer(0, 0, D3DBACKBUFFER_TYPE_MONO, &back));
        const RECT blue = {32, 0, 64, 16}, green = {32, 16, 64, 32};
        require(device->ColorFill(back, nullptr, 0xffff0000));
        require(device->ColorFill(back, &blue, 0xff0000ff));
        require(device->ColorFill(back, &green, 0xff00ff00));
        for (UINT frame = 0; frame < 3; frame++) {
            messages();
            require(device->Present(nullptr, nullptr, nullptr, nullptr));
            Sleep(50);
        }
        stretched_pixels(host, dpi, 9);
        back->Release();
        device->Release();
        api->Release();
    }
    DestroyWindow(host);
    record("stretch-present-complete", 0, width * 4, height * 4, S_OK);
}

static void focus_present_window(HWND hwnd)
{
    SetForegroundWindow(hwnd);
    if (GetForegroundWindow() != hwnd) {
        RECT client = {};
        require(GetClientRect(hwnd, &client) ? S_OK : E_FAIL);
        POINT point = {client.right / 2, client.bottom / 2};
        require(ClientToScreen(hwnd, &point) ? S_OK : E_FAIL);
        require(LogicalToPhysicalPointForPerMonitorDPI(hwnd, &point) ? S_OK
                                                                     : E_FAIL);
        record("flip-focus-ready", 1, point.x, point.y, S_OK);
    }
    for (UINT i = 0; i < 500 && GetForegroundWindow() != hwnd; i++) {
        messages();
        Sleep(10);
    }
    require(GetForegroundWindow() == hwnd ? S_OK : E_FAIL);
}

static void present_frames(HWND hwnd, ID3D11Device *device,
                           ID3D11DeviceContext *context, IDXGISwapChain1 *swap,
                           UINT phase)
{
    ID3D11Texture2D *buffer = nullptr;
    require(swap->GetBuffer(0, __uuidof(ID3D11Texture2D),
                            reinterpret_cast<void **>(&buffer)));
    ID3D11RenderTargetView *view = nullptr;
    require(device->CreateRenderTargetView(buffer, nullptr, &view));
    D3D11_TEXTURE2D_DESC desc = {};
    buffer->GetDesc(&desc);
    RECT client = {};
    require(GetClientRect(hwnd, &client) ? S_OK : E_FAIL);
    record("flip-client-size", phase, client.right, client.bottom, S_OK);
    desc.Usage = D3D11_USAGE_STAGING;
    desc.BindFlags = desc.MiscFlags = 0;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    ID3D11Texture2D *readback = nullptr;
    require(device->CreateTexture2D(&desc, nullptr, &readback));
    float color[] = {phase ? 0.f : .25f, phase ? 0.f : .5f, phase ? 1.f : .75f,
                     1};
    UINT expected = phase ? 0xff0000ff : 0xff4080bf;
    bool haveFirst = false;
    DXGI_FRAME_STATISTICS first = {}, last = {};
    UINT firstPresent = 0, lastPresent = 0;
    require(swap->GetLastPresentCount(&firstPresent));
    ID3D11Predicate *empty = nullptr;
    D3D11_QUERY_DESC predicate = {D3D11_QUERY_OCCLUSION_PREDICATE, 0};
    require(device->CreatePredicate(&predicate, &empty));
    context->Begin(empty);
    context->End(empty);
    for (UINT frame = 0; frame < 120; frame++) {
        messages();
        context->ClearRenderTargetView(view, color);
        if (frame == 0) {
            context->CopyResource(readback, buffer);
            D3D11_MAPPED_SUBRESOURCE mapped = {};
            require(context->Map(readback, 0, D3D11_MAP_READ, 0, &mapped));
            for (UINT y = 0; y < desc.Height; y++) {
                const auto *row = reinterpret_cast<const UINT *>(
                    static_cast<const BYTE *>(mapped.pData) +
                    y * mapped.RowPitch);
                for (UINT x = 0; x < desc.Width; x++) {
                    require(row[x] == expected ? S_OK : E_FAIL);
                }
            }
            context->Unmap(readback, 0);
            record("flip-buffer-pixels", phase, desc.Width, desc.Height, S_OK);
        }
        context->SetPredication(empty, FALSE);
        HRESULT result = swap->Present(1, 0);
        context->SetPredication(nullptr, FALSE);
        if (result != S_OK) {
            record("flip-present-failed", phase, frame, lastPresent, result);
            record("flip-window-state", phase, GetForegroundWindow() == hwnd,
                   IsWindowVisible(hwnd) | IsIconic(hwnd) << 1, S_OK);
            DWORD owner = 0;
            GetWindowThreadProcessId(GetForegroundWindow(), &owner);
            record("flip-foreground-process", phase, owner,
                   GetCurrentProcessId(), S_OK);
            record("flip-device-removed-reason", phase, 0, 0,
                   device->GetDeviceRemovedReason());
            require(E_FAIL);
        }
        require(swap->GetLastPresentCount(&lastPresent));
        if (lastPresent <= firstPresent) {
            record("flip-present-id-failed", phase, firstPresent, lastPresent,
                   E_FAIL);
            require(E_FAIL);
        }
        if (frame % 30 == 29 || frame == 119) {
            result = swap->GetFrameStatistics(&last);
            record("flip-statistics", phase, last.PresentCount,
                   last.SyncRefreshCount, result);
            if (result == DXGI_ERROR_FRAME_STATISTICS_DISJOINT) {
                haveFirst = false;
                continue;
            }
            require(result);
            if (!haveFirst) {
                first = last;
                haveFirst = true;
            }
        }
    }
    empty->Release();
    require(lastPresent - firstPresent == 120 ? S_OK : E_FAIL);
    require(haveFirst && last.PresentCount > first.PresentCount &&
                    last.PresentRefreshCount >= first.PresentRefreshCount &&
                    last.SyncRefreshCount > first.SyncRefreshCount &&
                    last.SyncQPCTime.QuadPart > first.SyncQPCTime.QuadPart
                ? S_OK
                : E_FAIL);
    record("flip-present-count", phase, firstPresent, lastPresent, S_OK);
    record("flip-refresh-count", phase, first.SyncRefreshCount,
           last.SyncRefreshCount, S_OK);
    record("flip-qpc", phase, first.SyncQPCTime.QuadPart,
           last.SyncQPCTime.QuadPart, S_OK);
    if (phase) {
        record("fullscreen-capture-ready", phase, desc.Width, desc.Height,
               S_OK);
        for (UINT i = 0; i < 300; i++) {
            messages();
            Sleep(10);
        }
    }
    readback->Release();
    view->Release();
    buffer->Release();
}

enum class PresentationCheck { Both, Windowed, Fullscreen };

static void presentation_workload(HWND hwnd, PresentationCheck selection,
                                  D3D_DRIVER_TYPE driver)
{
    EXECUTION_STATE previous = SetThreadExecutionState(
        ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED);
    require(previous ? S_OK : E_FAIL);
    require(SetWindowPos(hwnd, HWND_TOP, 64, 64, 640, 360, SWP_SHOWWINDOW)
                ? S_OK
                : E_FAIL);
    record("flip-window-ready", 0, driver, now(), S_OK);
    D3D_FEATURE_LEVEL requested = D3D_FEATURE_LEVEL_10_0, actual;
    ID3D11Device *device = nullptr;
    ID3D11DeviceContext *context = nullptr;
    require(D3D11CreateDevice(nullptr, driver, nullptr,
                              D3D11_CREATE_DEVICE_BGRA_SUPPORT, &requested, 1,
                              D3D11_SDK_VERSION, &device, &actual, &context));
    require(actual == requested ? S_OK : E_FAIL);
    record("flip-device-ready", 0, actual, now(), S_OK);
    IDXGIDevice *dxgi = nullptr;
    require(device->QueryInterface(__uuidof(IDXGIDevice),
                                   reinterpret_cast<void **>(&dxgi)));
    IDXGIAdapter *adapter = nullptr;
    require(dxgi->GetAdapter(&adapter));
    IDXGIFactory2 *factory = nullptr;
    require(adapter->GetParent(__uuidof(IDXGIFactory2),
                               reinterpret_cast<void **>(&factory)));
    DXGI_ADAPTER_DESC adapterDesc = {};
    require(adapter->GetDesc(&adapterDesc));
    record("flip-adapter", 0, adapterDesc.VendorId, adapterDesc.DeviceId, S_OK);
    DXGI_SWAP_CHAIN_DESC1 desc = {};
    desc.Width = 640;
    desc.Height = 360;
    desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
    desc.SampleDesc.Count = 1;
    desc.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT;
    if (selection == PresentationCheck::Fullscreen) {
        desc.BufferUsage |= DXGI_USAGE_SHADER_INPUT;
    }
    desc.BufferCount = 2;
    desc.SwapEffect = DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL;
    IDXGISwapChain1 *swap = nullptr;
    require(factory->CreateSwapChainForHwnd(device, hwnd, &desc, nullptr,
                                            nullptr, &swap));
    require(factory->MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER));
    if (selection != PresentationCheck::Fullscreen) {
        present_frames(hwnd, device, context, swap, 0);
    }
    if (selection != PresentationCheck::Windowed) {
        IDXGIOutput *output = nullptr;
        require(swap->GetContainingOutput(&output));
        DXGI_OUTPUT_DESC display = {};
        require(output->GetDesc(&display));
        UINT width =
            display.DesktopCoordinates.right - display.DesktopCoordinates.left;
        UINT height =
            display.DesktopCoordinates.bottom - display.DesktopCoordinates.top;
        focus_present_window(hwnd);
        require(swap->SetFullscreenState(TRUE, output));
        BOOL fullscreen = FALSE;
        require(swap->GetFullscreenState(&fullscreen, nullptr));
        require(fullscreen ? S_OK : E_FAIL);
        // Flip-model transitions require ResizeBuffers before the next Present.
        require(swap->ResizeBuffers(0, width, height, DXGI_FORMAT_UNKNOWN, 0));
        present_frames(hwnd, device, context, swap, 1);
        require(swap->SetFullscreenState(FALSE, nullptr));
        require(swap->ResizeBuffers(0, 640, 360, DXGI_FORMAT_UNKNOWN, 0));
        output->Release();
    }
    swap->Release();
    factory->Release();
    adapter->Release();
    dxgi->Release();
    context->Release();
    device->Release();
    require(SetThreadExecutionState(previous) ? S_OK : E_FAIL);
    record("flip-complete", static_cast<UINT>(selection), driver,
           selection == PresentationCheck::Both ? 240 : 120, S_OK);
}
