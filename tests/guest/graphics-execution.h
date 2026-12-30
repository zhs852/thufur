static void execution_data(ID3D11DeviceContext *context,
                           ID3D11Asynchronous *query, void *data, UINT bytes)
{
    context->Flush();
    ULONGLONG deadline = GetTickCount64() + 5000;
    HRESULT result;
    while ((result = context->GetData(query, data, bytes,
                                      D3D11_ASYNC_GETDATA_DONOTFLUSH)) ==
           S_FALSE) {
        require(GetTickCount64() < deadline ? S_OK : E_FAIL);
        Sleep(1);
    }
    if (FAILED(result)) {
        ID3D11Device *device = nullptr;
        context->GetDevice(&device);
        record("query-device-status", 0, 0, 0,
               device->GetDeviceRemovedReason());
        device->Release();
    }
    require(result);
}

static void execution_pixels(ID3D11DeviceContext *context,
                             ID3D11Texture2D *target, ID3D11Texture2D *readback,
                             UINT expected)
{
    context->CopyResource(readback, target);
    D3D11_MAPPED_SUBRESOURCE mapped = {};
    require(context->Map(readback, 0, D3D11_MAP_READ, 0, &mapped));
    for (UINT y = 0; y < 4; y++) {
        const auto *row = reinterpret_cast<const UINT *>(
            static_cast<const BYTE *>(mapped.pData) + y * mapped.RowPitch);
        for (UINT x = 0; x < 4; x++) {
            require(row[x] == expected ? S_OK : E_FAIL);
        }
    }
    context->Unmap(readback, 0);
}

// A destroyed query's storage goes with the batch that destroyed it, and a
// reused command buffer can put that batch before an older one holding the
// query. Retiring both must not touch the closed allocation.
static void execution_retirement(ID3D11Device *device,
                                 ID3D11DeviceContext *context,
                                 ID3D11VertexShader *vertex,
                                 ID3D11PixelShader *pixel,
                                 ID3D11RasterizerState *rasterizer)
{
    D3D11_TEXTURE2D_DESC image = {};
    image.Width = image.Height = 2048;
    image.MipLevels = image.ArraySize = image.SampleDesc.Count = 1;
    image.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    image.BindFlags = D3D11_BIND_RENDER_TARGET;
    ID3D11Texture2D *target = nullptr;
    ID3D11RenderTargetView *output = nullptr;
    require(device->CreateTexture2D(&image, nullptr, &target));
    require(device->CreateRenderTargetView(target, nullptr, &output));
    D3D11_VIEWPORT viewport = {0, 0, 2048, 2048, 0, 1};
    context->ClearState();
    context->OMSetRenderTargets(1, &output, nullptr);
    context->RSSetViewports(1, &viewport);
    context->RSSetState(rasterizer);
    context->VSSetShader(vertex, nullptr, 0);
    context->PSSetShader(pixel, nullptr, 0);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    D3D11_QUERY_DESC event = {D3D11_QUERY_EVENT, 0};
    D3D11_QUERY_DESC samples = {D3D11_QUERY_OCCLUSION, 0};
    BOOL done = FALSE;
    for (UINT round = 0; round < 8; round++) {
        ID3D11Query *first = nullptr, *last = nullptr, *held = nullptr;
        require(device->CreateQuery(&event, &first));
        require(device->CreateQuery(&event, &last));
        require(device->CreateQuery(&samples, &held));
        for (UINT i = 0; i < 20; i++) {
            context->Draw(6, 0);
        }
        context->End(first);
        context->Flush();
        context->Begin(held);
        for (UINT i = 0; i < 200; i++) {
            context->Draw(6, 0);
        }
        context->Flush();
        // The first command buffer is free again while the second still runs.
        execution_data(context, first, &done, sizeof(done));
        context->End(held);
        held->Release();
        context->Flush();
        context->End(last);
        execution_data(context, last, &done, sizeof(done));
        // Both retire together here, the newer one first.
        context->Draw(6, 0);
        context->Flush();
        require(device->GetDeviceRemovedReason());
        first->Release();
        last->Release();
    }
    output->Release();
    target->Release();
}

