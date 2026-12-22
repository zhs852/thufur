// FL10.1 admission and execution through the real runtime, with a WARP
// reference.
static const char sm41Triangle[] =
    "float4 vs(uint id:SV_VertexID):SV_Position{"
    "float2 p[3]={float2(-1,-1),float2(-1,3),float2(3,-1)};"
    "return float4(p[id],.25,1);}";

static ID3D11VertexShader *sm41_triangle(ID3D11Device *device,
                                         const char *profile)
{
    return vertex_shader(device, sm41Triangle, sizeof(sm41Triangle) - 1, "vs",
                         profile);
}

__declspec(noinline) static void sm41_wide(ID3D11Device *device,
                                           ID3D11DeviceContext *context,
                                           bool indexed = false)
{
    static char source[12288];
    lstrcpyA(source, "struct I{");
    char line[192];
    D3D11_INPUT_ELEMENT_DESC elements[32] = {};
    ID3D11Buffer *buffers[32] = {};
    UINT strides[32] = {}, offsets[32] = {};
    float expected = .25f / 16;
    for (UINT i = 0; i < 32; i++) {
        wsprintfA(line, "float4 a%u:ATTR%u;", i, i);
        lstrcatA(source, line);
        elements[i] = {"ATTR", i, DXGI_FORMAT_R32G32B32A32_FLOAT,
                       i,      0, D3D11_INPUT_PER_VERTEX_DATA,
                       0};
        float values[3][4] = {
            {-.5f, .5f, .25f, 1}, {.5f, -.5f, .25f, 1}, {-.5f, -.5f, .25f, 1}};
        if (i) {
            for (auto &value : values) {
                value[0] = i / 128.f;
                value[1] = i / 256.f;
                value[2] = i / 512.f;
                value[3] = 1 / 64.f;
            }
            expected += (i * 3 / 128.f + 1 / 8.f) / 32;
        }
        D3D11_BUFFER_DESC desc = {};
        desc.ByteWidth = sizeof(values);
        desc.Usage = D3D11_USAGE_IMMUTABLE;
        desc.BindFlags = D3D11_BIND_VERTEX_BUFFER;
        D3D11_SUBRESOURCE_DATA data = {values, 0, 0};
        require(device->CreateBuffer(&desc, &data, &buffers[i]));
        strides[i] = sizeof(values[0]);
    }
    lstrcatA(source, "};struct V{float4 p:SV_Position;");
    for (UINT i = 1; i < 32; i++) {
        wsprintfA(line, "float4 a%u:TEXCOORD%u;", i, i);
        lstrcatA(source, line);
    }
    lstrcatA(source, "};V vs(I input){V v;v.p=input.a0;");
    for (UINT i = 1; i < 32; i++) {
        wsprintfA(line, "v.a%u=input.a%u;", i, i);
        lstrcatA(source, line);
    }
    lstrcatA(source, "return v;}float ps(V v):SV_Target{float4 sum=0;");
    for (UINT i = 1; i < 32; i++) {
        wsprintfA(line, "sum+=v.a%u;", i);
        lstrcatA(source, line);
    }
    lstrcatA(source, "return dot(sum,float4(1,2,4,8))/32+v.p.z/16;}"
                     "[maxvertexcount(3)]void gs(triangle V input[3],"
                     "inout TriangleStream<V> output){"
                     "for(uint i=0;i<3;i++)output.Append(input[i]);}");
    ID3D11Buffer *control = nullptr;
    if (indexed) {
        lstrcpyA(
            source,
            "cbuffer C:register(b0){uint4 indices;}"
            "struct I{float4 a[32]:ATTR0;};struct V{float4 p:SV_Position;float4 a[31]:TEXCOORD0;};"
            "V vs(I input){V v;v.p=input.a[0];"
            "[unroll]for(uint i=0;i<31;i++)v.a[i]=input.a[i+1];"
            "v.a[30]=input.a[indices.x+1];return v;}"
            "float ps(V v):SV_Target{float4 sum=0;[unroll]for(uint i=0;i<31;i++)sum+=v.a[i];"
            "return dot(sum,float4(1,2,4,8))/32+v.p.z/16;}"
            "[maxvertexcount(3)]void gs(triangle V input[3],inout TriangleStream<V> output){"
            "[loop]for(uint v=0;v<3;v++){V o;o.p=input[v].p;"
            "[unroll]for(uint i=0;i<31;i++)o.a[i]=input[v].a[i];"
            "o.a[30]=input[v].a[indices.x];output.Append(o);}}");
        const UINT values[4] = {30, 0, 0, 0};
        D3D11_BUFFER_DESC desc = {};
        desc.ByteWidth = sizeof(values);
        desc.BindFlags = D3D11_BIND_CONSTANT_BUFFER;
        D3D11_SUBRESOURCE_DATA data = {&values, 0, 0};
        require(device->CreateBuffer(&desc, &data, &control));
        context->VSSetConstantBuffers(0, 1, &control);
        context->GSSetConstantBuffers(0, 1, &control);
    }
    ID3DBlob *vs = compile_shader(source, lstrlenA(source), "vs",
                                  indexed ? "vs_5_0" : "vs_4_1"),
             *ps = compile_shader(source, lstrlenA(source), "ps",
                                  indexed ? "ps_5_0" : "ps_4_1"),
             *gs = compile_shader(source, lstrlenA(source), "gs",
                                  indexed ? "gs_5_0" : "gs_4_1");
    ID3D11VertexShader *vertex = nullptr;
    ID3D11PixelShader *pixel = nullptr;
    ID3D11GeometryShader *geometry = nullptr;
    ID3D11InputLayout *layout = nullptr;
    require(device->CreateVertexShader(vs->GetBufferPointer(),
                                       vs->GetBufferSize(), nullptr, &vertex));
    require(device->CreatePixelShader(ps->GetBufferPointer(),
                                      ps->GetBufferSize(), nullptr, &pixel));
    require(device->CreateGeometryShader(
        gs->GetBufferPointer(), gs->GetBufferSize(), nullptr, &geometry));
    require(device->CreateInputLayout(elements, 32, vs->GetBufferPointer(),
                                      vs->GetBufferSize(), &layout));
    vs->Release();
    ps->Release();
    gs->Release();
    D3D11_TEXTURE2D_DESC desc = {};
    desc.Width = desc.Height = 4;
    desc.MipLevels = desc.ArraySize = 1;
    desc.Format = DXGI_FORMAT_R32_FLOAT;
    desc.SampleDesc.Count = 4;
    desc.BindFlags = D3D11_BIND_RENDER_TARGET;
    ID3D11Texture2D *target = nullptr, *resolved = nullptr, *staging = nullptr,
                    *depth = nullptr;
    require(device->CreateTexture2D(&desc, nullptr, &target));
    ID3D11RenderTargetView *output = nullptr;
    require(device->CreateRenderTargetView(target, nullptr, &output));
    desc.Format = DXGI_FORMAT_D24_UNORM_S8_UINT;
    desc.BindFlags = D3D11_BIND_DEPTH_STENCIL;
    require(device->CreateTexture2D(&desc, nullptr, &depth));
    ID3D11DepthStencilView *depthView = nullptr;
    require(device->CreateDepthStencilView(depth, nullptr, &depthView));
    desc.Format = DXGI_FORMAT_R32_FLOAT;
    desc.SampleDesc.Count = 1;
    desc.BindFlags = 0;
    require(device->CreateTexture2D(&desc, nullptr, &resolved));
    desc.Usage = D3D11_USAGE_STAGING;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    require(device->CreateTexture2D(&desc, nullptr, &staging));
    D3D11_RASTERIZER_DESC raster = {};
    raster.FillMode = D3D11_FILL_SOLID;
    raster.CullMode = D3D11_CULL_NONE;
    raster.DepthClipEnable = raster.MultisampleEnable = TRUE;
    ID3D11RasterizerState *rasterizer = nullptr;
    require(device->CreateRasterizerState(&raster, &rasterizer));
    context->IASetInputLayout(layout);
    context->IASetVertexBuffers(0, 32, buffers, strides, offsets);
    context->VSSetShader(vertex, nullptr, 0);
    context->PSSetShader(pixel, nullptr, 0);
    context->RSSetState(rasterizer);
    D3D11_VIEWPORT viewport = {0, 0, 4, 4, 0, 1};
    context->RSSetViewports(1, &viewport);
    context->OMSetRenderTargets(1, &output, depthView);
    const D3D11_PRIMITIVE_TOPOLOGY topologies[] = {
        D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
        D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
        D3D11_PRIMITIVE_TOPOLOGY_POINTLIST, D3D11_PRIMITIVE_TOPOLOGY_LINESTRIP};
    for (UINT mode = 0; mode < (indexed ? 2u : 4u); mode++) {
        record(indexed ? "sm5-indexed-start" : "sm41-wide-start", mode, 32, 4,
               S_OK);
        const float clear[4] = {};
        context->ClearRenderTargetView(output, clear);
        context->ClearDepthStencilView(depthView, D3D11_CLEAR_DEPTH, 1, 0);
        context->GSSetShader(mode == 1 ? geometry : nullptr, nullptr, 0);
        context->IASetPrimitiveTopology(topologies[mode]);
        context->Draw(3, 0);
        context->ResolveSubresource(resolved, 0, target, 0,
                                    DXGI_FORMAT_R32_FLOAT);
        context->CopyResource(staging, resolved);
        D3D11_MAPPED_SUBRESOURCE map = {};
        require(context->Map(staging, 0, D3D11_MAP_READ, 0, &map));
        UINT covered = 0;
        for (UINT y = 0; y < 4; y++) {
            auto *row = reinterpret_cast<const float *>(
                static_cast<const BYTE *>(map.pData) + y * map.RowPitch);
            for (UINT x = 0; x < 4; x++) {
                if (row[x] == 0) {
                    continue;
                }
                bool valid = false;
                for (UINT samples = 1; samples <= 4; samples++) {
                    float difference = row[x] - expected * samples / 4;
                    valid |= difference >= -.0001f && difference <= .0001f;
                }
                if (!valid) {
                    UINT bits;
                    memcpy(&bits, &row[x], 4);
                    record("sm41-wide-pixel", mode, y * 4 + x, bits, E_FAIL);
                    require(E_FAIL);
                }
                covered++;
            }
        }
        context->Unmap(staging, 0);
        require(covered ? S_OK : E_FAIL);
        record(indexed ? "sm5-indexed" : "sm41-wide", mode, covered, 32, S_OK);
    }
    context->ClearState();
    if (control) {
        control->Release();
    }
    for (auto *buffer : buffers) {
        buffer->Release();
    }
    rasterizer->Release();
    depthView->Release();
    output->Release();
    depth->Release();
    staging->Release();
    resolved->Release();
    target->Release();
    layout->Release();
    geometry->Release();
    pixel->Release();
    vertex->Release();
}

