// FL11 through the real runtime, with a WARP reference.
static void sm5_layered(bool warp)
{
    ID3D11Device *device = nullptr;
    ID3D11DeviceContext *context = nullptr;
    D3D_FEATURE_LEVEL level = D3D_FEATURE_LEVEL_11_0, actual;
    require(create_device11(warp, level, &device, &context, &actual));
    require(actual == level ? S_OK : E_FAIL);
    static const char source[] =
        "struct V{float4 p:SV_Position;uint layer:SV_RenderTargetArrayIndex;};"
        "float4 vs(uint id:SV_VertexID):SV_Position{return float4(id,0,0,1);}"
        "[maxvertexcount(4)]void gs(triangle float4 input[3]:SV_Position,inout TriangleStream<V> output){"
        "[unroll]for(uint i=0;i<4;i++){V v;v.p=float4(i<2?-1:1,(i&1)?-1:1,.5,1);"
        "v.layer=i==0?1:i==1?9:0;output.Append(v);}}"
        "float4 ps(V v):SV_Target{return float4(v.layer,.25,.5,1);}";
    ID3DBlob *vs = compile_shader(source, sizeof(source) - 1, "vs", "vs_5_0"),
             *gs = compile_shader(source, sizeof(source) - 1, "gs", "gs_5_0"),
             *ps = compile_shader(source, sizeof(source) - 1, "ps", "ps_5_0");
    ID3D11VertexShader *vertex = nullptr;
    ID3D11GeometryShader *geometry = nullptr;
    ID3D11PixelShader *pixel = nullptr;
    require(device->CreateVertexShader(vs->GetBufferPointer(),
                                       vs->GetBufferSize(), nullptr, &vertex));
    require(device->CreateGeometryShader(
        gs->GetBufferPointer(), gs->GetBufferSize(), nullptr, &geometry));
    require(device->CreatePixelShader(ps->GetBufferPointer(),
                                      ps->GetBufferSize(), nullptr, &pixel));
    D3D11_TEXTURE2D_DESC desc = {8,
                                 8,
                                 2,
                                 4,
                                 DXGI_FORMAT_R32G32B32A32_FLOAT,
                                 {1, 0},
                                 D3D11_USAGE_DEFAULT,
                                 D3D11_BIND_RENDER_TARGET,
                                 0,
                                 0};
    ID3D11Texture2D *color = nullptr, *depth = nullptr, *readColor = nullptr,
                    *readDepth = nullptr;
    require(device->CreateTexture2D(&desc, nullptr, &color));
    desc.Usage = D3D11_USAGE_STAGING;
    desc.BindFlags = 0;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    require(device->CreateTexture2D(&desc, nullptr, &readColor));
    desc.Format = DXGI_FORMAT_R32_TYPELESS;
    require(device->CreateTexture2D(&desc, nullptr, &readDepth));
    desc.Usage = D3D11_USAGE_DEFAULT;
    desc.BindFlags = D3D11_BIND_DEPTH_STENCIL;
    desc.CPUAccessFlags = 0;
    require(device->CreateTexture2D(&desc, nullptr, &depth));
    D3D11_RENDER_TARGET_VIEW_DESC rtv = {};
    rtv.Format = DXGI_FORMAT_R32G32B32A32_FLOAT;
    rtv.ViewDimension = D3D11_RTV_DIMENSION_TEXTURE2DARRAY;
    rtv.Texture2DArray = {1, 0, 4};
    D3D11_DEPTH_STENCIL_VIEW_DESC dsv = {};
    dsv.Format = DXGI_FORMAT_D32_FLOAT;
    dsv.ViewDimension = D3D11_DSV_DIMENSION_TEXTURE2DARRAY;
    dsv.Texture2DArray = {1, 0, 4};
    ID3D11RenderTargetView *allColor = nullptr, *target = nullptr;
    ID3D11DepthStencilView *allDepth = nullptr, *z = nullptr;
    require(device->CreateRenderTargetView(color, &rtv, &allColor));
    require(device->CreateDepthStencilView(depth, &dsv, &allDepth));
    const float clear[4] = {};
    context->ClearRenderTargetView(allColor, clear);
    context->ClearDepthStencilView(allDepth, D3D11_CLEAR_DEPTH, 1, 0);
    rtv.Texture2DArray = {1, 1, 2};
    dsv.Texture2DArray = {1, 1, 2};
    require(device->CreateRenderTargetView(color, &rtv, &target));
    require(device->CreateDepthStencilView(depth, &dsv, &z));
    D3D11_RASTERIZER_DESC raster = {};
    raster.FillMode = D3D11_FILL_SOLID;
    raster.CullMode = D3D11_CULL_NONE;
    raster.DepthClipEnable = TRUE;
    ID3D11RasterizerState *state = nullptr;
    require(device->CreateRasterizerState(&raster, &state));
    D3D11_VIEWPORT viewport = {0, 0, 4, 4, 0, 1};
    context->RSSetState(state);
    context->RSSetViewports(1, &viewport);
    context->OMSetRenderTargets(1, &target, z);
    context->VSSetShader(vertex, nullptr, 0);
    context->GSSetShader(geometry, nullptr, 0);
    context->PSSetShader(pixel, nullptr, 0);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    context->Draw(3, 0);
    context->CopyResource(readColor, color);
    context->CopyResource(readDepth, depth);
    UINT total = 0;
    for (UINT layer = 0; layer < 4; layer++) {
        D3D11_MAPPED_SUBRESOURCE c = {}, d = {};
        UINT sub = D3D11CalcSubresource(1, layer, 2), written = 0;
        require(context->Map(readColor, sub, D3D11_MAP_READ, 0, &c));
        require(context->Map(readDepth, sub, D3D11_MAP_READ, 0, &d));
        for (UINT y = 0; y < 4; y++) {
            const float *row = reinterpret_cast<const float *>(
                static_cast<const BYTE *>(c.pData) + y * c.RowPitch);
            const float *depthRow = reinterpret_cast<const float *>(
                static_cast<const BYTE *>(d.pData) + y * d.RowPitch);
            for (UINT x = 0; x < 4; x++) {
                bool colored = row[x * 4 + 3] == 1;
                require(depthRow[x] == (colored ? .5f : 1.f) ? S_OK : E_FAIL);
                if (colored) {
                    require((layer == 1 || layer == 2) &&
                                    row[x * 4] == (layer == 1 ? 9.f : 1.f) &&
                                    row[x * 4 + 1] == .25f &&
                                    row[x * 4 + 2] == .5f
                                ? S_OK
                                : E_FAIL);
                    written++;
                } else {
                    require(row[x * 4] == 0 && row[x * 4 + 1] == 0 &&
                                    row[x * 4 + 2] == 0 && row[x * 4 + 3] == 0
                                ? S_OK
                                : E_FAIL);
                }
            }
        }
        require(((layer == 1 || layer == 2) ? written > 0 : written == 0)
                    ? S_OK
                    : E_FAIL);
        total += written;
        context->Unmap(readColor, sub);
        context->Unmap(readDepth, sub);
    }
    require(total == 16 ? S_OK : E_FAIL);
    require(device->GetDeviceRemovedReason());
    context->ClearState();
    state->Release();
    allColor->Release();
    target->Release();
    allDepth->Release();
    z->Release();
    color->Release();
    depth->Release();
    readColor->Release();
    readDepth->Release();
    vertex->Release();
    geometry->Release();
    pixel->Release();
    vs->Release();
    gs->Release();
    ps->Release();
    context->Release();
    device->Release();
    record("sm5-layered", warp, total, 4, S_OK);
}

