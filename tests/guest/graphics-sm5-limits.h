// FL11 format support, BPTC images, resource limits and pipeline admission.
/// Optional in practice: the runtimes accept a GPU of at most four.
static bool eight_samples(ID3D11Device *device)
{
    UINT quality = 0;
    require(device->CheckMultisampleQualityLevels(DXGI_FORMAT_R8G8B8A8_UNORM, 8,
                                                  &quality));
    return quality != 0;
}

static void sm5_format_support(ID3D11Device *device, bool warp)
{
    bool valid = true;
    for (const auto &expected : graphics_formats::fl11Formats) {
        UINT support = 0;
        HRESULT result = device->CheckFormatSupport(expected.format, &support);
        if (!expected.mandatory && (FAILED(result) || !support)) {
            continue;
        }
        D3D11_FEATURE_DATA_FORMAT_SUPPORT2 support2 = {expected.format, 0};
        HRESULT result2 = device->CheckFeatureSupport(
            D3D11_FEATURE_FORMAT_SUPPORT2, &support2, sizeof(support2));
        UINT missing = expected.required & ~support,
             forbidden = expected.disallowed & support;
        // SHAREABLE was added in D3D11.2; this driver uses the D3D11.1 DDI.
        // The table describes hardware support, including newer API queries.
        UINT required2 = expected.required2 & ~D3D11_FORMAT_SUPPORT2_SHAREABLE;
        UINT missing2 = required2 & ~support2.OutFormatSupport2,
             forbidden2 = expected.disallowed2 & support2.OutFormatSupport2;
        record("fl11-format", expected.format, support,
               support2.OutFormatSupport2, result);
        if (FAILED(result) || (FAILED(result2) && required2) || missing ||
            forbidden || missing2 || forbidden2) {
            record("fl11-format-missing", expected.format, missing, missing2,
                   E_FAIL);
            record("fl11-format-disallowed", expected.format, forbidden,
                   forbidden2, E_FAIL);
            valid = false;
        }
        for (UINT samples = 4; samples <= 8; samples *= 2) {
            if (!(expected.samples & (1u << samples))) {
                continue;
            }
            UINT quality = 0;
            HRESULT status = device->CheckMultisampleQualityLevels(
                expected.format, samples, &quality);
            record("fl11-format-samples", expected.format, samples, quality,
                   status);
            valid &= SUCCEEDED(status) &&
                     (quality != 0) == (samples == 4 || eight_samples(device));
        }
    }
    record("fl11-format-complete", warp,
           ARRAYSIZE(graphics_formats::fl11Formats), valid,
           valid ? S_OK : E_FAIL);
    require(valid ? S_OK : E_FAIL);
}

