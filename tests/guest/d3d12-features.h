// Optional features: format casting, forced sample counts, UAVs in every stage,
// typed loads and min/max filtering.
/// Relaxed format casting: an RGBA8 texture listing R32_UINT and
/// R8G8B8A8_UINT, written as each by a UAV and by a render target, reads back
/// the bytes written through an RGBA8 view.
static void relaxed_casting()
{
    D3D12_FEATURE_DATA_D3D12_OPTIONS12 options = {};
    ID3D12Device10 *device10 = nullptr;
    if (FAILED(device->CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS12,
                                           &options, sizeof(options))) ||
        !options.RelaxedFormatCastingSupported ||
        FAILED(device->QueryInterface(IID_PPV_ARGS(&device10)))) {
        printf("relaxed-casting,0\n");
        return;
    }
    const DXGI_FORMAT formats[3] = {DXGI_FORMAT_R8G8B8A8_UNORM,
                                    DXGI_FORMAT_R32_UINT,
                                    DXGI_FORMAT_R8G8B8A8_UINT};
    D3D12_HEAP_PROPERTIES heap_type = {D3D12_HEAP_TYPE_DEFAULT};
    D3D12_RESOURCE_DESC1 texture_desc = {};
    texture_desc.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
    texture_desc.Width = texture_desc.Height = 4;
    texture_desc.DepthOrArraySize = texture_desc.MipLevels = 1;
    texture_desc.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    texture_desc.SampleDesc.Count = 1;
    texture_desc.Flags = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS |
                         D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
    ID3D12Resource *colors[2] = {};
    for (ID3D12Resource *&color : colors) {
        T(device10->CreateCommittedResource3(
            &heap_type, D3D12_HEAP_FLAG_NONE, &texture_desc,
            D3D12_BARRIER_LAYOUT_COMMON, nullptr, nullptr, 3, formats,
            IID_PPV_ARGS(&color)));
    }
    D3D12_DESCRIPTOR_RANGE ranges[2] = {
        {D3D12_DESCRIPTOR_RANGE_TYPE_UAV, 1, 0, 0, 0},
        {D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 1, 0, 0, 1}};
    D3D12_ROOT_PARAMETER parameters[2] = {};
    parameters[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
    parameters[0].DescriptorTable = {2, ranges};
    parameters[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV;
    parameters[1].Descriptor = {1, 0};
    ID3D12RootSignature *root =
        make_root({2, parameters, 0, nullptr, D3D12_ROOT_SIGNATURE_FLAG_NONE});
    static const char *const sources[2] = {
        R"(RWTexture2D<uint> image : register(u0);
[numthreads(1, 1, 1)] void main() { image[uint2(1, 1)] = 0x80402010u; })",
        R"(Texture2D<float4> image : register(t0);
RWByteAddressBuffer output : register(u1);
[numthreads(1, 1, 1)] void main() {
    uint4 c = uint4(round(image.Load(int3(1, 1, 0)) * 255.0f));
    output.Store(0, c.r | c.g << 8 | c.b << 16 | c.a << 24);
})"};
    ID3D12PipelineState *pipelines[2] = {};
    for (int i = 0; i < 2; i++) {
        auto cs = compile(sources[i], "cs_5_1");
        pipelines[i] = compute_pipeline(root, cs);
    }
    ID3D12DescriptorHeap *heap =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 2,
                         D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE});
    D3D12_CPU_DESCRIPTOR_HANDLE uav =
        heap->GetCPUDescriptorHandleForHeapStart();
    D3D12_CPU_DESCRIPTOR_HANDLE srv = {
        uav.ptr + device->GetDescriptorHandleIncrementSize(
                      D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)};
    ID3D12Resource *out = buffer(D3D12_HEAP_TYPE_DEFAULT, 256,
                                 D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                                 D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
    auto run = [&](int pipeline) {
        list->SetDescriptorHeaps(1, &heap);
        list->SetComputeRootSignature(root);
        list->SetPipelineState(pipelines[pipeline]);
        list->SetComputeRootDescriptorTable(
            0, heap->GetGPUDescriptorHandleForHeapStart());
        list->SetComputeRootUnorderedAccessView(1, out->GetGPUVirtualAddress());
        list->Dispatch(1, 1, 1);
    };
    auto read = [&](ID3D12Resource *color, D3D12_RESOURCE_STATES state,
                    const char *name) {
        D3D12_SHADER_RESOURCE_VIEW_DESC view = {};
        view.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
        view.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE2D;
        view.Shader4ComponentMapping = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING;
        view.Texture2D.MipLevels = 1;
        device->CreateShaderResourceView(color, &view, srv);
        transition(color, state,
                   D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE);
        run(1);
        read_buffer(name, out, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, 1);
    };

    // A UAV writes the texel as R32_UINT.
    D3D12_UNORDERED_ACCESS_VIEW_DESC word = {};
    word.Format = DXGI_FORMAT_R32_UINT;
    word.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE2D;
    device->CreateUnorderedAccessView(colors[0], nullptr, &word, uav);
    transition(colors[0], D3D12_RESOURCE_STATE_COMMON,
               D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    run(0);
    read(colors[0], D3D12_RESOURCE_STATE_UNORDERED_ACCESS, "cast-uav");

    // A render target writes it as R8G8B8A8_UINT.
    ID3D12RootSignature *plain =
        make_root({0, nullptr, 0, nullptr, D3D12_ROOT_SIGNATURE_FLAG_NONE});
    auto vs = compile(FULL_VS, "vs_5_1");
    auto ps = compile(R"(
uint4 main(float4 position : SV_Position) : SV_Target {
    return uint4(0x10, 0x20, 0x40, 0x80);
}
)",
                      "ps_5_1");
    auto desc = pipeline_desc(plain, vs, ps);
    desc.RTVFormats[0] = DXGI_FORMAT_R8G8B8A8_UINT;
    ID3D12PipelineState *pipeline = graphics_pipeline(desc);
    ID3D12DescriptorHeap *rtv =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 1});
    D3D12_CPU_DESCRIPTOR_HANDLE handle =
        rtv->GetCPUDescriptorHandleForHeapStart();
    D3D12_RENDER_TARGET_VIEW_DESC target = {DXGI_FORMAT_R8G8B8A8_UINT,
                                            D3D12_RTV_DIMENSION_TEXTURE2D};
    device->CreateRenderTargetView(colors[1], &target, handle);
    transition(colors[1], D3D12_RESOURCE_STATE_COMMON,
               D3D12_RESOURCE_STATE_RENDER_TARGET);
    list->OMSetRenderTargets(1, &handle, FALSE, nullptr);
    D3D12_VIEWPORT viewport = {0, 0, 4, 4, 0, 1};
    D3D12_RECT scissor = {0, 0, 4, 4};
    list->RSSetViewports(1, &viewport);
    list->RSSetScissorRects(1, &scissor);
    list->SetGraphicsRootSignature(plain);
    list->SetPipelineState(pipeline);
    list->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    list->DrawInstanced(3, 1, 0, 0);
    read(colors[1], D3D12_RESOURCE_STATE_RENDER_TARGET, "cast-target");
    // An R16_UNORM depth image listing D16_UNORM, as Dozen makes them: a
    // depth view clears it, and its texels copy out as R16.
    const DXGI_FORMAT depth_formats[2] = {DXGI_FORMAT_R16_UNORM,
                                          DXGI_FORMAT_D16_UNORM};
    D3D12_RESOURCE_DESC1 depth_desc = texture_desc;
    depth_desc.Format = DXGI_FORMAT_R16_UNORM;
    depth_desc.Flags = D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL;
    ID3D12Resource *depth = nullptr;
    T(device10->CreateCommittedResource3(
        &heap_type, D3D12_HEAP_FLAG_NONE, &depth_desc,
        D3D12_BARRIER_LAYOUT_COMMON, nullptr, nullptr, 2, depth_formats,
        IID_PPV_ARGS(&depth)));
    ID3D12DescriptorHeap *dsv =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_DSV, 1});
    D3D12_CPU_DESCRIPTOR_HANDLE ds = dsv->GetCPUDescriptorHandleForHeapStart();
    D3D12_DEPTH_STENCIL_VIEW_DESC depth_view = {DXGI_FORMAT_D16_UNORM,
                                                D3D12_DSV_DIMENSION_TEXTURE2D};
    device->CreateDepthStencilView(depth, &depth_view, ds);
    transition(depth, D3D12_RESOURCE_STATE_COMMON,
               D3D12_RESOURCE_STATE_DEPTH_WRITE);
    D3D12_RECT corner = {2, 2, 4, 4};
    list->ClearDepthStencilView(ds, D3D12_CLEAR_FLAG_DEPTH, 0.5f, 0, 1,
                                &corner);
    ID3D12Resource *staging =
        buffer(D3D12_HEAP_TYPE_READBACK, 1024, D3D12_RESOURCE_STATE_COPY_DEST);
    transition(depth, D3D12_RESOURCE_STATE_DEPTH_WRITE,
               D3D12_RESOURCE_STATE_COPY_SOURCE);
    D3D12_TEXTURE_COPY_LOCATION from = {
        depth, D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX};
    D3D12_TEXTURE_COPY_LOCATION to = {staging,
                                      D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT};
    to.PlacedFootprint.Footprint = {DXGI_FORMAT_R16_UNORM, 4, 4, 1, 256};
    list->CopyTextureRegion(&to, 0, 0, 0, &from, nullptr);
    submit();
    unsigned short *texels = nullptr;
    T(staging->Map(0, nullptr, (void **)&texels));
    printf("cast-depth,%04x\n", texels[128 * 3 + 3]);
    staging->Unmap(0, nullptr);
}