static void sm41_texture_pixels(ID3D11Device *device,
                                ID3D11DeviceContext *context,
                                ID3D11Texture2D *target,
                                ID3D11Texture2D *staging, const char *source,
                                ID3D11ShaderResourceView **views, UINT count,
                                ID3D11SamplerState *sampler,
                                const float expected[4])
{
    ID3D11PixelShader *pixel =
        pixel_shader(device, source, lstrlenA(source), "ps", "ps_4_1");
    context->PSSetShader(pixel, nullptr, 0);
    context->PSSetShaderResources(0, count, views);
    context->PSSetSamplers(0, 1, &sampler);
    context->Draw(3, 0);
    multisample_pixels(context, target, staging, expected);
    ID3D11ShaderResourceView *empty[2] = {};
    context->PSSetShaderResources(0, count, empty);
    pixel->Release();
}

static void sm41_textures(ID3D11Device *device, ID3D11DeviceContext *context)
{
    ID3D11VertexShader *vertex = sm41_triangle(device, "vs_4_1");
    context->VSSetShader(vertex, nullptr, 0);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    auto [target, output, staging] =
        readback_target(device, 4, 4, DXGI_FORMAT_R32G32B32A32_FLOAT);
    context->OMSetRenderTargets(1, &output, nullptr);
    D3D11_VIEWPORT viewport = {0, 0, 4, 4, 0, 1};
    context->RSSetViewports(1, &viewport);
    D3D11_SAMPLER_DESC sampling = {};
    sampling.Filter = D3D11_FILTER_MIN_MAG_MIP_POINT;
    sampling.AddressU = sampling.AddressV = sampling.AddressW =
        D3D11_TEXTURE_ADDRESS_CLAMP;
    sampling.MaxAnisotropy = 1;
    sampling.ComparisonFunc = D3D11_COMPARISON_NEVER;
    sampling.MaxLOD = D3D11_FLOAT32_MAX;
    ID3D11SamplerState *sampler = nullptr;
    require(device->CreateSamplerState(&sampling, &sampler));
    D3D11_TEXTURE2D_DESC desc = {};
    desc.MipLevels = desc.ArraySize = desc.SampleDesc.Count = 1;
    // Gather's ordering is lower-left, lower-right, upper-right, upper-left.
    const DXGI_FORMAT formats[] = {DXGI_FORMAT_R32_FLOAT, DXGI_FORMAT_R16_FLOAT,
                                   DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R16_SNORM,
                                   DXGI_FORMAT_R8_UNORM,  DXGI_FORMAT_R8_SNORM};
    for (UINT i = 0; i < 6; i++) {
        UINT support = 0;
        require(device->CheckFormatSupport(formats[i], &support));
        require(support & D3D11_FORMAT_SUPPORT_SHADER_GATHER ? S_OK : E_FAIL);
        float floats[] = {.25f, .5f, .75f, 1};
        const USHORT halves[] = {0x3400, 0x3800, 0x3a00, 0x3c00};
        USHORT words[4];
        BYTE bytes[4];
        UINT maximum = i == 2 ? 65535 : i == 3 ? 32767 : i == 4 ? 255 : 127;
        float expected[4];
        const UINT order[] = {2, 3, 1, 0};
        for (UINT n = 0; n < 4; n++) {
            UINT value = maximum * (n + 1) / 4;
            words[n] = static_cast<USHORT>(value);
            bytes[n] = static_cast<BYTE>(value);
            expected[n] = i < 2 ? floats[order[n]]
                                : float(maximum * (order[n] + 1) / 4) / maximum;
        }
        const void *data = i == 0   ? static_cast<void *>(floats)
                           : i == 1 ? static_cast<const void *>(halves)
                           : i < 4  ? static_cast<void *>(words)
                                    : static_cast<void *>(bytes);
        UINT unit = i == 0 ? 4 : i < 4 ? 2 : 1;
        desc.Width = desc.Height = 2;
        desc.Format = formats[i];
        desc.Usage = D3D11_USAGE_IMMUTABLE;
        desc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
        D3D11_SUBRESOURCE_DATA initial = {data, 2 * unit, 0};
        ID3D11Texture2D *image = nullptr;
        ID3D11ShaderResourceView *view = nullptr;
        require(device->CreateTexture2D(&desc, &initial, &image));
        require(device->CreateShaderResourceView(image, nullptr, &view));
        sm41_texture_pixels(
            device, context, target, staging,
            "Texture2D<float> t:register(t0);SamplerState s:register(s0);"
            "float4 ps():SV_Target{return t.Gather(s,float2(.5,.5));}",
            &view, 1, sampler, expected);
        if (!i) {
            const float lodExpected[] = {0, -1, 0, 1};
            sm41_texture_pixels(
                device, context, target, staging,
                "Texture2D<float> t:register(t0);SamplerState s:register(s0);"
                "float4 ps(float4 p:SV_Position):SV_Target{float2 uv=p.xy/4;"
                "return float4(t.CalculateLevelOfDetail(s,uv),"
                "t.CalculateLevelOfDetailUnclamped(s,uv),0,1);}",
                &view, 1, sampler, lodExpected);
        }
        view->Release();
        image->Release();
        record("sm41-gather", i, formats[i], support, S_OK);
    }
    float faces[12][4];
    D3D11_SUBRESOURCE_DATA initial[12] = {};
    for (UINT i = 0; i < 12; i++) {
        for (float &value : faces[i]) {
            value = (i + 1) / 16.f;
        }
        initial[i] = {faces[i], 2 * sizeof(float), 0};
    }
    desc.Format = DXGI_FORMAT_R32_FLOAT;
    desc.ArraySize = 12;
    desc.MiscFlags = D3D11_RESOURCE_MISC_TEXTURECUBE;
    ID3D11Texture2D *cube = nullptr;
    ID3D11ShaderResourceView *cubeView = nullptr;
    require(device->CreateTexture2D(&desc, initial, &cube));
    D3D11_SHADER_RESOURCE_VIEW_DESC srv = {};
    srv.Format = desc.Format;
    srv.ViewDimension = D3D11_SRV_DIMENSION_TEXTURECUBEARRAY;
    srv.TextureCubeArray = {0, 1, 6, 1};
    require(device->CreateShaderResourceView(cube, &srv, &cubeView));
    const float cubeExpected[] = {7 / 16.f, 8 / 16.f, 2, 1};
    sm41_texture_pixels(
        device, context, target, staging,
        "TextureCubeArray<float> t:register(t0);SamplerState s:register(s0);"
        "float4 ps():SV_Target{uint w,h,n,l;t.GetDimensions(0,w,h,n,l);"
        "return float4(t.SampleLevel(s,float4(1,0,0,0),0),"
        "t.SampleLevel(s,float4(-1,0,0,0),0),w,n);}",
        &cubeView, 1, sampler, cubeExpected);
    cubeView->Release();
    cube->Release();
    record("sm41-cube-array", 0, 12, 6, S_OK);
    ID3D11Resource *arrays[2] = {};
    ID3D11ShaderResourceView *arrayViews[2] = {};
    const float values[] = {.25f, .75f};
    D3D11_SUBRESOURCE_DATA arrayData[] = {{values, 4, 0}, {values + 1, 4, 0}};
    D3D11_TEXTURE1D_DESC one = {1,
                                1,
                                2,
                                DXGI_FORMAT_R32_FLOAT,
                                D3D11_USAGE_IMMUTABLE,
                                D3D11_BIND_SHADER_RESOURCE,
                                0,
                                0};
    ID3D11Texture1D *oneImage = nullptr;
    require(device->CreateTexture1D(&one, arrayData, &oneImage));
    arrays[0] = oneImage;
    desc.Width = desc.Height = 1;
    desc.ArraySize = 2;
    desc.MiscFlags = 0;
    ID3D11Texture2D *twoImage = nullptr;
    require(device->CreateTexture2D(&desc, arrayData, &twoImage));
    arrays[1] = twoImage;
    for (UINT i = 0; i < 2; i++) {
        require(device->CreateShaderResourceView(arrays[i], nullptr,
                                                 &arrayViews[i]));
    }
    sampling.Filter = D3D11_FILTER_COMPARISON_MIN_MAG_MIP_POINT;
    sampling.ComparisonFunc = D3D11_COMPARISON_LESS_EQUAL;
    ID3D11SamplerState *comparison = nullptr;
    require(device->CreateSamplerState(&sampling, &comparison));
    const float compareExpected[] = {1, 0, 1, 0};
    sm41_texture_pixels(
        device, context, target, staging,
        "Texture1DArray<float> a:register(t0);Texture2DArray<float> b:register(t1);"
        "SamplerComparisonState s:register(s0);float4 ps():SV_Target{"
        "return float4(a.SampleCmp(s,float2(.5,1),.5),"
        "a.SampleCmpLevelZero(s,float2(.5,0),.5),"
        "b.SampleCmp(s,float3(.5,.5,1),.5),"
        "b.SampleCmpLevelZero(s,float3(.5,.5,0),.5));}",
        arrayViews, 2, comparison, compareExpected);
    for (UINT i = 0; i < 2; i++) {
        arrayViews[i]->Release();
        arrays[i]->Release();
    }
    comparison->Release();
    sampler->Release();
    context->ClearState();
    output->Release();
    staging->Release();
    target->Release();
    vertex->Release();
    record("sm41-array-comparison", 0, 1, 2, S_OK);
}

