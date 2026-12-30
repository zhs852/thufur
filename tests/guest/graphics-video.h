#include <d3d11_1.h>

static void region_complete(ID3D11Device *device, ID3D11DeviceContext *context)
{
    D3D11_QUERY_DESC desc = {D3D11_QUERY_EVENT, 0};
    ID3D11Query *query = nullptr;
    require(device->CreateQuery(&desc, &query));
    context->End(query);
    context->Flush();
    BOOL complete = FALSE;
    HRESULT status = S_FALSE;
    for (UINT attempt = 0; attempt < 1000 && status == S_FALSE; attempt++) {
        status = context->GetData(query, &complete, sizeof(complete),
                                  D3D11_ASYNC_GETDATA_DONOTFLUSH);
        if (status == S_FALSE) {
            Sleep(5);
        }
    }
    require(status == S_OK && complete ? S_OK : E_FAIL);
    query->Release();
}

static void region_shared_image(ID3D11Device *device,
                                ID3D11DeviceContext *context,
                                D3D11_TEXTURE2D_DESC desc,
                                const D3D11_SUBRESOURCE_DATA *initial)
{
    desc.Usage = D3D11_USAGE_DEFAULT;
    desc.CPUAccessFlags = 0;
    desc.MiscFlags = D3D11_RESOURCE_MISC_SHARED;
    desc.ArraySize = 1;
    ID3D11Texture2D *shared = nullptr;
    require(device->CreateTexture2D(&desc, initial, &shared));
    region_complete(device, context);
    IDXGIResource *resource = nullptr;
    require(shared->QueryInterface(__uuidof(IDXGIResource),
                                   reinterpret_cast<void **>(&resource)));
    HANDLE handle = nullptr;
    require(resource->GetSharedHandle(&handle));
    resource->Release();
    IDXGIDevice *dxgi = nullptr;
    require(device->QueryInterface(__uuidof(IDXGIDevice),
                                   reinterpret_cast<void **>(&dxgi)));
    IDXGIAdapter *adapter = nullptr;
    require(dxgi->GetAdapter(&adapter));
    dxgi->Release();
    ID3D11Device *peer = nullptr;
    ID3D11DeviceContext *peerContext = nullptr;
    D3D_FEATURE_LEVEL level = D3D_FEATURE_LEVEL_10_0;
    require(D3D11CreateDevice(adapter, D3D_DRIVER_TYPE_UNKNOWN, nullptr, 0,
                              &level, 1, D3D11_SDK_VERSION, &peer, nullptr,
                              &peerContext));
    adapter->Release();
    ID3D11Texture2D *opened = nullptr, *copy = nullptr;
    require(peer->OpenSharedResource(handle, __uuidof(ID3D11Texture2D),
                                     reinterpret_cast<void **>(&opened)));
    desc.Usage = initial ? D3D11_USAGE_STAGING : D3D11_USAGE_DEFAULT;
    desc.BindFlags = desc.MiscFlags = 0;
    desc.CPUAccessFlags = initial ? D3D11_CPU_ACCESS_READ : 0;
    require(peer->CreateTexture2D(&desc, nullptr, &copy));
    peerContext->CopyResource(copy, opened);
    if (initial) {
        D3D11_MAPPED_SUBRESOURCE mapped = {};
        require(peerContext->Map(copy, 0, D3D11_MAP_READ, 0, &mapped));
        UINT rows = desc.Height +
                    (desc.Format == DXGI_FORMAT_NV12 ? desc.Height / 2 : 0);
        for (UINT y = 0; y < rows; y++) {
            const auto *row =
                static_cast<const BYTE *>(mapped.pData) + y * mapped.RowPitch;
            const auto *expected = static_cast<const BYTE *>(initial->pSysMem) +
                                   y * initial->SysMemPitch;
            for (UINT x = 0; x < initial->SysMemPitch; x++) {
                require(row[x] == expected[x] ? S_OK : E_FAIL);
            }
        }
        peerContext->Unmap(copy, 0);
    } else {
        region_complete(peer, peerContext);
    }
    require(peer->GetDeviceRemovedReason());
    copy->Release();
    opened->Release();
    peerContext->Release();
    peer->Release();
    shared->Release();
}

