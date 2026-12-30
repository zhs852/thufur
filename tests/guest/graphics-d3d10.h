#include <d3d10_1.h>

static void d3d10_workload(bool warp, bool sm41 = false)
{
    HMODULE runtime = LoadLibraryW(sm41 ? L"d3d10_1.dll" : L"d3d10.dll");
    require(runtime ? S_OK : E_FAIL);
    ID3D10Device *device = nullptr;
    auto driver = warp ? D3D10_DRIVER_TYPE_WARP : D3D10_DRIVER_TYPE_HARDWARE;
    HRESULT created;
    if (sm41) {
        auto create = reinterpret_cast<decltype(&D3D10CreateDevice1)>(
            GetProcAddress(runtime, "D3D10CreateDevice1"));
        require(create ? S_OK : E_FAIL);
        ID3D10Device1 *advanced = nullptr;
        created = create(nullptr, driver, nullptr, 0, D3D10_FEATURE_LEVEL_10_1,
                         D3D10_1_SDK_VERSION, &advanced);
        if (SUCCEEDED(created)) {
            require(advanced->GetFeatureLevel() == D3D10_FEATURE_LEVEL_10_1
                        ? S_OK
                        : E_FAIL);
        }
        device = advanced;
    } else {
        auto create = reinterpret_cast<decltype(&D3D10CreateDevice)>(
            GetProcAddress(runtime, "D3D10CreateDevice"));
        require(create ? S_OK : E_FAIL);
        created =
            create(nullptr, driver, nullptr, 0, D3D10_SDK_VERSION, &device);
    }
    record(sm41 ? "d3d10.1-create" : "d3d10-create", warp, 0, 0, created);
    require(created);
    IDXGIDevice *dxgi = nullptr;
    IDXGIAdapter *adapter = nullptr;
    IDXGIAdapter1 *adapter1 = nullptr;
    require(device->QueryInterface(__uuidof(IDXGIDevice),
                                   reinterpret_cast<void **>(&dxgi)));
    require(dxgi->GetAdapter(&adapter));
    require(adapter->QueryInterface(__uuidof(IDXGIAdapter1),
                                    reinterpret_cast<void **>(&adapter1)));
    DXGI_ADAPTER_DESC1 description = {};
    require(adapter1->GetDesc1(&description));
    require(!!(description.Flags & DXGI_ADAPTER_FLAG_SOFTWARE) == warp
                ? S_OK
                : E_FAIL);
    adapter1->Release();
    adapter->Release();
    dxgi->Release();

    const char source[] =
        "cbuffer C:register(b0){float4 color;}"
        "float4 vs(uint id:SV_VertexID):SV_Position{"
        "float2 p[3]={float2(-1,-1),float2(-1,3),float2(3,-1)};"
        "return float4(p[id],0,1);}"
        "float4 ps():SV_Target{return color;}";
    ID3DBlob *vs = compile_shader(source, sizeof(source) - 1, "vs",
                                  sm41 ? "vs_4_1" : "vs_4_0");
    ID3DBlob *ps = compile_shader(source, sizeof(source) - 1, "ps",
                                  sm41 ? "ps_4_1" : "ps_4_0");
    ID3D10VertexShader *vertex = nullptr;
    ID3D10PixelShader *pixel = nullptr;
    require(device->CreateVertexShader(vs->GetBufferPointer(),
                                       vs->GetBufferSize(), &vertex));
    require(device->CreatePixelShader(ps->GetBufferPointer(),
                                      ps->GetBufferSize(), &pixel));
    vs->Release();
    ps->Release();
    device->VSSetShader(vertex);
    device->PSSetShader(pixel);
    device->IASetPrimitiveTopology(D3D10_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    D3D10_VIEWPORT viewport = {0, 0, 5, 3, 0, 1};
    device->RSSetViewports(1, &viewport);
    D3D10_RASTERIZER_DESC rasterDescription = {};
    rasterDescription.FillMode = D3D10_FILL_SOLID;
    rasterDescription.CullMode = D3D10_CULL_NONE;
    rasterDescription.DepthClipEnable = TRUE;
    ID3D10RasterizerState *raster = nullptr;
    require(device->CreateRasterizerState(&rasterDescription, &raster));
    device->RSSetState(raster);
    D3D10_BUFFER_DESC bufferDescription = {};
    bufferDescription.ByteWidth = 16;
    bufferDescription.Usage = D3D10_USAGE_DYNAMIC;
    bufferDescription.BindFlags = D3D10_BIND_CONSTANT_BUFFER;
    bufferDescription.CPUAccessFlags = D3D10_CPU_ACCESS_WRITE;
    ID3D10Buffer *constant = nullptr;
    require(device->CreateBuffer(&bufferDescription, nullptr, &constant));
    device->PSSetConstantBuffers(0, 1, &constant);
    D3D10_TEXTURE2D_DESC textureDescription = {};
    textureDescription.Width = 5;
    textureDescription.Height = 3;
    textureDescription.MipLevels = textureDescription.ArraySize =
        textureDescription.SampleDesc.Count = 1;
    textureDescription.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    textureDescription.BindFlags = D3D10_BIND_RENDER_TARGET;
    ID3D10Texture2D *targets[2] = {}, *readbacks[2] = {};
    ID3D10RenderTargetView *views[2] = {};
    for (UINT i = 0; i < 2; i++) {
        require(
            device->CreateTexture2D(&textureDescription, nullptr, &targets[i]));
        require(device->CreateRenderTargetView(targets[i], nullptr, &views[i]));
    }
    textureDescription.Usage = D3D10_USAGE_STAGING;
    textureDescription.BindFlags = 0;
    textureDescription.CPUAccessFlags = D3D10_CPU_ACCESS_READ;
    for (auto &readback : readbacks) {
        require(
            device->CreateTexture2D(&textureDescription, nullptr, &readback));
    }
    ID3D10Query *statistics = nullptr, *event = nullptr;
    D3D10_QUERY_DESC queryDescription = {D3D10_QUERY_PIPELINE_STATISTICS, 0};
    require(device->CreateQuery(&queryDescription, &statistics));
    queryDescription.Query = D3D10_QUERY_EVENT;
    require(device->CreateQuery(&queryDescription, &event));
    statistics->Begin();
    for (UINT i = 0; i < 2; i++) {
        void *mapped = nullptr;
        require(constant->Map(D3D10_MAP_WRITE_DISCARD, 0, &mapped));
        const FLOAT colors[2][4] = {{1, 0, 0, 1}, {0, 1, 0, 1}};
        memcpy(mapped, colors[i], sizeof(colors[i]));
        constant->Unmap();
        device->OMSetRenderTargets(1, &views[i], nullptr);
        device->Draw(3, 0);
    }
    statistics->End();
    for (UINT i = 0; i < 2; i++) {
        device->CopyResource(readbacks[i], targets[i]);
    }
    event->End();
    device->Flush();
    BOOL ready = FALSE;
    HRESULT result = S_FALSE;
    for (UINT i = 0; i < 5000 && result == S_FALSE; i++) {
        result = event->GetData(&ready, sizeof(ready),
                                D3D10_ASYNC_GETDATA_DONOTFLUSH);
        if (result == S_FALSE) {
            Sleep(1);
        }
    }
    require(result == S_OK && ready ? S_OK : E_FAIL);
    struct {
        D3D10_QUERY_DATA_PIPELINE_STATISTICS value;
        BYTE canary[16];
    } counts;
    memset(&counts, 0xa5, sizeof(counts));
    require(statistics->GetData(&counts.value, sizeof(counts.value),
                                D3D10_ASYNC_GETDATA_DONOTFLUSH) == S_OK
                ? S_OK
                : E_FAIL);
    require(counts.value.IAVertices == 6 && counts.value.IAPrimitives == 2 &&
                    counts.value.VSInvocations == 6 &&
                    counts.value.GSInvocations == 0 &&
                    counts.value.GSPrimitives == 0 &&
                    counts.value.PSInvocations >= 30
                ? S_OK
                : E_FAIL);
    for (BYTE byte : counts.canary) {
        require(byte == 0xa5 ? S_OK : E_FAIL);
    }
    for (UINT i = 0; i < 2; i++) {
        D3D10_MAPPED_TEXTURE2D mapped = {};
        require(readbacks[i]->Map(0, D3D10_MAP_READ, 0, &mapped));
        require(mapped.pData && mapped.RowPitch >= 20 ? S_OK : E_FAIL);
        for (UINT y = 0; y < 3; y++) {
            const BYTE *row =
                static_cast<const BYTE *>(mapped.pData) + y * mapped.RowPitch;
            for (UINT x = 0; x < 5; x++) {
                const BYTE expected[] = {BYTE(i ? 0 : 255), BYTE(i ? 255 : 0),
                                         0, 255};
                for (UINT c = 0; c < 4; c++) {
                    require(row[x * 4 + c] == expected[c] ? S_OK : E_FAIL);
                }
            }
        }
        readbacks[i]->Unmap(0);
    }
    require(device->GetDeviceRemovedReason());
    device->ClearState();
    event->Release();
    statistics->Release();
    for (UINT i = 0; i < 2; i++) {
        views[i]->Release();
        targets[i]->Release();
        readbacks[i]->Release();
    }
    constant->Release();
    raster->Release();
    pixel->Release();
    vertex->Release();
    device->Release();
    FreeLibrary(runtime);
    record("d3d10-runtime", warp, 2, 30, S_OK);
}