static void execution_workload(bool warp, bool power = false)
{
    const bool fl11 = power;
    ID3D11Device *device = nullptr;
    ID3D11DeviceContext *context = nullptr;
    D3D_FEATURE_LEVEL level =
        fl11 ? D3D_FEATURE_LEVEL_11_0 : D3D_FEATURE_LEVEL_10_0;
    require(create_device11(warp, level, &device, &context));
    const char source[] =
        "struct V {float4 p:SV_Position;float4 v:TEXCOORD0;};"
        "V vs(uint id:SV_VertexID){"
        "float2 p[6]={float2(-1,-1),float2(-1,1),float2(1,-1),"
        "float2(1,-1),float2(-1,1),float2(1,1)};"
        "V o;o.p=float4(p[id],.5,1);o.v=float4(id+1,id+2,id+3,id+4);return o;}"
        "[maxvertexcount(3)]void gs(triangle V p[3],inout TriangleStream<V> s){"
        "for(uint i=0;i<3;i++)s.Append(p[i]);}"
        "float4 inputvs(float4 p:POSITION):SV_Position{return p;}"
        "float4 ps():SV_Target{return float4(0,1,0,1);}";
    ID3DBlob *code[4] = {};
    const char *entries[] = {"vs", "gs", "inputvs", "ps"};
    const char *profiles[] = {
        fl11 ? "vs_5_0" : "vs_4_0", fl11 ? "gs_5_0" : "gs_4_0",
        fl11 ? "vs_5_0" : "vs_4_0", fl11 ? "ps_5_0" : "ps_4_0"};
    for (UINT i = 0; i < ARRAYSIZE(code); i++) {
        HRESULT result =
            D3DCompile(source, sizeof(source) - 1, nullptr, nullptr, nullptr,
                       entries[i], profiles[i], 0, 0, &code[i], nullptr);
        record("execution-compile", i, code[i] ? code[i]->GetBufferSize() : 0,
               0, result);
        require(result);
    }
    ID3D11VertexShader *vertex = nullptr, *input = nullptr;
    ID3D11GeometryShader *geometry = nullptr;
    ID3D11PixelShader *pixel = nullptr;
    require(device->CreateVertexShader(code[0]->GetBufferPointer(),
                                       code[0]->GetBufferSize(), nullptr,
                                       &vertex));
    const D3D11_SO_DECLARATION_ENTRY declaration[] = {
        {0, "SV_Position", 0, 0, 4, 0}, {0, "TEXCOORD", 0, 0, 4, 0}};
    const UINT stride = 8 * sizeof(float);
    HRESULT geometryResult = device->CreateGeometryShaderWithStreamOutput(
        code[1]->GetBufferPointer(), code[1]->GetBufferSize(), declaration,
        ARRAYSIZE(declaration), &stride, 1, 0, nullptr, &geometry);
    record("execution-geometry-create", 0, stride, ARRAYSIZE(declaration),
           geometryResult);
    require(geometryResult);
    require(device->CreateVertexShader(code[2]->GetBufferPointer(),
                                       code[2]->GetBufferSize(), nullptr,
                                       &input));
    require(device->CreatePixelShader(code[3]->GetBufferPointer(),
                                      code[3]->GetBufferSize(), nullptr,
                                      &pixel));
    D3D11_INPUT_ELEMENT_DESC element = {
        "POSITION", 0, DXGI_FORMAT_R32G32B32A32_FLOAT,
        0,          0, D3D11_INPUT_PER_VERTEX_DATA,
        0};
    ID3D11InputLayout *layout = nullptr;
    require(device->CreateInputLayout(&element, 1, code[2]->GetBufferPointer(),
                                      code[2]->GetBufferSize(), &layout));
    for (auto *blob : code) {
        blob->Release();
    }
    ID3D11RasterizerState *rasterizer = nullptr;
    D3D11_RASTERIZER_DESC raster = {};
    raster.FillMode = D3D11_FILL_SOLID;
    raster.CullMode = D3D11_CULL_NONE;
    raster.DepthClipEnable = TRUE;
    require(device->CreateRasterizerState(&raster, &rasterizer));
    context->RSSetState(rasterizer);
    D3D11_BUFFER_DESC buffer = {};
    buffer.ByteWidth = 14 * stride;
    buffer.BindFlags = D3D11_BIND_STREAM_OUTPUT | D3D11_BIND_VERTEX_BUFFER;
    ID3D11Buffer *stream = nullptr, *bytes = nullptr;
    BYTE initial[14 * stride];
    memset(initial, 0xcc, sizeof(initial));
    D3D11_SUBRESOURCE_DATA initialData = {initial, 0, 0};
    require(device->CreateBuffer(&buffer, &initialData, &stream));
    buffer.Usage = D3D11_USAGE_STAGING;
    buffer.BindFlags = 0;
    buffer.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    require(device->CreateBuffer(&buffer, nullptr, &bytes));
    record("execution-buffers", 0, buffer.ByteWidth, 0, S_OK);
    ID3D11Query *statistics = nullptr, *pipeline = nullptr,
                *occlusion = nullptr, *overlap = nullptr;
    ID3D11Query *clock = nullptr, *timestamps[2] = {}, *event = nullptr;
    ID3D11Predicate *overflow = nullptr, *empty = nullptr;
    D3D11_QUERY_DESC query = {D3D11_QUERY_SO_STATISTICS, 0};
    require(device->CreateQuery(&query, &statistics));
    query.Query = D3D11_QUERY_PIPELINE_STATISTICS;
    require(device->CreateQuery(&query, &pipeline));
    query.Query = D3D11_QUERY_OCCLUSION;
    require(device->CreateQuery(&query, &occlusion));
    require(device->CreateQuery(&query, &overlap));
    query.Query = D3D11_QUERY_SO_OVERFLOW_PREDICATE;
    require(device->CreatePredicate(&query, &overflow));
    query.Query = D3D11_QUERY_OCCLUSION_PREDICATE;
    require(device->CreatePredicate(&query, &empty));
    query.Query = D3D11_QUERY_TIMESTAMP_DISJOINT;
    require(device->CreateQuery(&query, &clock));
    query.Query = D3D11_QUERY_TIMESTAMP;
    for (auto &timestamp : timestamps) {
        require(device->CreateQuery(&query, &timestamp));
    }
    query.Query = D3D11_QUERY_EVENT;
    require(device->CreateQuery(&query, &event));
    record("execution-queries", 0, 10, 0, S_OK);
    context->Begin(clock);
    context->End(timestamps[0]);
    context->VSSetShader(vertex, nullptr, 0);
    context->GSSetShader(geometry, nullptr, 0);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    UINT offset = stride;
    context->SOSetTargets(1, &stream, &offset);
    context->Begin(statistics);
    context->Begin(overflow);
    context->Draw(6, 0);
    offset = UINT_MAX;
    context->SOSetTargets(1, &stream, &offset);
    context->Draw(6, 0);
    context->End(overflow);
    context->End(statistics);
    context->SOSetTargets(0, nullptr, nullptr);
    context->CopyResource(bytes, stream);
    D3D11_MAPPED_SUBRESOURCE mapped = {};
    require(context->Map(bytes, 0, D3D11_MAP_READ, 0, &mapped));
    const float positions[6][4] = {{-1, -1, .5f, 1}, {-1, 1, .5f, 1},
                                   {1, -1, .5f, 1},  {1, -1, .5f, 1},
                                   {-1, 1, .5f, 1},  {1, 1, .5f, 1}};
    const auto *raw = static_cast<const BYTE *>(mapped.pData);
    for (UINT i = 0; i < stride; i++) {
        require(raw[i] == 0xcc && raw[13 * stride + i] == 0xcc ? S_OK : E_FAIL);
    }
    const auto *actual = reinterpret_cast<const float *>(raw + stride);
    for (UINT i = 0; i < 12; i++) {
        for (UINT c = 0; c < 4; c++) {
            require(actual[i * 8 + c] == positions[i % 6][c] &&
                            actual[i * 8 + 4 + c] ==
                                static_cast<float>(i % 6 + c + 1)
                        ? S_OK
                        : E_FAIL);
        }
    }
    context->Unmap(bytes, 0);
    D3D11_QUERY_DATA_SO_STATISTICS counters = {};
    execution_data(context, statistics, &counters, sizeof(counters));
    BOOL exceeded = TRUE;
    execution_data(context, overflow, &exceeded, sizeof(exceeded));
    record("execution-stream", 0, counters.NumPrimitivesWritten,
           counters.PrimitivesStorageNeeded, S_OK);
    require(counters.NumPrimitivesWritten == 4 &&
                    counters.PrimitivesStorageNeeded == 4 && exceeded == FALSE
                ? S_OK
                : E_FAIL);
    context->SOSetTargets(1, &stream, &offset);
    context->Begin(statistics);
    context->Begin(overflow);
    context->Draw(6, 0);
    context->End(overflow);
    context->End(statistics);
    context->SOSetTargets(0, nullptr, nullptr);
    // Release the unbound shader while its overflow draw is still pending.
    context->GSSetShader(nullptr, nullptr, 0);
    geometry->Release();
    context->Begin(empty);
    context->End(empty);
    auto [target, output, readback] =
        readback_target(device, 4, 4, DXGI_FORMAT_R8G8B8A8_UNORM);
    context->OMSetRenderTargets(1, &output, nullptr);
    D3D11_VIEWPORT viewport = {0, 0, 4, 4, 0, 1};
    context->RSSetViewports(1, &viewport);
    context->VSSetShader(input, nullptr, 0);
    context->PSSetShader(pixel, nullptr, 0);
    context->IASetInputLayout(layout);
    offset = stride;
    context->IASetVertexBuffers(0, 1, &stream, &stride, &offset);
    context->Begin(pipeline);
    context->Begin(occlusion);
    const float blue[4] = {0, 0, 1, 1};
    const float red[4] = {1, 0, 0, 1};
    for (UINT pass = 0; pass < 4; pass++) {
        if (pass == 2) {
            context->Begin(overlap);
        }
        context->ClearRenderTargetView(output, blue);
        context->SetPredication(pass < 2 ? overflow : empty,
                                pass == 0 || pass == 3);
        context->ClearRenderTargetView(output, red);
        context->DrawAuto();
        context->SetPredication(nullptr, FALSE);
        execution_pixels(context, target, readback,
                         pass % 2 ? 0xff00ff00 : 0xffff0000);
        record("execution-predicate-auto", pass, 16, pass % 2, S_OK);
    }
    context->End(overlap);
    context->End(occlusion);
    context->End(pipeline);
    context->End(timestamps[1]);
    context->End(clock);
    context->End(event);
    D3D11_QUERY_DATA_PIPELINE_STATISTICS counts = {};
    execution_data(context, pipeline, &counts, sizeof(counts));
    UINT64 samples = 0;
    execution_data(context, occlusion, &samples, sizeof(samples));
    UINT64 overlappingSamples = 0;
    execution_data(context, overlap, &overlappingSamples,
                   sizeof(overlappingSamples));
    require(overlappingSamples == 32 ? S_OK : E_FAIL);
    record("execution-overlap", 0, overlappingSamples, 0, S_OK);
    record("execution-auto-ia", 0, counts.IAVertices, counts.IAPrimitives,
           S_OK);
    record("execution-auto-clip", 0, counts.CInvocations, counts.CPrimitives,
           S_OK);
    record("execution-auto-samples", 0, samples, counts.PSInvocations, S_OK);
    require(counts.IAVertices == 24 && counts.IAPrimitives == 8 &&
                    counts.VSInvocations == 24 && counts.GSInvocations == 0 &&
                    counts.GSPrimitives == 0 && counts.CInvocations == 8 &&
                    counts.CPrimitives == 8 && counts.PSInvocations >= 64 &&
                    counts.HSInvocations == 0 && counts.DSInvocations == 0 &&
                    counts.CSInvocations == 0 && samples == 64
                ? S_OK
                : E_FAIL);
    execution_data(context, statistics, &counters, sizeof(counters));
    execution_data(context, overflow, &exceeded, sizeof(exceeded));
    BOOL invisible = TRUE;
    execution_data(context, empty, &invisible, sizeof(invisible));
    record("execution-overflow", exceeded, counters.NumPrimitivesWritten,
           counters.PrimitivesStorageNeeded, S_OK);
    require(counters.NumPrimitivesWritten == 0 &&
                    counters.PrimitivesStorageNeeded == 2 && exceeded == TRUE &&
                    invisible == FALSE
                ? S_OK
                : E_FAIL);
    D3D11_QUERY_DATA_TIMESTAMP_DISJOINT timing = {};
    UINT64 ticks[2] = {};
    execution_data(context, clock, &timing, sizeof(timing));
    for (UINT i = 0; i < ARRAYSIZE(timestamps); i++) {
        execution_data(context, timestamps[i], &ticks[i], sizeof(ticks[i]));
    }
    require(timing.Frequency != 0 && ticks[1] >= ticks[0] ? S_OK : E_FAIL);
    record("execution-timestamps", timing.Disjoint, timing.Frequency,
           ticks[1] - ticks[0], S_OK);
    for (UINT i = 0; i < 2; i++) {
        if (i) {
            context->End(event);
        }
        BOOL complete = FALSE;
        execution_data(context, event, &complete, sizeof(complete));
        require(complete ? S_OK : E_FAIL);
    }
    if (power) {
        wchar_t name[96];
        wsprintfW(name, L"Global\\ThufurGraphicsPower-%u",
                  GetCurrentProcessId());
        HANDLE resumed = CreateEventW(nullptr, TRUE, FALSE, name);
        require(resumed ? S_OK : E_FAIL);
        record("power-ready", GetCurrentProcessId(), 16, 0, S_OK);
        wait_external_event(resumed);
        require(CloseHandle(resumed) ? S_OK : E_FAIL);
        execution_pixels(context, target, readback, 0xff00ff00);
        context->ClearRenderTargetView(output, blue);
        context->Draw(6, 0);
        execution_pixels(context, target, readback, 0xff00ff00);
        require(device->GetDeviceRemovedReason());
        record("power-resumed", GetCurrentProcessId(), 16, buffer.ByteWidth,
               S_OK);
    }
    D3D11_FEATURE_DATA_THREADING threading = {};
    require(device->CheckFeatureSupport(D3D11_FEATURE_THREADING, &threading,
                                        sizeof(threading)));
    record("execution-threading", warp, threading.DriverConcurrentCreates,
           threading.DriverCommandLists, S_OK);
    ID3D11DeviceContext *deferred = nullptr;
    require(device->CreateDeferredContext(0, &deferred));
    require(deferred->GetType() == D3D11_DEVICE_CONTEXT_DEFERRED ? S_OK
                                                                 : E_FAIL);
    deferred->VSSetShader(vertex, nullptr, 0);
    deferred->PSSetShader(pixel, nullptr, 0);
    deferred->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    deferred->RSSetState(rasterizer);
    deferred->RSSetViewports(1, &viewport);
    deferred->OMSetRenderTargets(1, &output, nullptr);
    deferred->ClearRenderTargetView(output, blue);
    deferred->Draw(6, 0);
    ID3D11CommandList *commands = nullptr;
    require(deferred->FinishCommandList(FALSE, &commands));
    deferred->Release();
    for (UINT pass = 0; pass < 2; pass++) {
        context->ClearRenderTargetView(output, red);
        context->VSSetShader(input, nullptr, 0);
        context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_POINTLIST);
        context->OMSetRenderTargets(0, nullptr, nullptr);
        context->ExecuteCommandList(commands, pass == 0);
        execution_pixels(context, target, readback, 0xff00ff00);
        ID3D11VertexShader *restored = nullptr;
        context->VSGetShader(&restored, nullptr, nullptr);
        require(restored == (pass == 0 ? input : nullptr) ? S_OK : E_FAIL);
        if (restored) {
            restored->Release();
        }
        D3D11_PRIMITIVE_TOPOLOGY topology = {};
        context->IAGetPrimitiveTopology(&topology);
        require(topology == (pass == 0 ? D3D11_PRIMITIVE_TOPOLOGY_POINTLIST
                                       : D3D11_PRIMITIVE_TOPOLOGY_UNDEFINED)
                    ? S_OK
                    : E_FAIL);
        ID3D11RenderTargetView *bound = nullptr;
        context->OMGetRenderTargets(1, &bound, nullptr);
        require(bound == nullptr ? S_OK : E_FAIL);
        record("execution-command-list", pass, 16, pass == 0, S_OK);
    }
    commands->Release();
    require(device->GetDeviceRemovedReason());
    record("execution-complete", warp, buffer.ByteWidth, 64, S_OK);
    context->ClearState();
    for (auto *timestamp : timestamps) {
        timestamp->Release();
    }
    statistics->Release();
    pipeline->Release();
    occlusion->Release();
    overlap->Release();
    execution_retirement(device, context, vertex, pixel, rasterizer);
    clock->Release();
    event->Release();
    overflow->Release();
    empty->Release();
    target->Release();
    readback->Release();
    output->Release();
    stream->Release();
    bytes->Release();
    layout->Release();
    vertex->Release();
    input->Release();
    pixel->Release();
    rasterizer->Release();
    context->Release();
    device->Release();
}