static void sm5_bptc(ID3D11Device *device, ID3D11DeviceContext *context,
                     bool warp)
{
    const char source[] =
        "Texture2D<float4> t:register(t0);SamplerState s:register(s0);"
        "float4 ps(float4 p:SV_Position):SV_Target{uint w,h;t.GetDimensions(w,h);"
        "uint op=(uint)p.x%3;if(op==0)return t.Load(int3(p.xy,0));"
        "if(op==1)return t.SampleLevel(s,p.xy/float2(w,h),0);return t.Gather(s,p.xy/float2(w,h));}";
    ID3D11PixelShader *pixel =
        pixel_shader(device, source, sizeof(source) - 1, "ps", "ps_5_0");
    ID3D11VertexShader *vertex = sm41_triangle(device, "vs_5_0");
    D3D11_SAMPLER_DESC samplerDesc = {};
    samplerDesc.Filter = D3D11_FILTER_MIN_MAG_MIP_POINT;
    samplerDesc.AddressU = samplerDesc.AddressV = samplerDesc.AddressW =
        D3D11_TEXTURE_ADDRESS_CLAMP;
    samplerDesc.MaxLOD = D3D11_FLOAT32_MAX;
    ID3D11SamplerState *sampler = nullptr;
    require(device->CreateSamplerState(&samplerDesc, &sampler));
    const DXGI_FORMAT formats[] = {DXGI_FORMAT_BC6H_UF16, DXGI_FORMAT_BC6H_SF16,
                                   DXGI_FORMAT_BC7_UNORM,
                                   DXGI_FORMAT_BC7_UNORM_SRGB};
    const BYTE modes[] = {0, 1, 2, 6, 10, 14, 18, 22, 26, 30, 3, 7, 11, 15};
    for (UINT test = 0; test < ARRAYSIZE(formats); test++) {
        UINT blocks = test < 2 ? ARRAYSIZE(modes) : 8, width = blocks * 4;
        BYTE data[14 * 16];
        for (UINT i = 0; i < blocks * 16; i++) {
            data[i] = static_cast<BYTE>(i * 73 + 19);
        }
        for (UINT block = 0; block < blocks; block++) {
            UINT mask =
                test < 2 ? (block < 2 ? 3 : 31) : ((1u << (block + 1)) - 1);
            data[block * 16] =
                static_cast<BYTE>((data[block * 16] & ~mask) |
                                  (test < 2 ? modes[block] : 1u << block));
        }
        D3D11_TEXTURE2D_DESC image = {};
        image.Width = width;
        image.Height = 4;
        image.MipLevels = image.ArraySize = image.SampleDesc.Count = 1;
        image.Format = formats[test];
        image.BindFlags = D3D11_BIND_SHADER_RESOURCE;
        D3D11_SUBRESOURCE_DATA initial = {data, blocks * 16, blocks * 16};
        ID3D11Texture2D *input = nullptr;
        ID3D11ShaderResourceView *view = nullptr;
        require(device->CreateTexture2D(&image, &initial, &input));
        require(device->CreateShaderResourceView(input, nullptr, &view));
        auto [target, output, readback] =
            readback_target(device, width, 4, DXGI_FORMAT_R32G32B32A32_FLOAT);
        context->VSSetShader(vertex, nullptr, 0);
        context->PSSetShader(pixel, nullptr, 0);
        context->PSSetSamplers(0, 1, &sampler);
        context->PSSetShaderResources(0, 1, &view);
        context->OMSetRenderTargets(1, &output, nullptr);
        context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        D3D11_VIEWPORT viewport = {0, 0, static_cast<float>(width), 4, 0, 1};
        context->RSSetViewports(1, &viewport);
        context->Draw(3, 0);
        context->CopyResource(readback, target);
        D3D11_MAPPED_SUBRESOURCE mapped = {};
        require(context->Map(readback, 0, D3D11_MAP_READ, 0, &mapped));
        for (UINT y = 0; y < 4; y++) {
            for (UINT x = 0; x < width; x++) {
                UINT bits[4];
                memcpy(bits,
                       static_cast<const BYTE *>(mapped.pData) +
                           y * mapped.RowPitch + x * 16,
                       16);
                record("bptc-data", test * 224 + y * width + x,
                       static_cast<long long>(
                           static_cast<ULONGLONG>(bits[0]) |
                           (static_cast<ULONGLONG>(bits[1]) << 32)),
                       static_cast<long long>(
                           static_cast<ULONGLONG>(bits[2]) |
                           (static_cast<ULONGLONG>(bits[3]) << 32)),
                       S_OK);
            }
        }
        context->Unmap(readback, 0);
        context->ClearState();
        view->Release();
        input->Release();
        output->Release();
        target->Release();
        readback->Release();
        record("bptc-format", test, warp, formats[test], S_OK);
    }
    sampler->Release();
    pixel->Release();
    vertex->Release();
    record("bptc-complete", warp, 4, 14, S_OK);
}

