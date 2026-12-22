// SM5 UAV counters, and UAVs of a pass with and without render targets.
static void sm5_counters(ID3D11Device *device, ID3D11DeviceContext *context)
{
    ID3D11DeviceContext1 *context1 = nullptr;
    require(context->QueryInterface(__uuidof(ID3D11DeviceContext1),
                                    reinterpret_cast<void **>(&context1)));
    const char *append[] = {
        "RWStructuredBuffer<uint4> output:register(u0);[numthreads(4,1,1)]void cs(){"
        "uint n=output.IncrementCounter();output[n]=uint4(n,100+n,200+n,300+n);}",
        "AppendStructuredBuffer<uint4> output:register(u0);[numthreads(4,1,1)]void cs(uint n:SV_DispatchThreadID){"
        "output.Append(uint4(n,100+n,200+n,300+n));}",
    };
    const char *consume[] = {
        "RWStructuredBuffer<uint4> input:register(u0);RWStructuredBuffer<uint4> output:register(u1);"
        "[numthreads(4,1,1)]void cs(uint n:SV_DispatchThreadID){uint at=input.DecrementCounter();output[n]=input[at];}",
        "ConsumeStructuredBuffer<uint4> input:register(u0);RWStructuredBuffer<uint4> output:register(u1);"
        "[numthreads(4,1,1)]void cs(uint n:SV_DispatchThreadID){output[n]=input.Consume();}",
    };
    for (UINT index = 0; index < 2; index++) {
        UINT initial[72];
        for (UINT &value : initial) {
            value = 0xdeadbeef;
        }
        D3D11_SUBRESOURCE_DATA data = {initial, 0, 0};
        D3D11_BUFFER_DESC desc = {};
        desc.ByteWidth = sizeof(initial);
        desc.BindFlags = D3D11_BIND_UNORDERED_ACCESS;
        desc.MiscFlags = D3D11_RESOURCE_MISC_BUFFER_STRUCTURED;
        desc.StructureByteStride = 16;
        ID3D11Buffer *source = nullptr, *target = nullptr, *staging = nullptr,
                     *counts = nullptr, *countStaging = nullptr,
                     *readSource = nullptr;
        require(device->CreateBuffer(&desc, &data, &source));
        desc.ByteWidth = 160;
        require(device->CreateBuffer(&desc, &data, &target));
        desc.BindFlags = desc.MiscFlags = desc.StructureByteStride = 0;
        desc.Usage = D3D11_USAGE_STAGING;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
        require(device->CreateBuffer(&desc, nullptr, &staging));
        desc.ByteWidth = sizeof(initial);
        require(device->CreateBuffer(&desc, nullptr, &readSource));
        desc.ByteWidth = 16;
        require(device->CreateBuffer(&desc, nullptr, &countStaging));
        desc.Usage = D3D11_USAGE_DEFAULT;
        desc.CPUAccessFlags = 0;
        require(device->CreateBuffer(&desc, &data, &counts));
        D3D11_UNORDERED_ACCESS_VIEW_DESC view = {};
        view.ViewDimension = D3D11_UAV_DIMENSION_BUFFER;
        view.Buffer.FirstElement = 1;
        view.Buffer.NumElements = 16;
        view.Buffer.Flags = index ? D3D11_BUFFER_UAV_FLAG_APPEND
                                  : D3D11_BUFFER_UAV_FLAG_COUNTER;
        ID3D11UnorderedAccessView *views[2] = {};
        require(device->CreateUnorderedAccessView(source, &view, &views[0]));
        view.Buffer.NumElements = 8;
        view.Buffer.Flags = 0;
        require(device->CreateUnorderedAccessView(target, &view, &views[1]));
        ID3DBlob *code = compile_shader(append[index], lstrlenA(append[index]),
                                        "cs", "cs_5_0");
        ID3D11ComputeShader *allocate = nullptr, *release = nullptr;
        require(device->CreateComputeShader(code->GetBufferPointer(),
                                            code->GetBufferSize(), nullptr,
                                            &allocate));
        code->Release();
        code = compile_shader(consume[index], lstrlenA(consume[index]), "cs",
                              "cs_5_0");
        require(device->CreateComputeShader(code->GetBufferPointer(),
                                            code->GetBufferSize(), nullptr,
                                            &release));
        code->Release();
        UINT start = index ? 0 : 3, keep[] = {~0u, ~0u};
        context->CSSetShader(allocate, nullptr, 0);
        context->CSSetUnorderedAccessViews(0, 1, views, &start);
        const UINT clear[4] = {0x12345678, 1, 2, 3};
        context->ClearUnorderedAccessViewUint(views[0], clear);
        context->ClearUnorderedAccessViewUint(views[1], clear);
        const FLOAT numeric[4] = {7.75f, 99, 100, 101};
        const D3D11_RECT rectangle = {61, 0, 64, 1};
        for (UINT pass = 0; pass < 2; pass++) {
            context1->ClearView(views[0], numeric, pass ? nullptr : &rectangle,
                                pass ? 0 : 1);
            context->CopyResource(readSource, source);
            D3D11_MAPPED_SUBRESOURCE mapped = {};
            require(context->Map(readSource, 0, D3D11_MAP_READ, 0, &mapped));
            const auto *actual = static_cast<const UINT *>(mapped.pData);
            for (UINT i = 0; i < 72; i++) {
                UINT expected = i < 4 || i >= 68  ? 0xdeadbeef
                                : pass || i >= 65 ? 7
                                                  : clear[0];
                require(actual[i] == expected ? S_OK : E_FAIL);
            }
            context->Unmap(readSource, 0);
        }
        context->CopyStructureCount(counts, 4, views[0]);
        context->CopyResource(countStaging, counts);
        D3D11_MAPPED_SUBRESOURCE counter = {};
        require(context->Map(countStaging, 0, D3D11_MAP_READ, 0, &counter));
        require(static_cast<const UINT *>(counter.pData)[1] == start ? S_OK
                                                                     : E_FAIL);
        context->Unmap(countStaging, 0);
        context->ClearUnorderedAccessViewUint(views[0], clear);
        context->Dispatch(1, 1, 1);
        context->CopyStructureCount(counts, 4, views[0]);
        context->CSSetUnorderedAccessViews(0, 1, views, keep);
        context->Dispatch(1, 1, 1);
        context->CopyStructureCount(counts, 8, views[0]);
        UINT reset = start + 8;
        context->CSSetUnorderedAccessViews(0, 1, views, &reset);
        context->CSSetShader(release, nullptr, 0);
        context->CSSetUnorderedAccessViews(0, 2, views, keep);
        context->Dispatch(2, 1, 1);
        context->CopyStructureCount(counts, 12, views[0]);
        context->CopyResource(staging, target);
        context->CopyResource(countStaging, counts);
        D3D11_MAPPED_SUBRESOURCE mapped = {};
        require(context->Map(countStaging, 0, D3D11_MAP_READ, 0, &mapped));
        const UINT *actual = static_cast<const UINT *>(mapped.pData);
        require(actual[0] == 0xdeadbeef && actual[1] == start + 4 &&
                        actual[2] == start + 8 && actual[3] == start
                    ? S_OK
                    : E_FAIL);
        context->Unmap(countStaging, 0);
        require(context->Map(staging, 0, D3D11_MAP_READ, 0, &mapped));
        actual = static_cast<const UINT *>(mapped.pData);
        UINT seen[11] = {};
        for (UINT i = 0; i < 40; i++) {
            if (i < 4 || i >= 36) {
                require(actual[i] == 0xdeadbeef ? S_OK : E_FAIL);
            }
        }
        for (UINT i = 0; i < 8; i++) {
            const UINT *record = actual + 4 + i * 4;
            require(record[0] < (index ? 4u : 11u) && (index || record[0] >= 3)
                        ? S_OK
                        : E_FAIL);
            seen[record[0]]++;
            for (UINT lane = 1; lane < 4; lane++) {
                require(record[lane] == record[0] + lane * 100 ? S_OK : E_FAIL);
            }
        }
        for (UINT n = start; n < (index ? 4u : 11u); n++) {
            require(seen[n] == (index ? 2u : 1u) ? S_OK : E_FAIL);
        }
        context->Unmap(staging, 0);
        context->ClearState();
        release->Release();
        allocate->Release();
        for (auto *bound : views) {
            bound->Release();
        }
        countStaging->Release();
        readSource->Release();
        counts->Release();
        staging->Release();
        target->Release();
        source->Release();
        record("sm5-counter", index, start, start + 8, S_OK);
    }
    context1->Release();
}