/// Target-independent rasterization: one shading per pixel at the forced
/// count, its coverage read into a single-sample target. The edge runs through
/// the pixel read first, so the standard sample positions cover two of four and
/// three of eight. WARP shades such a pixel with one bit set, so only hardware
/// checks the edge.
static void independent_rasterization(bool hardware)
{
    ID3D12RootSignature *root =
        make_root({0, nullptr, 0, nullptr, D3D12_ROOT_SIGNATURE_FLAG_NONE});
    auto vs = compile(R"(
float4 main(uint id : SV_VertexID) : SV_Position {
    float2 corner[3] = {float2(-1, 1), float2(1.125, 1), float2(-1, -1.125)};
    return float4(corner[id], 0, 1);
}
)",
                      "vs_5_1");
    auto ps = compile(R"(
float4 main(float4 position : SV_Position, uint mask : SV_Coverage) : SV_Target {
    return float4(countbits(mask) / 8.0, 0.5, 0.25, 1);
}
)",
                      "ps_5_1");
    const UINT counts[] = {4, 8};
    for (UINT samples : counts) {
        auto desc = pipeline_desc(root, vs, ps);
        desc.RasterizerState.ForcedSampleCount = samples;
        ID3D12PipelineState *pipeline = graphics_pipeline(desc);
        Stage s = stage_begin(root, pipeline);
        list->DrawInstanced(3, 1, 0, 0);
        ID3D12Resource *staging = buffer(D3D12_HEAP_TYPE_READBACK, 256 * 16,
                                         D3D12_RESOURCE_STATE_COPY_DEST);
        transition(s.target, D3D12_RESOURCE_STATE_RENDER_TARGET,
                   D3D12_RESOURCE_STATE_COPY_SOURCE);
        D3D12_TEXTURE_COPY_LOCATION from = {
            s.target, D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX};
        D3D12_TEXTURE_COPY_LOCATION to = {
            staging, D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT};
        to.PlacedFootprint.Footprint = {DXGI_FORMAT_R8G8B8A8_UNORM, 16, 16, 1,
                                        256};
        list->CopyTextureRegion(&to, 0, 0, 0, &from, nullptr);
        submit();
        unsigned *pixels = nullptr;
        T(staging->Map(0, nullptr, (void **)&pixels));
        printf("independent,%08x\n", pixels[64 + 3]);
        unsigned edge = pixels[64 * 8 + 8] & 255;
        staging->Unmap(0, nullptr);
        if (hardware && edge != (samples == 4 ? 0x40u : 0x60u)) {
            printf("independent-edge,%u,%02x\n", samples, edge);
            fail("independent-edge", E_FAIL);
        }
    }
}