static void region_nv12_bytes(ID3D11DeviceContext *context,
                              ID3D11Texture2D *image, ID3D11Texture2D *staging,
                              const BYTE expected[2][24])
{
    context->CopyResource(staging, image);
    for (UINT layer = 0; layer < 2; layer++) {
        D3D11_MAPPED_SUBRESOURCE mapped = {};
        require(context->Map(staging, layer, D3D11_MAP_READ, 0, &mapped));
        for (UINT y = 0; y < 6; y++) {
            const auto *row =
                static_cast<const BYTE *>(mapped.pData) + y * mapped.RowPitch;
            for (UINT x = 0; x < 4; x++) {
                if (row[x] != expected[layer][y * 4 + x]) {
                    record("nv12-byte", layer * 24 + y * 4 + x, row[x],
                           expected[layer][y * 4 + x], E_FAIL);
                    require(E_FAIL);
                }
            }
        }
        context->Unmap(staging, layer);
    }
}

static void region_nv12_views(ID3D11Device *device,
                              ID3D11DeviceContext *context,
                              ID3D11Texture2D *target,
                              ID3D11Texture2D *readback,
                              ID3D11RenderTargetView *output, bool warp)
{
    UINT support = 0;
    require(device->CheckFormatSupport(DXGI_FORMAT_NV12, &support));
    UINT required =
        D3D11_FORMAT_SUPPORT_TEXTURE2D | D3D11_FORMAT_SUPPORT_SHADER_LOAD |
        D3D11_FORMAT_SUPPORT_SHADER_SAMPLE |
        D3D11_FORMAT_SUPPORT_RENDER_TARGET | D3D11_FORMAT_SUPPORT_BLENDABLE |
        D3D11_FORMAT_SUPPORT_CPU_LOCKABLE;
    record("nv12-support", DXGI_FORMAT_NV12, support, required, S_OK);
    require((support & required) == required ? S_OK : E_FAIL);
    ID3D11DeviceContext1 *context1 = nullptr;
    require(context->QueryInterface(__uuidof(ID3D11DeviceContext1),
                                    reinterpret_cast<void **>(&context1)));
    BYTE raw[2][24];
    for (UINT layer = 0; layer < 2; layer++) {
        for (UINT i = 0; i < 24; i++) {
            raw[layer][i] = i < 16  ? (layer ? 239 : 17)
                            : i % 2 ? (layer ? 127 : 211)
                                    : (layer ? 31 : 61);
        }
    }
    D3D11_TEXTURE2D_DESC desc = {};
    desc.Width = desc.Height = 4;
    desc.MipLevels = desc.SampleDesc.Count = 1;
    desc.ArraySize = 2;
    desc.Format = DXGI_FORMAT_NV12;
    desc.BindFlags = D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET;
    D3D11_SUBRESOURCE_DATA initial[2] = {{raw[0], 4, 0}, {raw[1], 4, 0}};
    ID3D11Texture2D *image = nullptr, *staging = nullptr;
    require(device->CreateTexture2D(&desc, initial, &image));
    desc.Usage = D3D11_USAGE_STAGING;
    desc.BindFlags = 0;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    require(device->CreateTexture2D(&desc, nullptr, &staging));
    region_nv12_bytes(context, image, staging, raw);
    D3D11_SAMPLER_DESC sampling = {};
    sampling.Filter = D3D11_FILTER_MIN_MAG_MIP_LINEAR;
    sampling.AddressU = sampling.AddressV = sampling.AddressW =
        D3D11_TEXTURE_ADDRESS_CLAMP;
    ID3D11SamplerState *sampler = nullptr;
    require(device->CreateSamplerState(&sampling, &sampler));
    context->PSSetSamplers(0, 1, &sampler);
    D3D11_BLEND_DESC blending = {};
    auto &blend = blending.RenderTarget[0];
    blend.BlendEnable = TRUE;
    blend.SrcBlend = blend.DestBlend = D3D11_BLEND_ONE;
    blend.BlendOp = blend.BlendOpAlpha = D3D11_BLEND_OP_ADD;
    blend.SrcBlendAlpha = D3D11_BLEND_ONE;
    blend.DestBlendAlpha = D3D11_BLEND_ZERO;
    blend.RenderTargetWriteMask = D3D11_COLOR_WRITE_ENABLE_ALL;
    ID3D11BlendState *add = nullptr;
    require(device->CreateBlendState(&blending, &add));
    const DXGI_FORMAT formats[] = {DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8_UINT,
                                   DXGI_FORMAT_R8G8_UNORM,
                                   DXGI_FORMAT_R8G8_UINT};
    for (UINT kind = 0; kind < ARRAYSIZE(formats); kind++) {
        bool integer = kind % 2 != 0, chroma = kind >= 2;
        UINT size = chroma ? 2 : 4;
        D3D11_SHADER_RESOURCE_VIEW_DESC view = {};
        view.Format = formats[kind];
        view.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE2DARRAY;
        view.Texture2DArray.MipLevels = view.Texture2DArray.ArraySize = 1;
        view.Texture2DArray.FirstArraySlice = 1;
        ID3D11ShaderResourceView *srv = nullptr;
        require(device->CreateShaderResourceView(image, &view, &srv));
        D3D11_RENDER_TARGET_VIEW_DESC render = {};
        render.Format = formats[kind];
        render.ViewDimension = D3D11_RTV_DIMENSION_TEXTURE2DARRAY;
        render.Texture2DArray.ArraySize = 1;
        render.Texture2DArray.FirstArraySlice = 1;
        ID3D11RenderTargetView *rtv = nullptr;
        require(device->CreateRenderTargetView(image, &render, &rtv));
        context->OMSetRenderTargets(1, &rtv, nullptr);
        D3D11_VIEWPORT viewport = {
            0, 0, static_cast<float>(size), static_cast<float>(size), 0, 1};
        context->RSSetViewports(1, &viewport);
        const float clear[4] = {integer ? 32.f : 32.f / 255,
                                integer ? 96.f : 96.f / 255, 0, 1};
        context->ClearRenderTargetView(rtv, clear);
        for (UINT i = chroma ? 16 : 0; i < (chroma ? 24u : 16u); i++) {
            raw[1][i] = chroma && i % 2 ? 96 : 32;
        }
        region_nv12_bytes(context, image, staging, raw);
        record("nv12-clear", kind, 0, 0, S_OK);
        for (UINT pass = 0; pass < (integer ? 1u : 2u); pass++) {
            const char *source =
                integer ? "uint4 ps():SV_Target{return uint4(64,128,0,1);}"
                : pass
                    ? "float4 ps():SV_Target{return float4(1.0/255,2.0/255,0,0);}"
                    : "float4 ps():SV_Target{return float4(64.0/255,128.0/255,0,1);}";
            ID3D11PixelShader *pixel =
                pixel_shader(device, source, lstrlenA(source), "ps", "ps_4_0");
            context->PSSetShader(pixel, nullptr, 0);
            context->OMSetBlendState(pass ? add : nullptr, nullptr, UINT_MAX);
            context->Draw(3, 0);
            for (UINT i = chroma ? 16 : 0; i < (chroma ? 24u : 16u); i++) {
                raw[1][i] =
                    static_cast<BYTE>((chroma && i % 2 ? 128 : 64) +
                                      (pass ? (chroma && i % 2 ? 2 : 1) : 0));
            }
            region_nv12_bytes(context, image, staging, raw);
            record("nv12-render", kind, pass, 0, S_OK);
            context->PSSetShader(nullptr, nullptr, 0);
            pixel->Release();
        }
        context->OMSetBlendState(nullptr, nullptr, UINT_MAX);
        D3D11_RECT rectangle = {
            static_cast<LONG>(size / 2), static_cast<LONG>(size / 2),
            static_cast<LONG>(size), static_cast<LONG>(size)};
        const float rectangleColor[4] = {integer ? 192.f : 192.f / 255,
                                         integer ? 224.f : 224.f / 255, 0, 1};
        context1->ClearView(rtv, rectangleColor, &rectangle, 1);
        for (UINT y = size / 2; y < size; y++) {
            for (UINT x = size / 2; x < size; x++) {
                UINT at = chroma ? 16 + y * 4 + x * 2 : y * 4 + x;
                raw[1][at] = 192;
                if (chroma) {
                    raw[1][at + 1] = 224;
                }
            }
        }
        region_nv12_bytes(context, image, staging, raw);
        record("nv12-clear-view", kind, 0, 0, S_OK);
        context->OMSetRenderTargets(1, &output, nullptr);
        viewport.Width = viewport.Height = 1;
        context->RSSetViewports(1, &viewport);
        context->PSSetShaderResources(0, 1, &srv);
        for (UINT operation = 0; operation < (integer ? 2u : 3u); operation++) {
            char source[512];
            int length = wsprintfA(
                source,
                "Texture2DArray<%s> image:register(t0);SamplerState sampling:register(s0);"
                "float4 ps():SV_Target {%s}",
                integer ? "uint4" : "float4",
                operation == 1
                    ? "uint w,h,a,m;image.GetDimensions(0,w,h,a,m);return float4(w,h,a,m);"
                : operation == 2
                    ? "return image.SampleLevel(sampling,float3(.75,.75,0),0);"
                    : "return float4(image.Load(int4(1,1,0,0))); ");
            ID3D11PixelShader *pixel =
                pixel_shader(device, source, length, "ps", "ps_4_0");
            context->PSSetShader(pixel, nullptr, 0);
            context->Draw(3, 0);
            context->CopyResource(readback, target);
            D3D11_MAPPED_SUBRESOURCE mapped = {};
            require(context->Map(readback, 0, D3D11_MAP_READ, 0, &mapped));
            const auto *actual = static_cast<const float *>(mapped.pData);
            UINT x = operation == 2 ? size - 1 : 1, y = x;
            UINT at = chroma ? 16 + y * 4 + x * 2 : y * 4 + x;
            float expected[4] = {
                raw[1][at] / (integer ? 1.f : 255.f),
                chroma ? raw[1][at + 1] / (integer ? 1.f : 255.f) : 0, 0, 1};
            if (operation == 1) {
                // This Windows WARP reports the luma extent for chroma;
                // native views retain the specified half-sized extent.
                expected[0] = expected[1] =
                    warp ? 4.f : static_cast<float>(size);
                expected[2] = expected[3] = 1;
                record("nv12-dimensions", formats[kind],
                       static_cast<UINT>(actual[0]),
                       static_cast<UINT>(actual[1]), S_OK);
            }
            if (warp && chroma && operation == 2) {
                // The same WARP extent error samples outside the UV plane.
                expected[0] = expected[1] = 0;
                record("nv12-warp-chroma-sampling", formats[kind], 0, 0,
                       S_FALSE);
            }
            for (UINT c = 0; c < 4; c++) {
                float difference = actual[c] - expected[c];
                if (!(difference >= -.00001f && difference <= .00001f)) {
                    UINT value, wanted;
                    memcpy(&value, &actual[c], sizeof(value));
                    memcpy(&wanted, &expected[c], sizeof(wanted));
                    record("nv12-pixel", kind * 12 + operation * 4 + c, value,
                           wanted, E_FAIL);
                    require(E_FAIL);
                }
            }
            context->Unmap(readback, 0);
            context->PSSetShader(nullptr, nullptr, 0);
            pixel->Release();
        }
        ID3D11ShaderResourceView *empty = nullptr;
        context->PSSetShaderResources(0, 1, &empty);
        srv->Release();
        rtv->Release();
        record("nv12-plane", formats[kind], size, integer, S_OK);
    }
    const BYTE update[6] = {221, 221, 221, 221, 17, 239};
    D3D11_BOX box = {2, 2, 0, 4, 4, 1};
    context->UpdateSubresource(image, 1, &box, update, 2, 0);
    const UINT positions[] = {10, 11, 14, 15};
    for (UINT i : positions) {
        raw[1][i] = 221;
    }
    raw[1][22] = 17;
    raw[1][23] = 239;
    region_nv12_bytes(context, image, staging, raw);
    desc.BindFlags = D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET;
    region_shared_image(device, context, desc, initial);
    D3D11_SHADER_RESOURCE_VIEW_DESC invalid = {};
    invalid.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    invalid.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE2DARRAY;
    invalid.Texture2DArray.MipLevels = invalid.Texture2DArray.ArraySize = 1;
    ID3D11ShaderResourceView *bad = nullptr;
    HRESULT rejected = device->CreateShaderResourceView(image, &invalid, &bad);
    if (bad) {
        bad->Release();
    }
    require(rejected == E_INVALIDARG ? S_OK : E_FAIL);
    region_nv12_bytes(context, image, staging, raw);
    require(device->GetDeviceRemovedReason());
    context1->Release();
    staging->Release();
    image->Release();
    sampler->Release();
    add->Release();
    record("nv12-updates-shared", 0, 24, 0, S_OK);
}