static void sm5_resource_limits(ID3D11Device *device,
                                ID3D11DeviceContext *context, bool warp)
{
    struct LimitCase {
        UINT kind, width, height, depth, layers, levels;
        const char *type, *dimensions, *first, *last;
    };
    const LimitCase cases[] = {
        {0, 16384, 1, 1, 1, 15, "Texture1D", "w,m", "int2(w-1,0)",
         "int2(0,m-1)"},
        {1, 1, 16384, 1, 1, 15, "Texture2D", "w,h,m", "int3(w-1,h-1,0)",
         "int3(0,0,m-1)"},
        {0, 1, 1, 1, 2048, 1, "Texture1DArray", "w,d,m", "int3(w-1,d-1,0)",
         "int3(0,d-1,m-1)"},
        {1, 1, 1, 1, 2048, 1, "Texture2DArray", "w,h,d,m",
         "int4(w-1,h-1,d-1,0)", "int4(0,0,d-1,m-1)"},
        {2, 1, 1, 1, 2046, 1, "TextureCubeArray", "w,h,d,m", "", ""},
        {3, 2048, 1, 1, 1, 1, "Texture3D", "w,h,d,m", "int4(w-1,h-1,d-1,0)",
         "int4(0,0,0,m-1)"},
        {3, 1, 2048, 1, 1, 1, "Texture3D", "w,h,d,m", "int4(w-1,h-1,d-1,0)",
         "int4(0,0,0,m-1)"},
        {3, 1, 1, 2048, 1, 1, "Texture3D", "w,h,d,m", "int4(w-1,h-1,d-1,0)",
         "int4(0,0,0,m-1)"},
    };
    ID3D11Buffer *result = nullptr, *readback = nullptr;
    execution_buffer_pair(device, 32, D3D11_BIND_UNORDERED_ACCESS,
                          D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS, nullptr,
                          &result, &readback);
    D3D11_UNORDERED_ACCESS_VIEW_DESC raw = {};
    raw.Format = DXGI_FORMAT_R32_TYPELESS;
    raw.ViewDimension = D3D11_UAV_DIMENSION_BUFFER;
    raw.Buffer.NumElements = 8;
    raw.Buffer.Flags = D3D11_BUFFER_UAV_FLAG_RAW;
    ID3D11UnorderedAccessView *output = nullptr;
    require(device->CreateUnorderedAccessView(result, &raw, &output));
    D3D11_SAMPLER_DESC sampling = {};
    sampling.Filter = D3D11_FILTER_MIN_MAG_MIP_POINT;
    sampling.AddressU = sampling.AddressV = sampling.AddressW =
        D3D11_TEXTURE_ADDRESS_CLAMP;
    sampling.MaxAnisotropy = 1;
    sampling.ComparisonFunc = D3D11_COMPARISON_NEVER;
    sampling.MaxLOD = D3D11_FLOAT32_MAX;
    ID3D11SamplerState *sampler = nullptr;
    require(device->CreateSamplerState(&sampling, &sampler));
    for (UINT test = 0; test < ARRAYSIZE(cases); test++) {
        const auto &shape = cases[test];
        ID3D11Resource *image = nullptr;
        if (shape.kind == 0) {
            D3D11_TEXTURE1D_DESC desc = {};
            desc.Width = shape.width;
            desc.MipLevels = shape.levels;
            desc.ArraySize = shape.layers;
            desc.Format = DXGI_FORMAT_R32_FLOAT;
            desc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
            ID3D11Texture1D *texture = nullptr;
            require(device->CreateTexture1D(&desc, nullptr, &texture));
            image = texture;
            if (test == 0) {
                desc.Width++;
                texture = nullptr;
                HRESULT rejected =
                    device->CreateTexture1D(&desc, nullptr, &texture);
                record("sm5-resource-invalid", test, desc.Width, desc.MipLevels,
                       rejected);
                require(rejected == E_INVALIDARG && !texture ? S_OK : E_FAIL);
                desc.Width--;
                desc.MipLevels++;
                rejected = device->CreateTexture1D(&desc, nullptr, &texture);
                record("sm5-resource-invalid", test, desc.Width, desc.MipLevels,
                       rejected);
                require(rejected == E_INVALIDARG && !texture ? S_OK : E_FAIL);
            }
        } else if (shape.kind < 3) {
            D3D11_TEXTURE2D_DESC desc = {};
            desc.Width = shape.width;
            desc.Height = shape.height;
            desc.MipLevels = shape.levels;
            desc.ArraySize = shape.layers;
            desc.SampleDesc.Count = 1;
            desc.Format = DXGI_FORMAT_R32_FLOAT;
            desc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
            desc.MiscFlags =
                shape.kind == 2 ? D3D11_RESOURCE_MISC_TEXTURECUBE : 0;
            ID3D11Texture2D *texture = nullptr;
            require(device->CreateTexture2D(&desc, nullptr, &texture));
            image = texture;
            if (test == 3) {
                desc.ArraySize++;
                texture = nullptr;
                HRESULT rejected =
                    device->CreateTexture2D(&desc, nullptr, &texture);
                record("sm5-resource-invalid", test, desc.ArraySize, 0,
                       rejected);
                require(rejected == E_INVALIDARG && !texture ? S_OK : E_FAIL);
            }
        } else {
            D3D11_TEXTURE3D_DESC desc = {};
            desc.Width = shape.width;
            desc.Height = shape.height;
            desc.Depth = shape.depth;
            desc.MipLevels = shape.levels;
            desc.Format = DXGI_FORMAT_R32_FLOAT;
            desc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
            ID3D11Texture3D *texture = nullptr;
            require(device->CreateTexture3D(&desc, nullptr, &texture));
            image = texture;
            desc.Width = 2049;
            texture = nullptr;
            HRESULT rejected =
                device->CreateTexture3D(&desc, nullptr, &texture);
            record("sm5-resource-invalid", test, desc.Width, 0, rejected);
            require(rejected == E_INVALIDARG && !texture ? S_OK : E_FAIL);
        }
        ID3D11ShaderResourceView *input = nullptr;
        require(device->CreateShaderResourceView(image, nullptr, &input));
        UINT base = (shape.layers - 1) * shape.levels;
        D3D11_BOX box = {shape.width - 1, shape.height - 1, shape.depth - 1,
                         shape.width,     shape.height,     shape.depth};
        float values[] = {.25f + test / 32.f, .75f};
        context->UpdateSubresource(image, base, &box, &values[0], 4, 4);
        if (shape.levels > 1) {
            box = {0, 0, 0, 1, 1, 1};
            context->UpdateSubresource(image, base + shape.levels - 1, &box,
                                       &values[1], 4, 4);
        }
        char loads[384], source[1536];
        if (shape.kind == 2) {
            lstrcpyA(
                loads,
                "float a=image.SampleLevel(s,float4(0,0,-1,d-1),0);float b=a;");
        } else {
            wsprintfA(loads,
                      "float a=image.Load(%s);float b=m==1?a:image.Load(%s);",
                      shape.first, shape.last);
        }
        int bytes = wsprintfA(
            source,
            "%s<float> image:register(t0);SamplerState s:register(s0);"
            "RWByteAddressBuffer output:register(u0);[numthreads(1,1,1)]void cs(){"
            "uint w=1,h=1,d=1,m=0;image.GetDimensions(0,%s);%s"
            "output.Store4(0,uint4(w,h,d,m));output.Store2(16,asuint(float2(a,b)));}",
            shape.type, shape.dimensions, loads);
        ID3DBlob *code = compile_shader(source, bytes, "cs", "cs_5_0");
        ID3D11ComputeShader *compute = nullptr;
        require(device->CreateComputeShader(code->GetBufferPointer(),
                                            code->GetBufferSize(), nullptr,
                                            &compute));
        code->Release();
        context->CSSetShader(compute, nullptr, 0);
        context->CSSetShaderResources(0, 1, &input);
        context->CSSetSamplers(0, 1, &sampler);
        context->CSSetUnorderedAccessViews(0, 1, &output, nullptr);
        context->Dispatch(1, 1, 1);
        context->CopyResource(readback, result);
        D3D11_MAPPED_SUBRESOURCE mapped = {};
        require(context->Map(readback, 0, D3D11_MAP_READ, 0, &mapped));
        const auto *words = static_cast<const UINT *>(mapped.pData);
        UINT extent = shape.kind == 2    ? shape.layers / 6
                      : shape.layers > 1 ? shape.layers
                                         : shape.depth;
        UINT expected[6] = {
            shape.width, shape.height, extent, shape.levels, 0, 0};
        memcpy(expected + 4, &values[0], 4);
        memcpy(expected + 5, &values[shape.levels > 1], 4);
        for (UINT i = 0; i < ARRAYSIZE(expected); i++) {
            record("sm5-resource-limit", test * 6 + i, words[i], expected[i],
                   S_OK);
            require(words[i] == expected[i] ? S_OK : E_FAIL);
        }
        context->Unmap(readback, 0);
        context->ClearState();
        compute->Release();
        input->Release();
        image->Release();
    }
    ID3D11Buffer *rendered = nullptr, *unused = nullptr;
    execution_buffer_pair(device, D3D11_REQ_RENDER_TO_BUFFER_WINDOW_WIDTH * 4,
                          D3D11_BIND_RENDER_TARGET, 0, nullptr, &rendered,
                          &unused);
    unused->Release();
    D3D11_RENDER_TARGET_VIEW_DESC targetView = {};
    targetView.Format = DXGI_FORMAT_R32_UINT;
    targetView.ViewDimension = D3D11_RTV_DIMENSION_BUFFER;
    targetView.Buffer.NumElements = D3D11_REQ_RENDER_TO_BUFFER_WINDOW_WIDTH;
    ID3D11RenderTargetView *target = nullptr;
    require(device->CreateRenderTargetView(rendered, &targetView, &target));
    char source[512];
    lstrcpyA(source, sm41Triangle);
    lstrcatA(source, "uint ps():SV_Target{return 6789;}");
    ID3D11VertexShader *vertex =
        vertex_shader(device, source, lstrlenA(source), "vs", "vs_5_0");
    ID3D11PixelShader *pixel =
        pixel_shader(device, source, lstrlenA(source), "ps", "ps_5_0");
    D3D11_VIEWPORT viewport = {0, 0, D3D11_REQ_RENDER_TO_BUFFER_WINDOW_WIDTH,
                               1, 0, 1};
    context->RSSetViewports(1, &viewport);
    context->VSSetShader(vertex, nullptr, 0);
    context->PSSetShader(pixel, nullptr, 0);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    context->OMSetRenderTargets(1, &target, nullptr);
    D3D11_VIEWPORT outside = {32766, 0, 1, 1, 0, 1};
    context->RSSetViewports(1, &outside);
    context->Draw(3, 0);
    context->RSSetViewports(1, &viewport);
    context->Draw(3, 0);
    context->ClearState();
    D3D11_BOX last = {D3D11_REQ_RENDER_TO_BUFFER_WINDOW_WIDTH * 4 - 4, 0, 0,
                      D3D11_REQ_RENDER_TO_BUFFER_WINDOW_WIDTH * 4,     1, 1};
    context->CopySubresourceRegion(readback, 0, 0, 0, 0, rendered, 0, &last);
    D3D11_MAPPED_SUBRESOURCE mapped = {};
    require(context->Map(readback, 0, D3D11_MAP_READ, 0, &mapped));
    UINT value = *static_cast<const UINT *>(mapped.pData);
    record("sm5-render-buffer-limit", warp, value, 6789, S_OK);
    require(value == 6789 ? S_OK : E_FAIL);
    context->Unmap(readback, 0);
    const char uavSource[] =
        "RWByteAddressBuffer result:register(u0);"
        "void ps(float4 p:SV_Position){result.Store2(0,(uint2)p.xy);"
        "result.InterlockedAdd(8,1);}";
    ID3D11PixelShader *unboundPixel =
        pixel_shader(device, uavSource, sizeof(uavSource) - 1, "ps", "ps_5_0");
    context->VSSetShader(vertex, nullptr, 0);
    context->PSSetShader(unboundPixel, nullptr, 0);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    const UINT edge = warp ? 16000 : 32766;
    const UINT positions[][2] = {
        {warp ? 16000u : 20000u, 0}, {0, edge}, {edge, edge}};
    const UINT zeros[4] = {};
    for (const auto &position : positions) {
        context->ClearUnorderedAccessViewUint(output, zeros);
        context->OMSetRenderTargetsAndUnorderedAccessViews(
            0, nullptr, nullptr, 0, 1, &output, nullptr);
        D3D11_VIEWPORT wide = {static_cast<float>(position[0]),
                               static_cast<float>(position[1]),
                               1,
                               1,
                               0,
                               1};
        context->RSSetViewports(1, &wide);
        context->Draw(3, 0);
        ID3D11UnorderedAccessView *empty = nullptr;
        context->OMSetRenderTargetsAndUnorderedAccessViews(
            0, nullptr, nullptr, 0, 1, &empty, nullptr);
        context->CopyResource(readback, result);
        require(context->Map(readback, 0, D3D11_MAP_READ, 0, &mapped));
        const UINT *values = static_cast<const UINT *>(mapped.pData);
        record("sm5-uav-viewport-limit", warp, values[0], values[1], S_OK);
        require(values[0] == position[0] && values[1] == position[1] &&
                        values[2] == 1
                    ? S_OK
                    : E_FAIL);
        for (UINT i = 3; i < 8; i++) {
            require(values[i] == 0 ? S_OK : E_FAIL);
        }
        context->Unmap(readback, 0);
    }
    context->ClearState();
    unboundPixel->Release();
    pixel->Release();
    vertex->Release();
    target->Release();
    rendered->Release();
    sampler->Release();
    output->Release();
    readback->Release();
    result->Release();
    require(device->GetDeviceRemovedReason());
    record("sm5-resource-limits-complete", warp, ARRAYSIZE(cases), 0, S_OK);
}