static void execution_buffer_pair(ID3D11Device *device, UINT bytes, UINT bind,
                                  UINT misc, const void *initial,
                                  ID3D11Buffer **buffer,
                                  ID3D11Buffer **readback)
{
    D3D11_BUFFER_DESC desc = {};
    desc.ByteWidth = bytes;
    desc.BindFlags = bind;
    desc.MiscFlags = misc;
    D3D11_SUBRESOURCE_DATA data = {initial, 0, 0};
    require(device->CreateBuffer(&desc, initial ? &data : nullptr, buffer));
    desc.BindFlags = desc.MiscFlags = 0;
    desc.Usage = D3D11_USAGE_STAGING;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    require(device->CreateBuffer(&desc, nullptr, readback));
}

struct ExecutionArguments {
    ID3D11Buffer *buffer = nullptr, *constants = nullptr;
    ID3D11UnorderedAccessView *view = nullptr;
    ID3D11ComputeShader *producer = nullptr;

    void create(ID3D11Device *device)
    {
        D3D11_BUFFER_DESC desc = {};
        desc.ByteWidth = 64;
        desc.BindFlags = D3D11_BIND_UNORDERED_ACCESS;
        desc.MiscFlags = D3D11_RESOURCE_MISC_DRAWINDIRECT_ARGS |
                         D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS;
        require(device->CreateBuffer(&desc, nullptr, &buffer));
        D3D11_UNORDERED_ACCESS_VIEW_DESC raw = {};
        raw.Format = DXGI_FORMAT_R32_TYPELESS;
        raw.ViewDimension = D3D11_UAV_DIMENSION_BUFFER;
        raw.Buffer.NumElements = 16;
        raw.Buffer.Flags = D3D11_BUFFER_UAV_FLAG_RAW;
        require(device->CreateUnorderedAccessView(buffer, &raw, &view));
        desc.ByteWidth = 32;
        desc.BindFlags = D3D11_BIND_CONSTANT_BUFFER;
        desc.MiscFlags = 0;
        require(device->CreateBuffer(&desc, nullptr, &constants));
        const char source[] =
            "cbuffer A:register(b0){uint4 a;uint4 b;}"
            "RWByteAddressBuffer arguments:register(u0);"
            "[numthreads(1,1,1)]void cs(){arguments.Store4(16,a);arguments.Store4(32,b);}";
        ID3DBlob *code =
            compile_shader(source, sizeof(source) - 1, "cs", "cs_5_0");
        require(device->CreateComputeShader(code->GetBufferPointer(),
                                            code->GetBufferSize(), nullptr,
                                            &producer));
        code->Release();
    }