/// Sixteen forced samples with no target: each pixel shades once with the whole
/// mask. An edge runs through one pixel, whose mask the standard positions
/// give.
static void forced_sixteen(bool hardware)
{
    D3D12_ROOT_PARAMETER parameter = {};
    parameter.ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV;
    D3D12_ROOT_SIGNATURE_DESC root_desc = {1, &parameter, 0, nullptr,
                                           D3D12_ROOT_SIGNATURE_FLAG_NONE};
    ID3D12RootSignature *root = make_root(root_desc);
    auto vs = compile(R"(
float4 main(uint id : SV_VertexID) : SV_Position {
    float2 corner[3] = {float2(-1, 1), float2(1.125, 1), float2(-1, -1.125)};
    return float4(corner[id], 0, 1);
}
)",
                      "vs_5_1");
    auto ps = compile(R"(
RWByteAddressBuffer output : register(u0);
void main(float4 position : SV_Position, uint mask : SV_Coverage) {
    uint at = (uint(position.y) * 16 + uint(position.x)) * 8;
    output.Store(at, mask);
    output.InterlockedAdd(at + 4, 1);
}
)",
                      "ps_5_1");
    auto desc = pipeline_desc(root, vs, ps);
    desc.NumRenderTargets = 0;
    desc.RTVFormats[0] = DXGI_FORMAT_UNKNOWN;
    desc.RasterizerState.ForcedSampleCount = 16;
    ID3D12PipelineState *pipeline = graphics_pipeline(desc);
    ID3D12Resource *words = buffer(D3D12_HEAP_TYPE_DEFAULT, 65536,
                                   D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                                   D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
    D3D12_VIEWPORT viewport = {0, 0, 16, 16, 0, 1};
    D3D12_RECT scissor = {0, 0, 16, 16};
    list->OMSetRenderTargets(0, nullptr, FALSE, nullptr);
    list->RSSetViewports(1, &viewport);
    list->RSSetScissorRects(1, &scissor);
    list->SetGraphicsRootSignature(root);
    list->SetPipelineState(pipeline);
    list->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    list->SetGraphicsRootUnorderedAccessView(0, words->GetGPUVirtualAddress());
    list->DrawInstanced(3, 1, 0, 0);
    ID3D12Resource *staging =
        buffer(D3D12_HEAP_TYPE_READBACK, 4096, D3D12_RESOURCE_STATE_COPY_DEST);
    transition(words, D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
               D3D12_RESOURCE_STATE_COPY_SOURCE);
    list->CopyBufferRegion(staging, 0, words, 0, 4096);
    submit();
    unsigned *data = nullptr;
    T(staging->Map(0, nullptr, (void **)&data));
    const unsigned *whole = data + (1 * 16 + 3) * 2,
                   *edge = data + (8 * 16 + 8) * 2;
    printf("forced-sixteen,%08x,%u\n", whole[0], whole[1]);
    unsigned mask = edge[0], count = edge[1];
    staging->Unmap(0, nullptr);
    if (hardware && (mask != 0x9e96 || count != 1)) {
        printf("forced-sixteen-edge,%08x,%u\n", mask, count);
        fail("forced-sixteen-edge", E_FAIL);
    }
}