static void region_opaque(ID3D11Device *device, ID3D11DeviceContext *context)
{
    UINT support = 0;
    require(device->CheckFormatSupport(DXGI_FORMAT_420_OPAQUE, &support));
    require((support & (D3D11_FORMAT_SUPPORT_TEXTURE2D |
                        D3D11_FORMAT_SUPPORT_CPU_LOCKABLE)) ==
                    D3D11_FORMAT_SUPPORT_TEXTURE2D
                ? S_OK
                : E_FAIL);
    D3D11_TEXTURE2D_DESC desc = {};
    desc.Width = desc.Height = 4;
    desc.MipLevels = desc.SampleDesc.Count = 1;
    desc.ArraySize = 2;
    desc.Format = DXGI_FORMAT_420_OPAQUE;
    ID3D11Texture2D *image = nullptr, *copy = nullptr;
    require(device->CreateTexture2D(&desc, nullptr, &image));
    require(device->CreateTexture2D(&desc, nullptr, &copy));
    context->CopyResource(copy, image);
    region_complete(device, context);
    copy->Release();
    image->Release();
    region_shared_image(device, context, desc, nullptr);
    desc.Usage = D3D11_USAGE_STAGING;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    image = nullptr;
    HRESULT mapped = device->CreateTexture2D(&desc, nullptr, &image);
    if (image) {
        image->Release();
    }
    require(mapped == E_INVALIDARG ? S_OK : E_FAIL);
    require(device->GetDeviceRemovedReason());
    record("opaque-storage-shared", 0, 2, 0, S_OK);
}

