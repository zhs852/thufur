static void depth_bytes(ID3D11DeviceContext *context, ID3D11Texture2D *staging,
                        UINT subresource, UINT width, DXGI_FORMAT format,
                        UINT expected, UINT stencil)
{
    D3D11_MAPPED_SUBRESOURCE mapped = {};
    require(context->Map(staging, subresource, D3D11_MAP_READ, 0, &mapped));
    UINT unit = format == DXGI_FORMAT_D16_UNORM              ? 2
                : format == DXGI_FORMAT_D32_FLOAT_S8X24_UINT ? 8
                                                             : 4;
    for (UINT y = 0; y < width; y++) {
        const auto *row =
            static_cast<const BYTE *>(mapped.pData) + y * mapped.RowPitch;
        for (UINT x = 0; x < width; x++) {
            UINT raw = 0;
            memcpy(&raw, row + x * unit, unit == 2 ? 2 : 4);
            UINT actual =
                format == DXGI_FORMAT_D24_UNORM_S8_UINT ? raw & 0xffffff : raw;
            if (actual != expected) {
                record("depth-api-bytes", format, actual, expected, E_FAIL);
                require(E_FAIL);
            }
            if (format == DXGI_FORMAT_D24_UNORM_S8_UINT || unit == 8) {
                UINT actualStencil = row[x * unit + (unit == 8 ? 4 : 3)];
                require(actualStencil == stencil ? S_OK : E_FAIL);
            }
        }
    }
    context->Unmap(staging, subresource);
}

