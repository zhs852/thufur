#include <d2d1_1.h>
#include <dcomp.h>
#include <dwrite.h>

static void d2d_status(const char *name, HRESULT result)
{
    record(name, 0, 0, 0, result);
    require(result);
}
static void d2d_map_ready(ID3D11Device *device, ID3D11DeviceContext *context,
                          ID3D11Resource *resource,
                          D3D11_MAPPED_SUBRESOURCE *mapped)
{
    ULONGLONG start = GetTickCount64();
    UINT busy = 0;
    HRESULT result;
    do {
        result = context->Map(resource, 0, D3D11_MAP_READ,
                              D3D11_MAP_FLAG_DO_NOT_WAIT, mapped);
        if (result != DXGI_ERROR_WAS_STILL_DRAWING) {
            break;
        }
        require(device->GetDeviceRemovedReason());
        busy++;
        Sleep(1);
    } while (GetTickCount64() - start < 5000);
    d2d_status("nonblocking-map", result);
    record("nonblocking-map-busy", 0, busy, 0, S_OK);
}
static void direct2d_workload(HWND hwnd, bool warp)
{
    HMODULE d2dModule = LoadLibraryW(L"d2d1.dll");
    require(d2dModule ? S_OK : E_FAIL);
    using CreateFactory = HRESULT(WINAPI *)(
        D2D1_FACTORY_TYPE, REFIID, const D2D1_FACTORY_OPTIONS *, void **);
    auto createFactory = reinterpret_cast<CreateFactory>(
        GetProcAddress(d2dModule, "D2D1CreateFactory"));
    require(createFactory ? S_OK : E_FAIL);
    ID3D11Device *device = nullptr;
    ID3D11DeviceContext *context = nullptr;
    D3D_FEATURE_LEVEL requested = D3D_FEATURE_LEVEL_10_0, actual;
    d2d_status("d3d-device",
               D3D11CreateDevice(
                   nullptr,
                   warp ? D3D_DRIVER_TYPE_WARP : D3D_DRIVER_TYPE_HARDWARE,
                   nullptr, D3D11_CREATE_DEVICE_BGRA_SUPPORT, &requested, 1,
                   D3D11_SDK_VERSION, &device, &actual, &context));
    require(actual == requested ? S_OK : E_FAIL);
    ID3D11Device *peer = nullptr;
    ID3D11DeviceContext *peerContext = nullptr;
    d2d_status("peer-device",
               D3D11CreateDevice(
                   nullptr,
                   warp ? D3D_DRIVER_TYPE_WARP : D3D_DRIVER_TYPE_HARDWARE,
                   nullptr, D3D11_CREATE_DEVICE_BGRA_SUPPORT, nullptr, 0,
                   D3D11_SDK_VERSION, &peer, &actual, &peerContext));
    // The peer asks the runtime for its highest default feature level.
    require(actual >= requested ? S_OK : E_FAIL);
    record("peer-feature-level", 0, actual, 0, S_OK);
    IDXGIDevice *dxgi = nullptr;
    d2d_status("dxgi-device",
               device->QueryInterface(__uuidof(IDXGIDevice),
                                      reinterpret_cast<void **>(&dxgi)));
    IDXGIAdapter *adapter = nullptr;
    d2d_status("adapter", dxgi->GetAdapter(&adapter));
    IDXGIAdapter1 *adapter1 = nullptr;
    d2d_status("adapter1",
               adapter->QueryInterface(__uuidof(IDXGIAdapter1),
                                       reinterpret_cast<void **>(&adapter1)));
    DXGI_ADAPTER_DESC1 adapterDescription = {};
    d2d_status("adapter-description", adapter1->GetDesc1(&adapterDescription));
    require(!!(adapterDescription.Flags & DXGI_ADAPTER_FLAG_SOFTWARE) == warp
                ? S_OK
                : E_FAIL);
    record("d2d-software-adapter", 0, warp, 0, S_OK);
    adapter1->Release();
    adapter->Release();
    UINT inputSupport = 0;
    d2d_status("signed-input-support",
               device->CheckFormatSupport(DXGI_FORMAT_R32_SINT, &inputSupport));
    require(inputSupport & D3D11_FORMAT_SUPPORT_IA_VERTEX_BUFFER ? S_OK
                                                                 : E_FAIL);

    ID2D1Factory1 *factory = nullptr;
    d2d_status("d2d-factory",
               createFactory(D2D1_FACTORY_TYPE_MULTI_THREADED,
                             __uuidof(ID2D1Factory1), nullptr,
                             reinterpret_cast<void **>(&factory)));
    ID2D1Device *d2d = nullptr;
    d2d_status("d2d-device", factory->CreateDevice(dxgi, &d2d));
    ID2D1DeviceContext *drawing = nullptr;
    d2d_status("d2d-context", d2d->CreateDeviceContext(
                                  D2D1_DEVICE_CONTEXT_OPTIONS_NONE, &drawing));
    D2D1_BITMAP_PROPERTIES1 properties = {};
    properties.pixelFormat.format = DXGI_FORMAT_B8G8R8A8_UNORM;
    properties.pixelFormat.alphaMode = D2D1_ALPHA_MODE_PREMULTIPLIED;
    properties.dpiX = properties.dpiY = 96;
    properties.bitmapOptions = D2D1_BITMAP_OPTIONS_TARGET;
    IDXGIDevice *peerDxgi = nullptr;
    d2d_status("peer-dxgi",
               peer->QueryInterface(__uuidof(IDXGIDevice),
                                    reinterpret_cast<void **>(&peerDxgi)));
    ID2D1Device *peerD2D = nullptr;
    d2d_status("peer-d2d", factory->CreateDevice(peerDxgi, &peerD2D));
    ID2D1DeviceContext *peerDrawing = nullptr;
    d2d_status("peer-context",
               peerD2D->CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE,
                                            &peerDrawing));
    ID2D1Bitmap1 *peerBitmap = nullptr;
    d2d_status("peer-bitmap",
               peerDrawing->CreateBitmap(D2D1_SIZE_U{1, 1}, nullptr, 0,
                                         &properties, &peerBitmap));
    peerDrawing->SetTarget(peerBitmap);
    peerDrawing->BeginDraw();
    D2D1_COLOR_F peerColor = {0, 1, 0, 1};
    peerDrawing->Clear(&peerColor);
    d2d_status("peer-end", peerDrawing->EndDraw());
    ID2D1Bitmap1 *bitmap = nullptr;
    d2d_status("d2d-bitmap", drawing->CreateBitmap(D2D1_SIZE_U{2, 2}, nullptr,
                                                   0, &properties, &bitmap));
    drawing->SetTarget(bitmap);
    drawing->BeginDraw();
    D2D1_COLOR_F color = {.25f, .5f, .75f, 1};
    drawing->Clear(&color);
    ID2D1SolidColorBrush *brush = nullptr;
    D2D1_COLOR_F red = {1, 0, 0, 1};
    d2d_status("d2d-brush",
               drawing->CreateSolidColorBrush(&red, nullptr, &brush));
    drawing->SetAntialiasMode(D2D1_ANTIALIAS_MODE_ALIASED);
    D2D1_RECT_F rectangle = {0, 0, 1, 1};
    drawing->FillRectangle(&rectangle, brush);
    brush->Release();
    D2D1_BITMAP_PROPERTIES1 imageProperties = properties;
    imageProperties.bitmapOptions = D2D1_BITMAP_OPTIONS_NONE;
    UINT greenPixel = 0xff00ff00;
    ID2D1Bitmap1 *image = nullptr;
    d2d_status("d2d-image",
               drawing->CreateBitmap(D2D1_SIZE_U{1, 1}, &greenPixel, 4,
                                     &imageProperties, &image));
    D2D1_RECT_F imageDestination = {1, 1, 2, 2};
    drawing->DrawBitmap(image, &imageDestination, 1,
                        D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR, nullptr,
                        nullptr);
    d2d_status("d2d-end", drawing->EndDraw());
    image->Release();
    d2d_status("device-after-clear", device->GetDeviceRemovedReason());

    IDXGISurface *surface = nullptr;
    d2d_status("surface", bitmap->GetSurface(&surface));
    ID3D11Texture2D *texture = nullptr;
    d2d_status("texture",
               surface->QueryInterface(__uuidof(ID3D11Texture2D),
                                       reinterpret_cast<void **>(&texture)));
    D3D11_TEXTURE2D_DESC description = {};
    texture->GetDesc(&description);
    description.Usage = D3D11_USAGE_STAGING;
    description.BindFlags = description.MiscFlags = 0;
    description.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    ID3D11Texture2D *staging = nullptr;
    d2d_status("staging",
               device->CreateTexture2D(&description, nullptr, &staging));
    context->CopyResource(staging, texture);
    D3D11_MAPPED_SUBRESOURCE mapped = {};
    d2d_map_ready(device, context, staging, &mapped);
    for (UINT y = 0; y < 2; y++) {
        auto *row = reinterpret_cast<UINT *>(static_cast<BYTE *>(mapped.pData) +
                                             y * mapped.RowPitch);
        for (UINT x = 0; x < 2; x++) {
            UINT expected = x == 0 && y == 0   ? 0xffff0000
                            : x == 1 && y == 1 ? 0xff00ff00
                                               : 0xff4080bf;
            require(row[x] == expected ? S_OK : E_FAIL);
        }
    }
    context->Unmap(staging, 0);
    record("d2d-pixels", 0, 4, 0, S_OK);
    drawing->BeginDraw();
    D2D1_COLOR_F blue = {0, 0, 1, 1};
    drawing->Clear(&blue);
    d2d_status("d2d-repaint", drawing->EndDraw());
    D3D11_BOX corner = {0, 0, 0, 1, 1, 1};
    context->CopySubresourceRegion(staging, 0, 1, 0, 0, texture, 0, &corner);
    d2d_map_ready(device, context, staging, &mapped);
    for (UINT y = 0; y < 2; y++) {
        auto *row = reinterpret_cast<UINT *>(static_cast<BYTE *>(mapped.pData) +
                                             y * mapped.RowPitch);
        for (UINT x = 0; x < 2; x++) {
            UINT expected = x == 0 && y == 0   ? 0xffff0000
                            : x == 1 && y == 0 ? 0xff0000ff
                            : x == 1 && y == 1 ? 0xff00ff00
                                               : 0xff4080bf;
            require(row[x] == expected ? S_OK : E_FAIL);
        }
    }
    context->Unmap(staging, 0);
    record("d2d-nonblocking-recopy-pixels", 0, 4, 0, S_OK);

    HMODULE compositionModule = LoadLibraryW(L"dcomp.dll");
    require(compositionModule ? S_OK : E_FAIL);
    auto createComposition =
        reinterpret_cast<decltype(&DCompositionCreateDevice)>(
            GetProcAddress(compositionModule, "DCompositionCreateDevice"));
    require(createComposition ? S_OK : E_FAIL);
    IDCompositionDevice *composition = nullptr;
    d2d_status("composition-device",
               createComposition(dxgi, __uuidof(IDCompositionDevice),
                                 reinterpret_cast<void **>(&composition)));
    IDCompositionSurface *compositionSurface = nullptr;
    d2d_status("composition-surface",
               composition->CreateSurface(16, 16, DXGI_FORMAT_B8G8R8A8_UNORM,
                                          DXGI_ALPHA_MODE_PREMULTIPLIED,
                                          &compositionSurface));
    IDXGISurface *compositionDxgi = nullptr;
    POINT offset = {};
    d2d_status("composition-begin",
               compositionSurface->BeginDraw(
                   nullptr, __uuidof(IDXGISurface),
                   reinterpret_cast<void **>(&compositionDxgi), &offset));
    ID2D1Bitmap1 *compositionBitmap = nullptr;
    D2D1_BITMAP_PROPERTIES1 compositionProperties = properties;
    compositionProperties.bitmapOptions = static_cast<D2D1_BITMAP_OPTIONS>(
        D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW);
    d2d_status("composition-bitmap",
               drawing->CreateBitmapFromDxgiSurface(compositionDxgi,
                                                    &compositionProperties,
                                                    &compositionBitmap));
    drawing->SetTarget(compositionBitmap);
    HMODULE writeModule = LoadLibraryW(L"dwrite.dll");
    require(writeModule ? S_OK : E_FAIL);
    auto createWrite = reinterpret_cast<decltype(&DWriteCreateFactory)>(
        GetProcAddress(writeModule, "DWriteCreateFactory"));
    require(createWrite ? S_OK : E_FAIL);
    IDWriteFactory *write = nullptr;
    d2d_status("write-factory",
               createWrite(DWRITE_FACTORY_TYPE_SHARED, __uuidof(IDWriteFactory),
                           reinterpret_cast<IUnknown **>(&write)));
    IDWriteTextFormat *textFormat = nullptr;
    d2d_status("text-format",
               write->CreateTextFormat(
                   L"Segoe UI", nullptr, DWRITE_FONT_WEIGHT_NORMAL,
                   DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, 12,
                   L"en-US", &textFormat));
    drawing->SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
    drawing->BeginDraw();
    D2D1_RECT_F compositionClip = {
        static_cast<FLOAT>(offset.x), static_cast<FLOAT>(offset.y),
        static_cast<FLOAT>(offset.x + 16), static_cast<FLOAT>(offset.y + 16)};
    drawing->PushAxisAlignedClip(&compositionClip, D2D1_ANTIALIAS_MODE_ALIASED);
    D2D1_COLOR_F transparent = {};
    drawing->Clear(&transparent);
    ID2D1SolidColorBrush *compositionBrush = nullptr;
    d2d_status("composition-brush", drawing->CreateSolidColorBrush(
                                        &red, nullptr, &compositionBrush));
    D2D1_RECT_F compositionRectangle = {
        static_cast<FLOAT>(offset.x), static_cast<FLOAT>(offset.y),
        static_cast<FLOAT>(offset.x + 2), static_cast<FLOAT>(offset.y + 2)};
    drawing->FillRectangle(&compositionRectangle, compositionBrush);
    D2D1_COLOR_F white = {1, 1, 1, 1};
    compositionBrush->SetColor(&white);
    D2D1_RECT_F textRectangle = {
        static_cast<FLOAT>(offset.x + 4), static_cast<FLOAT>(offset.y),
        static_cast<FLOAT>(offset.x + 16), static_cast<FLOAT>(offset.y + 16)};
    drawing->DrawText(L"A", 1, textFormat, &textRectangle, compositionBrush,
                      D2D1_DRAW_TEXT_OPTIONS_NONE,
                      DWRITE_MEASURING_MODE_NATURAL);
    drawing->PopAxisAlignedClip();
    textFormat->Release();
    write->Release();
    compositionBrush->Release();
    HRESULT compositionResult = drawing->EndDraw();
    record("composition-device-status", 0, 0, 0,
           device->GetDeviceRemovedReason());
    d2d_status("composition-draw", compositionResult);
    FreeLibrary(writeModule);
    ID3D11Texture2D *compositionTexture = nullptr;
    d2d_status("composition-texture",
               compositionDxgi->QueryInterface(
                   __uuidof(ID3D11Texture2D),
                   reinterpret_cast<void **>(&compositionTexture)));
    D3D11_BOX compositionBox = {
        static_cast<UINT>(offset.x),     static_cast<UINT>(offset.y),     0,
        static_cast<UINT>(offset.x + 2), static_cast<UINT>(offset.y + 2), 1};
    context->CopySubresourceRegion(staging, 0, 0, 0, 0, compositionTexture, 0,
                                   &compositionBox);
    d2d_status("composition-map",
               context->Map(staging, 0, D3D11_MAP_READ, 0, &mapped));
    for (UINT y = 0; y < 2; y++) {
        const auto *row = reinterpret_cast<const UINT *>(
            static_cast<const BYTE *>(mapped.pData) + y * mapped.RowPitch);
        for (UINT x = 0; x < 2; x++) {
            require(row[x] == 0xffff0000 ? S_OK : E_FAIL);
        }
    }
    context->Unmap(staging, 0);
    record("composition-pixels", 0, 4, 0, S_OK);
    D3D11_TEXTURE2D_DESC glyphDescription = description;
    glyphDescription.Width = glyphDescription.Height = 16;
    ID3D11Texture2D *glyphReadback = nullptr;
    d2d_status(
        "glyph-staging",
        device->CreateTexture2D(&glyphDescription, nullptr, &glyphReadback));
    compositionBox.right += 14;
    compositionBox.bottom += 14;
    context->CopySubresourceRegion(glyphReadback, 0, 0, 0, 0,
                                   compositionTexture, 0, &compositionBox);
    d2d_status("glyph-map",
               context->Map(glyphReadback, 0, D3D11_MAP_READ, 0, &mapped));
    UINT glyphPixels = 0, glyphHash = 2166136261u;
    for (UINT y = 0; y < 16; y++) {
        const auto *row = reinterpret_cast<const UINT *>(
            static_cast<const BYTE *>(mapped.pData) + y * mapped.RowPitch);
        for (UINT x = 4; x < 16; x++) {
            glyphPixels += (row[x] & 0xffffff) != 0;
            glyphHash = (glyphHash ^ row[x]) * 16777619u;
        }
    }
    context->Unmap(glyphReadback, 0);
    glyphReadback->Release();
    require(glyphPixels != 0 && glyphPixels < 12 * 16 ? S_OK : E_FAIL);
    // Compare the glyph hash with WARP using the same Windows font build.
    record("glyph-pixels", 0, glyphPixels, glyphHash, S_OK);
    drawing->SetTarget(bitmap);
    compositionTexture->Release();
    compositionBitmap->Release();
    compositionDxgi->Release();
    d2d_status("composition-end", compositionSurface->EndDraw());
    IDCompositionTarget *compositionTarget = nullptr;
    IDCompositionVisual *compositionVisual = nullptr;
    d2d_status("composition-target", composition->CreateTargetForHwnd(
                                         hwnd, TRUE, &compositionTarget));
    d2d_status("composition-visual",
               composition->CreateVisual(&compositionVisual));
    d2d_status("composition-content",
               compositionVisual->SetContent(compositionSurface));
    d2d_status("composition-root",
               compositionTarget->SetRoot(compositionVisual));
    d2d_status("composition-commit", composition->Commit());
    d2d_status("composition-complete", composition->WaitForCommitCompletion());
    d2d_status("composition-detach", compositionTarget->SetRoot(nullptr));
    d2d_status("composition-detach-commit", composition->Commit());
    d2d_status("composition-detach-complete",
               composition->WaitForCommitCompletion());
    compositionVisual->Release();
    compositionTarget->Release();
    compositionSurface->Release();
    composition->Release();
    FreeLibrary(compositionModule);
    IDXGIDevice2 *policy = nullptr;
    d2d_status("dxgi-policy",
               dxgi->QueryInterface(__uuidof(IDXGIDevice2),
                                    reinterpret_cast<void **>(&policy)));
    IDXGIResource *stagingResource = nullptr;
    d2d_status(
        "staging-resource",
        staging->QueryInterface(__uuidof(IDXGIResource),
                                reinterpret_cast<void **>(&stagingResource)));
    d2d_status("offer-staging",
               policy->OfferResources(1, &stagingResource,
                                      DXGI_OFFER_RESOURCE_PRIORITY_NORMAL));
    BOOL discarded = FALSE;
    d2d_status("reclaim-staging",
               policy->ReclaimResources(1, &stagingResource, &discarded));
    d2d_status("device-after-offer", device->GetDeviceRemovedReason());
    UINT initial[] = {0xff0000ff, 0xff00ff00, 0xffff0000, 0xffffffff};
    D3D11_SUBRESOURCE_DATA immutableData = {initial, 8, sizeof(initial)};
    description.Usage = D3D11_USAGE_IMMUTABLE;
    description.BindFlags = D3D11_BIND_SHADER_RESOURCE;
    description.CPUAccessFlags = 0;
    ID3D11Texture2D *immutable = nullptr;
    d2d_status("immutable", device->CreateTexture2D(
                                &description, &immutableData, &immutable));
    IDXGIResource *immutableResource = nullptr;
    d2d_status("immutable-resource",
               immutable->QueryInterface(
                   __uuidof(IDXGIResource),
                   reinterpret_cast<void **>(&immutableResource)));
    require(policy->OfferResources(1, &immutableResource,
                                   DXGI_OFFER_RESOURCE_PRIORITY_NORMAL) ==
                    E_INVALIDARG
                ? S_OK
                : E_FAIL);
    d2d_status("immutable-offer-rejected", device->GetDeviceRemovedReason());
    immutableResource->Release();
    immutable->Release();
    stagingResource->Release();
    policy->Release();
    staging->Release();
    texture->Release();
    surface->Release();
    drawing->SetTarget(nullptr);
    bitmap->Release();
    drawing->Release();
    d2d->Release();
    dxgi->Release();
    factory->Release();
    context->Release();
    device->Release();
    peerDrawing->SetTarget(nullptr);
    peerBitmap->Release();
    peerDrawing->Release();
    peerD2D->Release();
    peerDxgi->Release();
    peerContext->Release();
    peer->Release();
    FreeLibrary(d2dModule);
    record("d2d-released", 0, 1, 0, S_OK);
}