static void sm5_staging_structured(ID3D11Device *device,
                                   ID3D11DeviceContext *context, bool warp)
{
    UINT values[6] = {0x12345678, 2, 3, 5, 8, 0xdeadbeef};
    D3D11_BUFFER_DESC desc = {};
    desc.ByteWidth = desc.StructureByteStride = sizeof(values);
    desc.Usage = D3D11_USAGE_STAGING;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    desc.MiscFlags = D3D11_RESOURCE_MISC_BUFFER_STRUCTURED;
    D3D11_SUBRESOURCE_DATA initial = {values, 0, 0};
    ID3D11Buffer *staging = nullptr, *source = nullptr;
    require(device->CreateBuffer(&desc, &initial, &staging));
    for (UINT pass = 0; pass < 2; pass++) {
        if (pass) {
            for (auto &value : values) {
                value ^= 0x87654321;
            }
            desc.Usage = D3D11_USAGE_DEFAULT;
            desc.CPUAccessFlags = 0;
            desc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
            require(device->CreateBuffer(&desc, &initial, &source));
            context->CopyResource(staging, source);
        }
        D3D11_MAPPED_SUBRESOURCE mapped = {};
        require(context->Map(staging, 0, D3D11_MAP_READ, 0, &mapped));
        const auto *actual = static_cast<const UINT *>(mapped.pData);
        for (UINT i = 0; i < ARRAYSIZE(values); i++) {
            require(actual[i] == values[i] ? S_OK : E_FAIL);
        }
        context->Unmap(staging, 0);
    }
    source->Release();
    staging->Release();
    record("staging-structured-complete", warp, sizeof(values), sizeof(values),
           S_OK);
}