// The caller retains a fullscreen vertex shader and a one-pixel float target.
static void region_yuy2(ID3D11Device *device, ID3D11DeviceContext *context,
                        ID3D11Texture2D *target, ID3D11Texture2D *readback)
{
    UINT support = 0;
    require(device->CheckFormatSupport(DXGI_FORMAT_YUY2, &support));
    require(support & D3D11_FORMAT_SUPPORT_TEXTURE2D ? S_OK : E_FAIL);
    const BYTE original[2][4] = {{17, 253, 193, 7}, {239, 61, 3, 211}};
    BYTE raw[2][16];
    for (UINT layer = 0; layer < 2; layer++) {
        for (UINT i = 0; i < 16; i++) {
            raw[layer][i] = original[layer][i % 4];
        }
    }
    D3D11_TEXTURE2D_DESC packed = {};
    packed.Width = 4;
    packed.Height = 2;
    packed.MipLevels = packed.SampleDesc.Count = 1;
    packed.ArraySize = 2;
    packed.Format = DXGI_FORMAT_YUY2;
    packed.BindFlags = D3D11_BIND_SHADER_RESOURCE;
    D3D11_SUBRESOURCE_DATA initial[2] = {{raw[0], 8, 0}, {raw[1], 8, 0}};
    ID3D11Texture2D *image = nullptr, *bytes = nullptr;
    require(device->CreateTexture2D(&packed, initial, &image));
    packed.Usage = D3D11_USAGE_STAGING;
    packed.BindFlags = 0;
    packed.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    require(device->CreateTexture2D(&packed, nullptr, &bytes));
    D3D11_SAMPLER_DESC sampling = {};
    sampling.Filter = D3D11_FILTER_MIN_MAG_MIP_LINEAR;
    sampling.AddressU = sampling.AddressV = sampling.AddressW =
        D3D11_TEXTURE_ADDRESS_CLAMP;
    ID3D11SamplerState *sampler = nullptr;
    require(device->CreateSamplerState(&sampling, &sampler));
    context->PSSetSamplers(0, 1, &sampler);
    const DXGI_FORMAT views[] = {DXGI_FORMAT_R8G8B8A8_UNORM,
                                 DXGI_FORMAT_R8G8B8A8_UINT,
                                 DXGI_FORMAT_R8G8_B8G8_UNORM};
    for (UINT kind = 0; kind < ARRAYSIZE(views); kind++) {
        D3D11_SHADER_RESOURCE_VIEW_DESC view = {};
        view.Format = views[kind];
        view.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE2DARRAY;
        view.Texture2DArray.MipLevels = view.Texture2DArray.ArraySize = 1;
        view.Texture2DArray.FirstArraySlice = 1;
        ID3D11ShaderResourceView *srv = nullptr;
        require(device->CreateShaderResourceView(image, &view, &srv));
        context->PSSetShaderResources(0, 1, &srv);
        for (UINT dimensions = 0; dimensions < (kind == 0 ? 3u : 2u);
             dimensions++) {
            char source[512];
            int length = wsprintfA(
                source,
                "Texture2DArray<%s> image:register(t0);"
                "SamplerState sampling:register(s0);"
                "float4 ps():SV_Target {%s}",
                kind == 1 ? "uint4" : "float4",
                dimensions == 2
                    ? "return image.SampleLevel(sampling,float3(.5,.5,0),0);"
                : dimensions ? "uint w,h,a,m;image.GetDimensions(0,w,h,a,m);"
                               "return float4(w,h,a,m);"
                             : "return float4(image.Load(int4(1,1,0,0))); ");
            ID3D11PixelShader *pixel =
                pixel_shader(device, source, length, "ps", "ps_4_0");
            context->PSSetShader(pixel, nullptr, 0);
            for (UINT update = 0; update < 2; update++) {
                const BYTE values[2][4] = {{239, 61, 3, 211},
                                           {31, 127, 223, 251}};
                for (UINT i = 0; i < 16; i++) {
                    raw[1][i] = values[update][i % 4];
                }
                context->UpdateSubresource(image, 1, nullptr, raw[1], 8, 0);
                context->Draw(3, 0);
                context->CopyResource(readback, target);
                D3D11_MAPPED_SUBRESOURCE mapped = {};
                require(context->Map(readback, 0, D3D11_MAP_READ, 0, &mapped));
                const auto *actual = static_cast<const float *>(mapped.pData);
                float expected[4];
                for (UINT c = 0; c < 4; c++) {
                    expected[c] = values[update][c] / (kind == 1 ? 1.f : 255.f);
                }
                if (kind == 2) {
                    expected[0] = values[update][0] / 255.f;
                    expected[1] = values[update][3] / 255.f;
                    expected[2] = values[update][2] / 255.f;
                    expected[3] = 1;
                }
                if (dimensions == 1) {
                    expected[0] = kind == 2 ? 4.f : 2.f;
                    expected[1] = 2;
                    expected[2] = expected[3] = 1;
                }
                for (UINT c = 0; c < 4; c++) {
                    float difference = actual[c] - expected[c];
                    require(difference >= -.00001f && difference <= .00001f
                                ? S_OK
                                : E_FAIL);
                }
                context->Unmap(readback, 0);
                record("yuy2-view", views[kind], dimensions, update, S_OK);
            }
            context->PSSetShader(nullptr, nullptr, 0);
            pixel->Release();
        }
        ID3D11ShaderResourceView *empty = nullptr;
        context->PSSetShaderResources(0, 1, &empty);
        srv->Release();
    }
    context->CopyResource(bytes, image);
    for (UINT layer = 0; layer < 2; layer++) {
        D3D11_MAPPED_SUBRESOURCE mapped = {};
        require(context->Map(bytes, layer, D3D11_MAP_READ, 0, &mapped));
        for (UINT y = 0; y < 2; y++) {
            const auto *row =
                static_cast<const BYTE *>(mapped.pData) + y * mapped.RowPitch;
            for (UINT x = 0; x < 8; x++) {
                require(row[x] == raw[layer][y * 8 + x] ? S_OK : E_FAIL);
            }
        }
        context->Unmap(bytes, layer);
    }
    require(device->GetDeviceRemovedReason());
    packed.BindFlags = D3D11_BIND_SHADER_RESOURCE;
    region_shared_image(device, context, packed, initial);
    record("yuy2-shared-bytes", 0, 16, 0, S_OK);
    bytes->Release();
    image->Release();
    sampler->Release();
}