static void depth_workload(bool warp)
{
    ID3D11Device *device = nullptr;
    ID3D11DeviceContext *context = nullptr;
    require(create_device11(warp, D3D_FEATURE_LEVEL_10_0, &device, &context));
    const char source[] =
        "cbuffer C:register(b0){uint reverse;uint nullPixel;};"
        "float4 vs(uint id:SV_VertexID):SV_Position {"
        "float2 p[3]={float2(-1,-1),float2(-1,3),float2(3,-1)};"
        "return float4(p[reverse?2-id:id],nullPixel?.5:.75,1);}"
        "struct O{float4 c:SV_Target;float d:SV_Depth;};"
        "O ps(){O o;o.c=float4(1,0,0,1);o.d=.5;return o;}";
    ID3D11PixelShader *pixels[3] = {};
    ID3D11VertexShader *vertex =
        vertex_shader(device, source, sizeof(source) - 1, "vs", "vs_4_0");
    pixels[0] =
        pixel_shader(device, source, sizeof(source) - 1, "ps", "ps_4_0");
    for (UINT kind = 0; kind < 2; kind++) {
        char sampled[512];
        int length =
            wsprintfA(sampled,
                      "Texture2DArray<%s> image:register(t0);"
                      "struct O{float4 c:SV_Target;float d:SV_Depth;};"
                      "O ps(){O o;o.c=%s;o.d=.5;return o;}",
                      kind ? "uint4" : "float",
                      kind ? "float4(image.Load(int4(0,0,0,0)))/255"
                           : "float4(image.Load(int4(0,0,0,0)),0,0,1)");
        pixels[kind + 1] =
            pixel_shader(device, sampled, length, "ps", "ps_4_0");
    }
    D3D11_BUFFER_DESC constant = {};
    constant.ByteWidth = 16;
    constant.BindFlags = D3D11_BIND_CONSTANT_BUFFER;
    ID3D11Buffer *arguments = nullptr;
    require(device->CreateBuffer(&constant, nullptr, &arguments));
    context->VSSetConstantBuffers(0, 1, &arguments);
    D3D11_RASTERIZER_DESC raster = {};
    raster.FillMode = D3D11_FILL_SOLID;
    raster.CullMode = D3D11_CULL_NONE;
    raster.DepthClipEnable = TRUE;
    ID3D11RasterizerState *rasterizer = nullptr;
    require(device->CreateRasterizerState(&raster, &rasterizer));
    context->RSSetState(rasterizer);
    ID3D11DepthStencilState *states[5] = {};
    for (UINT i = 0; i < 5; i++) {
        D3D11_DEPTH_STENCIL_DESC desc = {};
        desc.DepthEnable = i < 3;
        desc.DepthWriteMask =
            i ? D3D11_DEPTH_WRITE_MASK_ZERO : D3D11_DEPTH_WRITE_MASK_ALL;
        desc.DepthFunc = i == 0   ? D3D11_COMPARISON_LESS
                         : i == 1 ? D3D11_COMPARISON_GREATER
                                  : D3D11_COMPARISON_LESS_EQUAL;
        desc.StencilEnable = i >= 3;
        desc.StencilReadMask = 15;
        desc.StencilWriteMask = i == 3 ? 15 : 0;
        desc.FrontFace.StencilFailOp = desc.FrontFace.StencilDepthFailOp =
            D3D11_STENCIL_OP_KEEP;
        desc.FrontFace.StencilPassOp =
            i == 3 ? D3D11_STENCIL_OP_REPLACE : D3D11_STENCIL_OP_KEEP;
        desc.FrontFace.StencilFunc =
            i == 3 ? D3D11_COMPARISON_ALWAYS : D3D11_COMPARISON_EQUAL;
        desc.BackFace = desc.FrontFace;
        if (i == 3) {
            desc.BackFace.StencilPassOp = D3D11_STENCIL_OP_INVERT;
        }
        require(device->CreateDepthStencilState(&desc, &states[i]));
    }
    auto [target, output, readback] =
        readback_target(device, 4, 4, DXGI_FORMAT_R8G8B8A8_UNORM);
    context->VSSetShader(vertex, nullptr, 0);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    D3D11_VIEWPORT viewport = {0, 0, 4, 4, 0, 1};
    context->RSSetViewports(1, &viewport);
    {
        D3D11_DEPTH_STENCIL_DESC desc;
        states[4]->GetDesc(&desc);
        desc.DepthEnable = TRUE;
        desc.DepthWriteMask = D3D11_DEPTH_WRITE_MASK_ALL;
        desc.DepthFunc = D3D11_COMPARISON_NEVER;
        desc.FrontFace.StencilFunc = desc.BackFace.StencilFunc =
            D3D11_COMPARISON_NEVER;
        ID3D11DepthStencilState *unbound = nullptr;
        require(device->CreateDepthStencilState(&desc, &unbound));
        UINT values[4] = {};
        context->UpdateSubresource(arguments, 0, nullptr, values, 0, 0);
        context->OMSetRenderTargets(1, &output, nullptr);
        context->OMSetDepthStencilState(unbound, 0);
        context->PSSetShader(pixels[0], nullptr, 0);
        const float blue[] = {0, 0, 1, 1};
        context->ClearRenderTargetView(output, blue);
        context->Draw(3, 0);
        execution_pixels(context, target, readback, 0xff0000ff);
        unbound->Release();
        record("depth-api-unbound-tests", warp, 0, 0, S_OK);
    }
    const DXGI_FORMAT formats[] = {
        DXGI_FORMAT_D16_UNORM, DXGI_FORMAT_D24_UNORM_S8_UINT,
        DXGI_FORMAT_D32_FLOAT, DXGI_FORMAT_D32_FLOAT_S8X24_UINT};
    for (auto format : formats) {
        bool wide = format == DXGI_FORMAT_D32_FLOAT_S8X24_UINT;
        bool stencil = wide || format == DXGI_FORMAT_D24_UNORM_S8_UINT;
        DXGI_FORMAT storage = wide      ? DXGI_FORMAT_R32G8X24_TYPELESS
                              : stencil ? DXGI_FORMAT_R24G8_TYPELESS
                              : format == DXGI_FORMAT_D16_UNORM
                                  ? DXGI_FORMAT_R16_TYPELESS
                                  : DXGI_FORMAT_R32_TYPELESS;
        DXGI_FORMAT sample = wide      ? DXGI_FORMAT_R32_FLOAT_X8X24_TYPELESS
                             : stencil ? DXGI_FORMAT_R24_UNORM_X8_TYPELESS
                             : format == DXGI_FORMAT_D16_UNORM
                                 ? DXGI_FORMAT_R16_UNORM
                                 : DXGI_FORMAT_R32_FLOAT;
        UINT half = format == DXGI_FORMAT_D16_UNORM           ? 0x8000
                    : format == DXGI_FORMAT_D24_UNORM_S8_UINT ? 0x800000
                                                              : 0x3f000000;
        UINT quarter = format == DXGI_FORMAT_D16_UNORM           ? 0x4000
                       : format == DXGI_FORMAT_D24_UNORM_S8_UINT ? 0x400000
                                                                 : 0x3e800000;
        for (UINT typeless = 0; typeless < 2; typeless++) {
            record("depth-api-case", format, typeless, 0, S_OK);
            D3D11_TEXTURE2D_DESC desc = {};
            desc.Width = desc.Height = 8;
            desc.MipLevels = desc.ArraySize = 2;
            desc.SampleDesc.Count = 1;
            desc.Format = typeless ? storage : format;
            desc.BindFlags = D3D11_BIND_DEPTH_STENCIL |
                             (typeless ? D3D11_BIND_SHADER_RESOURCE : 0);
            ID3D11Texture2D *image = nullptr, *bytes = nullptr;
            HRESULT created = device->CreateTexture2D(&desc, nullptr, &image);
            record("depth-api-resource", format, typeless, 0, created);
            require(created);
            desc.Format = storage;
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
            created = device->CreateTexture2D(&desc, nullptr, &bytes);
            record("depth-api-resource", format, typeless, 1, created);
            require(created);
            ID3D11DepthStencilView *views[2] = {};
            D3D11_DEPTH_STENCIL_VIEW_DESC dsv = {};
            dsv.Format = format;
            dsv.ViewDimension = D3D11_DSV_DIMENSION_TEXTURE2DARRAY;
            dsv.Texture2DArray.ArraySize = 1;
            for (UINT i = 0; i < 2; i++) {
                dsv.Texture2DArray.FirstArraySlice =
                    dsv.Texture2DArray.MipSlice = i ? 0 : 1;
                created =
                    device->CreateDepthStencilView(image, &dsv, &views[i]);
                record("depth-api-view", format, i, dsv.Flags, created);
                require(created);
            }
            dsv.Flags = D3D11_DSV_READ_ONLY_DEPTH |
                        (stencil ? D3D11_DSV_READ_ONLY_STENCIL : 0);
            ID3D11DepthStencilView *readonly = nullptr;
            created = device->CreateDepthStencilView(image, &dsv, &readonly);
            record("depth-api-readonly-rejected", format, typeless, 0, created);
            require(created == E_INVALIDARG && !readonly ? S_OK : E_FAIL);
            UINT flags =
                D3D11_CLEAR_DEPTH | (stencil ? D3D11_CLEAR_STENCIL : 0);
            context->ClearDepthStencilView(views[1], flags, .25f, 0xc3);
            context->ClearDepthStencilView(views[0], flags, 1, 0x65);
            UINT stencilValue = 0x65;
            for (UINT pass = 0; pass < (stencil ? 7u : 4u); pass++) {
                const float blue[] = {0, 0, 1, 1};
                context->ClearRenderTargetView(output, blue);
                context->OMSetRenderTargets(1, &output, views[0]);
                UINT reverse[4] = {pass == 6 ? 1u : 0u, 0, 0, 0};
                context->UpdateSubresource(arguments, 0, nullptr, reverse, 0,
                                           0);
                context->PSSetShader(pixels[0], nullptr, 0);
                UINT state = !stencil && pass == 3 ? 4
                             : pass < 4            ? pass
                             : pass == 6           ? 3
                                                   : 4;
                UINT reference = pass == 3 || pass == 6 ? 0x3a
                                 : pass == 4            ? 0x16b
                                                        : 0x16a;
                context->OMSetDepthStencilState(states[state], reference);
                context->Draw(3, 0);
                bool drawn = pass != 1 && pass != 4;
                execution_pixels(context, target, readback,
                                 drawn ? 0xff0000ff : 0xffff0000);
                if (pass == 3) {
                    stencilValue = 0x6a;
                }
                if (pass == 6) {
                    stencilValue = 0x65;
                }
                context->CopyResource(bytes, image);
                depth_bytes(context, bytes, 3, 4, format, half, stencilValue);
                depth_bytes(context, bytes, 0, 8, format, quarter, 0xc3);
                record("depth-api-pass", format, typeless, pass, S_OK);
            }
            if (typeless) {
                D3D11_SHADER_RESOURCE_VIEW_DESC srv = {};
                srv.Format = sample;
                srv.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE2DARRAY;
                srv.Texture2DArray.MostDetailedMip =
                    srv.Texture2DArray.FirstArraySlice = 1;
                srv.Texture2DArray.MipLevels = srv.Texture2DArray.ArraySize = 1;
                ID3D11ShaderResourceView *view = nullptr;
                require(device->CreateShaderResourceView(image, &srv, &view));
                context->PSSetShaderResources(0, 1, &view);
                ID3D11ShaderResourceView *bound = nullptr;
                context->PSGetShaderResources(0, 1, &bound);
                require(!bound ? S_OK : E_FAIL);
                context->OMSetRenderTargets(1, &output, nullptr);
                context->OMSetDepthStencilState(states[2], 0);
                context->PSSetShaderResources(0, 1, &view);
                context->PSGetShaderResources(0, 1, &bound);
                require(bound == view ? S_OK : E_FAIL);
                bound->Release();
                context->PSSetShader(pixels[1], nullptr, 0);
                context->Draw(3, 0);
                execution_pixels(context, target, readback, 0xff000080);
                ID3D11ShaderResourceView *empty = nullptr;
                context->PSSetShaderResources(0, 1, &empty);
                view->Release();
                if (stencil) {
                    srv.Format = wide ? DXGI_FORMAT_X32_TYPELESS_G8X24_UINT
                                      : DXGI_FORMAT_X24_TYPELESS_G8_UINT;
                    require(
                        device->CreateShaderResourceView(image, &srv, &view));
                    const UINT values[] = {101, 167};
                    for (UINT value : values) {
                        context->ClearDepthStencilView(
                            views[0], D3D11_CLEAR_STENCIL, 0, value);
                        context->PSSetShaderResources(0, 1, &view);
                        context->PSSetShader(pixels[2], nullptr, 0);
                        context->Draw(3, 0);
                        execution_pixels(context, target, readback,
                                         0x01000000 | value << 8);
                        context->PSSetShaderResources(0, 1, &empty);
                    }
                    view->Release();
                }
            }
            if (!typeless && (format == DXGI_FORMAT_D24_UNORM_S8_UINT ||
                              format == DXGI_FORMAT_D32_FLOAT)) {
                UINT values[4] = {0, 1, 0, 0};
                context->UpdateSubresource(arguments, 0, nullptr, values, 0, 0);
                context->PSSetShader(nullptr, nullptr, 0);
                context->OMSetDepthStencilState(states[0], 0);
                for (UINT colorBound = 0; colorBound < 2; colorBound++) {
                    const float blue[] = {0, 0, 1, 1};
                    context->ClearRenderTargetView(output, blue);
                    context->ClearDepthStencilView(views[0], flags, 1, 0x65);
                    context->OMSetRenderTargets(
                        colorBound, colorBound ? &output : nullptr, views[0]);
                    context->Draw(3, 0);
                    execution_pixels(context, target, readback, 0xffff0000);
                    context->CopyResource(bytes, image);
                    depth_bytes(context, bytes, 3, 4, format, half, 0x65);
                    depth_bytes(context, bytes, 0, 8, format, quarter, 0xc3);
                    record("depth-api-null-pixel", format, colorBound, 0, S_OK);
                }
            }
            context->OMSetRenderTargets(0, nullptr, nullptr);
            for (auto *view : views) {
                view->Release();
            }
            bytes->Release();
            image->Release();
        }
    }
    context->ClearState();
    for (auto *state : states) {
        state->Release();
    }
    for (auto *pixel : pixels) {
        pixel->Release();
    }
    vertex->Release();
    rasterizer->Release();
    arguments->Release();
    output->Release();
    target->Release();
    readback->Release();
    require(device->GetDeviceRemovedReason());
    context->Release();
    device->Release();
    record("depth-api-complete", warp, 8, 4, S_OK);
}