/// A vertex shader writing a UAV, in the slot FL11_1 adds past eight.
static void vertex_writes()
{
    D3D12_ROOT_PARAMETER parameter = {};
    parameter.ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV;
    parameter.Descriptor.ShaderRegister = 40;
    D3D12_ROOT_SIGNATURE_DESC root_desc = {1, &parameter, 0, nullptr,
                                           D3D12_ROOT_SIGNATURE_FLAG_NONE};
    ID3D12RootSignature *root = make_root(root_desc);
    auto vs = compile(R"(
RWByteAddressBuffer output : register(u40);
float4 main(uint id : SV_VertexID) : SV_Position {
    output.Store(id * 4, 0x100 + id);
    float2 corner[3] = {float2(-1, 3), float2(3, 3), float2(-1, -1)};
    return float4(corner[id], 0, 1);
}
)",
                      "vs_5_1");
    auto ps = compile(R"(
float4 main() : SV_Target { return float4(0.25, 0.5, 0.75, 1); }
)",
                      "ps_5_1");
    auto desc = pipeline_desc(root, vs, ps);
    ID3D12PipelineState *pipeline = graphics_pipeline(desc);
    ID3D12Resource *words = buffer(D3D12_HEAP_TYPE_DEFAULT, 4096,
                                   D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                                   D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
    Stage s = stage_begin(root, pipeline);
    list->SetGraphicsRootUnorderedAccessView(0, words->GetGPUVirtualAddress());
    list->DrawInstanced(3, 1, 0, 0);
    read_target("vertex-writes-target", s.target,
                D3D12_RESOURCE_STATE_RENDER_TARGET);
    read_buffer("vertex-writes", words, D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                3);
}