static void sm5_uav_only(ID3D11Device *device, ID3D11DeviceContext *context,
                         bool warp)
{
    context->ClearState();
    ID3D11Device1 *device1 = nullptr;
    require(device->QueryInterface(__uuidof(ID3D11Device1),
                                   reinterpret_cast<void **>(&device1)));
    D3D11_BUFFER_DESC desc = {};
    desc.ByteWidth = 512;
    desc.BindFlags = D3D11_BIND_UNORDERED_ACCESS;
    desc.MiscFlags = D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS;
    ID3D11Buffer *buffer = nullptr, *staging = nullptr;
    require(device->CreateBuffer(&desc, nullptr, &buffer));
    desc.BindFlags = desc.MiscFlags = 0;
    desc.Usage = D3D11_USAGE_STAGING;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    require(device->CreateBuffer(&desc, nullptr, &staging));
    D3D11_UNORDERED_ACCESS_VIEW_DESC view = {};
    view.Format = DXGI_FORMAT_R32_TYPELESS;
    view.ViewDimension = D3D11_UAV_DIMENSION_BUFFER;
    view.Buffer.NumElements = 128;
    view.Buffer.Flags = D3D11_BUFFER_UAV_FLAG_RAW;
    ID3D11UnorderedAccessView *output = nullptr;
    require(device->CreateUnorderedAccessView(buffer, &view, &output));
    static const char vertexSource[] =
        "float4 vs(uint id:SV_VertexID):SV_Position{"
        "float2 p[3]={float2(-1,1),float2(1,1),float2(-1,-1)};"
        "return float4(p[id],.5,1);}";
    static const char pixelSource[] =
        "RWByteAddressBuffer a:register(u0);"
        "void ps(float4 p:SV_Position,uint coverage:SV_Coverage){"
        "uint k=4*(uint(p.y)*8+uint(p.x));a.Store(k,coverage);"
        "uint old;a.InterlockedAdd(k+256,1,old);}";
    ID3D11VertexShader *vertex = vertex_shader(
        device, vertexSource, sizeof(vertexSource) - 1, "vs", "vs_5_0");
    ID3D11PixelShader *pixel = pixel_shader(
        device, pixelSource, sizeof(pixelSource) - 1, "ps", "ps_5_0");
    D3D11_DEPTH_STENCIL_DESC depth = {};
    depth.DepthFunc = D3D11_COMPARISON_ALWAYS;
    ID3D11DepthStencilState *disabled = nullptr;
    require(device->CreateDepthStencilState(&depth, &disabled));
    context->OMSetDepthStencilState(disabled, 0);
    context->VSSetShader(vertex, nullptr, 0);
    context->PSSetShader(pixel, nullptr, 0);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    D3D11_VIEWPORT viewport = {1, 1, 5.75f, 6, 0, 1};
    D3D11_RECT scissor = {2, 2, 6, 6};
    context->RSSetViewports(1, &viewport);
    context->RSSetScissorRects(1, &scissor);
    context->OMSetBlendState(nullptr, nullptr, 0);
    context->OMSetRenderTargetsAndUnorderedAccessViews(0, nullptr, nullptr, 0,
                                                       1, &output, nullptr);
    static const int positions[][2] = {
        {8, 8},  {6, 2}, {14, 6}, {2, 10}, {10, 14}, {9, 5}, {7, 11},
        {13, 9}, {5, 3}, {3, 13}, {1, 7},  {11, 15}, {15, 1}};
    const UINT counts[] = {0, 1, 4, 8};
    const UINT zero[4] = {};
    for (UINT samples : counts) {
        D3D11_RASTERIZER_DESC1 raster = {};
        raster.FillMode = D3D11_FILL_SOLID;
        raster.CullMode = D3D11_CULL_NONE;
        raster.DepthClipEnable = raster.ScissorEnable = TRUE;
        raster.ForcedSampleCount = samples;
        ID3D11RasterizerState1 *state = nullptr;
        require(device1->CreateRasterizerState1(&raster, &state));
        context->RSSetState(state);
        const D3D11_VIEWPORT areas[] = {viewport, {2.25f, 2, .25f, 1, 0, 1}};
        for (const auto &area : areas) {
            context->RSSetViewports(1, &area);
            context->ClearUnorderedAccessViewUint(output, zero);
            context->Draw(3, 0);
            context->CopyResource(staging, buffer);
            require(device->GetDeviceRemovedReason());
            D3D11_MAPPED_SUBRESOURCE map = {};
            require(context->Map(staging, 0, D3D11_MAP_READ, 0, &map));
            const UINT *words = static_cast<const UINT *>(map.pData);
            UINT base = samples == 8 ? 5 : samples == 4 ? 1 : 0;
            for (UINT y = 0; y < 8; y++) {
                for (UINT x = 0; x < 8; x++) {
                    UINT mask = 0;
                    for (UINT i = 0; i < (samples ? samples : 1); i++) {
                        float sx = positions[base + i][0] / 16.0f;
                        float sy = positions[base + i][1] / 16.0f;
                        if (x >= 2 && x < 6 && y >= 2 && y < 6 &&
                            x < UINT(area.TopLeftX + area.Width) &&
                            y < UINT(area.TopLeftY + area.Height) &&
                            float(x) + sx >= area.TopLeftX &&
                            float(y) + sy >= area.TopLeftY &&
                            (float(x) - area.TopLeftX + sx) * area.Height +
                                    (float(y) - area.TopLeftY + sy) *
                                        area.Width <
                                area.Width * area.Height) {
                            mask |= 1u << i;
                        }
                    }
                    UINT at = y * 8 + x;
                    if (words[at] != mask ||
                        words[64 + at] != (mask ? 1u : 0u)) {
                        record("sm5-uav-only-mask", samples * 64 + at,
                               words[at], mask, E_FAIL);
                        record("sm5-uav-only-invocations", at, words[64 + at],
                               mask ? 1 : 0, E_FAIL);
                        require(E_FAIL);
                    }
                }
            }
            context->Unmap(staging, 0);
        }
        state->Release();
        record("sm5-uav-only", samples, warp, 0, S_OK);
    }
    require(device->GetDeviceRemovedReason());
    context->ClearState();
    disabled->Release();
    pixel->Release();
    vertex->Release();
    output->Release();
    staging->Release();
    buffer->Release();
    device1->Release();
}