static void sm5_disassemble(ID3DBlob *code)
{
    if (!code) {
        return;
    }
    ID3DBlob *assembly = nullptr;
    auto disassemble =
        reinterpret_cast<decltype(&D3DDisassemble)>(GetProcAddress(
            GetModuleHandleW(L"d3dcompiler_47.dll"), "D3DDisassemble"));
    if (disassemble &&
        SUCCEEDED(disassemble(code->GetBufferPointer(), code->GetBufferSize(),
                              0x20, nullptr, &assembly))) {
        DWORD written;
        WriteFile(GetStdHandle(STD_ERROR_HANDLE), assembly->GetBufferPointer(),
                  static_cast<DWORD>(assembly->GetBufferSize()), &written,
                  nullptr);
        assembly->Release();
    }
}

static void sm5_workload(bool warp)
{
    ID3D11Device *device = nullptr;
    ID3D11DeviceContext *context = nullptr;
    D3D_FEATURE_LEVEL level = D3D_FEATURE_LEVEL_11_0, actual;
    require(create_device11(warp, level, &device, &context, &actual));
    require(actual == level ? S_OK : E_FAIL);
    record("sm5-device", warp, actual, 0, S_OK);
    const DXGI_FORMAT integerFormats[] = {
        DXGI_FORMAT_R32_UINT, DXGI_FORMAT_R32_SINT,
        DXGI_FORMAT_R32G32B32A32_UINT, DXGI_FORMAT_R32G32B32A32_SINT};
    for (DXGI_FORMAT format : integerFormats) {
        UINT support = 0;
        require(device->CheckFormatSupport(format, &support));
        require(support & (D3D11_FORMAT_SUPPORT_SHADER_SAMPLE |
                           D3D11_FORMAT_SUPPORT_SHADER_GATHER |
                           D3D11_FORMAT_SUPPORT_SHADER_GATHER_COMPARISON)
                    ? E_FAIL
                    : S_OK);
        record("sm5-integer-format", warp, format, support, S_OK);
    }
    ID3D11VertexShader *vertex = sm41_triangle(device, "vs_5_0");
    D3D11_BUFFER_DESC buffer = {};
    buffer.ByteWidth = 32;
    buffer.BindFlags = D3D11_BIND_CONSTANT_BUFFER;
    ID3D11Buffer *constants = nullptr;
    require(device->CreateBuffer(&buffer, nullptr, &constants));
    auto target = readback_target(device, 4, 4, DXGI_FORMAT_R32G32B32A32_UINT);
    D3D11_VIEWPORT viewport = {0, 0, 4, 4, 0, 1};
    context->VSSetShader(vertex, nullptr, 0);
    context->PSSetConstantBuffers(0, 1, &constants);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    context->RSSetViewports(1, &viewport);
    context->OMSetRenderTargets(1, &target.view, nullptr);
    auto read_pixels = [&](const UINT *expected, const char *label, UINT index,
                           ID3DBlob *diagnostic = nullptr,
                           float tolerance = 0) {
        context->CopyResource(target.staging, target.texture);
        D3D11_MAPPED_SUBRESOURCE map = {};
        HRESULT result =
            context->Map(target.staging, 0, D3D11_MAP_READ, 0, &map);
        if (FAILED(result)) {
            sm5_disassemble(diagnostic);
        }
        require(result);
        for (UINT y = 0; y < 4; y++) {
            const UINT *row = reinterpret_cast<const UINT *>(
                static_cast<const BYTE *>(map.pData) + y * map.RowPitch);
            for (UINT x = 0; x < 16; x++) {
                bool correct = row[x] == expected[x % 4];
                if (!correct && tolerance > 0) {
                    float actual, reference;
                    memcpy(&actual, row + x, sizeof(actual));
                    memcpy(&reference, expected + x % 4, sizeof(reference));
                    float error = actual - reference;
                    if (error < 0) {
                        error = -error;
                    }
                    correct = error <= tolerance;
                }
                if (!correct) {
                    record(label, index, row[x], expected[x % 4], E_FAIL);
                    sm5_disassemble(diagnostic);
                    require(E_FAIL);
                }
            }
        }
        context->Unmap(target.staging, 0);
    };
    struct Case {
        const char *body;
        UINT input[4], expected[4];
    };
    const Case cases[] = {
        {"return uint4(countbits(b.x),reversebits(b.y),firstbithigh(b.z),"
         "firstbitlow(b.w));",
         {0xf0f0f0, 0x01234567, 0x10000000, 0x80000000},
         {12, 0xe6a2c480, 28, 31}},
        {"return f32tof16(f);", {}, {0x3c00, 0x7bff, 0x8000, 1}},
        {"return asuint(f16tof32(b));",
         {0xffff3c00, 0x7c00, 0x8000, 1},
         {0x3f800000, 0x7f800000, 0x80000000, 0x33800000}},
        {"return asuint(saturate(f16tof32(b)));",
         {0xffff3c00, 0xbc00, 0x8000, 1},
         {0x3f800000, 0, 0, 0x33800000}},
        {"return asuint(-f16tof32(b));",
         {0xffff3c00, 0xbc00, 0x8000, 1},
         {0xbf800000, 0x3f800000, 0, 0xb3800000}},
        {"return uint4(firstbithigh(asint(b.x)),firstbithigh(b.y),"
         "firstbitlow(b.z),countbits(b.w));",
         {0xfffffffe, 0, 0, 0xffffffff},
         {0, 0xffffffff, 0xffffffff, 32}},
    };
    for (UINT index = 0; index < sizeof(cases) / sizeof(cases[0]); index++) {
        char source[512];
        lstrcpyA(source,
                 "cbuffer Values{uint4 b;float4 f;}uint4 ps():SV_Target{");
        lstrcatA(source, cases[index].body);
        lstrcatA(source, "}");
        ID3D11PixelShader *pixel =
            pixel_shader(device, source, lstrlenA(source), "ps", "ps_5_0");
        struct Values {
            UINT bits[4];
            float values[4];
        } values = {};
        memcpy(values.bits, cases[index].input, sizeof(values.bits));
        const float floats[] = {1, 65504, -0.f, 0.000000059604644775390625f};
        memcpy(values.values, floats, sizeof(floats));
        context->UpdateSubresource(constants, 0, nullptr, &values, 0, 0);
        context->PSSetShader(pixel, nullptr, 0);
        context->Draw(3, 0);
        read_pixels(cases[index].expected, "sm5-bits", index);
        context->PSSetShader(nullptr, nullptr, 0);
        pixel->Release();
        record("sm5-arithmetic", index, 16, 4, S_OK);
    }
    ID3D11Texture2D *images[2] = {};
    ID3D11ShaderResourceView *views[2] = {};
    ID3D11SamplerState *samplers[2] = {};
    float colors[16][4] = {}, depths[16] = {};
    for (UINT y = 0; y < 4; y++) {
        for (UINT x = 0; x < 4; x++) {
            UINT at = y * 4 + x;
            colors[at][0] = x / 4.f;
            colors[at][1] = y / 4.f;
            colors[at][2] = (x + y) / 8.f;
            colors[at][3] = 1;
            depths[at] = at / 16.f;
        }
    }
    for (UINT i = 0; i < 2; i++) {
        D3D11_TEXTURE2D_DESC desc = {};
        desc.Width = desc.Height = 4;
        desc.MipLevels = desc.ArraySize = desc.SampleDesc.Count = 1;
        desc.Usage = D3D11_USAGE_IMMUTABLE;
        desc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
        desc.Format =
            i ? DXGI_FORMAT_R32_FLOAT : DXGI_FORMAT_R32G32B32A32_FLOAT;
        D3D11_SUBRESOURCE_DATA data = {i ? static_cast<const void *>(depths)
                                         : static_cast<const void *>(colors),
                                       i ? 16u : 64u, 0};
        require(device->CreateTexture2D(&desc, &data, &images[i]));
        require(
            device->CreateShaderResourceView(images[i], nullptr, &views[i]));
        D3D11_SAMPLER_DESC sampler = {};
        sampler.Filter = i ? D3D11_FILTER_COMPARISON_MIN_MAG_MIP_POINT
                           : D3D11_FILTER_MIN_MAG_MIP_POINT;
        sampler.AddressU = sampler.AddressV = sampler.AddressW =
            D3D11_TEXTURE_ADDRESS_CLAMP;
        sampler.ComparisonFunc = D3D11_COMPARISON_LESS_EQUAL;
        sampler.MaxLOD = D3D11_FLOAT32_MAX;
        require(device->CreateSamplerState(&sampler, &samplers[i]));
    }
    D3D11_SAMPLER_DESC borderDesc = {};
    borderDesc.Filter = D3D11_FILTER_MIN_MAG_MIP_POINT;
    borderDesc.AddressU = borderDesc.AddressV = borderDesc.AddressW =
        D3D11_TEXTURE_ADDRESS_BORDER;
    borderDesc.MaxAnisotropy = 1;
    borderDesc.ComparisonFunc = D3D11_COMPARISON_NEVER;
    borderDesc.MaxLOD = D3D11_FLOAT32_MAX;
    const float fullBorder[] = {-0.25f, 0.125f, 1.5f, 2.0f};
    memcpy(borderDesc.BorderColor, fullBorder, sizeof(fullBorder));
    ID3D11SamplerState *borderSampler = nullptr;
    require(device->CreateSamplerState(&borderDesc, &borderSampler));
    UINT offsets[8] = {65, static_cast<UINT>(-65)};
    context->UpdateSubresource(constants, 0, nullptr, offsets, 0, 0);
    const Case gathers[] = {
        {"return asuint(t.GatherGreen(s,float2(.5,.5)));",
         {},
         {0x3f000000, 0x3f000000, 0x3e800000, 0x3e800000}},
        {"return asuint(t.GatherBlue(s,float2(.5,.5),int2(b.xy)));",
         {},
         {0x3ec00000, 0x3f000000, 0x3ec00000, 0x3e800000}},
        {"return asuint(t.GatherCmp(s,float2(.5,.5),.5));",
         {},
         {0x3f800000, 0x3f800000, 0, 0}},
        {"return asuint(t.GatherCmp(s,float2(.5,.5),.1875,int2(b.xy)));",
         {},
         {0x3f800000, 0x3f800000, 0x3f800000, 0}},
        {"return asuint(t.SampleLevel(s,float2(-4,-4),0));",
         {},
         {0xbe800000, 0x3e000000, 0x3fc00000, 0x40000000}},
        {"return asuint(t.GatherBlue(s,float2(-4,-4)));",
         {},
         {0x3fc00000, 0x3fc00000, 0x3fc00000, 0x3fc00000}},
    };
    for (UINT index = 0; index < ARRAYSIZE(gathers); index++) {
        bool comparison = index >= 2 && index < 4;
        char source[512];
        lstrcpyA(source, "cbuffer Values{uint4 b;}");
        lstrcatA(source, comparison
                             ? "Texture2D<float> t;SamplerComparisonState s;"
                             : "Texture2D<float4> t;SamplerState s;");
        lstrcatA(source, "uint4 ps():SV_Target{");
        lstrcatA(source, gathers[index].body);
        lstrcatA(source, "}");
        ID3DBlob *code =
            compile_shader(source, lstrlenA(source), "ps", "ps_5_0");
        ID3D11PixelShader *pixel = nullptr;
        HRESULT result = device->CreatePixelShader(
            code->GetBufferPointer(), code->GetBufferSize(), nullptr, &pixel);
        if (FAILED(result)) {
            sm5_disassemble(code);
        }
        require(result);
        code->Release();
        context->PSSetShaderResources(0, 1, &views[comparison]);
        ID3D11SamplerState *sampling =
            index >= 4 ? borderSampler : samplers[comparison];
        context->PSSetSamplers(0, 1, &sampling);
        context->PSSetShader(pixel, nullptr, 0);
        context->Draw(3, 0);
        read_pixels(gathers[index].expected, "sm5-gather-bits", index);
        context->PSSetShader(nullptr, nullptr, 0);
        pixel->Release();
        record("sm5-gather", index, warp, 16, S_OK);
    }
    struct BorderFormat {
        DXGI_FORMAT format;
        float expected[4], tolerance;
    };
    // Fixed point filters may quantize the border to their format precision.
    const BorderFormat borderFormats[] = {
        {DXGI_FORMAT_R32G32B32A32_FLOAT, {-2, 0.125f, 2, 70000}, 0},
        {DXGI_FORMAT_R16G16B16A16_FLOAT, {-2, 0.125f, 2, 70000}, 0},
        {DXGI_FORMAT_R8G8B8A8_UNORM, {0, 0.125f, 1, 1}, 1.0f / 255},
        {DXGI_FORMAT_R8G8B8A8_SNORM, {-1, 0.125f, 1, 1}, 1.0f / 127},
        {DXGI_FORMAT_R32_FLOAT, {-2, 0, 0, 1}, 0},
    };
    const float formatBorder[] = {-2, 0.125f, 2, 70000};
    memcpy(borderDesc.BorderColor, formatBorder, sizeof(formatBorder));
    borderSampler->Release();
    require(device->CreateSamplerState(&borderDesc, &borderSampler));
    static const char borderSource[] =
        "Texture2D<float4> t;SamplerState s;uint4 ps():SV_Target{"
        "return asuint(t.SampleLevel(s,float2(-4,-4),0));}";
    ID3DBlob *code =
        compile_shader(borderSource, lstrlenA(borderSource), "ps", "ps_5_0");
    ID3D11PixelShader *borderPixel = nullptr;
    require(device->CreatePixelShader(code->GetBufferPointer(),
                                      code->GetBufferSize(), nullptr,
                                      &borderPixel));
    context->PSSetShader(borderPixel, nullptr, 0);
    context->PSSetSamplers(0, 1, &borderSampler);
    for (UINT index = 0; index < ARRAYSIZE(borderFormats); index++) {
        D3D11_TEXTURE2D_DESC formatDesc = {};
        formatDesc.Width = formatDesc.Height = formatDesc.MipLevels =
            formatDesc.ArraySize = formatDesc.SampleDesc.Count = 1;
        formatDesc.Format = borderFormats[index].format;
        formatDesc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
        formatDesc.Usage = D3D11_USAGE_IMMUTABLE;
        const UINT zero[4] = {};
        D3D11_SUBRESOURCE_DATA data = {zero, 16, 16};
        ID3D11Texture2D *image = nullptr;
        ID3D11ShaderResourceView *view = nullptr;
        require(device->CreateTexture2D(&formatDesc, &data, &image));
        require(device->CreateShaderResourceView(image, nullptr, &view));
        context->PSSetShaderResources(0, 1, &view);
        const float clear[4] = {};
        context->ClearRenderTargetView(target.view, clear);
        context->Draw(3, 0);
        UINT expected[4];
        memcpy(expected, borderFormats[index].expected, sizeof(expected));
        read_pixels(expected, "sm5-border-format-bits", index, code,
                    borderFormats[index].tolerance);
        record("sm5-border-format", index, warp, borderFormats[index].format,
               S_OK);
        ID3D11ShaderResourceView *unbound = nullptr;
        context->PSSetShaderResources(0, 1, &unbound);
        view->Release();
        image->Release();
    }
    context->PSSetShader(nullptr, nullptr, 0);
    borderPixel->Release();
    code->Release();
    borderSampler->Release();
    const char *pixelSources[] = {
        "uint4 ps(uint c:SV_Coverage):SV_Target{return uint4(c,c,c,c);}",
        "struct O{uint4 c:SV_Target;float d:SV_DepthGreaterEqual;};"
        "O ps(){O o;o.c=uint4(11,12,13,14);o.d=.75;return o;}",
        "struct O{uint4 c:SV_Target;float d:SV_DepthLessEqual;};"
        "O ps(){O o;o.c=uint4(21,22,23,24);o.d=.25;return o;}",
    };
    const UINT pixelExpected[][4] = {
        {1, 1, 1, 1}, {11, 12, 13, 14}, {21, 22, 23, 24}};
    D3D11_TEXTURE2D_DESC depthDesc = {};
    depthDesc.Width = depthDesc.Height = 4;
    depthDesc.ArraySize = depthDesc.MipLevels = depthDesc.SampleDesc.Count = 1;
    depthDesc.Format = DXGI_FORMAT_R32_TYPELESS;
    depthDesc.BindFlags = D3D11_BIND_DEPTH_STENCIL | D3D11_BIND_SHADER_RESOURCE;
    ID3D11Texture2D *depthTarget = nullptr, *depthRead = nullptr;
    ID3D11DepthStencilView *depthView = nullptr;
    require(device->CreateTexture2D(&depthDesc, nullptr, &depthTarget));
    D3D11_DEPTH_STENCIL_VIEW_DESC depthViewDesc = {};
    depthViewDesc.Format = DXGI_FORMAT_D32_FLOAT;
    depthViewDesc.ViewDimension = D3D11_DSV_DIMENSION_TEXTURE2D;
    require(device->CreateDepthStencilView(depthTarget, &depthViewDesc,
                                           &depthView));
    depthDesc.Format = DXGI_FORMAT_R32_TYPELESS;
    depthDesc.BindFlags = 0;
    depthDesc.Usage = D3D11_USAGE_STAGING;
    depthDesc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    require(device->CreateTexture2D(&depthDesc, nullptr, &depthRead));
    D3D11_DEPTH_STENCIL_DESC depthStateDesc = {};
    depthStateDesc.DepthEnable = TRUE;
    depthStateDesc.DepthWriteMask = D3D11_DEPTH_WRITE_MASK_ALL;
    depthStateDesc.DepthFunc = D3D11_COMPARISON_ALWAYS;
    ID3D11DepthStencilState *depthState = nullptr;
    require(device->CreateDepthStencilState(&depthStateDesc, &depthState));
    for (UINT index = 0; index < ARRAYSIZE(pixelSources); index++) {
        context->OMSetRenderTargets(1, &target.view,
                                    index ? depthView : nullptr);
        context->OMSetDepthStencilState(depthState, 0);
        context->ClearDepthStencilView(depthView, D3D11_CLEAR_DEPTH, 1, 0);
        ID3D11PixelShader *pixel =
            pixel_shader(device, pixelSources[index],
                         lstrlenA(pixelSources[index]), "ps", "ps_5_0");
        context->PSSetShader(pixel, nullptr, 0);
        context->Draw(3, 0);
        read_pixels(pixelExpected[index], "sm5-pixel-bits", index);
        if (index) {
            context->CopyResource(depthRead, depthTarget);
            D3D11_MAPPED_SUBRESOURCE map = {};
            require(context->Map(depthRead, 0, D3D11_MAP_READ, 0, &map));
            float expected = index == 1 ? .75f : .25f;
            for (UINT y = 0; y < 4; y++) {
                const float *row = reinterpret_cast<const float *>(
                    static_cast<const BYTE *>(map.pData) + y * map.RowPitch);
                for (UINT x = 0; x < 4; x++) {
                    require(row[x] == expected ? S_OK : E_FAIL);
                }
            }
            context->Unmap(depthRead, 0);
        }
        context->PSSetShader(nullptr, nullptr, 0);
        pixel->Release();
        record("sm5-pixel", index, warp, 16, S_OK);
    }
    depthViewDesc.Flags = D3D11_DSV_READ_ONLY_DEPTH;
    ID3D11DepthStencilView *readOnlyDepth = nullptr;
    require(device->CreateDepthStencilView(depthTarget, &depthViewDesc,
                                           &readOnlyDepth));
    D3D11_SHADER_RESOURCE_VIEW_DESC depthResourceDesc = {};
    depthResourceDesc.Format = DXGI_FORMAT_R32_FLOAT;
    depthResourceDesc.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE2D;
    depthResourceDesc.Texture2D.MipLevels = 1;
    ID3D11ShaderResourceView *depthResource = nullptr;
    require(device->CreateShaderResourceView(depthTarget, &depthResourceDesc,
                                             &depthResource));
    const char readOnlySource[] =
        "Texture2D<float> t:register(t122);struct O{uint4 c:SV_Target;float d:SV_Depth;};"
        "O ps(){O o;o.c=uint4(asuint(t.Load(int3(0,0,0))),0,0,1);o.d=.25;return o;}";
    code = compile_shader(readOnlySource, sizeof(readOnlySource) - 1, "ps",
                          "ps_5_0");
    ID3D11PixelShader *readOnlyPixel = nullptr;
    require(device->CreatePixelShader(code->GetBufferPointer(),
                                      code->GetBufferSize(), nullptr,
                                      &readOnlyPixel));
    context->ClearDepthStencilView(depthView, D3D11_CLEAR_DEPTH, .75f, 0);
    context->OMSetRenderTargets(1, &target.view, readOnlyDepth);
    context->PSSetShaderResources(122, 1, &depthResource);
    ID3D11ShaderResourceView *retained = nullptr;
    context->PSGetShaderResources(122, 1, &retained);
    require(retained == depthResource ? S_OK : E_FAIL);
    retained->Release();
    context->PSSetShader(readOnlyPixel, nullptr, 0);
    context->Draw(3, 0);
    const UINT readOnlyExpected[] = {0x3f400000, 0, 0, 1};
    read_pixels(readOnlyExpected, "sm5-readonly-depth", warp, code);
    context->CopyResource(depthRead, depthTarget);
    depth_bytes(context, depthRead, 0, 4, DXGI_FORMAT_D32_FLOAT, 0x3f400000, 0);
    context->OMSetRenderTargets(1, &target.view, depthView);
    context->PSSetShaderResources(122, 1, &depthResource);
    retained = nullptr;
    context->PSGetShaderResources(122, 1, &retained);
    require(!retained ? S_OK : E_FAIL);
    context->OMSetRenderTargets(1, &target.view, nullptr);
    context->OMSetDepthStencilState(nullptr, 0);
    context->PSSetShader(nullptr, nullptr, 0);
    readOnlyPixel->Release();
    code->Release();
    depthResource->Release();
    readOnlyDepth->Release();
    record("sm5-readonly-depth", warp, 16, 0, S_OK);
    const char *memoryDeclarations[] = {
        "ByteAddressBuffer b:register(t127);"
        "uint4 value(){uint n;b.GetDimensions(n);return n==32?b.Load4(0):0;}",
        "StructuredBuffer<uint4> b:register(t127);"
        "uint4 value(){uint n,s;b.GetDimensions(n,s);return n==3&&s==16?b[0]:0;}",
    };
    static const char varying[] =
        "struct O{float4 p:SV_Position;nointerpolation uint4 c:COLOR;};";
    static const char passPixel[] =
        "struct O{float4 p:SV_Position;nointerpolation uint4 c:COLOR;};"
        "uint4 ps(O i):SV_Target{return i.c;}";
    const UINT memoryExpected[] = {104, 105, 106, 107};
    for (UINT kind = 0; kind < 2; kind++) {
        UINT data[24];
        for (UINT i = 0; i < ARRAYSIZE(data); i++) {
            data[i] = 100 + i;
        }
        D3D11_BUFFER_DESC memoryDesc = {};
        memoryDesc.ByteWidth = sizeof(data);
        memoryDesc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
        memoryDesc.MiscFlags = kind
                                   ? D3D11_RESOURCE_MISC_BUFFER_STRUCTURED
                                   : D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS;
        memoryDesc.StructureByteStride = kind ? 16 : 0;
        D3D11_SUBRESOURCE_DATA initial = {data, 0, 0};
        ID3D11Buffer *memory = nullptr;
        require(device->CreateBuffer(&memoryDesc, &initial, &memory));
        D3D11_SHADER_RESOURCE_VIEW_DESC viewDesc = {};
        viewDesc.Format = kind ? DXGI_FORMAT_UNKNOWN : DXGI_FORMAT_R32_TYPELESS;
        viewDesc.ViewDimension =
            kind ? D3D11_SRV_DIMENSION_BUFFER : D3D11_SRV_DIMENSION_BUFFEREX;
        viewDesc.BufferEx.FirstElement = kind ? 1 : 4;
        viewDesc.BufferEx.NumElements = kind ? 3 : 8;
        viewDesc.BufferEx.Flags = kind ? 0 : D3D11_BUFFEREX_SRV_FLAG_RAW;
        ID3D11ShaderResourceView *memoryView = nullptr;
        require(
            device->CreateShaderResourceView(memory, &viewDesc, &memoryView));
        for (UINT stage = 0; stage < 3; stage++) {
            const float zero[4] = {};
            context->ClearRenderTargetView(target.view, zero);
            char source[1024];
            lstrcpyA(source, memoryDeclarations[kind]);
            lstrcatA(source, varying);
            lstrcatA(
                source,
                stage == 0
                    ? "O vs(uint id:SV_VertexID){O o;"
                      "float2 p[3]={float2(-1,-1),float2(-1,3),float2(3,-1)};"
                      "o.p=float4(p[id],.25,1);o.c=value();return o;}"
                : stage == 1
                    ? "uint4 ps():SV_Target{return value();}"
                    : "[maxvertexcount(3)]void gs(triangle float4 p[3]:SV_Position,"
                      "inout TriangleStream<O> output){O o;o.c=value();"
                      "[unroll]for(uint i=0;i<3;i++){o.p=p[i];output.Append(o);}}");
            ID3D11VertexShader *vs = nullptr;
            ID3D11GeometryShader *gs = nullptr;
            ID3D11PixelShader *ps = nullptr;
            code = compile_shader(source, lstrlenA(source),
                                  stage == 0   ? "vs"
                                  : stage == 1 ? "ps"
                                               : "gs",
                                  stage == 0   ? "vs_5_0"
                                  : stage == 1 ? "ps_5_0"
                                               : "gs_5_0");
            if (stage == 0) {
                require(device->CreateVertexShader(code->GetBufferPointer(),
                                                   code->GetBufferSize(),
                                                   nullptr, &vs));
            } else if (stage == 1) {
                require(device->CreatePixelShader(code->GetBufferPointer(),
                                                  code->GetBufferSize(),
                                                  nullptr, &ps));
            } else {
                require(device->CreateGeometryShader(code->GetBufferPointer(),
                                                     code->GetBufferSize(),
                                                     nullptr, &gs));
            }
            ID3DBlob *storageCode = code;
            if (stage != 1) {
                ps = pixel_shader(device, passPixel, sizeof(passPixel) - 1,
                                  "ps", "ps_5_0");
            }
            context->VSSetShader(vs ? vs : vertex, nullptr, 0);
            context->PSSetShader(ps, nullptr, 0);
            context->GSSetShader(gs, nullptr, 0);
            if (stage == 0) {
                context->VSSetShaderResources(127, 1, &memoryView);
            } else if (stage == 1) {
                context->PSSetShaderResources(127, 1, &memoryView);
            } else {
                context->GSSetShaderResources(127, 1, &memoryView);
            }
            context->Draw(3, 0);
            read_pixels(memoryExpected, "sm5-storage-bits", kind * 3 + stage,
                        storageCode);
            storageCode->Release();
            context->ClearState();
            context->IASetPrimitiveTopology(
                D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context->RSSetViewports(1, &viewport);
            context->OMSetRenderTargets(1, &target.view, nullptr);
            if (vs) {
                vs->Release();
            }
            if (gs) {
                gs->Release();
            }
            ps->Release();
            record("sm5-storage", kind, stage, warp, S_OK);
        }
        memoryView->Release();
        memory->Release();
    }
    context->ClearState();
    depthState->Release();
    depthView->Release();
    depthRead->Release();
    depthTarget->Release();
    for (UINT i = 0; i < 2; i++) {
        samplers[i]->Release();
        views[i]->Release();
        images[i]->Release();
    }
    target.view->Release();
    target.staging->Release();
    target.texture->Release();
    constants->Release();
    vertex->Release();
    context->Release();
    device->Release();
    record("sm5-api-complete", warp, ARRAYSIZE(cases), ARRAYSIZE(gathers),
           S_OK);
}

static void sm5_evaluation(ID3D11Device *device, ID3D11DeviceContext *context,
                           bool warp)
{
    context->ClearState();
    static const char vertexSource[] =
        "cbuffer C{int4 control;};struct V{float4 p:SV_Position;float4 q[2]:TEXCOORD0;};"
        "V vs(uint id:SV_VertexID){V v;float2 uv=float2((id<<1)&2,id&2);"
        "float w=1+uv.x*control.w;v.p=float4((uv*float2(2,-2)+float2(-1,1))*w,.5,w);"
        "v.q[0]=float4(uv,30,1);v.q[1]=float4(uv,31,1);return v;}";
    ID3D11VertexShader *vertex = vertex_shader(
        device, vertexSource, sizeof(vertexSource) - 1, "vs", "vs_5_0");
    D3D11_BUFFER_DESC buffer = {};
    buffer.ByteWidth = 16;
    buffer.BindFlags = D3D11_BIND_CONSTANT_BUFFER;
    ID3D11Buffer *constants = nullptr;
    require(device->CreateBuffer(&buffer, nullptr, &constants));
    D3D11_RASTERIZER_DESC raster = {};
    raster.FillMode = D3D11_FILL_SOLID;
    raster.CullMode = D3D11_CULL_NONE;
    raster.DepthClipEnable = raster.MultisampleEnable = TRUE;
    ID3D11RasterizerState *rasterizer = nullptr;
    require(device->CreateRasterizerState(&raster, &rasterizer));
    context->VSSetShader(vertex, nullptr, 0);
    context->PSSetConstantBuffers(0, 1, &constants);
    context->VSSetConstantBuffers(0, 1, &constants);
    context->RSSetState(rasterizer);
    D3D11_VIEWPORT viewport = {0, 0, 4, 4, 0, 1};
    context->RSSetViewports(1, &viewport);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    const char *qualifiers[] = {"centroid", "noperspective sample"};
    const char *operations[] = {
        "float4(EvaluateAttributeCentroid(v.q[index]).xy-v.q[index].xy,v.q[index].zw)",
        "EvaluateAttributeAtSample(v.q[index],control.x)",
        "EvaluateAttributeSnapped(v.q[index],control.yz)"};
    // WARP's pull evaluator disagrees with signed offsets, nonuniform W and
    // multisample locations; those use analytic native and diskless checks.
    for (UINT samples = 1; samples <= (warp ? 1u : 4u); samples *= 4) {
        D3D11_TEXTURE2D_DESC desc = {};
        desc.Width = desc.Height = 4;
        desc.MipLevels = desc.ArraySize = 1;
        desc.Format = DXGI_FORMAT_R32_FLOAT;
        desc.SampleDesc.Count = samples;
        desc.SampleDesc.Quality =
            samples > 1 ? D3D11_STANDARD_MULTISAMPLE_PATTERN : 0;
        desc.BindFlags = D3D11_BIND_RENDER_TARGET;
        ID3D11Texture2D *target = nullptr, *resolved = nullptr,
                        *staging = nullptr;
        ID3D11RenderTargetView *output = nullptr;
        require(device->CreateTexture2D(&desc, nullptr, &target));
        require(device->CreateRenderTargetView(target, nullptr, &output));
        desc.SampleDesc.Count = 1;
        desc.SampleDesc.Quality = 0;
        desc.BindFlags = 0;
        require(device->CreateTexture2D(&desc, nullptr, &resolved));
        desc.Usage = D3D11_USAGE_STAGING;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
        require(device->CreateTexture2D(&desc, nullptr, &staging));
        context->OMSetRenderTargets(1, &output, nullptr);
        for (UINT mode = 0; mode < ARRAYSIZE(qualifiers); mode++) {
            for (UINT operation = 0; operation < ARRAYSIZE(operations);
                 operation++) {
                char source[1024];
                wsprintfA(
                    source,
                    "cbuffer C{int4 control;};struct V{float4 p:SV_Position;"
                    "%s float4 q[2]:TEXCOORD0;};"
                    "float ps(V v):SV_Target{uint index=uint(v.p.x)&1;return dot(%s,float4(1,2,4,8));}",
                    (mode == 1 && operation == 0) ? "noperspective centroid"
                                                  : qualifiers[mode],
                    operations[operation]);
                ID3DBlob *code =
                    compile_shader(source, lstrlenA(source), "ps", "ps_5_0");
                ID3D11PixelShader *pixel = nullptr;
                HRESULT result = device->CreatePixelShader(
                    code->GetBufferPointer(), code->GetBufferSize(), nullptr,
                    &pixel);
                if (FAILED(result)) {
                    sm5_disassemble(code);
                }
                require(result);
                context->PSSetShader(pixel, nullptr, 0);
                for (UINT sample = 0; sample < (operation == 1 ? samples : 1);
                     sample++) {
                    // WARP's snapped X offset uses unsigned low bits and center
                    // 1/w. Keep its comparison on the Y axis; native also
                    // checks negative X.
                    UINT controls[4] = {sample, warp ? 0u : UINT(-8), 7,
                                        warp ? 0u : 1u};
                    context->UpdateSubresource(constants, 0, nullptr, controls,
                                               0, 0);
                    context->Draw(3, 0);
                    if (samples > 1) {
                        context->ResolveSubresource(resolved, 0, target, 0,
                                                    desc.Format);
                        context->CopyResource(staging, resolved);
                    } else {
                        context->CopyResource(staging, target);
                    }
                    D3D11_MAPPED_SUBRESOURCE map = {};
                    require(context->Map(staging, 0, D3D11_MAP_READ, 0, &map));
                    static const float positions[4][2] = {{-.125f, -.375f},
                                                          {.375f, -.125f},
                                                          {-.375f, .125f},
                                                          {.125f, .375f}};
                    for (UINT y = 0; y < 4; y++) {
                        auto *row = reinterpret_cast<const float *>(
                            static_cast<const BYTE *>(map.pData) +
                            y * map.RowPitch);
                        for (UINT x = 0; x < 4; x++) {
                            float dx = operation == 2 ? (warp ? 0.f : -.5f)
                                       : operation == 1 && samples == 4
                                           ? positions[sample][0]
                                           : 0;
                            float dy = operation == 2 ? .4375f
                                       : operation == 1 && samples == 4
                                           ? positions[sample][1]
                                           : 0;
                            float u = (x + .5f + dx) / 4,
                                  v = (y + .5f + dy) / 4;
                            float expected[4] = {
                                operation == 0       ? 0
                                : mode == 0 && !warp ? u / (3 - u)
                                                     : u,
                                operation == 0       ? 0
                                : mode == 0 && !warp ? 3 * v / (3 - u)
                                                     : v,
                                30.f + (x & 1), 1};
                            float expectedValue =
                                expected[0] + 2 * expected[1] +
                                4 * expected[2] + 8 * expected[3];
                            float difference = row[x] - expectedValue;
                            if (!(difference >= -.0001f &&
                                  difference <= .0001f)) {
                                UINT bits;
                                memcpy(&bits, &row[x], 4);
                                record("sm5-eval-pixel", mode * 10 + operation,
                                       y * 4 + x, bits, E_FAIL);
                                sm5_disassemble(code);
                                require(E_FAIL);
                            }
                        }
                    }
                    context->Unmap(staging, 0);
                }
                code->Release();
                pixel->Release();
                record("sm5-evaluation", mode * 10 + operation, samples, warp,
                       S_OK);
            }
        }
        context->OMSetRenderTargets(0, nullptr, nullptr);
        output->Release();
        target->Release();
        resolved->Release();
        staging->Release();
    }
    context->ClearState();
    rasterizer->Release();
    constants->Release();
    vertex->Release();
}

#include "graphics-sm5-uavs.h"
#include "graphics-sm5-typed.h"
#include "graphics-sm5-linkage.h"
#include "graphics-sm5-tessellation.h"
#include "graphics-sm5-limits.h"

enum class SM5Workload {
    All,
    Admission,
    Compute,
    Evaluation,
    Linkage,
    Clears,
    Raster,
    Formats,
    Tessellation,
    Execution,
    Limits,
    Staging
};

static void sm5_compute(bool warp, SM5Workload workload = SM5Workload::All)
{
    ID3D11Device *device = nullptr;
    ID3D11DeviceContext *context = nullptr;
    D3D_FEATURE_LEVEL level = D3D_FEATURE_LEVEL_11_0, actual;
    require(create_device11(warp, level, &device, &context, &actual));
    require(actual == level ? S_OK : E_FAIL);
    // The full run also checks native capabilities. The individual WARP
    // runs compare pixels and avoid the unsupported 32-slot IA interface.
    bool nativeChecks = !warp || workload == SM5Workload::All;
    auto limits = [&] {
        if (nativeChecks) {
            sm41_wide(device, context, true);
        }
        sm5_resource_limits(device, context, warp);
        sm5_tessellation_indexing(device, context, warp);
    };
    auto formats = [&] {
        multisample_workload(warp, 4, true);
        if (eight_samples(device)) {
            multisample_workload(warp, 8, true);
        }
        if (nativeChecks) {
            sm5_format_support(device, warp);
        }
    };
    auto clears = [&] {
        sm5_counters(device, context);
        sm5_typed_buffers(device, context, warp);
        sm5_typed_images(device, context, warp);
    };
    auto raster = [&] {
        sm5_uav_only(device, context, warp);
        sm5_pixel_uavs(device, context, warp);
    };
    auto linkage = [&] {
        sm5_linkage(device, context, warp);
        sm5_linkage(device, context, warp, true);
        sm5_linkage_buffers(device, context, warp);
    };
    if (workload == SM5Workload::All || workload == SM5Workload::Compute) {
        sm5_uav_casts(device, context, warp);
    }
    if (workload != SM5Workload::All && workload != SM5Workload::Compute) {
        if (workload == SM5Workload::Admission) {
            sm5_admission(device, context, warp);
            sm5_uav_casts(device, context, warp);
            sm5_indirect_execution(device, context, warp);
            sm5_tessellation(device, context, warp);
        } else if (workload == SM5Workload::Staging) {
            sm5_staging_structured(device, context, warp);
        } else if (workload == SM5Workload::Limits) {
            limits();
        } else if (workload == SM5Workload::Execution) {
            sm5_stream_execution(device, context, warp);
            sm5_indirect_execution(device, context, warp);
            sm5_tessellation(device, context, warp, true);
        } else if (workload == SM5Workload::Tessellation) {
            sm5_tessellation(device, context, warp);
        } else if (workload == SM5Workload::Evaluation) {
            sm5_evaluation(device, context, warp);
        } else if (workload == SM5Workload::Formats) {
            sm5_bptc(device, context, warp);
            sm5_typed_formats(device, context, warp);
            sm5_typed_formats(device, context, warp, true);
            formats();
        } else if (workload == SM5Workload::Raster) {
            raster();
        } else if (workload == SM5Workload::Clears) {
            clears();
        } else {
            linkage();
        }
        require(device->GetDeviceRemovedReason());
        context->Release();
        device->Release();
        return;
    }
    UINT input[16];
    for (UINT i = 0; i < 16; i++) {
        input[i] = 100 + i;
    }
    D3D11_BUFFER_DESC desc = {};
    desc.ByteWidth = sizeof(input);
    desc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
    desc.MiscFlags = D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS;
    D3D11_SUBRESOURCE_DATA initial = {input, 0, 0};
    ID3D11Buffer *source = nullptr;
    require(device->CreateBuffer(&desc, &initial, &source));
    D3D11_SHADER_RESOURCE_VIEW_DESC srv = {};
    srv.Format = DXGI_FORMAT_R32_TYPELESS;
    srv.ViewDimension = D3D11_SRV_DIMENSION_BUFFEREX;
    srv.BufferEx.FirstElement = 4;
    srv.BufferEx.NumElements = 8;
    srv.BufferEx.Flags = D3D11_BUFFEREX_SRV_FLAG_RAW;
    ID3D11ShaderResourceView *inputView = nullptr;
    require(device->CreateShaderResourceView(source, &srv, &inputView));
    D3D11_BUFFER_DESC dynamicDesc = {};
    dynamicDesc.ByteWidth = 8 * 384;
    dynamicDesc.Usage = D3D11_USAGE_DYNAMIC;
    dynamicDesc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
    dynamicDesc.CPUAccessFlags = D3D11_CPU_ACCESS_WRITE;
    dynamicDesc.MiscFlags = D3D11_RESOURCE_MISC_BUFFER_STRUCTURED;
    dynamicDesc.StructureByteStride = 384;
    ID3D11Buffer *dynamicSource = nullptr;
    ID3D11ShaderResourceView *dynamicView = nullptr;
    require(device->CreateBuffer(&dynamicDesc, nullptr, &dynamicSource));
    require(
        device->CreateShaderResourceView(dynamicSource, nullptr, &dynamicView));
    D3D11_MAPPED_SUBRESOURCE dynamicMap = {};
    require(context->Map(dynamicSource, 0, D3D11_MAP_WRITE_DISCARD, 0,
                         &dynamicMap));
    memset(dynamicMap.pData, 0, dynamicDesc.ByteWidth);
    for (UINT i = 0; i < 8; i++) {
        static_cast<UINT *>(dynamicMap.pData)[i * 96] = 104 + i;
    }
    static_cast<UINT *>(dynamicMap.pData)[4] = 0x3f800001;
    static_cast<UINT *>(dynamicMap.pData)[5] = 0x3f7ffffe;
    context->Unmap(dynamicSource, 0);
    static UINT constantData[16384];
    const UINT last[] = {0x80000000, 0x7fc01234, 0xffffffff, 0x12345678};
    for (UINT lane = 0; lane < 4; lane++) {
        constantData[16380 + lane] = last[lane];
    }
    D3D11_BUFFER_DESC constantDesc = {};
    constantDesc.ByteWidth = sizeof(constantData);
    constantDesc.BindFlags = D3D11_BIND_CONSTANT_BUFFER;
    D3D11_SUBRESOURCE_DATA constantInitial = {constantData, 0, 0};
    ID3D11Buffer *constants = nullptr;
    require(device->CreateBuffer(&constantDesc, &constantInitial, &constants));
    float texels[16];
    for (UINT i = 0; i < ARRAYSIZE(texels); i++) {
        texels[i] = static_cast<float>(i + 1);
    }
    D3D11_TEXTURE2D_DESC textureDesc = {};
    textureDesc.Width = textureDesc.Height = 2;
    textureDesc.MipLevels = textureDesc.ArraySize =
        textureDesc.SampleDesc.Count = 1;
    textureDesc.Format = DXGI_FORMAT_R32G32B32A32_FLOAT;
    textureDesc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
    D3D11_SUBRESOURCE_DATA textureData = {texels, 32, 64};
    ID3D11Texture2D *texture = nullptr;
    ID3D11ShaderResourceView *textureView = nullptr;
    require(device->CreateTexture2D(&textureDesc, &textureData, &texture));
    require(device->CreateShaderResourceView(texture, nullptr, &textureView));
    D3D11_SAMPLER_DESC samplerDesc = {};
    samplerDesc.Filter = D3D11_FILTER_MIN_MAG_MIP_LINEAR;
    samplerDesc.AddressU = samplerDesc.AddressV = samplerDesc.AddressW =
        D3D11_TEXTURE_ADDRESS_BORDER;
    const float border[] = {-0.25f, 0.125f, 1.5f, 2.0f};
    memcpy(samplerDesc.BorderColor, border, sizeof(border));
    samplerDesc.MaxAnisotropy = 1;
    samplerDesc.ComparisonFunc = D3D11_COMPARISON_NEVER;
    samplerDesc.MaxLOD = D3D11_FLOAT32_MAX;
    ID3D11SamplerState *filtering = nullptr;
    require(device->CreateSamplerState(&samplerDesc, &filtering));
    static const char shared[] =
        "ByteAddressBuffer source:register(t0);RWStructuredBuffer<uint4> output:register(u0);"
        "struct Record{uint4 lanes[24];};StructuredBuffer<Record> records:register(t1);"
        "groupshared uint memory[8192];"
        "[numthreads(4,2,1)]void cs(uint3 global:SV_DispatchThreadID,uint3 group:SV_GroupID,"
        "uint3 local:SV_GroupThreadID,uint flat:SV_GroupIndex){"
        "uint bytes,count,stride;source.GetDimensions(bytes);output.GetDimensions(count,stride);"
        "uint recordsCount,recordsStride;records.GetDimensions(recordsCount,recordsStride);"
        "memory[flat]=records[flat].lanes[0].x;GroupMemoryBarrierWithGroupSync();"
        "uint value=memory[(flat+1)&7];memory[8184+flat]=value;"
        "GroupMemoryBarrierWithGroupSync();"
        "int3 delta=int3(local)-int3(global)+int3(group)*int3(4,2,1);"
        "output[global.y*8+global.x]=uint4(memory[8184+flat],group.x+(uint)(delta.x|delta.y|delta.z),flat,"
        "local.y+(bytes!=32||count!=16||stride!=16||recordsCount!=8||recordsStride!=384?1000:0));}";
    static const char raw[] =
        "ByteAddressBuffer source:register(t0);RWByteAddressBuffer output:register(u0);"
        "[numthreads(1,1,1)]void cs(){uint4 value=source.Load4(0);"
        "output.Store4(0,value.wzyx);output.Store(16,source.Load(64));DeviceMemoryBarrier();}";
    static const char atomic[] =
        "RWByteAddressBuffer output:register(u0);groupshared uint memory[8192];"
        "[numthreads(64,1,1)]void cs(uint global:SV_DispatchThreadID,uint group:SV_GroupID,uint flat:SV_GroupIndex){"
        "if(flat==0)memory[8191]=0;GroupMemoryBarrierWithGroupSync();"
        "uint before,local;output.InterlockedAdd(0,1,before);InterlockedAdd(memory[8191],1,local);"
        "output.Store2(16+global*8,uint2(before,local));GroupMemoryBarrierWithGroupSync();"
        "if(flat==0)output.Store(8+group*4,memory[8191]);}";
    static const char wideConstants[] =
        "cbuffer Values:register(b13){uint4 values[4096];}"
        "RWByteAddressBuffer output:register(u0);"
        "[numthreads(1,1,1)]void cs(uint id:SV_DispatchThreadID){"
        "int index=id==0?4095:id==1?-1:4096;output.Store4(id*16,values[index]);}";
    static const char imageReads[] =
        "Texture2D<float4> image:register(t126);SamplerState filtering:register(s15);"
        "struct Record{uint4 lanes[24];};StructuredBuffer<Record> records:register(t1);"
        "RWByteAddressBuffer output:register(u0);"
        "[numthreads(1,1,1)]void cs(){"
        "output.Store4(0,asuint(image.SampleLevel(filtering,float2(.25,.25),0,int2(1,0))));"
        "output.Store4(16,asuint(image.Load(int3(2,0,0))));"
        "output.Store4(32,asuint(image.SampleLevel(filtering,float2(.5,.5),0)));"
        "output.Store4(48,asuint(image.SampleLevel(filtering,float2(-4,-4),0)));"
        "float2 numbers=asfloat(records[0].lanes[1].xy);"
        "precise float product=numbers.x*numbers.y;"
        "precise float difference=product-1.0;"
        "precise float fused=mad(numbers.x,2.0,3.0);"
        "output.Store4(64,asuint(float4(difference*70368744177664.0,fused,.5,1)));}";
    const char *profiles[] = {"cs_5_0", "cs_4_0", "cs_4_1",
                              "cs_5_0", "cs_5_0", "cs_5_0"};
    for (UINT index = 0; index < ARRAYSIZE(profiles); index++) {
        bool structured = index == 0;
        bool atomics = index == 3;
        bool wide = index == 4;
        bool images = index == 5;
        const char *text = structured ? shared
                           : atomics  ? atomic
                           : wide     ? wideConstants
                           : images   ? imageReads
                                      : raw;
        ID3DBlob *code =
            compile_shader(text, lstrlenA(text), "cs", profiles[index]);
        ID3D11ComputeShader *shader = nullptr;
        require(device->CreateComputeShader(
            code->GetBufferPointer(), code->GetBufferSize(), nullptr, &shader));
        UINT expected[268];
        for (UINT i = 0; i < 268; i++) {
            expected[i] = 0xdeadbeef;
        }
        if (atomics) {
            expected[4] = 0;
        }
        desc = {};
        desc.ByteWidth = structured ? 288 : atomics ? sizeof(expected) : 512;
        desc.BindFlags = D3D11_BIND_UNORDERED_ACCESS;
        desc.MiscFlags = structured
                             ? D3D11_RESOURCE_MISC_BUFFER_STRUCTURED
                             : D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS;
        desc.StructureByteStride = structured ? 16 : 0;
        initial.pSysMem = expected;
        ID3D11Buffer *target = nullptr, *staging = nullptr;
        require(device->CreateBuffer(&desc, &initial, &target));
        D3D11_UNORDERED_ACCESS_VIEW_DESC uav = {};
        uav.Format =
            structured ? DXGI_FORMAT_UNKNOWN : DXGI_FORMAT_R32_TYPELESS;
        uav.ViewDimension = D3D11_UAV_DIMENSION_BUFFER;
        uav.Buffer.FirstElement = structured ? 1 : atomics ? 4 : 64;
        uav.Buffer.NumElements = structured ? 16
                                 : atomics  ? 260
                                 : images   ? 20
                                 : wide     ? 12
                                            : 8;
        uav.Buffer.Flags = structured ? 0 : D3D11_BUFFER_UAV_FLAG_RAW;
        ID3D11UnorderedAccessView *outputView = nullptr;
        require(device->CreateUnorderedAccessView(target, &uav, &outputView));
        desc.BindFlags = desc.MiscFlags = desc.StructureByteStride = 0;
        desc.Usage = D3D11_USAGE_STAGING;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
        require(device->CreateBuffer(&desc, nullptr, &staging));
        context->CSSetShader(shader, nullptr, 0);
        context->CSSetShaderResources(0, 1, &inputView);
        context->CSSetShaderResources(1, 1, &dynamicView);
        context->CSSetUnorderedAccessViews(0, 1, &outputView, nullptr);
        if (wide) {
            context->CSSetConstantBuffers(13, 1, &constants);
        }
        if (images) {
            context->CSSetShaderResources(126, 1, &textureView);
            context->CSSetSamplers(15, 1, &filtering);
        }
        context->Dispatch(wide ? 3 : structured || atomics ? 2 : 1, 1, 1);
        context->Dispatch(0, 1, 1);
        context->CopyResource(staging, target);
        if (structured) {
            for (UINT y = 0; y < 2; y++) {
                for (UINT x = 0; x < 8; x++) {
                    UINT flat = y * 4 + x % 4;
                    UINT at = 4 + (y * 8 + x) * 4;
                    expected[at] = 104 + (flat + 1) % 8;
                    expected[at + 1] = x / 4;
                    expected[at + 2] = flat;
                    expected[at + 3] = y;
                }
            }
        } else if (atomics) {
            expected[4] = 128;
            expected[6] = expected[7] = 64;
        } else if (images) {
            const float values[] = {5,    6,    7, 8, 0,   0,      0,
                                    0,    7,    8, 9, 10,  -0.25f, 0.125f,
                                    1.5f, 2.0f, 0, 5, .5f, 1};
            memcpy(expected + 64, values, sizeof(values));
        } else if (wide) {
            for (UINT lane = 0; lane < 12; lane++) {
                expected[64 + lane] = lane < 4 ? last[lane] : 0;
            }
        } else {
            for (UINT lane = 0; lane < 4; lane++) {
                expected[64 + lane] = 107 - lane;
            }
            expected[68] = 0;
        }
        D3D11_MAPPED_SUBRESOURCE map = {};
        HRESULT mapped = context->Map(staging, 0, D3D11_MAP_READ, 0, &map);
        if (FAILED(mapped)) {
            sm5_disassemble(code);
        }
        require(mapped);
        const UINT *words = static_cast<const UINT *>(map.pData);
        UINT globalSeen[4] = {}, localSeen[2][2] = {};
        for (UINT i = 0; i < desc.ByteWidth / 4; i++) {
            bool correct = words[i] == expected[i];
            if (atomics && i >= 8 && i < 264) {
                UINT value = words[i];
                bool local = (i & 1) != 0;
                correct = value < (local ? 64u : 128u);
                if (correct) {
                    UINT *seen = local ? localSeen[(i - 8) / 128] : globalSeen;
                    UINT bit = 1u << (value % 32);
                    correct = (seen[value / 32] & bit) == 0;
                    seen[value / 32] |= bit;
                }
            }
            if (!correct) {
                record("sm5-compute-bits", index, i, words[i], E_FAIL);
                sm5_disassemble(code);
                require(E_FAIL);
            }
        }
        context->Unmap(staging, 0);
        ID3D11UnorderedAccessView *unbound = nullptr;
        context->CSSetUnorderedAccessViews(0, 1, &unbound, nullptr);
        context->CSSetShader(nullptr, nullptr, 0);
        outputView->Release();
        staging->Release();
        target->Release();
        shader->Release();
        code->Release();
        record("sm5-compute", index, warp, desc.ByteWidth, S_OK);
    }
    context->ClearState();
    if (workload == SM5Workload::All) {
        sm5_tessellation(device, context, warp);
        sm5_stream_execution(device, context, warp);
        sm5_indirect_execution(device, context, warp);
        clears();
        sm5_typed_formats(device, context, warp);
        sm5_bptc(device, context, warp);
        sm5_typed_formats(device, context, warp, true);
        raster();
        sm5_evaluation(device, context, warp);
        linkage();
        formats();
        limits();
    }
    require(device->GetDeviceRemovedReason());
    inputView->Release();
    dynamicView->Release();
    dynamicSource->Release();
    source->Release();
    constants->Release();
    filtering->Release();
    textureView->Release();
    texture->Release();
    context->Release();
    device->Release();
    record("sm5-compute-complete", warp, ARRAYSIZE(profiles), 0, S_OK);
}