static void sm41_sample_queries(ID3D11Device *device,
                                ID3D11DeviceContext *context)
{
    ID3D11VertexShader *vertex = sm41_triangle(device, "vs_4_1");
    context->VSSetShader(vertex, nullptr, 0);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    D3D11_VIEWPORT viewport = {0, 0, 4, 4, 0, 1};
    context->RSSetViewports(1, &viewport);
    D3D11_TEXTURE2D_DESC desc = {};
    desc.Width = desc.Height = 4;
    desc.MipLevels = desc.ArraySize = 1;
    desc.SampleDesc.Count = 4;
    desc.Format = DXGI_FORMAT_R32_FLOAT;
    desc.BindFlags = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
    ID3D11Texture2D *image = nullptr, *target = nullptr, *staging = nullptr;
    ID3D11RenderTargetView *multisample = nullptr, *output = nullptr;
    ID3D11ShaderResourceView *view = nullptr;
    require(device->CreateTexture2D(&desc, nullptr, &image));
    require(device->CreateRenderTargetView(image, nullptr, &multisample));
    require(device->CreateShaderResourceView(image, nullptr, &view));
    context->OMSetRenderTargets(1, &multisample, nullptr);
    const float clear[4] = {};
    context->ClearRenderTargetView(multisample, clear);
    const char write[] =
        "struct O{float value:SV_Target;uint mask:SV_Coverage;};"
        "O ps(uint id:SV_SampleIndex){O o;o.value=float(id+1)/4;o.mask=11;return o;}";
    ID3D11PixelShader *pixel =
        pixel_shader(device, write, sizeof(write) - 1, "ps", "ps_4_1");
    context->PSSetShader(pixel, nullptr, 0);
    context->Draw(3, 0);
    desc.SampleDesc.Count = 1;
    desc.Format = DXGI_FORMAT_R32G32B32A32_FLOAT;
    desc.BindFlags = D3D11_BIND_RENDER_TARGET;
    require(device->CreateTexture2D(&desc, nullptr, &target));
    require(device->CreateRenderTargetView(target, nullptr, &output));
    context->OMSetRenderTargets(1, &output, nullptr);
    desc.Usage = D3D11_USAGE_STAGING;
    desc.BindFlags = 0;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    require(device->CreateTexture2D(&desc, nullptr, &staging));
    const float expected[][4] = {{4, .25f, .5f, 0},
                                 {.375f, .125f, .875f, .375f},
                                 {.125f, .625f, .625f, .875f}};
    const char *queries[] = {
        "Texture2DMS<float> t:register(t0);float4 ps(float4 p:SV_Position):SV_Target{"
        "uint w,h,n;t.GetDimensions(w,h,n);int2 xy=int2(p.xy);"
        "return float4(n,t.Load(xy,0),t.Load(xy,1),t.Load(xy,2));}",
        "Texture2DMS<float> t:register(t0);float4 ps():SV_Target{"
        "return float4(t.GetSamplePosition(0)+.5,t.GetSamplePosition(1)+.5);}",
        "Texture2DMS<float> t:register(t0);float4 ps():SV_Target{"
        "return float4(t.GetSamplePosition(2)+.5,t.GetSamplePosition(3)+.5);}"};
    for (UINT i = 0; i < 3; i++) {
        sm41_texture_pixels(device, context, target, staging, queries[i], &view,
                            1, nullptr, expected[i]);
        record("sm41-sample-query", i, 4, 11, S_OK);
    }
    context->ClearState();
    staging->Release();
    target->Release();
    image->Release();
    output->Release();
    multisample->Release();
    view->Release();
    pixel->Release();
    vertex->Release();
}