static void sm5_admission(ID3D11Device *device, ID3D11DeviceContext *context,
                          bool warp)
{
    const char source[] =
        "cbuffer C:register(b0){uint iterations;uint views;}"
        "Texture1D<float4> skipped:register(t0);"
        "struct V{float4 p:SV_Position;uint viewport:SV_ViewportArrayIndex;};"
        "float4 vs(uint id:SV_VertexID):SV_Position{"
        "return float4(id==1?3:-1,id==2?-3:1,0.5,1);}"
        "[maxvertexcount(6)]void gs(triangle float4 p[3]:SV_Position,"
        "inout TriangleStream<V> stream){"
        "[loop]for(uint n=0;n<views;n++){[unroll]for(uint i=0;i<3;i++){"
        "V v;v.p=p[i];[branch]if(iterations==0)v.p.x=skipped.Load(0).x;"
        "v.viewport=n==0?15:1;stream.Append(v);}stream.RestartStrip();}}"
        "struct P{float f:SV_Target0;uint u:SV_Target1;int s:SV_Target2;};"
        "P ps(V v){uint value=1;[loop]for(uint i=0;i<iterations;i++)"
        "value=(value+17)^(value>>1);P p;p.f=0.5;p.u=value+v.viewport;"
        "p.s=-7;[branch]if(views==0)p.f=skipped.Load(0).x;return p;}";
    ID3D11VertexShader *vs =
        vertex_shader(device, source, sizeof(source) - 1, "vs", "vs_5_0");
    // Keep the mismatched load inside its unexecuted branch in the bytecode.
    ID3DBlob *code = compile_shader(source, sizeof(source) - 1, "gs", "gs_5_0",
                                    D3DCOMPILE_SKIP_OPTIMIZATION);
    ID3D11GeometryShader *gs = nullptr;
    require(device->CreateGeometryShader(code->GetBufferPointer(),
                                         code->GetBufferSize(), nullptr, &gs));
    code->Release();
    ID3D11PixelShader *ps =
        pixel_shader(device, source, sizeof(source) - 1, "ps", "ps_5_0");
    const DXGI_FORMAT formats[] = {DXGI_FORMAT_R32_FLOAT, DXGI_FORMAT_R32_UINT,
                                   DXGI_FORMAT_R32_SINT};
    ID3D11Texture2D *targets[3] = {}, *staging[3] = {};
    ID3D11RenderTargetView *views[3] = {};
    for (UINT i = 0; i < 3; i++) {
        D3D11_TEXTURE2D_DESC desc = {};
        desc.Width = 8;
        desc.Height = 4;
        desc.MipLevels = desc.ArraySize = desc.SampleDesc.Count = 1;
        desc.Format = formats[i];
        desc.BindFlags = D3D11_BIND_RENDER_TARGET;
        require(device->CreateTexture2D(&desc, nullptr, &targets[i]));
        require(device->CreateRenderTargetView(targets[i], nullptr, &views[i]));
        desc.BindFlags = 0;
        desc.Usage = D3D11_USAGE_STAGING;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
        require(device->CreateTexture2D(&desc, nullptr, &staging[i]));
    }
    const UINT special[] = {0x7f800000, 0xff800000, 0x7fc00000, 0x3f800000};
    float color[4];
    memcpy(color, special, sizeof(color));
    context->ClearRenderTargetView(views[0], color);
    context->CopyResource(staging[0], targets[0]);
    D3D11_MAPPED_SUBRESOURCE map = {};
    require(context->Map(staging[0], 0, D3D11_MAP_READ, 0, &map));
    require(*static_cast<const UINT *>(map.pData) == special[0] ? S_OK
                                                                : E_FAIL);
    context->Unmap(staging[0], 0);
    context->OMSetBlendState(nullptr, color, ~0u);
    D3D11_BUFFER_DESC buffer = {};
    buffer.ByteWidth = 16;
    buffer.BindFlags = D3D11_BIND_CONSTANT_BUFFER;
    UINT values[4] = {70000, 2, 0, 0};
    D3D11_SUBRESOURCE_DATA initial = {values, 0, 0};
    ID3D11Buffer *constants = nullptr;
    require(device->CreateBuffer(&buffer, &initial, &constants));
    D3D11_TEXTURE2D_DESC unusedDesc = {};
    unusedDesc.Width = unusedDesc.Height = unusedDesc.MipLevels =
        unusedDesc.ArraySize = unusedDesc.SampleDesc.Count = 1;
    unusedDesc.Format = DXGI_FORMAT_R32_FLOAT;
    unusedDesc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
    ID3D11Texture2D *unused = nullptr;
    ID3D11ShaderResourceView *unusedView = nullptr;
    require(device->CreateTexture2D(&unusedDesc, nullptr, &unused));
    require(device->CreateShaderResourceView(unused, nullptr, &unusedView));
    context->PSSetShaderResources(0, 1, &unusedView);
    context->GSSetShaderResources(0, 1, &unusedView);
    context->PSSetConstantBuffers(0, 1, &constants);
    context->GSSetConstantBuffers(0, 1, &constants);
    context->VSSetShader(vs, nullptr, 0);
    context->GSSetShader(gs, nullptr, 0);
    context->PSSetShader(ps, nullptr, 0);
    context->OMSetRenderTargets(3, views, nullptr);
    D3D11_VIEWPORT viewports[16] = {};
    viewports[15] = {0, 0, 4, 4, 0, 1};
    viewports[1] = {4, 0, 4, 4, 0, 1};
    context->RSSetViewports(16, viewports);
    D3D11_RECT scissors[16] = {};
    scissors[15] = {0, 0, 4, 4};
    scissors[1] = {4, 0, 8, 4};
    context->RSSetScissorRects(16, scissors);
    D3D11_RASTERIZER_DESC raster = {};
    raster.FillMode = D3D11_FILL_SOLID;
    raster.CullMode = D3D11_CULL_NONE;
    raster.DepthClipEnable = TRUE;
    raster.ScissorEnable = TRUE;
    ID3D11RasterizerState *state = nullptr;
    require(device->CreateRasterizerState(&raster, &state));
    context->RSSetState(state);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    context->Draw(3, 0);
    UINT expected = 1;
    for (UINT i = 0; i < values[0]; i++) {
        expected = (expected + 17) ^ (expected >> 1);
    }
    for (UINT i = 0; i < 3; i++) {
        context->CopyResource(staging[i], targets[i]);
        require(context->Map(staging[i], 0, D3D11_MAP_READ, 0, &map));
        for (UINT y = 0; y < 4; y++) {
            const UINT *row = reinterpret_cast<const UINT *>(
                static_cast<const BYTE *>(map.pData) + y * map.RowPitch);
            for (UINT x = 0; x < 8; x++) {
                UINT wanted = i == 0   ? 0x3f000000
                              : i == 1 ? expected + (x < 4 ? 15 : 1)
                                       : UINT(-7);
                if (row[x] != wanted) {
                    record("admission-pixel", i, row[x], wanted, E_FAIL);
                }
                require(row[x] == wanted ? S_OK : E_FAIL);
            }
        }
        context->Unmap(staging[i], 0);
    }
    // A short bound index buffer supplies zero for the missing third index.
    buffer.ByteWidth = 4;
    buffer.BindFlags = D3D11_BIND_INDEX_BUFFER;
    const USHORT indices[2] = {0, 1};
    initial.pSysMem = indices;
    ID3D11Buffer *index = nullptr;
    require(device->CreateBuffer(&buffer, &initial, &index));
    context->IASetIndexBuffer(index, DXGI_FORMAT_R16_UINT, 0);
    context->DrawIndexed(3, 0, 0);
    context->CopyResource(staging[0], targets[0]);
    require(context->Map(staging[0], 0, D3D11_MAP_READ, 0, &map));
    require(*static_cast<const UINT *>(map.pData) == 0x3f000000 ? S_OK
                                                                : E_FAIL);
    context->Unmap(staging[0], 0);
    context->ClearState();
    require(device->GetDeviceRemovedReason());
    // Fractional negative viewports use the same projected coordinates in
    // point and antialiased-line expansion; both retain original primitive IDs.
    const char primitives[] =
        "float4 line_vertex(uint id:SV_VertexID):SV_Position{"
        "return float4((id&1)?1:-1,id<2?2.0/3:-2.0/3,0.5,1);}"
        "float4 point_vertex(uint id:SV_VertexID):SV_Position{"
        "return float4(id?0.5:-0.5,0.2,0.5,1);}"
        "float ps(uint id:SV_PrimitiveID):SV_Target{return id+1;}";
    ID3D11VertexShader *lineVS = vertex_shader(
        device, primitives, sizeof(primitives) - 1, "line_vertex", "vs_5_0");
    ID3D11VertexShader *pointVS = vertex_shader(
        device, primitives, sizeof(primitives) - 1, "point_vertex", "vs_5_0");
    ID3D11PixelShader *primitivePS = pixel_shader(
        device, primitives, sizeof(primitives) - 1, "ps", "ps_5_0");
    raster.ScissorEnable = FALSE;
    raster.AntialiasedLineEnable = TRUE;
    ID3D11RasterizerState *lineState = nullptr;
    require(device->CreateRasterizerState(&raster, &lineState));
    D3D11_VIEWPORT fractional = {-.25f, -.25f, 8.5f, 4.5f, 0, 1};
    const float zero[4] = {};
    for (UINT points = 0; points < 2; points++) {
        context->ClearRenderTargetView(views[0], zero);
        context->OMSetRenderTargets(1, views, nullptr);
        context->RSSetState(lineState);
        context->RSSetViewports(1, &fractional);
        context->VSSetShader(points ? pointVS : lineVS, nullptr, 0);
        context->PSSetShader(primitivePS, nullptr, 0);
        context->IASetPrimitiveTopology(
            points ? D3D11_PRIMITIVE_TOPOLOGY_POINTLIST
                   : D3D11_PRIMITIVE_TOPOLOGY_LINELIST);
        context->Draw(points ? 2 : 4, 0);
        context->CopyResource(staging[0], targets[0]);
        require(context->Map(staging[0], 0, D3D11_MAP_READ, 0, &map));
        for (UINT primitive = 0; primitive < 2; primitive++) {
            UINT x = points ? (primitive ? 6 : 1) : 3,
                 y = points ? 1 : primitive * 3;
            const float *row = reinterpret_cast<const float *>(
                static_cast<const BYTE *>(map.pData) + y * map.RowPitch);
            if (row[x] != float(primitive + 1)) {
                record("admission-primitive", points, primitive,
                       *reinterpret_cast<const UINT *>(row + x), E_FAIL);
            }
            require(row[x] == float(primitive + 1) ? S_OK : E_FAIL);
        }
        context->Unmap(staging[0], 0);
        context->ClearState();
    }
    lineState->Release();
    primitivePS->Release();
    pointVS->Release();
    lineVS->Release();
    unusedView->Release();
    unused->Release();
    for (UINT i = 0; i < 3; i++) {
        views[i]->Release();
        targets[i]->Release();
        staging[i]->Release();
    }
    index->Release();
    constants->Release();
    state->Release();
    ps->Release();
    gs->Release();
    vs->Release();
    record("admission-raster-complete", warp, 70000, 16, S_OK);
}