    void write(ID3D11DeviceContext *context, UINT a, UINT b, UINT c, UINT d = 0,
               UINT e = 0)
    {
        const UINT values[8] = {a, b, c, d, e, 0, 0, 0};
        context->UpdateSubresource(constants, 0, nullptr, values, 0, 0);
        context->CSSetConstantBuffers(0, 1, &constants);
        context->CSSetShader(producer, nullptr, 0);
        context->CSSetUnorderedAccessViews(0, 1, &view, nullptr);
        context->Dispatch(1, 1, 1);
        ID3D11UnorderedAccessView *empty = nullptr;
        context->CSSetUnorderedAccessViews(0, 1, &empty, nullptr);
    }

    void release()
    {
        producer->Release();
        view->Release();
        constants->Release();
        buffer->Release();
    }
};

static void sm5_stream_execution(ID3D11Device *device,
                                 ID3D11DeviceContext *context, bool warp)
{
    const char source[] =
        "struct P{float4 p:SV_Position;uint4 d:TEXCOORD0;};"
        "float4 vs(uint id:SV_VertexID):SV_Position{return float4(id,0,.5,1);}"
        "[instance(32)][maxvertexcount(4)]"
        "void gs(point float4 p[1]:SV_Position,uint primitive:SV_PrimitiveID,"
        "uint instance:SV_GSInstanceID,inout PointStream<P> a,"
        "inout PointStream<P> b,inout PointStream<P> c,inout PointStream<P> d){"
        "P o;o.p=float4((float2(instance&3,(instance>>2)&3)+.5)*"
        "float2(.5,-.5)+float2(-1,1),.5,1);"
        "o.d=uint4(0,primitive,instance,4660);a.Append(o);"
        "o.d.x=1;b.Append(o);o.d.x=2;c.Append(o);o.d.x=3;d.Append(o);}"
        "uint ps(P p):SV_Target{return p.d.x+1;}";
    ID3DBlob *vsCode =
                 compile_shader(source, sizeof(source) - 1, "vs", "vs_5_0"),
             *gsCode =
                 compile_shader(source, sizeof(source) - 1, "gs", "gs_5_0"),
             *psCode =
                 compile_shader(source, sizeof(source) - 1, "ps", "ps_5_0");
    ID3D11VertexShader *vertex = nullptr;
    ID3D11PixelShader *pixel = nullptr;
    ID3D11GeometryShader *geometry[2] = {};
    require(device->CreateVertexShader(
        vsCode->GetBufferPointer(), vsCode->GetBufferSize(), nullptr, &vertex));
    require(device->CreatePixelShader(
        psCode->GetBufferPointer(), psCode->GetBufferSize(), nullptr, &pixel));
    D3D11_SO_DECLARATION_ENTRY entries[4] = {};
    UINT strides[4] = {16, 16, 16, 16};
    for (UINT stream = 0; stream < 4; stream++) {
        entries[stream] = {stream, "TEXCOORD", 0,
                           0,      4,          static_cast<BYTE>(stream)};
    }
    for (UINT pass = 0; pass < 2; pass++) {
        require(device->CreateGeometryShaderWithStreamOutput(
            gsCode->GetBufferPointer(), gsCode->GetBufferSize(), entries, 4,
            strides, 4, pass + 2, nullptr, &geometry[pass]));
    }
    vsCode->Release();
    gsCode->Release();
    psCode->Release();
    BYTE initial[2080];
    memset(initial, 0xCC, sizeof(initial));
    ID3D11Buffer *streams[4] = {}, *copies[4] = {};
    for (UINT stream = 0; stream < 4; stream++) {
        execution_buffer_pair(device, stream == 1 ? 64 : sizeof(initial),
                              D3D11_BIND_STREAM_OUTPUT, 0, initial,
                              &streams[stream], &copies[stream]);
    }
    auto [target, output, readback] =
        readback_target(device, 4, 4, DXGI_FORMAT_R32_UINT);
    D3D11_VIEWPORT viewport = {0, 0, 4, 4, 0, 1};
    context->RSSetViewports(1, &viewport);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_POINTLIST);
    context->VSSetShader(vertex, nullptr, 0);
    context->PSSetShader(pixel, nullptr, 0);
    context->OMSetRenderTargets(1, &output, nullptr);
    D3D11_QUERY_DESC queryDesc = {D3D11_QUERY_PIPELINE_STATISTICS, 0};
    ID3D11Query *pipeline = nullptr, *statistics = nullptr;
    require(device->CreateQuery(&queryDesc, &pipeline));
    queryDesc.Query = D3D11_QUERY_SO_STATISTICS;
    require(device->CreateQuery(&queryDesc, &statistics));
    ID3D11Query *streamStatistics[4] = {};
    ID3D11Query *overflows[4] = {};
    ID3D11Predicate *anyOverflowPredicate = nullptr;
    for (UINT stream = 0; stream < 4; stream++) {
        queryDesc.Query = static_cast<D3D11_QUERY>(
            D3D11_QUERY_SO_STATISTICS_STREAM0 + stream * 2);
        require(device->CreateQuery(&queryDesc, &streamStatistics[stream]));
        queryDesc.Query = static_cast<D3D11_QUERY>(
            D3D11_QUERY_SO_OVERFLOW_PREDICATE_STREAM0 + stream * 2);
        require(device->CreateQuery(&queryDesc, &overflows[stream]));
    }
    queryDesc.Query = D3D11_QUERY_SO_OVERFLOW_PREDICATE;
    require(device->CreatePredicate(&queryDesc, &anyOverflowPredicate));
    const float black[4] = {};
    for (UINT pass = 0; pass < 2; pass++) {
        UINT offsets[4] = {pass ? ~0u : 16, pass ? ~0u : 16, pass ? ~0u : 16,
                           pass ? ~0u : 16};
        context->SOSetTargets(4, streams, offsets);
        context->GSSetShader(geometry[pass], nullptr, 0);
        context->ClearRenderTargetView(output, black);
        context->Begin(pipeline);
        context->Begin(statistics);
        for (UINT stream = 0; stream < 4; stream++) {
            context->Begin(streamStatistics[stream]);
            context->Begin(overflows[stream]);
        }
        context->Begin(anyOverflowPredicate);
        context->Draw(2, 0);
        context->End(anyOverflowPredicate);
        for (UINT stream = 0; stream < 4; stream++) {
            context->End(overflows[stream]);
            context->End(streamStatistics[stream]);
        }
        context->End(statistics);
        context->End(pipeline);
        D3D11_QUERY_DATA_PIPELINE_STATISTICS counts = {};
        D3D11_QUERY_DATA_SO_STATISTICS captured = {};
        execution_data(context, pipeline, &counts, sizeof(counts));
        execution_data(context, statistics, &captured, sizeof(captured));
        record("sm5-stream-counts", pass, counts.GSInvocations,
               counts.GSPrimitives, S_OK);
        require(counts.IAVertices == 2 && counts.IAPrimitives == 2 &&
                        counts.VSInvocations == 2 &&
                        counts.GSInvocations == 64 &&
                        counts.GSPrimitives == 256 &&
                        captured.NumPrimitivesWritten == 64 &&
                        captured.PrimitivesStorageNeeded == 64
                    ? S_OK
                    : E_FAIL);
        for (UINT stream = 0; stream < 4; stream++) {
            D3D11_QUERY_DATA_SO_STATISTICS value = {};
            BOOL overflow = FALSE;
            execution_data(context, streamStatistics[stream], &value,
                           sizeof(value));
            execution_data(context, overflows[stream], &overflow,
                           sizeof(overflow));
            UINT written = stream == 1 ? (pass ? 0 : 3) : 64;
            record("sm5-stream-query", pass * 4 + stream,
                   value.NumPrimitivesWritten, value.PrimitivesStorageNeeded,
                   S_OK);
            require(value.NumPrimitivesWritten == written &&
                            value.PrimitivesStorageNeeded == 64 &&
                            !!overflow == (stream == 1)
                        ? S_OK
                        : E_FAIL);
        }
        BOOL anyOverflow = FALSE;
        execution_data(context, anyOverflowPredicate, &anyOverflow,
                       sizeof(anyOverflow));
        require(anyOverflow ? S_OK : E_FAIL);
        // Public CreatePredicate accepts the any-stream overflow query only.
        context->SetPredication(anyOverflowPredicate, TRUE);
        context->Draw(2, 0);
        context->SetPredication(nullptr, FALSE);
        execution_pixels(context, target, readback, pass + 3);
        context->SOSetTargets(0, nullptr, nullptr);
        for (UINT stream = 0; stream < 4; stream++) {
            context->CopyResource(copies[stream], streams[stream]);
            D3D11_MAPPED_SUBRESOURCE mapped = {};
            require(
                context->Map(copies[stream], 0, D3D11_MAP_READ, 0, &mapped));
            const auto *bytes = static_cast<const BYTE *>(mapped.pData);
            UINT records = stream == 1 ? 3 : (pass + 1) * 64,
                 size = stream == 1 ? 64 : sizeof(initial);
            for (UINT i = 0; i < 16; i++) {
                require(bytes[i] == 0xCC ? S_OK : E_FAIL);
            }
            for (UINT i = 0; i < records; i++) {
                const auto *record =
                    reinterpret_cast<const UINT *>(bytes + 16 + i * 16);
                require(record[0] == stream && record[1] == (i % 64) / 32 &&
                                record[2] == i % 32 && record[3] == 4660
                            ? S_OK
                            : E_FAIL);
            }
            for (UINT i = 16 + records * 16; i < size; i++) {
                require(bytes[i] == 0xCC ? S_OK : E_FAIL);
            }
            context->Unmap(copies[stream], 0);
            record("sm5-stream-bytes", pass * 4 + stream, warp, records, S_OK);
        }
    }
    context->ClearState();
    for (UINT stream = 0; stream < 4; stream++) {
        streams[stream]->Release();
        copies[stream]->Release();
    }
    for (UINT stream = 0; stream < 4; stream++) {
        streamStatistics[stream]->Release();
        overflows[stream]->Release();
    }
    anyOverflowPredicate->Release();
    const char fullSource[] =
        "struct F{float4 v[32]:TEXCOORD0;};"
        "F value(uint s){F f;[unroll]for(uint i=0;i<32;i++)"
        "f.v[i]=float4(s*128+i*4,s*128+i*4+1,s*128+i*4+2,s*128+i*4+3);return f;}"
        "[maxvertexcount(4)]void gs(point float4 p[1]:SV_Position,"
        "inout PointStream<F> a,inout PointStream<F> b,inout PointStream<F> c,inout PointStream<F> d){"
        "a.Append(value(0));b.Append(value(1));c.Append(value(2));d.Append(value(3));}";
    ID3DBlob *fullCode =
        compile_shader(fullSource, sizeof(fullSource) - 1, "gs", "gs_5_0");
    D3D11_SO_DECLARATION_ENTRY fullEntries[512] = {};
    UINT next = 0;
    for (UINT stream = 0; stream < 4; stream++) {
        for (UINT reg = 0; reg < 32; reg++) {
            for (UINT lane = 0; lane < 4; lane++) {
                fullEntries[next++] = {stream, "TEXCOORD",
                                       reg,    static_cast<BYTE>(lane),
                                       1,      static_cast<BYTE>(stream)};
            }
        }
    }
    UINT fullStrides[4] = {512, 512, 512, 512};
    ID3D11GeometryShader *full = nullptr;
    require(device->CreateGeometryShaderWithStreamOutput(
        fullCode->GetBufferPointer(), fullCode->GetBufferSize(), fullEntries,
        512, fullStrides, 4, D3D11_SO_NO_RASTERIZED_STREAM, nullptr, &full));
    fullCode->Release();
    for (UINT stream = 0; stream < 4; stream++) {
        execution_buffer_pair(device, 1056, D3D11_BIND_STREAM_OUTPUT, 0,
                              initial, &streams[stream], &copies[stream]);
    }
    context->VSSetShader(vertex, nullptr, 0);
    context->GSSetShader(full, nullptr, 0);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_POINTLIST);
    for (UINT pass = 0; pass < 2; pass++) {
        UINT offsets[4] = {pass ? ~0u : 16, pass ? ~0u : 16, pass ? ~0u : 16,
                           pass ? ~0u : 16};
        context->SOSetTargets(4, streams, offsets);
        context->Draw(1, 0);
        context->SOSetTargets(0, nullptr, nullptr);
        for (UINT stream = 0; stream < 4; stream++) {
            context->CopyResource(copies[stream], streams[stream]);
            D3D11_MAPPED_SUBRESOURCE mapped = {};
            require(
                context->Map(copies[stream], 0, D3D11_MAP_READ, 0, &mapped));
            const auto *bytes = static_cast<const BYTE *>(mapped.pData);
            for (UINT i = 0; i < 16; i++) {
                require(bytes[i] == 0xCC ? S_OK : E_FAIL);
            }
            const auto *values = reinterpret_cast<const float *>(bytes + 16);
            for (UINT i = 0; i < (pass + 1) * 128; i++) {
                require(values[i] == float(stream * 128 + i % 128) ? S_OK
                                                                   : E_FAIL);
            }
            for (UINT i = 16 + (pass + 1) * 512; i < 1056; i++) {
                require(bytes[i] == 0xCC ? S_OK : E_FAIL);
            }
            context->Unmap(copies[stream], 0);
        }
        record("sm5-stream-full-record", pass, warp, 512, S_OK);
    }
    context->ClearState();
    full->Release();
    for (UINT stream = 0; stream < 4; stream++) {
        streams[stream]->Release();
        copies[stream]->Release();
    }
    for (auto *shader : geometry) {
        shader->Release();
    }
    vertex->Release();
    pixel->Release();
    target->Release();
    readback->Release();
    output->Release();
    pipeline->Release();
    statistics->Release();
    record("sm5-stream-complete", warp, 32, 512, S_OK);
}