static void sm41_conversion(ID3D11Device *device, ID3D11DeviceContext *context)
{
    struct Pair {
        DXGI_FORMAT integer, encoded;
        UINT words, block;
    };
    const Pair pairs[] = {
        {DXGI_FORMAT_R32_UINT, DXGI_FORMAT_R9G9B9E5_SHAREDEXP, 1, 1},
        {DXGI_FORMAT_R32G32_UINT, DXGI_FORMAT_BC1_UNORM, 2, 4},
        {DXGI_FORMAT_R32G32B32A32_UINT, DXGI_FORMAT_BC2_UNORM, 4, 4},
        {DXGI_FORMAT_R32G32B32A32_UINT, DXGI_FORMAT_BC3_UNORM, 4, 4},
        {DXGI_FORMAT_R32G32_UINT, DXGI_FORMAT_BC4_SNORM, 2, 4},
        {DXGI_FORMAT_R32G32B32A32_UINT, DXGI_FORMAT_BC5_UNORM, 4, 4}};
    for (UINT i = 0; i < 6; i++) {
        const auto &pair = pairs[i];
        UINT values[16];
        for (UINT n = 0; n < 16; n++) {
            values[n] = 0x12345678u + n * 0x10203u;
        }
        D3D11_TEXTURE2D_DESC desc = {};
        desc.Width = desc.Height = 2;
        desc.MipLevels = desc.ArraySize = desc.SampleDesc.Count = 1;
        desc.Format = pair.integer;
        desc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
        D3D11_SUBRESOURCE_DATA initial = {values, 2 * pair.words * 4, 0};
        ID3D11Texture2D *source = nullptr, *encoded = nullptr,
                        *result = nullptr;
        require(device->CreateTexture2D(&desc, &initial, &source));
        desc.Usage = D3D11_USAGE_STAGING;
        desc.BindFlags = 0;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
        require(device->CreateTexture2D(&desc, nullptr, &result));
        desc.Usage = D3D11_USAGE_DEFAULT;
        desc.CPUAccessFlags = 0;
        desc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
        desc.Format = pair.encoded;
        desc.Width = desc.Height = 2 * pair.block;
        require(device->CreateTexture2D(&desc, nullptr, &encoded));
        context->CopyResource(encoded, source);
        context->CopyResource(result, encoded);
        // Exercise the region DDI as well as whole-resource conversion.
        D3D11_BOX box = {0, 0, 0, 2, 1, 1};
        context->CopySubresourceRegion(encoded, 0, 0, pair.block, 0, source, 0,
                                       &box);
        box = {0, pair.block, 0, 2 * pair.block, 2 * pair.block, 1};
        context->CopySubresourceRegion(result, 0, 0, 1, 0, encoded, 0, &box);
        D3D11_MAPPED_SUBRESOURCE map = {};
        require(context->Map(result, 0, D3D11_MAP_READ, 0, &map));
        for (UINT y = 0; y < 2; y++) {
            auto *row = reinterpret_cast<const UINT *>(
                static_cast<const BYTE *>(map.pData) + y * map.RowPitch);
            for (UINT x = 0; x < 2 * pair.words; x++) {
                if (row[x] != values[x]) {
                    record("sm41-conversion-bits", i, row[x], values[x],
                           E_FAIL);
                    require(E_FAIL);
                }
            }
        }
        context->Unmap(result, 0);
        result->Release();
        encoded->Release();
        source->Release();
        record("sm41-conversion", i, pair.integer, pair.encoded, S_OK);
    }
}

static void sm41_workload(bool warp, bool samplesOnly)
{
    ID3D11Device *device = nullptr;
    ID3D11DeviceContext *context = nullptr;
    D3D_FEATURE_LEVEL level = D3D_FEATURE_LEVEL_10_1, actual;
    require(create_device11(warp, level, &device, &context, &actual));
    record("sm41-device", warp, actual, 0, S_OK);
    require(actual == level ? S_OK : E_FAIL);
    if (!samplesOnly) {
        sm41_textures(device, context);
    }
    sm41_sample_queries(device, context);
    if (!samplesOnly) {
        sm41_conversion(device, context);
        sm41_wide(device, context);
    }
    require(device->GetDeviceRemovedReason());
    context->Release();
    device->Release();
    if (!samplesOnly) {
        d3d10_workload(warp, true);
    }
    record(samplesOnly ? "sm41-samples-complete" : "sm41-api-complete", warp,
           32, 6, S_OK);
}