/// The 18 typed UAV load formats, through buffer and texture views, with a
/// write read back in the same thread.
static void typed_loads()
{
    D3D12_DESCRIPTOR_RANGE range = {D3D12_DESCRIPTOR_RANGE_TYPE_UAV, 2, 0, 0,
                                    0};
    D3D12_ROOT_PARAMETER parameters[2] = {};
    parameters[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
    parameters[0].DescriptorTable = {1, &range};
    parameters[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV;
    parameters[1].Descriptor = {2, 0};
    D3D12_ROOT_SIGNATURE_DESC root_desc = {2, parameters, 0, nullptr,
                                           D3D12_ROOT_SIGNATURE_FLAG_NONE};
    ID3D12RootSignature *root = make_root(root_desc);
    ID3D12PipelineState *pipelines[3] = {};
    static const char *const types[3] = {"float4", "uint4", "int4"};
    for (int i = 0; i < 3; i++) {
        char source[640];
        snprintf(source, sizeof(source), R"(
RWBuffer<%s> elements : register(u0);
RWTexture2D<%s> image : register(u1);
RWByteAddressBuffer output : register(u2);
[numthreads(1, 1, 1)] void main() {
    %s a = elements[1];
    %s b = image[uint2(1, 1)];
    output.Store4(0, asuint(a));
    output.Store4(16, asuint(b));
    elements[2] = a;
    image[uint2(2, 2)] = b;
    output.Store4(32, asuint(elements[2]));
    output.Store4(48, asuint(image[uint2(2, 2)]));
}
)",
                 types[i], types[i], types[i], types[i]);
        auto cs = compile(source, "cs_5_1");
        pipelines[i] = compute_pipeline(root, cs);
    }
    static const struct {
        const char *name;
        DXGI_FORMAT format;
        int type;
    } rows[] = {
        {"r32g32b32a32f", DXGI_FORMAT_R32G32B32A32_FLOAT, 0},
        {"r32g32b32a32u", DXGI_FORMAT_R32G32B32A32_UINT, 1},
        {"r32g32b32a32s", DXGI_FORMAT_R32G32B32A32_SINT, 2},
        {"r16g16b16a16f", DXGI_FORMAT_R16G16B16A16_FLOAT, 0},
        {"r16g16b16a16u", DXGI_FORMAT_R16G16B16A16_UINT, 1},
        {"r16g16b16a16s", DXGI_FORMAT_R16G16B16A16_SINT, 2},
        {"r8g8b8a8", DXGI_FORMAT_R8G8B8A8_UNORM, 0},
        {"r8g8b8a8u", DXGI_FORMAT_R8G8B8A8_UINT, 1},
        {"r8g8b8a8s", DXGI_FORMAT_R8G8B8A8_SINT, 2},
        {"r32f", DXGI_FORMAT_R32_FLOAT, 0},
        {"r32u", DXGI_FORMAT_R32_UINT, 1},
        {"r32s", DXGI_FORMAT_R32_SINT, 2},
        {"r16f", DXGI_FORMAT_R16_FLOAT, 0},
        {"r16u", DXGI_FORMAT_R16_UINT, 1},
        {"r16s", DXGI_FORMAT_R16_SINT, 2},
        {"r8", DXGI_FORMAT_R8_UNORM, 0},
        {"r8u", DXGI_FORMAT_R8_UINT, 1},
        {"r8s", DXGI_FORMAT_R8_SINT, 2},
    };
    ID3D12DescriptorHeap *visible =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 2,
                         D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE});
    ID3D12DescriptorHeap *cpu_heap =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 2});
    UINT step = device->GetDescriptorHandleIncrementSize(
        D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    for (const auto &row : rows) {
        char name[48];
        D3D12_FEATURE_DATA_FORMAT_SUPPORT support = {row.format};
        T(device->CheckFeatureSupport(D3D12_FEATURE_FORMAT_SUPPORT, &support,
                                      sizeof(support)));
        snprintf(name, sizeof(name), "typed-load-support-%s", row.name);
        printf("%s,%d\n", name,
               (support.Support2 & D3D12_FORMAT_SUPPORT2_UAV_TYPED_LOAD) != 0);
        ID3D12Resource *elements =
            buffer(D3D12_HEAP_TYPE_DEFAULT, 4096,
                   D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                   D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
        ID3D12Resource *output =
            buffer(D3D12_HEAP_TYPE_DEFAULT, 4096,
                   D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                   D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
        ID3D12Resource *image =
            texture(row.format, 8, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
        D3D12_UNORDERED_ACCESS_VIEW_DESC view = {};
        view.Format = row.format;
        view.ViewDimension = D3D12_UAV_DIMENSION_BUFFER;
        view.Buffer.NumElements = 16;
        D3D12_CPU_DESCRIPTOR_HANDLE cpu =
            cpu_heap->GetCPUDescriptorHandleForHeapStart();
        device->CreateUnorderedAccessView(elements, nullptr, &view, cpu);
        view = {};
        view.Format = row.format;
        view.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE2D;
        D3D12_CPU_DESCRIPTOR_HANDLE second = cpu;
        second.ptr += step;
        device->CreateUnorderedAccessView(image, nullptr, &view, second);
        device->CopyDescriptorsSimple(
            2, visible->GetCPUDescriptorHandleForHeapStart(), cpu,
            D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
        list->SetDescriptorHeaps(1, &visible);
        D3D12_GPU_DESCRIPTOR_HANDLE gpu =
            visible->GetGPUDescriptorHandleForHeapStart();
        D3D12_GPU_DESCRIPTOR_HANDLE gpu_image = gpu;
        gpu_image.ptr += step;
        if (row.type == 0) {
            FLOAT values[4] = {0.25f, 0.5f, 0.75f, 1};
            list->ClearUnorderedAccessViewFloat(gpu, cpu, elements, values, 0,
                                                nullptr);
            list->ClearUnorderedAccessViewFloat(gpu_image, second, image,
                                                values, 0, nullptr);
        } else {
            UINT values[4] = {1, 2, 3, 4};
            if (row.type == 2) {
                values[0] = (UINT)-1;
                values[2] = (UINT)-3;
            }
            list->ClearUnorderedAccessViewUint(gpu, cpu, elements, values, 0,
                                               nullptr);
            list->ClearUnorderedAccessViewUint(gpu_image, second, image, values,
                                               0, nullptr);
        }
        D3D12_RESOURCE_BARRIER barrier = {};
        barrier.Type = D3D12_RESOURCE_BARRIER_TYPE_UAV;
        list->ResourceBarrier(1, &barrier);
        list->SetComputeRootSignature(root);
        list->SetPipelineState(pipelines[row.type]);
        list->SetComputeRootDescriptorTable(0, gpu);
        list->SetComputeRootUnorderedAccessView(1,
                                                output->GetGPUVirtualAddress());
        list->Dispatch(1, 1, 1);
        list->ResourceBarrier(1, &barrier);
        snprintf(name, sizeof(name), "typed-load-%s", row.name);
        read_buffer(name, output, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, 16);
        image->Release();
        output->Release();
        elements->Release();
    }
}

/// Minimum and maximum reduction, across texels and across mips, with the
/// filter combinations Metal treats differently.
static void min_max_filtering()
{
    static const D3D12_FILTER filters[] = {
        D3D12_FILTER_MINIMUM_MIN_MAG_MIP_LINEAR,
        D3D12_FILTER_MAXIMUM_MIN_MAG_MIP_LINEAR,
        D3D12_FILTER_MINIMUM_MIN_MAG_MIP_POINT,
        D3D12_FILTER_MAXIMUM_MIN_MAG_MIP_POINT,
        D3D12_FILTER_MINIMUM_MIN_MAG_LINEAR_MIP_POINT,
        D3D12_FILTER_MAXIMUM_MIN_MAG_LINEAR_MIP_POINT,
        D3D12_FILTER_MINIMUM_MIN_MAG_POINT_MIP_LINEAR,
        D3D12_FILTER_MAXIMUM_MIN_MAG_POINT_MIP_LINEAR,
    };
    const UINT count = sizeof(filters) / sizeof(filters[0]);
    D3D12_STATIC_SAMPLER_DESC samplers[8] = {};
    for (UINT i = 0; i < count; i++) {
        samplers[i].Filter = filters[i];
        samplers[i].AddressU = samplers[i].AddressV = samplers[i].AddressW =
            D3D12_TEXTURE_ADDRESS_MODE_CLAMP;
        samplers[i].MaxLOD = D3D12_FLOAT32_MAX;
        samplers[i].ShaderRegister = i;
    }
    D3D12_DESCRIPTOR_RANGE range = {D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 1, 0, 0,
                                    0};
    D3D12_ROOT_PARAMETER parameters[2] = {};
    parameters[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
    parameters[0].DescriptorTable = {1, &range};
    parameters[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV;
    parameters[1].Descriptor = {0, 0};
    D3D12_ROOT_SIGNATURE_DESC root_desc = {2, parameters, count, samplers,
                                           D3D12_ROOT_SIGNATURE_FLAG_NONE};
    ID3D12RootSignature *root = make_root(root_desc);
    auto cs = compile(R"(
Texture2D<float4> image : register(t0);
SamplerState s0 : register(s0);
SamplerState s1 : register(s1);
SamplerState s2 : register(s2);
SamplerState s3 : register(s3);
SamplerState s4 : register(s4);
SamplerState s5 : register(s5);
SamplerState s6 : register(s6);
SamplerState s7 : register(s7);
RWByteAddressBuffer output : register(u0);
// Four texels of the top level, then towards a level of one color, either
// side of the rounding a point mip filter does.
void put(uint at, SamplerState s) {
    static const float levels[4] = {0, 0.25, 0.75, 1};
    for (uint l = 0; l < 4; l++) {
        uint value = uint(image.SampleLevel(s, float2(0.5, 0.5), levels[l]).r * 255 + 0.5);
        output.Store((at * 4 + l) * 4, value);
    }
}
[numthreads(1, 1, 1)] void main() {
    put(0, s0);
    put(1, s1);
    put(2, s2);
    put(3, s3);
    put(4, s4);
    put(5, s5);
    put(6, s6);
    put(7, s7);
    // What the clears left, unfiltered.
    for (uint t = 0; t < 4; t++) {
        output.Store((32 + t) * 4, uint(image.Load(int3(t % 2, t / 2, 0)).r * 255 + 0.5));
    }
    output.Store(36 * 4, uint(image.Load(int3(0, 0, 1)).r * 255 + 0.5));
}
)",
                      "cs_5_1");
    ID3D12PipelineState *pipeline = compute_pipeline(root, cs);
    D3D12_HEAP_PROPERTIES heap = {D3D12_HEAP_TYPE_DEFAULT};
    D3D12_RESOURCE_DESC image_desc = {};
    image_desc.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
    image_desc.Width = image_desc.Height = 2;
    image_desc.DepthOrArraySize = 1;
    image_desc.MipLevels = 2;
    image_desc.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    image_desc.SampleDesc.Count = 1;
    image_desc.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
    ID3D12Resource *image = nullptr;
    T(device->CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &image_desc,
                                      D3D12_RESOURCE_STATE_RENDER_TARGET,
                                      nullptr, IID_PPV_ARGS(&image)));
    ID3D12DescriptorHeap *targets =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 2});
    UINT target_step = device->GetDescriptorHandleIncrementSize(
        D3D12_DESCRIPTOR_HEAP_TYPE_RTV);
    D3D12_CPU_DESCRIPTOR_HANDLE target =
        targets->GetCPUDescriptorHandleForHeapStart();
    D3D12_RENDER_TARGET_VIEW_DESC view = {};
    view.Format = image_desc.Format;
    view.ViewDimension = D3D12_RTV_DIMENSION_TEXTURE2D;
    device->CreateRenderTargetView(image, &view, target);
    // The top level: 0x20, 0x40 over 0x60, 0x80.
    static const FLOAT reds[4] = {32 / 255.f, 64 / 255.f, 96 / 255.f,
                                  128 / 255.f};
    for (LONG i = 0; i < 4; i++) {
        D3D12_RECT rectangle = {i % 2, i / 2, i % 2 + 1, i / 2 + 1};
        FLOAT color[4] = {reds[i], 0, 0, 1};
        list->ClearRenderTargetView(target, color, 1, &rectangle);
    }
    view.Texture2D.MipSlice = 1;
    target.ptr += target_step;
    device->CreateRenderTargetView(image, &view, target);
    FLOAT low[4] = {200 / 255.f, 0, 0, 1};
    list->ClearRenderTargetView(target, low, 0, nullptr);
    transition(image, D3D12_RESOURCE_STATE_RENDER_TARGET,
               D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE);
    ID3D12Resource *output = buffer(D3D12_HEAP_TYPE_DEFAULT, 4096,
                                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                                    D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
    ID3D12DescriptorHeap *views =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 1,
                         D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE});
    device->CreateShaderResourceView(
        image, nullptr, views->GetCPUDescriptorHandleForHeapStart());
    list->SetDescriptorHeaps(1, &views);
    list->SetComputeRootSignature(root);
    list->SetPipelineState(pipeline);
    list->SetComputeRootDescriptorTable(
        0, views->GetGPUDescriptorHandleForHeapStart());
    list->SetComputeRootUnorderedAccessView(1, output->GetGPUVirtualAddress());
    list->Dispatch(1, 1, 1);
    read_buffer("min-max", output, D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                count * 4 + 5);
}