static void sm5_pixel_uavs(ID3D11Device *device, ID3D11DeviceContext *context,
                           bool warp)
{
    context->ClearState();
    UINT initial[32] = {};
    D3D11_SUBRESOURCE_DATA data = {initial, 4, 4};
    D3D11_BUFFER_DESC desc = {};
    desc.ByteWidth = 64;
    desc.BindFlags = D3D11_BIND_UNORDERED_ACCESS | D3D11_BIND_SHADER_RESOURCE;
    desc.MiscFlags = D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS;
    ID3D11Buffer *raw = nullptr, *structured = nullptr, *staging = nullptr;
    require(device->CreateBuffer(&desc, &data, &raw));
    desc.ByteWidth = 128;
    desc.MiscFlags = D3D11_RESOURCE_MISC_BUFFER_STRUCTURED;
    desc.StructureByteStride = 4;
    require(device->CreateBuffer(&desc, &data, &structured));
    desc.ByteWidth = 64;
    desc.MiscFlags = desc.BindFlags = desc.StructureByteStride = 0;
    desc.Usage = D3D11_USAGE_STAGING;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    require(device->CreateBuffer(&desc, nullptr, &staging));
    D3D11_TEXTURE2D_DESC image = {};
    image.Width = image.Height = image.MipLevels = image.ArraySize =
        image.SampleDesc.Count = 1;
    image.Format = DXGI_FORMAT_R32_UINT;
    image.BindFlags = D3D11_BIND_UNORDERED_ACCESS;
    ID3D11Texture2D *texture = nullptr, *imageStaging = nullptr,
                    *target = nullptr, *targetStaging = nullptr;
    require(device->CreateTexture2D(&image, &data, &texture));
    image.BindFlags = 0;
    image.Usage = D3D11_USAGE_STAGING;
    image.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    require(device->CreateTexture2D(&image, nullptr, &imageStaging));
    image.Width = image.Height = 4;
    image.Format = DXGI_FORMAT_R32G32B32A32_UINT;
    require(device->CreateTexture2D(&image, nullptr, &targetStaging));
    image.BindFlags = D3D11_BIND_RENDER_TARGET;
    image.Usage = D3D11_USAGE_DEFAULT;
    image.CPUAccessFlags = 0;
    require(device->CreateTexture2D(&image, nullptr, &target));
    ID3D11RenderTargetView *output = nullptr;
    require(device->CreateRenderTargetView(target, nullptr, &output));
    D3D11_UNORDERED_ACCESS_VIEW_DESC view = {};
    view.Format = DXGI_FORMAT_R32_TYPELESS;
    view.ViewDimension = D3D11_UAV_DIMENSION_BUFFER;
    view.Buffer.NumElements = 16;
    view.Buffer.Flags = D3D11_BUFFER_UAV_FLAG_RAW;
    ID3D11UnorderedAccessView *views[3] = {};
    require(device->CreateUnorderedAccessView(raw, &view, &views[0]));
    view.Format = DXGI_FORMAT_UNKNOWN;
    view.Buffer.NumElements = 32;
    view.Buffer.Flags = D3D11_BUFFER_UAV_FLAG_COUNTER;
    require(device->CreateUnorderedAccessView(structured, &view, &views[1]));
    require(device->CreateUnorderedAccessView(texture, nullptr, &views[2]));
    D3D11_SHADER_RESOURCE_VIEW_DESC sourceView = {};
    sourceView.Format = DXGI_FORMAT_R32_TYPELESS;
    sourceView.ViewDimension = D3D11_SRV_DIMENSION_BUFFEREX;
    sourceView.BufferEx.NumElements = 16;
    sourceView.BufferEx.Flags = D3D11_BUFFEREX_SRV_FLAG_RAW;
    ID3D11ShaderResourceView *source = nullptr;
    require(device->CreateShaderResourceView(raw, &sourceView, &source));
    ID3D11VertexShader *vertex = sm41_triangle(device, "vs_5_0");
    const char *sources[] = {
        "RWByteAddressBuffer a:register(u1);RWStructuredBuffer<uint> b:register(u2);"
        "RWTexture2D<uint> c:register(u3);uint4 ps(float4 p:SV_Position):SV_Target{"
        "a.Store(4*(uint(p.y)*4+uint(p.x)),7);uint slot=b.IncrementCounter();"
        "b[slot]=slot;uint old;InterlockedAdd(c[uint2(0,0)],1,old);return uint4(0,1,0,1);}",
        "uint4 ps():SV_Target{return uint4(0,1,0,1);}",
        "RWByteAddressBuffer a:register(u1);uint4 ps(float4 p:SV_Position):SV_Target{"
        "uint k=4*(uint(p.y)*4+uint(p.x));a.Store(k,a.Load(k)+1);return uint4(0,1,0,1);}",
        "ByteAddressBuffer a:register(t0);uint4 ps():SV_Target{return a.Load(0).xxxx;}"};
    ID3D11PixelShader *shaders[4] = {};
    for (UINT i = 0; i < ARRAYSIZE(sources); i++) {
        ID3DBlob *code =
            compile_shader(sources[i], lstrlenA(sources[i]), "ps", "ps_5_0");
        HRESULT result = device->CreatePixelShader(code->GetBufferPointer(),
                                                   code->GetBufferSize(),
                                                   nullptr, &shaders[i]);
        if (FAILED(result)) {
            sm5_disassemble(code);
        }
        require(result);
        code->Release();
    }
    D3D11_VIEWPORT viewport = {0, 0, 4, 4, 0, 1};
    context->VSSetShader(vertex, nullptr, 0);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    context->RSSetViewports(1, &viewport);
    UINT counts[] = {UINT_MAX, 0, UINT_MAX};
    context->OMSetRenderTargetsAndUnorderedAccessViews(1, &output, nullptr, 1,
                                                       3, views, counts);
    context->PSSetShader(shaders[0], nullptr, 0);
    context->Draw(3, 0);
    context->PSSetShader(shaders[1], nullptr, 0);
    context->Draw(3, 0);
    counts[1] = UINT_MAX;
    context->OMSetRenderTargetsAndUnorderedAccessViews(
        D3D11_KEEP_RENDER_TARGETS_AND_DEPTH_STENCIL, nullptr, nullptr, 1, 3,
        views, counts);
    context->PSSetShader(shaders[0], nullptr, 0);
    context->Draw(3, 0);
    context->PSSetShader(shaders[2], nullptr, 0);
    context->Draw(3, 0);
    context->OMSetRenderTargets(1, &output, nullptr);
    context->PSSetShaderResources(0, 1, &source);
    context->PSSetShader(shaders[3], nullptr, 0);
    context->Draw(3, 0);
    context->CopyResource(targetStaging, target);
    D3D11_MAPPED_SUBRESOURCE map = {};
    require(context->Map(targetStaging, 0, D3D11_MAP_READ, 0, &map));
    for (UINT y = 0; y < 4; y++) {
        const UINT *row = reinterpret_cast<const UINT *>(
            static_cast<const BYTE *>(map.pData) + y * map.RowPitch);
        for (UINT x = 0; x < 16; x++) {
            if (row[x] != 8) {
                record("sm5-pixel-uav-color", warp, row[x], 8, E_FAIL);
                require(E_FAIL);
            }
        }
    }
    context->Unmap(targetStaging, 0);
    context->CopyResource(staging, raw);
    require(context->Map(staging, 0, D3D11_MAP_READ, 0, &map));
    for (UINT i = 0; i < 16; i++) {
        require(static_cast<const UINT *>(map.pData)[i] == 8 ? S_OK : E_FAIL);
    }
    context->Unmap(staging, 0);
    context->CopyStructureCount(raw, 0, views[1]);
    context->CopyResource(staging, raw);
    require(context->Map(staging, 0, D3D11_MAP_READ, 0, &map));
    require(*static_cast<const UINT *>(map.pData) == 32 ? S_OK : E_FAIL);
    context->Unmap(staging, 0);
    context->CopyResource(imageStaging, texture);
    require(context->Map(imageStaging, 0, D3D11_MAP_READ, 0, &map));
    require(*static_cast<const UINT *>(map.pData) == 32 ? S_OK : E_FAIL);
    context->Unmap(imageStaging, 0);
    require(device->GetDeviceRemovedReason());
    context->ClearState();
    static const char earlyVertex[] =
        "float4 vs(uint id:SV_VertexID):SV_Position{"
        "if(id>=6)return float4(0,0,0,1);"
        "float2 p[3]={float2(-1,-1),float2(-1,3),float2(3,-1)};"
        "return float4(p[id%3],.5+.1*(id/3),1);}";
    ID3D11VertexShader *earlyVS = vertex_shader(
        device, earlyVertex, sizeof(earlyVertex) - 1, "vs", "vs_5_0");
    const char *earlySources[] = {
        "RWByteAddressBuffer b:register(u1);float4 ps(float4 p:SV_Position):SV_Target{b.InterlockedOr(4*(uint(p.y)*4+uint(p.x)),p.z>.55?2:1);return float4(0,1,0,1);}",
        "RWByteAddressBuffer b:register(u1);[earlydepthstencil]float4 ps(float4 p:SV_Position):SV_Target{b.InterlockedOr(4*(uint(p.y)*4+uint(p.x)),p.z>.55?2:1);return float4(0,1,0,1);}",
        "RWByteAddressBuffer b:register(u1);[earlydepthstencil]float4 ps(float4 p:SV_Position):SV_Target{discard;b.InterlockedOr(4*(uint(p.y)*4+uint(p.x)),p.z>.55?2:1);return float4(0,1,0,1);}",
        "RWByteAddressBuffer b:register(u1);struct O{float4 c:SV_Target;uint m:SV_Coverage;};"
        "[earlydepthstencil]O ps(float4 p:SV_Position){O o;b.InterlockedOr(4*(uint(p.y)*4+uint(p.x)),p.z>.55?2:1);o.c=float4(0,1,0,1);o.m=0;return o;}"};
    ID3D11PixelShader *earlyPS[4] = {};
    for (UINT i = 0; i < ARRAYSIZE(earlySources); i++) {
        earlyPS[i] = pixel_shader(device, earlySources[i],
                                  lstrlenA(earlySources[i]), "ps", "ps_5_0");
    }
    for (UINT kind = 0; kind < 2; kind++) {
        for (UINT samples = 1; samples <= 4; samples *= 4) {
            D3D11_TEXTURE2D_DESC depthDesc = {};
            depthDesc.Width = depthDesc.Height = 4;
            depthDesc.MipLevels = depthDesc.ArraySize = 1;
            depthDesc.SampleDesc.Count = samples;
            depthDesc.Format =
                kind ? DXGI_FORMAT_D24_UNORM_S8_UINT : DXGI_FORMAT_D32_FLOAT;
            depthDesc.BindFlags = D3D11_BIND_DEPTH_STENCIL;
            ID3D11Texture2D *depthTexture = nullptr, *colorTexture = nullptr;
            ID3D11DepthStencilView *depthView = nullptr;
            ID3D11RenderTargetView *colorView = nullptr;
            require(
                device->CreateTexture2D(&depthDesc, nullptr, &depthTexture));
            require(device->CreateDepthStencilView(depthTexture, nullptr,
                                                   &depthView));
            depthDesc.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
            depthDesc.BindFlags = D3D11_BIND_RENDER_TARGET;
            require(
                device->CreateTexture2D(&depthDesc, nullptr, &colorTexture));
            require(device->CreateRenderTargetView(colorTexture, nullptr,
                                                   &colorView));
            D3D11_DEPTH_STENCIL_DESC depthTest = {};
            depthTest.DepthEnable = TRUE;
            depthTest.DepthWriteMask = D3D11_DEPTH_WRITE_MASK_ALL;
            depthTest.DepthFunc = D3D11_COMPARISON_LESS;
            depthTest.StencilEnable = kind != 0;
            depthTest.StencilReadMask = depthTest.StencilWriteMask = 255;
            depthTest.FrontFace = {D3D11_STENCIL_OP_KEEP, D3D11_STENCIL_OP_KEEP,
                                   D3D11_STENCIL_OP_REPLACE,
                                   D3D11_COMPARISON_ALWAYS};
            depthTest.BackFace = depthTest.FrontFace;
            ID3D11DepthStencilState *depthState = nullptr;
            require(device->CreateDepthStencilState(&depthTest, &depthState));
            D3D11_QUERY_DESC queryDesc = {D3D11_QUERY_OCCLUSION, 0};
            ID3D11Query *query = nullptr;
            require(device->CreateQuery(&queryDesc, &query));
            context->VSSetShader(earlyVS, nullptr, 0);
            context->IASetPrimitiveTopology(
                D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context->RSSetViewports(1, &viewport);
            context->OMSetDepthStencilState(depthState, 42);
            for (UINT test = 0; test < 5; test++) {
                context->UpdateSubresource(raw, 0, nullptr, initial, 0, 0);
                context->ClearDepthStencilView(
                    depthView,
                    D3D11_CLEAR_DEPTH | (kind ? D3D11_CLEAR_STENCIL : 0),
                    test < 2 ? .25f : .75f, 0);
                context->OMSetRenderTargetsAndUnorderedAccessViews(
                    1, &colorView, depthView, 1, 1, views, nullptr);
                context->PSSetShader(
                    earlyPS[test < 3 ? (test ? 1 : 0) : test - 1], nullptr, 0);
                context->Begin(query);
                context->Draw(6, 0);
                context->End(query);
                context->CopyResource(staging, raw);
                HRESULT mapped =
                    context->Map(staging, 0, D3D11_MAP_READ, 0, &map);
                if (FAILED(mapped)) {
                    record("sm5-early-device", kind * 10 + test, samples, 0,
                           device->GetDeviceRemovedReason());
                }
                require(mapped);
                UINT expected = test == 0 ? 3 : test == 2 || test == 4 ? 1 : 0;
                bool correct = true;
                UINT count = 0;
                for (UINT pixel = 0; pixel < 16; pixel++) {
                    count = static_cast<const UINT *>(map.pData)[pixel];
                    if (count != expected) {
                        correct = false;
                        break;
                    }
                }
                context->Unmap(staging, 0);
                if (!correct) {
                    record("sm5-early-uav", kind * 10 + test, count, expected,
                           E_FAIL);
                    require(E_FAIL);
                }
                UINT64 visible = 0;
                HRESULT result = S_FALSE;
                for (UINT attempt = 0; attempt < 1000 && result == S_FALSE;
                     attempt++) {
                    result =
                        context->GetData(query, &visible, sizeof(visible), 0);
                    if (result == S_FALSE) {
                        Sleep(1);
                    }
                }
                require(result == S_OK ? S_OK : E_FAIL);
                UINT expectedVisible = test < 2 ? 0 : 16 * samples;
                if (visible != expectedVisible) {
                    record("sm5-early-occlusion", kind * 10 + test,
                           static_cast<UINT>(visible), expectedVisible, E_FAIL);
                    require(E_FAIL);
                }
                record("sm5-early-depth", kind * 10 + test, samples, warp,
                       S_OK);
            }
            if (kind && samples == 1) {
                context->UpdateSubresource(raw, 0, nullptr, initial, 0, 0);
                context->ClearDepthStencilView(
                    depthView, D3D11_CLEAR_DEPTH | D3D11_CLEAR_STENCIL, .75f,
                    0);
                context->PSSetShader(earlyPS[1], nullptr, 0);
                context->Draw(101871, 0);
                context->CopyResource(staging, raw);
                require(context->Map(staging, 0, D3D11_MAP_READ, 0, &map));
                for (UINT pixel = 0; pixel < 16; pixel++) {
                    require(static_cast<const UINT *>(map.pData)[pixel] == 1
                                ? S_OK
                                : E_FAIL);
                }
                context->Unmap(staging, 0);
                record("sm5-early-large", warp, 101871, 16, S_OK);

                const char readonlySource[] =
                    "float4 vs(uint id:SV_VertexID):SV_Position{"
                    "float2 p[3]={float2(-1,-1),float2(-1,3),float2(3,-1)};"
                    "float z[3]={.25,.5,.75};"
                    "return float4(p[id%3],z[id/3],1);}";
                ID3D11VertexShader *readonlyVS =
                    vertex_shader(device, readonlySource,
                                  sizeof(readonlySource) - 1, "vs", "vs_5_0");
                depthTest.DepthWriteMask = D3D11_DEPTH_WRITE_MASK_ZERO;
                depthTest.DepthFunc = D3D11_COMPARISON_LESS_EQUAL;
                depthTest.StencilWriteMask = 1;
                ID3D11DepthStencilState *readonlyState = nullptr;
                require(device->CreateDepthStencilState(&depthTest,
                                                        &readonlyState));
                context->VSSetShader(readonlyVS, nullptr, 0);
                context->OMSetDepthStencilState(readonlyState, 255);
                context->UpdateSubresource(raw, 0, nullptr, initial, 0, 0);
                context->ClearDepthStencilView(
                    depthView, D3D11_CLEAR_DEPTH | D3D11_CLEAR_STENCIL, .5f,
                    128);
                context->Begin(query);
                context->Draw(9, 0);
                context->End(query);
                context->CopyResource(staging, raw);
                require(context->Map(staging, 0, D3D11_MAP_READ, 0, &map));
                for (UINT pixel = 0; pixel < 16; pixel++) {
                    require(static_cast<const UINT *>(map.pData)[pixel] == 1
                                ? S_OK
                                : E_FAIL);
                }
                context->Unmap(staging, 0);
                UINT64 visible = 0;
                execution_data(context, query, &visible, sizeof(visible));
                require(visible == 32 ? S_OK : E_FAIL);
                D3D11_TEXTURE2D_DESC readDesc = {};
                depthTexture->GetDesc(&readDesc);
                readDesc.BindFlags = 0;
                readDesc.Usage = D3D11_USAGE_STAGING;
                readDesc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
                ID3D11Texture2D *depthReadback = nullptr;
                require(device->CreateTexture2D(&readDesc, nullptr,
                                                &depthReadback));
                context->CopyResource(depthReadback, depthTexture);
                require(
                    context->Map(depthReadback, 0, D3D11_MAP_READ, 0, &map));
                for (UINT y = 0; y < 4; y++) {
                    const UINT *row = reinterpret_cast<const UINT *>(
                        static_cast<const BYTE *>(map.pData) +
                        y * map.RowPitch);
                    for (UINT x = 0; x < 4; x++) {
                        require(row[x] == 0x81800000 ? S_OK : E_FAIL);
                    }
                }
                context->Unmap(depthReadback, 0);
                depthReadback->Release();
                readonlyState->Release();
                readonlyVS->Release();
                record("sm5-early-readonly", warp, 9, 16, S_OK);
            }
            context->ClearState();
            query->Release();
            depthState->Release();
            depthView->Release();
            colorView->Release();
            depthTexture->Release();
            colorTexture->Release();
        }
    }
    earlyVS->Release();
    for (auto pixel : earlyPS) {
        pixel->Release();
    }
    for (auto shader : shaders) {
        shader->Release();
    }
    for (auto binding : views) {
        binding->Release();
    }
    vertex->Release();
    source->Release();
    output->Release();
    raw->Release();
    structured->Release();
    staging->Release();
    texture->Release();
    imageStaging->Release();
    target->Release();
    targetStaging->Release();
    require(device->GetDeviceRemovedReason());
    record("sm5-pixel-uav", warp, 32, 8, S_OK);
}