static void multisample_pixels(ID3D11DeviceContext *context,
                               ID3D11Texture2D *target,
                               ID3D11Texture2D *staging,
                               const float expected[4])
{
    context->CopyResource(staging, target);
    D3D11_MAPPED_SUBRESOURCE mapped = {};
    require(context->Map(staging, 0, D3D11_MAP_READ, 0, &mapped));
    for (UINT y = 0; y < 4; y++) {
        const auto *row = reinterpret_cast<const float *>(
            static_cast<const BYTE *>(mapped.pData) + y * mapped.RowPitch);
        for (UINT x = 0; x < 4; x++) {
            for (UINT c = 0; c < 4; c++) {
                float difference = row[x * 4 + c] - expected[c];
                if (!(difference >= -.003f && difference <= .003f)) {
                    UINT actualBits, expectedBits;
                    memcpy(&actualBits, &row[x * 4 + c], 4);
                    memcpy(&expectedBits, &expected[c], 4);
                    record("msaa-pixel", c, actualBits, expectedBits, E_FAIL);
                    for (UINT channel = 0; channel < 4; channel++) {
                        memcpy(&actualBits, &row[x * 4 + channel], 4);
                        memcpy(&expectedBits, &expected[channel], 4);
                        record("msaa-channel", channel, actualBits,
                               expectedBits, E_FAIL);
                    }
                    ID3D11Device *device = nullptr;
                    context->GetDevice(&device);
                    record("msaa-device-status", x, y, 0,
                           device->GetDeviceRemovedReason());
                    device->Release();
                    require(E_FAIL);
                }
            }
        }
    }
    context->Unmap(staging, 0);
}