static void sm5_indirect_execution(ID3D11Device *device,
                                   ID3D11DeviceContext *context, bool warp)
{
    ExecutionArguments arguments;
    arguments.create(device);
    BYTE initial[256];
    memset(initial, 0xCC, sizeof(initial));
    ID3D11Buffer *result = nullptr, *readback = nullptr;
    execution_buffer_pair(device, sizeof(initial), D3D11_BIND_UNORDERED_ACCESS,
                          D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS, initial,
                          &result, &readback);
    D3D11_UNORDERED_ACCESS_VIEW_DESC raw = {};
    raw.Format = DXGI_FORMAT_R32_TYPELESS;
    raw.ViewDimension = D3D11_UAV_DIMENSION_BUFFER;
    raw.Buffer.NumElements = 64;
    raw.Buffer.Flags = D3D11_BUFFER_UAV_FLAG_RAW;
    ID3D11UnorderedAccessView *view = nullptr;
    require(device->CreateUnorderedAccessView(result, &raw, &view));
    const char compute[] =
        "RWByteAddressBuffer result:register(u1);"
        "[numthreads(2,1,1)]void cs(uint3 id:SV_DispatchThreadID){result.Store4(16+(id.y*4+id.x)*16,uint4(id,4660));}";
    ID3DBlob *code =
        compile_shader(compute, sizeof(compute) - 1, "cs", "cs_5_0");
    ID3D11ComputeShader *consumer = nullptr;
    require(device->CreateComputeShader(
        code->GetBufferPointer(), code->GetBufferSize(), nullptr, &consumer));
    code->Release();
    D3D11_QUERY_DESC pipelineDesc = {D3D11_QUERY_PIPELINE_STATISTICS, 0};
    ID3D11Query *pipeline = nullptr;
    require(device->CreateQuery(&pipelineDesc, &pipeline));
    for (UINT pass = 0; pass < 4; pass++) {
        context->Begin(pipeline);
        context->UpdateSubresource(result, 0, nullptr, initial, 0, 0);
        arguments.write(context, pass == 1 ? 0 : 2, pass == 2 ? 0 : 3,
                        pass == 3 ? 0 : 1);
        context->CSSetShader(consumer, nullptr, 0);
        context->CSSetUnorderedAccessViews(1, 1, &view, nullptr);
        context->DispatchIndirect(arguments.buffer, 16);
        context->End(pipeline);
        D3D11_QUERY_DATA_PIPELINE_STATISTICS counts = {};
        execution_data(context, pipeline, &counts, sizeof(counts));
        require(counts.CSInvocations == (pass ? 1 : 13) &&
                        counts.IAVertices == 0 && counts.IAPrimitives == 0 &&
                        counts.VSInvocations == 0 &&
                        counts.GSInvocations == 0 && counts.GSPrimitives == 0 &&
                        counts.CInvocations == 0 && counts.CPrimitives == 0 &&
                        counts.PSInvocations == 0 &&
                        counts.HSInvocations == 0 && counts.DSInvocations == 0
                    ? S_OK
                    : E_FAIL);
        record("sm5-indirect-dispatch-counts", pass, warp, counts.CSInvocations,
               S_OK);
        ID3D11UnorderedAccessView *empty = nullptr;
        context->CSSetUnorderedAccessViews(1, 1, &empty, nullptr);
        context->CopyResource(readback, result);
        D3D11_MAPPED_SUBRESOURCE mapped = {};
        require(context->Map(readback, 0, D3D11_MAP_READ, 0, &mapped));
        const auto *bytes = static_cast<const BYTE *>(mapped.pData);
        for (UINT i = 0; i < sizeof(initial); i++) {
            BYTE expected = 0xCC;
            if (pass == 0 && i >= 16 && i < 208) {
                UINT record = (i - 16) / 16, lane = (i - 16) % 16 / 4;
                UINT value = lane == 0   ? record % 4
                             : lane == 1 ? record / 4
                             : lane == 2 ? 0
                                         : 4660;
                expected = static_cast<BYTE>(value >> ((i % 4) * 8));
            }
            require(bytes[i] == expected ? S_OK : E_FAIL);
        }
        context->Unmap(readback, 0);
        record("sm5-indirect-dispatch", pass, warp, pass ? 0 : 12, S_OK);
    }
    context->ClearState();
    pipeline->Release();
    consumer->Release();
    view->Release();
    result->Release();
    readback->Release();
    const char source[] =
        "struct V{float4 p:SV_Position;nointerpolation uint4 d:TEXCOORD0;};"
        "V vs(uint id:SV_VertexID,uint instance:SV_InstanceID){"
        "float2 p[3]={float2(-1,1),float2(3,1),float2(-1,-3)};"
        "V v;v.p=float4(p[id%3],.5,1);v.d=uint4(instance+1,0,0,1);return v;}"
        "V inputvs(float4 p:POSITION,uint value:VALUE,uint id:SV_VertexID,uint instance:SV_InstanceID){"
        "V v;v.p=p;v.d=uint4(id,instance,value,asuint(p.x));return v;}"
        "uint ps(V v):SV_Target{return v.d.x;}";
    ID3DBlob *vsCode =
                 compile_shader(source, sizeof(source) - 1, "vs", "vs_5_0"),
             *inputCode = compile_shader(source, sizeof(source) - 1, "inputvs",
                                         "vs_5_0"),
             *psCode =
                 compile_shader(source, sizeof(source) - 1, "ps", "ps_5_0");
    ID3D11VertexShader *vertex = nullptr, *input = nullptr;
    ID3D11PixelShader *pixel = nullptr;
    ID3D11GeometryShader *capture = nullptr;
    require(device->CreateVertexShader(
        vsCode->GetBufferPointer(), vsCode->GetBufferSize(), nullptr, &vertex));
    require(device->CreateVertexShader(inputCode->GetBufferPointer(),
                                       inputCode->GetBufferSize(), nullptr,
                                       &input));
    require(device->CreatePixelShader(
        psCode->GetBufferPointer(), psCode->GetBufferSize(), nullptr, &pixel));
    D3D11_SO_DECLARATION_ENTRY entry = {0, "TEXCOORD", 0, 0, 4, 0};
    UINT stride = 16;
    require(device->CreateGeometryShaderWithStreamOutput(
        inputCode->GetBufferPointer(), inputCode->GetBufferSize(), &entry, 1,
        &stride, 1, D3D11_SO_NO_RASTERIZED_STREAM, nullptr, &capture));
    D3D11_INPUT_ELEMENT_DESC elements[2] = {
        {"POSITION", 0, DXGI_FORMAT_R32G32B32A32_FLOAT, 0, 0,
         D3D11_INPUT_PER_VERTEX_DATA, 0},
        {"VALUE", 0, DXGI_FORMAT_R32_UINT, 1, 0, D3D11_INPUT_PER_INSTANCE_DATA,
         2}};
    ID3D11InputLayout *layouts[2] = {};
    for (UINT i = 0; i < 2; i++) {
        elements[1].InstanceDataStepRate = i ? 0 : 2;
        require(device->CreateInputLayout(
            elements, 2, inputCode->GetBufferPointer(),
            inputCode->GetBufferSize(), &layouts[i]));
    }
    vsCode->Release();
    inputCode->Release();
    psCode->Release();
    auto [target, output, pixels] =
        readback_target(device, 4, 4, DXGI_FORMAT_R32_UINT);
    D3D11_RASTERIZER_DESC raster = {};
    raster.FillMode = D3D11_FILL_SOLID;
    raster.CullMode = D3D11_CULL_NONE;
    raster.DepthClipEnable = TRUE;
    ID3D11RasterizerState *state = nullptr;
    require(device->CreateRasterizerState(&raster, &state));
    context->RSSetState(state);
    D3D11_VIEWPORT viewport = {0, 0, 4, 4, 0, 1};
    context->RSSetViewports(1, &viewport);
    context->OMSetRenderTargets(1, &output, nullptr);
    context->VSSetShader(vertex, nullptr, 0);
    context->PSSetShader(pixel, nullptr, 0);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    const float black[4] = {};
    for (UINT pass = 0; pass < 3; pass++) {
        arguments.write(context, pass == 1 ? 0 : 3, pass == 2 ? 0 : 3, 7, 5);
        context->ClearRenderTargetView(output, black);
        context->DrawInstancedIndirect(arguments.buffer, 16);
        execution_pixels(context, target, pixels, pass ? 0 : 3);
        record("sm5-indirect-draw", pass, warp, pass ? 0 : 9, S_OK);
    }
    context->OMSetRenderTargets(0, nullptr, nullptr);
    context->VSSetShader(input, nullptr, 0);
    context->GSSetShader(capture, nullptr, 0);
    struct Inputs {
        float positions[12];
        UINT values[20];
    } values = {{-1, 1, .5f, 1, 3, 1, .5f, 1, -1, -3, .5f, 1}, {}};
    for (UINT i = 0; i < 20; i++) {
        values.values[i] = 100 + i;
    }
    ID3D11Buffer *vertices = nullptr, *vertexCopy = nullptr, *stream = nullptr,
                 *streamCopy = nullptr;
    execution_buffer_pair(device, sizeof(values), D3D11_BIND_VERTEX_BUFFER, 0,
                          &values, &vertices, &vertexCopy);
    BYTE sentinel[640];
    memset(sentinel, 0xCC, sizeof(sentinel));
    execution_buffer_pair(device, sizeof(sentinel), D3D11_BIND_STREAM_OUTPUT, 0,
                          sentinel, &stream, &streamCopy);
    ID3D11Buffer *bindings[2] = {vertices, vertices};
    UINT strides[2] = {16, 4}, offsets[2] = {0, 48};
    context->IASetVertexBuffers(0, 2, bindings, strides, offsets);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
    arguments.write(context, 7, 3, 1, UINT_MAX - 1, 5);
    for (UINT pass = 0; pass < 3; pass++) {
        const UINT indices32[8] = {99, 2, 3, 4, UINT_MAX, 2, 3, 4};
        const USHORT indices16[8] = {99, 2, 3, 4, 65535, 2, 3, 4};
        ID3D11Buffer *indices = nullptr, *indexCopy = nullptr;
        execution_buffer_pair(device,
                              pass ? sizeof(indices32) : sizeof(indices16),
                              D3D11_BIND_INDEX_BUFFER, 0,
                              pass ? static_cast<const void *>(indices32)
                                   : static_cast<const void *>(indices16),
                              &indices, &indexCopy);
        context->IASetIndexBuffer(
            indices, pass ? DXGI_FORMAT_R32_UINT : DXGI_FORMAT_R16_UINT, 0);
        context->IASetInputLayout(layouts[pass == 2]);
        context->UpdateSubresource(stream, 0, nullptr, sentinel, 0, 0);
        UINT offset = 16;
        context->SOSetTargets(1, &stream, &offset);
        context->DrawIndexedInstancedIndirect(arguments.buffer, 16);
        context->SOSetTargets(0, nullptr, nullptr);
        context->CopyResource(streamCopy, stream);
        D3D11_MAPPED_SUBRESOURCE mapped = {};
        require(context->Map(streamCopy, 0, D3D11_MAP_READ, 0, &mapped));
        const auto *bytes = static_cast<const BYTE *>(mapped.pData);
        for (UINT i = 0; i < 16; i++) {
            require(bytes[i] == 0xCC ? S_OK : E_FAIL);
        }
        for (UINT i = 0; i < 18; i++) {
            const auto *v = reinterpret_cast<const UINT *>(bytes + 16 + i * 16);
            UINT instance = i / 6, index = i % 3;
            float x = index == 1 ? 3.0f : -1.0f;
            UINT bits;
            memcpy(&bits, &x, 4);
            require(v[0] == index + 2 && v[1] == instance &&
                            v[2] == 105 + (pass == 2 ? 0 : instance / 2) &&
                            v[3] == bits
                        ? S_OK
                        : E_FAIL);
        }
        for (UINT i = 16 + 18 * 16; i < sizeof(sentinel); i++) {
            require(bytes[i] == 0xCC ? S_OK : E_FAIL);
        }
        context->Unmap(streamCopy, 0);
        indices->Release();
        indexCopy->Release();
        record("sm5-indirect-indexed", pass, warp, 18, S_OK);
    }
    context->ClearState();
    arguments.release();
    for (auto *layout : layouts) {
        layout->Release();
    }
    vertex->Release();
    input->Release();
    pixel->Release();
    capture->Release();
    target->Release();
    pixels->Release();
    output->Release();
    state->Release();
    vertices->Release();
    vertexCopy->Release();
    stream->Release();
    streamCopy->Release();
    record("sm5-indirect-complete", warp, 3, 18, S_OK);
}