static void multisample_workload(bool warp, UINT samples = 4, bool fl11 = false)
{
    ID3D11Device *device = nullptr;
    ID3D11DeviceContext *context = nullptr;
    D3D_FEATURE_LEVEL level =
        fl11 ? D3D_FEATURE_LEVEL_11_0 : D3D_FEATURE_LEVEL_10_1;
    require(create_device11(warp, level, &device, &context));
    record("msaa-device", warp, level, 0, S_OK);
    // The runtime enables multisample and depth destinations at FL10.1.
    constexpr UINT imagesToCheck = 2;
    // The required FL10.1 4x rows. Channels default to (0,0,0,1), except A8.
    struct Format {
        DXGI_FORMAT format;
        UINT channels, kind;
        float resolved;
    };
    const Format formats[] = {
        {DXGI_FORMAT_R32G32B32A32_FLOAT, 15, 0, .5f},
        {DXGI_FORMAT_R32G32B32A32_UINT, 15, 1, 0},
        {DXGI_FORMAT_R32G32B32A32_SINT, 15, 2, 0},
        {DXGI_FORMAT_R16G16B16A16_FLOAT, 15, 0, .5f},
        {DXGI_FORMAT_R16G16B16A16_UNORM, 15, 0, 32768.0f / 65535},
        {DXGI_FORMAT_R16G16B16A16_UINT, 15, 1, 0},
        {DXGI_FORMAT_R16G16B16A16_SNORM, 15, 0, 16384.0f / 32767},
        {DXGI_FORMAT_R16G16B16A16_SINT, 15, 2, 0},
        {DXGI_FORMAT_R32G32_FLOAT, 3, 0, .5f},
        {DXGI_FORMAT_R32G32_UINT, 3, 1, 0},
        {DXGI_FORMAT_R32G32_SINT, 3, 2, 0},
        {DXGI_FORMAT_R10G10B10A2_UNORM, 15, 0, 512.0f / 1023},
        {DXGI_FORMAT_R10G10B10A2_UINT, 15, 1, 0},
        {DXGI_FORMAT_R11G11B10_FLOAT, 7, 0, .5f},
        {DXGI_FORMAT_R8G8B8A8_UNORM, 15, 0, 128.0f / 255},
        {DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, 15, 0, .7529422f},
        {DXGI_FORMAT_R8G8B8A8_UINT, 15, 1, 0},
        {DXGI_FORMAT_R8G8B8A8_SNORM, 15, 0, 64.0f / 127},
        {DXGI_FORMAT_R8G8B8A8_SINT, 15, 2, 0},
        {DXGI_FORMAT_R16G16_FLOAT, 3, 0, .5f},
        {DXGI_FORMAT_R16G16_UNORM, 3, 0, 32768.0f / 65535},
        {DXGI_FORMAT_R16G16_UINT, 3, 1, 0},
        {DXGI_FORMAT_R16G16_SNORM, 3, 0, 16384.0f / 32767},
        {DXGI_FORMAT_R16G16_SINT, 3, 2, 0},
        {DXGI_FORMAT_R32_FLOAT, 1, 0, .5f},
        {DXGI_FORMAT_R32_UINT, 1, 1, 0},
        {DXGI_FORMAT_R32_SINT, 1, 2, 0},
        {DXGI_FORMAT_R8G8_UNORM, 3, 0, 128.0f / 255},
        {DXGI_FORMAT_R8G8_UINT, 3, 1, 0},
        {DXGI_FORMAT_R8G8_SNORM, 3, 0, 64.0f / 127},
        {DXGI_FORMAT_R8G8_SINT, 3, 2, 0},
        {DXGI_FORMAT_R16_FLOAT, 1, 0, .5f},
        {DXGI_FORMAT_R16_UNORM, 1, 0, 32768.0f / 65535},
        {DXGI_FORMAT_R16_UINT, 1, 1, 0},
        {DXGI_FORMAT_R16_SNORM, 1, 0, 16384.0f / 32767},
        {DXGI_FORMAT_R16_SINT, 1, 2, 0},
        {DXGI_FORMAT_R8_UNORM, 1, 0, 128.0f / 255},
        {DXGI_FORMAT_R8_UINT, 1, 1, 0},
        {DXGI_FORMAT_R8_SNORM, 1, 0, 64.0f / 127},
        {DXGI_FORMAT_R8_SINT, 1, 2, 0},
        {DXGI_FORMAT_A8_UNORM, 8, 0, 128.0f / 255},
        {DXGI_FORMAT_B5G6R5_UNORM, 7, 0, 16.0f / 31},
        {DXGI_FORMAT_B8G8R8A8_UNORM, 15, 0, 128.0f / 255},
        {DXGI_FORMAT_B8G8R8A8_UNORM_SRGB, 15, 0, .7529422f},
        {DXGI_FORMAT_B8G8R8X8_UNORM, 7, 0, 128.0f / 255},
        {DXGI_FORMAT_B8G8R8X8_UNORM_SRGB, 7, 0, .7529422f},
    };
    const char vertexSource[] =
        "float4 vs(uint id:SV_VertexID):SV_Position{"
        "float2 p[3]={float2(-1,-1),float2(-1,3),float2(3,-1)};"
        "return float4(p[id],.5,1);}";
    ID3D11VertexShader *vertex = vertex_shader(
        device, vertexSource, sizeof(vertexSource) - 1, "vs", "vs_4_0");
    record("msaa-vertex", 0, 0, 0, S_OK);
    ID3D11PixelShader *writes[3] = {}, *loads[3][8] = {};
    const char *types[] = {"float4", "uint4", "int4"};
    for (UINT kind = 0; kind < 3; kind++) {
        for (UINT load = 0; load <= samples; load++) {
            char source[512];
            int length =
                load ? wsprintfA(
                           source,
                           "Texture2DMSArray<%s,%u> image:register(t0);"
                           "float4 ps(float4 p:SV_Position):SV_Target{"
                           "return float4(image.Load(int3(int2(p.xy),0),%u));}",
                           types[kind], samples, load - 1)
                     : wsprintfA(source,
                                 "%s ps():SV_Target{return %s(0,1,0,0);}",
                                 types[kind], types[kind]);
            ID3DBlob *code = compile_shader(source, length, "ps", "ps_4_0");
            record("msaa-shader", kind, load, 0, S_OK);
            require(device->CreatePixelShader(
                code->GetBufferPointer(), code->GetBufferSize(), nullptr,
                load ? &loads[kind][load - 1] : &writes[kind]));
            code->Release();
        }
    }
    const char resolveSource[] = "Texture2DArray<float4> image:register(t0);"
                                 "float4 ps(float4 p:SV_Position):SV_Target{"
                                 "return image.Load(int4(int2(p.xy),0,0));}";
    ID3D11PixelShader *resolved = pixel_shader(
        device, resolveSource, sizeof(resolveSource) - 1, "ps", "ps_4_0");
    D3D11_RASTERIZER_DESC raster = {};
    raster.FillMode = D3D11_FILL_SOLID;
    raster.CullMode = D3D11_CULL_NONE;
    raster.DepthClipEnable = raster.MultisampleEnable = TRUE;
    ID3D11RasterizerState *rasterizer = nullptr;
    require(device->CreateRasterizerState(&raster, &rasterizer));
    context->RSSetState(rasterizer);
    context->VSSetShader(vertex, nullptr, 0);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    D3D11_VIEWPORT viewport = {0, 0, 4, 4, 0, 1};
    context->RSSetViewports(1, &viewport);
    auto [target, output, staging] =
        readback_target(device, 4, 4, DXGI_FORMAT_R32G32B32A32_FLOAT);
    D3D11_TEXTURE2D_DESC desc = {};
    desc.Width = desc.Height = 4;
    desc.MipLevels = 1;
    desc.ArraySize = 2;
    desc.BindFlags = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
    for (const auto &format : formats) {
        bool wide = format.format == DXGI_FORMAT_R32G32B32A32_FLOAT ||
                    format.format == DXGI_FORMAT_R32G32B32A32_UINT ||
                    format.format == DXGI_FORMAT_R32G32B32A32_SINT;
        if (wide != (fl11 && samples == 4)) {
            continue;
        }
        UINT quality = 0, support = 0;
        require(device->CheckMultisampleQualityLevels(format.format, samples,
                                                      &quality));
        require(device->CheckFormatSupport(format.format, &support));
        record("msaa-format", format.format, quality, support, S_OK);
        require(quality ? S_OK : E_FAIL);
        require((support & (D3D11_FORMAT_SUPPORT_MULTISAMPLE_RENDERTARGET |
                            D3D11_FORMAT_SUPPORT_MULTISAMPLE_LOAD)) ==
                        (D3D11_FORMAT_SUPPORT_MULTISAMPLE_RENDERTARGET |
                         D3D11_FORMAT_SUPPORT_MULTISAMPLE_LOAD)
                    ? S_OK
                    : E_FAIL);
        desc.Format = format.format;
        desc.SampleDesc.Count = samples;
        ID3D11Texture2D *images[2] = {};
        require(device->CreateTexture2D(&desc, nullptr, &images[0]));
        require(device->CreateTexture2D(&desc, nullptr, &images[1]));
        D3D11_RENDER_TARGET_VIEW_DESC rtv = {};
        rtv.Format = format.format;
        rtv.ViewDimension = D3D11_RTV_DIMENSION_TEXTURE2DMSARRAY;
        rtv.Texture2DMSArray.FirstArraySlice = 1;
        rtv.Texture2DMSArray.ArraySize = 1;
        ID3D11RenderTargetView *view = nullptr;
        require(device->CreateRenderTargetView(images[0], &rtv, &view));
        const float initial[] = {1, 0, 0, 1};
        context->ClearRenderTargetView(view, initial);
        context->OMSetRenderTargets(1, &view, nullptr);
        // Resolve sRGB at 1/4 and 3/4 to avoid the rounding tie near 1/2.
        bool srgb = format.format == DXGI_FORMAT_R8G8B8A8_UNORM_SRGB ||
                    format.format == DXGI_FORMAT_B8G8R8A8_UNORM_SRGB ||
                    format.format == DXGI_FORMAT_B8G8R8X8_UNORM_SRGB;
        UINT mask = srgb ? 0x11 : 0x55;
        context->OMSetBlendState(nullptr, nullptr, mask);
        context->PSSetShader(writes[format.kind], nullptr, 0);
        context->Draw(3, 0);
        context->OMSetRenderTargets(0, nullptr, nullptr);
        context->CopyResource(images[1], images[0]);
        context->OMSetRenderTargets(1, &output, nullptr);
        context->OMSetBlendState(nullptr, nullptr, UINT_MAX);
        D3D11_SHADER_RESOURCE_VIEW_DESC srv = {};
        srv.Format = format.format;
        srv.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE2DMSARRAY;
        srv.Texture2DMSArray.FirstArraySlice = 1;
        srv.Texture2DMSArray.ArraySize = 1;
        for (UINT imageIndex = 0; imageIndex < imagesToCheck; imageIndex++) {
            auto *image = images[imageIndex];
            ID3D11ShaderResourceView *sampled = nullptr;
            require(device->CreateShaderResourceView(image, &srv, &sampled));
            context->PSSetShaderResources(0, 1, &sampled);
            for (UINT sample = 0; sample < samples; sample++) {
                context->PSSetShader(loads[format.kind][sample], nullptr, 0);
                context->Draw(3, 0);
                float expected[] = {0, 0, 0, 1};
                if (!(mask & (1u << sample))) {
                    expected[0] = format.channels & 1 ? 1.0f : 0;
                } else {
                    expected[1] = format.channels & 2 ? 1.0f : 0;
                    expected[3] = format.channels & 8 ? 0 : 1.0f;
                }
                record("msaa-load", format.format, image == images[1], sample,
                       S_OK);
                multisample_pixels(context, target, staging, expected);
            }
            ID3D11ShaderResourceView *empty = nullptr;
            context->PSSetShaderResources(0, 1, &empty);
            sampled->Release();
        }
        if (!format.kind) {
            desc.SampleDesc.Count = 1;
            ID3D11Texture2D *single = nullptr;
            require(device->CreateTexture2D(&desc, nullptr, &single));
            context->ResolveSubresource(single, 1, images[imagesToCheck - 1], 1,
                                        format.format);
            srv.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE2DARRAY;
            srv.Texture2DArray.MostDetailedMip = 0;
            srv.Texture2DArray.MipLevels = 1;
            srv.Texture2DArray.FirstArraySlice = 1;
            srv.Texture2DArray.ArraySize = 1;
            ID3D11ShaderResourceView *sampled = nullptr;
            require(device->CreateShaderResourceView(single, &srv, &sampled));
            context->PSSetShaderResources(0, 1, &sampled);
            context->PSSetShader(resolved, nullptr, 0);
            context->Draw(3, 0);
            float expected[] = {format.channels & 1 ? format.resolved : 0,
                                format.channels & 2 ? format.resolved : 0, 0,
                                format.channels & 8 ? format.resolved : 1.0f};
            if (format.format == DXGI_FORMAT_R10G10B10A2_UNORM) {
                expected[3] = 2.0f / 3;
            } else if (format.format == DXGI_FORMAT_B5G6R5_UNORM) {
                expected[1] = 32.0f / 63;
            } else if (srgb) {
                expected[1] = .2501583f;
                expected[3] = format.channels & 8 ? 191.0f / 255 : 1.0f;
            }
            multisample_pixels(context, target, staging, expected);
            ID3D11ShaderResourceView *empty = nullptr;
            context->PSSetShaderResources(0, 1, &empty);
            sampled->Release();
            single->Release();
        }
        view->Release();
        for (UINT imageIndex = 0; imageIndex < imagesToCheck; imageIndex++) {
            images[imageIndex]->Release();
        }
    }
    const DXGI_FORMAT depthFormats[] = {
        DXGI_FORMAT_D16_UNORM, DXGI_FORMAT_D24_UNORM_S8_UINT,
        DXGI_FORMAT_D32_FLOAT, DXGI_FORMAT_D32_FLOAT_S8X24_UINT};
    desc.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    desc.SampleDesc.Count = samples;
    ID3D11Texture2D *color = nullptr;
    ID3D11RenderTargetView *colorView = nullptr;
    require(device->CreateTexture2D(&desc, nullptr, &color));
    D3D11_RENDER_TARGET_VIEW_DESC colorDesc = {};
    colorDesc.Format = desc.Format;
    colorDesc.ViewDimension = D3D11_RTV_DIMENSION_TEXTURE2DMSARRAY;
    colorDesc.Texture2DMSArray.FirstArraySlice = 1;
    colorDesc.Texture2DMSArray.ArraySize = 1;
    require(device->CreateRenderTargetView(color, &colorDesc, &colorView));
    for (auto format : depthFormats) {
        if (fl11 && samples == 4) {
            break;
        }
        UINT quality = 0;
        require(
            device->CheckMultisampleQualityLevels(format, samples, &quality));
        require(quality ? S_OK : E_FAIL);
        record("msaa-depth-start", format, quality, level, S_OK);
        bool wide = format == DXGI_FORMAT_D32_FLOAT_S8X24_UINT;
        bool stencil = wide || format == DXGI_FORMAT_D24_UNORM_S8_UINT;
        desc.Format = wide      ? DXGI_FORMAT_R32G8X24_TYPELESS
                      : stencil ? DXGI_FORMAT_R24G8_TYPELESS
                      : format == DXGI_FORMAT_D16_UNORM
                          ? DXGI_FORMAT_R16_TYPELESS
                          : DXGI_FORMAT_R32_TYPELESS;
        desc.BindFlags = D3D11_BIND_DEPTH_STENCIL | D3D11_BIND_SHADER_RESOURCE;
        ID3D11Texture2D *images[2] = {};
        require(device->CreateTexture2D(&desc, nullptr, &images[0]));
        require(device->CreateTexture2D(&desc, nullptr, &images[1]));
        D3D11_DEPTH_STENCIL_VIEW_DESC dsv = {};
        dsv.Format = format;
        dsv.ViewDimension = D3D11_DSV_DIMENSION_TEXTURE2DMSARRAY;
        dsv.Texture2DMSArray.FirstArraySlice = 1;
        dsv.Texture2DMSArray.ArraySize = 1;
        ID3D11DepthStencilView *view = nullptr;
        require(device->CreateDepthStencilView(images[0], &dsv, &view));
        context->ClearDepthStencilView(
            view, D3D11_CLEAR_DEPTH | (stencil ? D3D11_CLEAR_STENCIL : 0), .75f,
            73);
        context->OMSetRenderTargets(1, &colorView, view);
        context->OMSetBlendState(nullptr, nullptr, samples == 8 ? 85 : 5);
        context->PSSetShader(writes[0], nullptr, 0);
        context->Draw(3, 0);
        context->OMSetRenderTargets(1, &output, nullptr);
        context->OMSetBlendState(nullptr, nullptr, UINT_MAX);
        context->CopyResource(images[1], images[0]);
        {
            D3D11_SHADER_RESOURCE_VIEW_DESC srv = {};
            srv.Format = wide      ? DXGI_FORMAT_R32_FLOAT_X8X24_TYPELESS
                         : stencil ? DXGI_FORMAT_R24_UNORM_X8_TYPELESS
                         : format == DXGI_FORMAT_D16_UNORM
                             ? DXGI_FORMAT_R16_UNORM
                             : DXGI_FORMAT_R32_FLOAT;
            srv.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE2DMSARRAY;
            srv.Texture2DMSArray.FirstArraySlice = 1;
            srv.Texture2DMSArray.ArraySize = 1;
            for (UINT imageIndex = 0; imageIndex < imagesToCheck;
                 imageIndex++) {
                auto *image = images[imageIndex];
                ID3D11ShaderResourceView *sampled = nullptr;
                require(
                    device->CreateShaderResourceView(image, &srv, &sampled));
                context->PSSetShaderResources(0, 1, &sampled);
                for (UINT sample = 0; sample < samples; sample++) {
                    context->PSSetShader(loads[0][sample], nullptr, 0);
                    context->Draw(3, 0);
                    const float expected[] = {sample & 1 ? .75f : .5f, 0, 0, 1};
                    multisample_pixels(context, target, staging, expected);
                }
                ID3D11ShaderResourceView *empty = nullptr;
                context->PSSetShaderResources(0, 1, &empty);
                sampled->Release();
            }
            if (stencil) {
                srv.Format = wide ? DXGI_FORMAT_X32_TYPELESS_G8X24_UINT
                                  : DXGI_FORMAT_X24_TYPELESS_G8_UINT;
                ID3D11ShaderResourceView *sampled = nullptr;
                require(device->CreateShaderResourceView(
                    images[imagesToCheck - 1], &srv, &sampled));
                context->PSSetShaderResources(0, 1, &sampled);
                context->PSSetShader(loads[1][0], nullptr, 0);
                context->Draw(3, 0);
                const float expected[] = {0, 73, 0, 1};
                multisample_pixels(context, target, staging, expected);
                ID3D11ShaderResourceView *empty = nullptr;
                context->PSSetShaderResources(0, 1, &empty);
                sampled->Release();
            }
        }
        D3D11_DEPTH_STENCIL_DESC depthState = {};
        depthState.DepthEnable = TRUE;
        depthState.DepthWriteMask = D3D11_DEPTH_WRITE_MASK_ALL;
        depthState.DepthFunc = D3D11_COMPARISON_LESS;
        depthState.StencilEnable = stencil;
        depthState.StencilReadMask = depthState.StencilWriteMask = 255;
        depthState.FrontFace.StencilFunc = D3D11_COMPARISON_EQUAL;
        depthState.FrontFace.StencilFailOp = D3D11_STENCIL_OP_KEEP;
        depthState.FrontFace.StencilDepthFailOp = D3D11_STENCIL_OP_KEEP;
        depthState.FrontFace.StencilPassOp = D3D11_STENCIL_OP_KEEP;
        depthState.BackFace = depthState.FrontFace;
        ID3D11DepthStencilState *state = nullptr;
        require(device->CreateDepthStencilState(&depthState, &state));
        context->OMSetDepthStencilState(state, 73);
        const float initial[] = {1, 0, 0, 1};
        context->ClearRenderTargetView(colorView, initial);
        context->OMSetRenderTargets(1, &colorView, view);
        context->PSSetShader(writes[0], nullptr, 0);
        context->Draw(3, 0);
        context->OMSetRenderTargets(1, &output, nullptr);
        context->OMSetDepthStencilState(nullptr, 0);
        state->Release();
        ID3D11ShaderResourceView *sampled = nullptr;
        D3D11_SHADER_RESOURCE_VIEW_DESC colorRead = {};
        colorRead.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
        colorRead.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE2DMSARRAY;
        colorRead.Texture2DMSArray.FirstArraySlice = 1;
        colorRead.Texture2DMSArray.ArraySize = 1;
        require(device->CreateShaderResourceView(color, &colorRead, &sampled));
        context->PSSetShaderResources(0, 1, &sampled);
        for (UINT sample = 0; sample < samples; sample++) {
            context->PSSetShader(loads[0][sample], nullptr, 0);
            context->Draw(3, 0);
            const float expected[] = {sample & 1 ? 0.0f : 1.0f,
                                      sample & 1 ? 1.0f : 0.0f, 0,
                                      sample & 1 ? 0.0f : 1.0f};
            multisample_pixels(context, target, staging, expected);
        }
        ID3D11ShaderResourceView *empty = nullptr;
        context->PSSetShaderResources(0, 1, &empty);
        sampled->Release();
        view->Release();
        for (UINT imageIndex = 0; imageIndex < imagesToCheck; imageIndex++) {
            images[imageIndex]->Release();
        }
        record("msaa-depth", format, quality, samples, S_OK);
    }
    context->ClearState();
    colorView->Release();
    color->Release();
    for (auto *shader : writes) {
        shader->Release();
    }
    for (auto &kind : loads) {
        for (auto *shader : kind) {
            if (shader) {
                shader->Release();
            }
        }
    }
    resolved->Release();
    vertex->Release();
    rasterizer->Release();
    output->Release();
    target->Release();
    staging->Release();
    require(device->GetDeviceRemovedReason());
    context->Release();
    device->Release();
    record("msaa-api-complete", warp,
           fl11 && samples == 4
               ? 3
               : ARRAYSIZE(formats) - 3 + ARRAYSIZE(depthFormats),
           samples, S_OK);
}
