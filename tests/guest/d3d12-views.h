// Views, multisampling, queries and depth through one vertex and pixel stage.
struct Stage {
    ID3D12DescriptorHeap *rtv;
    D3D12_CPU_DESCRIPTOR_HANDLE handle;
    ID3D12Resource *target;
};

static Stage stage_begin(
    ID3D12RootSignature *root, ID3D12PipelineState *pipeline, UINT samples = 1,
    D3D_PRIMITIVE_TOPOLOGY topology = D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST)
{
    Stage s;
    s.target = texture(DXGI_FORMAT_R8G8B8A8_UNORM, 16,
                       D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                       D3D12_RESOURCE_STATE_RENDER_TARGET, samples);
    s.rtv = descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 1});
    s.handle = s.rtv->GetCPUDescriptorHandleForHeapStart();
    device->CreateRenderTargetView(s.target, nullptr, s.handle);
    FLOAT black[4] = {0, 0, 0, 1};
    list->ClearRenderTargetView(s.handle, black, 0, nullptr);
    list->OMSetRenderTargets(1, &s.handle, FALSE, nullptr);
    D3D12_VIEWPORT viewport = {0, 0, 16, 16, 0, 1};
    D3D12_RECT scissor = {0, 0, 16, 16};
    list->RSSetViewports(1, &viewport);
    list->RSSetScissorRects(1, &scissor);
    list->SetGraphicsRootSignature(root);
    list->SetPipelineState(pipeline);
    list->IASetPrimitiveTopology(topology);
    return s;
}

/// Raw, structured and typed buffer views in one table.
static void buffer_views()
{
    D3D12_DESCRIPTOR_RANGE range = {D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 3, 0, 0,
                                    0};
    D3D12_ROOT_PARAMETER parameter = {};
    parameter.ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
    parameter.DescriptorTable = {1, &range};
    D3D12_ROOT_SIGNATURE_DESC root_desc = {1, &parameter, 0, nullptr,
                                           D3D12_ROOT_SIGNATURE_FLAG_NONE};
    ID3D12RootSignature *root = make_root(root_desc);
    auto vs = compile(FULL_VS, "vs_5_1");
    auto ps = compile(R"(
ByteAddressBuffer raw : register(t0);
StructuredBuffer<float2> structured : register(t1);
Buffer<float4> typed : register(t2);
float4 main(float4 p : SV_Position, float2 uv : TEXCOORD) : SV_Target {
    return float4(asfloat(raw.Load(4)), structured[1].y, typed[1].z, 1);
}
)",
                      "ps_5_1");
    auto desc = pipeline_desc(root, vs, ps);
    ID3D12PipelineState *pipeline = graphics_pipeline(desc);
    ID3D12Resource *upload =
        buffer(D3D12_HEAP_TYPE_UPLOAD, 4096, D3D12_RESOURCE_STATE_GENERIC_READ);
    float *data = nullptr;
    T(upload->Map(0, nullptr, (void **)&data));
    for (int i = 0; i < 64; i++) {
        data[i] = (i % 4 + 1) * 0.125f;
    }
    upload->Unmap(0, nullptr);
    ID3D12DescriptorHeap *heap =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 3,
                         D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE});
    UINT step = device->GetDescriptorHandleIncrementSize(
        D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    D3D12_CPU_DESCRIPTOR_HANDLE cpu =
        heap->GetCPUDescriptorHandleForHeapStart();
    D3D12_SHADER_RESOURCE_VIEW_DESC srv = {};
    srv.Shader4ComponentMapping = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING;
    srv.ViewDimension = D3D12_SRV_DIMENSION_BUFFER;
    srv.Format = DXGI_FORMAT_R32_TYPELESS;
    srv.Buffer.NumElements = 16;
    srv.Buffer.Flags = D3D12_BUFFER_SRV_FLAG_RAW;
    device->CreateShaderResourceView(upload, &srv, cpu);
    cpu.ptr += step;
    srv.Format = DXGI_FORMAT_UNKNOWN;
    srv.Buffer.StructureByteStride = 8;
    srv.Buffer.Flags = D3D12_BUFFER_SRV_FLAG_NONE;
    device->CreateShaderResourceView(upload, &srv, cpu);
    cpu.ptr += step;
    srv.Format = DXGI_FORMAT_R32G32B32A32_FLOAT;
    srv.Buffer.StructureByteStride = 0;
    device->CreateShaderResourceView(upload, &srv, cpu);
    Stage s = stage_begin(root, pipeline);
    list->SetDescriptorHeaps(1, &heap);
    list->SetGraphicsRootDescriptorTable(
        0, heap->GetGPUDescriptorHandleForHeapStart());
    list->DrawInstanced(3, 1, 0, 0);
    read_target("buffer-views", s.target, D3D12_RESOURCE_STATE_RENDER_TARGET);
}

/// The same direction in a cube and the second cube of an array must
/// read faces six slices apart.
static void image_views()
{
    D3D12_DESCRIPTOR_RANGE ranges[2] = {
        {D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 4, 0, 0, 0},
        {D3D12_DESCRIPTOR_RANGE_TYPE_SAMPLER, 1, 0, 0, 0},
    };
    D3D12_ROOT_PARAMETER parameters[2] = {};
    parameters[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
    parameters[0].DescriptorTable = {1, &ranges[0]};
    parameters[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
    parameters[1].DescriptorTable = {1, &ranges[1]};
    D3D12_ROOT_SIGNATURE_DESC root_desc = {2, parameters, 0, nullptr,
                                           D3D12_ROOT_SIGNATURE_FLAG_NONE};
    ID3D12RootSignature *root = make_root(root_desc);
    auto vs = compile(FULL_VS, "vs_5_1");
    auto ps = compile(R"(
Texture2D chain : register(t0);
Texture2DArray layers : register(t1);
TextureCube cube : register(t2);
TextureCubeArray cubes : register(t3);
SamplerState nearest : register(s0);
float4 main(float4 p : SV_Position, float2 uv : TEXCOORD) : SV_Target {
    float r = chain.SampleLevel(nearest, uv, 1).r;
    float g = layers.SampleLevel(nearest, float3(uv, 1), 0).g;
    float b = cube.SampleLevel(nearest, float3(0, 1, 0), 0).b;
    float a = cubes.SampleLevel(nearest, float4(0, 1, 0, 1), 0).a;
    return float4(r, g, b, a);
}
)",
                      "ps_5_1");
    auto desc = pipeline_desc(root, vs, ps);
    ID3D12PipelineState *pipeline = graphics_pipeline(desc);

    // Each subresource holds its index in every channel, in sixteenths.
    ID3D12Resource *upload = buffer(D3D12_HEAP_TYPE_UPLOAD, 1 << 20,
                                    D3D12_RESOURCE_STATE_GENERIC_READ);
    unsigned char *bytes = nullptr;
    T(upload->Map(0, nullptr, (void **)&bytes));
    UINT64 at = 0;
    auto make = [&](UINT layers_count, UINT mips) {
        D3D12_RESOURCE_DESC d = {};
        d.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
        d.Width = d.Height = 4;
        d.DepthOrArraySize = (UINT16)layers_count;
        d.MipLevels = (UINT16)mips;
        d.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
        d.SampleDesc.Count = 1;
        D3D12_HEAP_PROPERTIES hp = {D3D12_HEAP_TYPE_DEFAULT};
        ID3D12Resource *out = nullptr;
        T(device->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &d,
                                          D3D12_RESOURCE_STATE_COPY_DEST,
                                          nullptr, IID_PPV_ARGS(&out)));
        for (UINT s = 0; s < layers_count * mips; s++) {
            UINT mip = s % mips;
            UINT size = 4 >> mip;
            for (UINT y = 0; y < size; y++) {
                memset(bytes + at + 256 * y, (s + 1) * 16, size * 4);
            }
            D3D12_TEXTURE_COPY_LOCATION to = {
                out, D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX};
            to.SubresourceIndex = s;
            D3D12_TEXTURE_COPY_LOCATION from = {
                upload, D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT};
            from.PlacedFootprint.Offset = at;
            from.PlacedFootprint.Footprint = {DXGI_FORMAT_R8G8B8A8_UNORM, size,
                                              size, 1, 256};
            list->CopyTextureRegion(&to, 0, 0, 0, &from, nullptr);
            at += 1024 + 512;
        }
        transition(out, D3D12_RESOURCE_STATE_COPY_DEST,
                   D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE);
        return out;
    };
    ID3D12Resource *chain = make(1, 3), *layers = make(2, 1),
                   *cube = make(12, 1);
    upload->Unmap(0, nullptr);
    ID3D12DescriptorHeap *heap =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 4,
                         D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE});
    ID3D12DescriptorHeap *samplers =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER, 1,
                         D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE});
    UINT step = device->GetDescriptorHandleIncrementSize(
        D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    D3D12_CPU_DESCRIPTOR_HANDLE cpu =
        heap->GetCPUDescriptorHandleForHeapStart();
    device->CreateShaderResourceView(chain, nullptr, cpu);
    cpu.ptr += step;
    device->CreateShaderResourceView(layers, nullptr, cpu);
    cpu.ptr += step;
    D3D12_SHADER_RESOURCE_VIEW_DESC srv = {};
    srv.Shader4ComponentMapping = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING;
    srv.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    srv.ViewDimension = D3D12_SRV_DIMENSION_TEXTURECUBE;
    srv.TextureCube.MipLevels = 1;
    device->CreateShaderResourceView(cube, &srv, cpu);
    cpu.ptr += step;
    srv.ViewDimension = D3D12_SRV_DIMENSION_TEXTURECUBEARRAY;
    srv.TextureCubeArray = {0, 1, 0, 2, 0};
    device->CreateShaderResourceView(cube, &srv, cpu);
    D3D12_SAMPLER_DESC sampler = {};
    sampler.Filter = D3D12_FILTER_MIN_MAG_MIP_POINT;
    sampler.AddressU = sampler.AddressV = sampler.AddressW =
        D3D12_TEXTURE_ADDRESS_MODE_WRAP;
    sampler.MaxLOD = D3D12_FLOAT32_MAX;
    device->CreateSampler(&sampler,
                          samplers->GetCPUDescriptorHandleForHeapStart());
    Stage s = stage_begin(root, pipeline);
    ID3D12DescriptorHeap *both[] = {heap, samplers};
    list->SetDescriptorHeaps(2, both);
    list->SetGraphicsRootDescriptorTable(
        0, heap->GetGPUDescriptorHandleForHeapStart());
    list->SetGraphicsRootDescriptorTable(
        1, samplers->GetGPUDescriptorHandleForHeapStart());
    list->DrawInstanced(3, 1, 0, 0);
    read_target("image-views", s.target, D3D12_RESOURCE_STATE_RENDER_TARGET);
}

/// A 4x target resolved, and depth read back through its own view.
static void multisample()
{
    D3D12_ROOT_SIGNATURE_DESC root_desc = {0, nullptr, 0, nullptr,
                                           D3D12_ROOT_SIGNATURE_FLAG_NONE};
    ID3D12RootSignature *root = make_root(root_desc);
    auto vs = compile(FULL_VS, "vs_5_1");
    auto ps = compile(
        "float4 main(float4 p : SV_Position, float2 uv : TEXCOORD) : SV_Target { return float4(0.5, 0.25, 1, 1); }",
        "ps_5_1");
    auto desc = pipeline_desc(root, vs, ps, 4);
    ID3D12PipelineState *pipeline = graphics_pipeline(desc);
    Stage s = stage_begin(root, pipeline, 4);
    list->DrawInstanced(3, 1, 0, 0);
    ID3D12Resource *single =
        texture(DXGI_FORMAT_R8G8B8A8_UNORM, 16, D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_RESOLVE_DEST);
    transition(s.target, D3D12_RESOURCE_STATE_RENDER_TARGET,
               D3D12_RESOURCE_STATE_RESOLVE_SOURCE);
    list->ResolveSubresource(single, 0, s.target, 0,
                             DXGI_FORMAT_R8G8B8A8_UNORM);
    read_target("resolve", single, D3D12_RESOURCE_STATE_RESOLVE_DEST);
}

/// Geometry and tessellation stages, reading a root CBV.
static void stages()
{
    // Through a table, as games bind constants to hull and domain shaders.
    D3D12_DESCRIPTOR_RANGE range = {D3D12_DESCRIPTOR_RANGE_TYPE_CBV, 1, 0, 0,
                                    0};
    D3D12_ROOT_PARAMETER parameter = {};
    parameter.ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
    parameter.DescriptorTable = {1, &range};
    D3D12_ROOT_SIGNATURE_DESC root_desc = {1, &parameter, 0, nullptr,
                                           D3D12_ROOT_SIGNATURE_FLAG_NONE};
    ID3D12RootSignature *root = make_root(root_desc);
    auto vs = compile(R"(
cbuffer C : register(b0) { float4 shift; };
float4 main(uint id : SV_VertexID) : POSITION { return float4(float2((id << 1) & 2, id & 2) * float2(2, -2) + float2(-1, 1) + shift.xy, 0, 1); }
)",
                      "vs_5_1");
    auto ps = compile(R"(
cbuffer C : register(b0) { float4 shift; };
float4 main(float4 p : SV_Position) : SV_Target { return float4(shift.zw, 0.5, 1); }
)",
                      "ps_5_1");
    auto gs = compile(R"(
cbuffer C : register(b0) { float4 shift; };
struct V { float4 p : SV_Position; };
[maxvertexcount(3)]
void main(triangle float4 input[3] : POSITION, inout TriangleStream<V> out_stream) {
    for (int i = 0; i < 3; i++) { V v; v.p = input[i] + float4(shift.x * 0, 0, 0, 0); out_stream.Append(v); }
}
)",
                      "gs_5_1");
    auto hs = compile(R"(
cbuffer C : register(b0) { float4 shift; };
struct Patch { float edges[3] : SV_TessFactor; float inside : SV_InsideTessFactor; };
struct V { float4 p : POSITION; };
Patch constants(InputPatch<V, 3> p) { Patch o; o.edges[0] = o.edges[1] = o.edges[2] = 2 + shift.x; o.inside = 2; return o; }
[domain("tri")] [partitioning("integer")] [outputtopology("triangle_cw")] [outputcontrolpoints(3)] [patchconstantfunc("constants")]
V main(InputPatch<V, 3> p, uint i : SV_OutputControlPointID) { return p[i]; }
)",
                      "hs_5_1");
    auto ds = compile(R"(
cbuffer C : register(b0) { float4 shift; };
struct Patch { float edges[3] : SV_TessFactor; float inside : SV_InsideTessFactor; };
struct V { float4 p : POSITION; };
[domain("tri")]
float4 main(Patch patch_data, float3 at : SV_DomainLocation, const OutputPatch<V, 3> p) : SV_Position {
    return p[0].p * at.x + p[1].p * at.y + p[2].p * at.z + float4(shift.x, 0, 0, 0);
}
)",
                      "ds_5_1");
    ID3D12Resource *upload =
        buffer(D3D12_HEAP_TYPE_UPLOAD, 4096, D3D12_RESOURCE_STATE_GENERIC_READ);
    float *data = nullptr;
    T(upload->Map(0, nullptr, (void **)&data));
    data[0] = data[1] = 0;
    data[2] = 0.25f;
    data[3] = 0.75f;
    upload->Unmap(0, nullptr);
    ID3D12DescriptorHeap *heap =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 1,
                         D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE});
    D3D12_CONSTANT_BUFFER_VIEW_DESC constants = {upload->GetGPUVirtualAddress(),
                                                 256};
    device->CreateConstantBufferView(
        &constants, heap->GetCPUDescriptorHandleForHeapStart());
    auto geometry_desc = pipeline_desc(root, vs, ps);
    geometry_desc.GS = gs.bytes;
    ID3D12PipelineState *geometry_pipeline = graphics_pipeline(geometry_desc);
    Stage s = stage_begin(root, geometry_pipeline);
    list->SetDescriptorHeaps(1, &heap);
    list->SetGraphicsRootDescriptorTable(
        0, heap->GetGPUDescriptorHandleForHeapStart());
    list->DrawInstanced(3, 1, 0, 0);
    read_target("geometry", s.target, D3D12_RESOURCE_STATE_RENDER_TARGET);
    auto patch_desc = pipeline_desc(root, vs, ps);
    patch_desc.HS = hs.bytes;
    patch_desc.DS = ds.bytes;
    patch_desc.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_PATCH;
    ID3D12PipelineState *patch_pipeline = graphics_pipeline(patch_desc);
    Stage p = stage_begin(root, patch_pipeline, 1,
                          D3D_PRIMITIVE_TOPOLOGY_3_CONTROL_POINT_PATCHLIST);
    list->SetDescriptorHeaps(1, &heap);
    list->SetGraphicsRootDescriptorTable(
        0, heap->GetGPUDescriptorHandleForHeapStart());
    list->DrawInstanced(3, 1, 0, 0);
    read_target("tessellation", p.target, D3D12_RESOURCE_STATE_RENDER_TARGET);
}

/// Typed buffer UAVs, written and read back through R32_UINT, with a counter.
static void typed_unordered()
{
    D3D12_DESCRIPTOR_RANGE range = {D3D12_DESCRIPTOR_RANGE_TYPE_UAV, 3, 0, 0,
                                    0};
    D3D12_ROOT_PARAMETER parameter = {};
    parameter.ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
    parameter.DescriptorTable = {1, &range};
    D3D12_ROOT_SIGNATURE_DESC root_desc = {1, &parameter, 0, nullptr,
                                           D3D12_ROOT_SIGNATURE_FLAG_NONE};
    ID3D12RootSignature *root = make_root(root_desc);
    auto cs = compile(R"(
RWBuffer<float4> colors : register(u0);
RWBuffer<uint> numbers : register(u1);
RWStructuredBuffer<uint2> counted : register(u2);
[numthreads(1, 1, 1)]
void main() {
    colors[1] = float4(0.25, 0.5, 0.75, 1);
    numbers[1] = numbers[1] + 7;
    uint at = counted.IncrementCounter();
    counted[at] = uint2(at + 1, 0xabc);
}
)",
                      "cs_5_1");
    ID3D12PipelineState *pipeline = compute_pipeline(root, cs);
    ID3D12Resource *memory = buffer(D3D12_HEAP_TYPE_DEFAULT, 8192,
                                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                                    D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
    ID3D12DescriptorHeap *heap =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 3,
                         D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE});
    UINT step = device->GetDescriptorHandleIncrementSize(
        D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    D3D12_CPU_DESCRIPTOR_HANDLE cpu =
        heap->GetCPUDescriptorHandleForHeapStart();
    D3D12_UNORDERED_ACCESS_VIEW_DESC uav = {};
    uav.ViewDimension = D3D12_UAV_DIMENSION_BUFFER;
    uav.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    uav.Buffer.NumElements = 4;
    device->CreateUnorderedAccessView(memory, nullptr, &uav, cpu);
    cpu.ptr += step;
    uav.Format = DXGI_FORMAT_R32_UINT;
    uav.Buffer.FirstElement = 4;
    device->CreateUnorderedAccessView(memory, nullptr, &uav, cpu);
    cpu.ptr += step;
    uav.Format = DXGI_FORMAT_UNKNOWN;
    uav.Buffer.FirstElement = 4;
    uav.Buffer.StructureByteStride = 8;
    uav.Buffer.CounterOffsetInBytes = 4096;
    device->CreateUnorderedAccessView(memory, memory, &uav, cpu);
    list->SetDescriptorHeaps(1, &heap);
    list->SetComputeRootSignature(root);
    list->SetPipelineState(pipeline);
    list->SetComputeRootDescriptorTable(
        0, heap->GetGPUDescriptorHandleForHeapStart());
    list->Dispatch(1, 1, 1);
    read_buffer("typed-uav", memory, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, 12);
}

/// Occlusion counted and reduced to a boolean, a timestamp's order, and a
/// predicate read from a resolved result.
static void queries()
{
    D3D12_ROOT_SIGNATURE_DESC root_desc = {0, nullptr, 0, nullptr,
                                           D3D12_ROOT_SIGNATURE_FLAG_NONE};
    ID3D12RootSignature *root = make_root(root_desc);
    auto vs = compile(FULL_VS, "vs_5_1");
    auto ps = compile(
        "float4 main(float4 p : SV_Position, float2 uv : TEXCOORD) : SV_Target { return float4(0, 0, 1, 1); }",
        "ps_5_1");
    auto desc = pipeline_desc(root, vs, ps);
    ID3D12PipelineState *pipeline = graphics_pipeline(desc);
    D3D12_QUERY_HEAP_DESC occlusion_desc = {D3D12_QUERY_HEAP_TYPE_OCCLUSION, 3};
    D3D12_QUERY_HEAP_DESC time_desc = {D3D12_QUERY_HEAP_TYPE_TIMESTAMP, 2};
    ID3D12QueryHeap *occlusion = nullptr, *times = nullptr;
    T(device->CreateQueryHeap(&occlusion_desc, IID_PPV_ARGS(&occlusion)));
    T(device->CreateQueryHeap(&time_desc, IID_PPV_ARGS(&times)));
    ID3D12Resource *results =
        buffer(D3D12_HEAP_TYPE_READBACK, 4096, D3D12_RESOURCE_STATE_COPY_DEST);
    ID3D12Resource *predicate =
        buffer(D3D12_HEAP_TYPE_DEFAULT, 4096, D3D12_RESOURCE_STATE_COPY_DEST);
    Stage s = stage_begin(root, pipeline);
    list->EndQuery(times, D3D12_QUERY_TYPE_TIMESTAMP, 0);
    list->BeginQuery(occlusion, D3D12_QUERY_TYPE_OCCLUSION, 0);
    list->DrawInstanced(3, 1, 0, 0);
    list->EndQuery(occlusion, D3D12_QUERY_TYPE_OCCLUSION, 0);
    list->BeginQuery(occlusion, D3D12_QUERY_TYPE_BINARY_OCCLUSION, 1);
    list->DrawInstanced(3, 1, 0, 0);
    list->EndQuery(occlusion, D3D12_QUERY_TYPE_BINARY_OCCLUSION, 1);
    list->BeginQuery(occlusion, D3D12_QUERY_TYPE_OCCLUSION, 2);
    list->EndQuery(occlusion, D3D12_QUERY_TYPE_OCCLUSION, 2);
    list->EndQuery(times, D3D12_QUERY_TYPE_TIMESTAMP, 1);
    list->ResolveQueryData(occlusion, D3D12_QUERY_TYPE_OCCLUSION, 0, 1, results,
                           0);
    list->ResolveQueryData(occlusion, D3D12_QUERY_TYPE_BINARY_OCCLUSION, 1, 1,
                           results, 8);
    list->ResolveQueryData(occlusion, D3D12_QUERY_TYPE_OCCLUSION, 2, 1, results,
                           16);
    list->ResolveQueryData(times, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, results,
                           64);
    list->ResolveQueryData(occlusion, D3D12_QUERY_TYPE_OCCLUSION, 0, 1,
                           predicate, 0);
    transition(predicate, D3D12_RESOURCE_STATE_COPY_DEST,
               D3D12_RESOURCE_STATE_PREDICATION);
    // Samples passed, so a draw predicated on nonzero is hidden: only the clear
    // shows.
    FLOAT green[4] = {0, 1, 0, 1};
    list->ClearRenderTargetView(s.handle, green, 0, nullptr);
    list->SetPredication(predicate, 0, D3D12_PREDICATION_OP_NOT_EQUAL_ZERO);
    list->DrawInstanced(3, 1, 0, 0);
    list->SetPredication(nullptr, 0, D3D12_PREDICATION_OP_EQUAL_ZERO);
    read_target("query-predicate", s.target,
                D3D12_RESOURCE_STATE_RENDER_TARGET);
    unsigned long long *data = nullptr;
    T(results->Map(0, nullptr, (void **)&data));
    printf("query-occlusion,%llu,%llu,%llu\n", data[0], data[1], data[2]);
    printf("query-time,%d\n", data[9] >= data[8] && data[8] != 0 ? 1 : 0);
    UINT64 hertz = 0;
    T(queue->GetTimestampFrequency(&hertz));
    printf("query-frequency,%d\n", hertz != 0);
    results->Unmap(0, nullptr);
}

/// A flip-model swap chain shows a solid colour, read by the host's capture.
/// A depth clear by rectangle keeps the draw off half of the target, and a
/// view's component mapping rearranges what it reads.
/// Depth in a typeless resource of the given format, through a typed view.
static void depth_and_mapping(DXGI_FORMAT storage, DXGI_FORMAT format,
                              const char *name)
{
    D3D12_DESCRIPTOR_RANGE range = {D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 1, 0, 0,
                                    0};
    D3D12_ROOT_PARAMETER parameter = {};
    parameter.ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
    parameter.DescriptorTable = {1, &range};
    D3D12_ROOT_SIGNATURE_DESC root_desc = {1, &parameter, 0, nullptr,
                                           D3D12_ROOT_SIGNATURE_FLAG_NONE};
    ID3D12RootSignature *root = make_root(root_desc);
    auto vs = compile(FULL_VS, "vs_5_1");
    auto ps = compile(R"(
Texture2D<float4> image : register(t0);
float4 main(float4 position : SV_Position) : SV_Target {
    return image.Load(int3(0, 0, 0));
}
)",
                      "ps_5_1");
    auto desc = pipeline_desc(root, vs, ps);
    desc.DepthStencilState.DepthEnable = TRUE;
    desc.DepthStencilState.DepthWriteMask = D3D12_DEPTH_WRITE_MASK_ALL;
    desc.DepthStencilState.DepthFunc = D3D12_COMPARISON_FUNC_LESS;
    desc.DSVFormat = format;
    ID3D12PipelineState *pipeline = graphics_pipeline(desc);

    ID3D12Resource *image = texture(DXGI_FORMAT_R8G8B8A8_UNORM, 4,
                                    D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                                    D3D12_RESOURCE_STATE_RENDER_TARGET);
    // A displayable target's heap starts resident like any other, so the
    // app can evict it and bring it back.
    ID3D12Pageable *pageable = image;
    T(device->Evict(1, &pageable));
    T(device->MakeResident(1, &pageable));
    ID3D12DescriptorHeap *rtv =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 1});
    device->CreateRenderTargetView(image, nullptr,
                                   rtv->GetCPUDescriptorHandleForHeapStart());
    FLOAT color[4] = {0.25f, 0.5f, 0.75f, 0.125f};
    list->ClearRenderTargetView(rtv->GetCPUDescriptorHandleForHeapStart(),
                                color, 0, nullptr);
    transition(image, D3D12_RESOURCE_STATE_RENDER_TARGET,
               D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE);
    ID3D12DescriptorHeap *heap =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 1,
                         D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE});
    D3D12_SHADER_RESOURCE_VIEW_DESC srv = {};
    srv.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    srv.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE2D;
    srv.Shader4ComponentMapping = D3D12_ENCODE_SHADER_4_COMPONENT_MAPPING(
        2, 1, D3D12_SHADER_COMPONENT_MAPPING_FORCE_VALUE_0,
        D3D12_SHADER_COMPONENT_MAPPING_FORCE_VALUE_1);
    srv.Texture2D.MipLevels = 1;
    device->CreateShaderResourceView(
        image, &srv, heap->GetCPUDescriptorHandleForHeapStart());

    // Typeless, as games make depth they also sample.
    ID3D12Resource *depth =
        texture(storage, 16, D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL,
                D3D12_RESOURCE_STATE_DEPTH_WRITE);
    ID3D12DescriptorHeap *dsv =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_DSV, 1});
    D3D12_CPU_DESCRIPTOR_HANDLE depth_view =
        dsv->GetCPUDescriptorHandleForHeapStart();
    D3D12_DEPTH_STENCIL_VIEW_DESC typed = {format,
                                           D3D12_DSV_DIMENSION_TEXTURE2D};
    device->CreateDepthStencilView(depth, &typed, depth_view);
    Stage s = stage_begin(root, pipeline);
    list->ClearDepthStencilView(depth_view, D3D12_CLEAR_FLAG_DEPTH, 1, 0, 0,
                                nullptr);
    D3D12_RECT half = {0, 0, 8, 16};
    list->ClearDepthStencilView(depth_view, D3D12_CLEAR_FLAG_DEPTH, 0, 0, 1,
                                &half);
    // The draw tests against a copy, made a plane at a time as OpenGL
    // through the Compatibility Pack copies depth and stencil.
    ID3D12Resource *copy =
        texture(storage, 16, D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL,
                D3D12_RESOURCE_STATE_COPY_DEST);
    transition(depth, D3D12_RESOURCE_STATE_DEPTH_WRITE,
               D3D12_RESOURCE_STATE_COPY_SOURCE);
    UINT planes = format == DXGI_FORMAT_D24_UNORM_S8_UINT ? 2 : 1;
    for (UINT plane = 0; plane < planes; plane++) {
        D3D12_TEXTURE_COPY_LOCATION to = {copy};
        D3D12_TEXTURE_COPY_LOCATION from = {depth};
        to.SubresourceIndex = from.SubresourceIndex = plane;
        list->CopyTextureRegion(&to, 0, 0, 0, &from, nullptr);
    }
    transition(copy, D3D12_RESOURCE_STATE_COPY_DEST,
               D3D12_RESOURCE_STATE_DEPTH_WRITE);
    device->CreateDepthStencilView(copy, &typed, depth_view);
    list->OMSetRenderTargets(1, &s.handle, FALSE, &depth_view);
    list->SetDescriptorHeaps(1, &heap);
    list->SetGraphicsRootDescriptorTable(
        0, heap->GetGPUDescriptorHandleForHeapStart());
    list->DrawInstanced(3, 1, 0, 0);
    read_target(name, s.target, D3D12_RESOURCE_STATE_RENDER_TARGET);
}

/// A texture uploaded by a copy and read through a view of another format,
/// loaded and sampled: an alpha-only glyph cache, or sRGB colors.
static void texture_reads(DXGI_FORMAT storage, DXGI_FORMAT copied,
                          DXGI_FORMAT format, const char *name)
{
    D3D12_DESCRIPTOR_RANGE range = {D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 1, 0, 0,
                                    0};
    D3D12_ROOT_PARAMETER parameter = {};
    parameter.ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
    parameter.DescriptorTable = {1, &range};
    D3D12_STATIC_SAMPLER_DESC point = {};
    point.Filter = D3D12_FILTER_MIN_MAG_MIP_POINT;
    point.AddressU = point.AddressV = point.AddressW =
        D3D12_TEXTURE_ADDRESS_MODE_CLAMP;
    point.MaxLOD = D3D12_FLOAT32_MAX;
    point.ShaderVisibility = D3D12_SHADER_VISIBILITY_ALL;
    ID3D12RootSignature *root =
        make_root({1, &parameter, 1, &point, D3D12_ROOT_SIGNATURE_FLAG_NONE});
    auto vs = compile(FULL_VS, "vs_5_1");
    auto ps = compile(R"(
Texture2D<float4> glyphs : register(t0);
SamplerState nearest : register(s0);
float4 main(float4 position : SV_Position) : SV_Target {
    float4 a = glyphs.Load(int3(1, 0, 0));
    float4 b = glyphs.Sample(nearest, float2(0.625, 0.875));
    return float4(a.a, b.a, a.r, b.g + 0.5);
}
)",
                      "ps_5_1");
    auto desc = pipeline_desc(root, vs, ps);
    ID3D12PipelineState *pipeline = graphics_pipeline(desc);
    ID3D12Resource *upload =
        buffer(D3D12_HEAP_TYPE_UPLOAD, 1024, D3D12_RESOURCE_STATE_GENERIC_READ);
    unsigned char *bytes = nullptr;
    T(upload->Map(0, nullptr, (void **)&bytes));
    for (int i = 0; i < 1024; i++) {
        bytes[i] = (unsigned char)(i * 37 + 11);
    }
    upload->Unmap(0, nullptr);
    ID3D12Resource *glyphs = texture(storage, 4, D3D12_RESOURCE_FLAG_NONE,
                                     D3D12_RESOURCE_STATE_COPY_DEST);
    D3D12_TEXTURE_COPY_LOCATION to = {
        glyphs, D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX};
    D3D12_TEXTURE_COPY_LOCATION from = {
        upload, D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT};
    from.PlacedFootprint.Footprint = {copied, 4, 4, 1, 256};
    list->CopyTextureRegion(&to, 0, 0, 0, &from, nullptr);
    transition(glyphs, D3D12_RESOURCE_STATE_COPY_DEST,
               D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE);
    ID3D12DescriptorHeap *heap =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 1,
                         D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE});
    D3D12_SHADER_RESOURCE_VIEW_DESC view = {};
    view.Format = format;
    view.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE2D;
    view.Shader4ComponentMapping = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING;
    view.Texture2D.MipLevels = 1;
    device->CreateShaderResourceView(
        glyphs, &view, heap->GetCPUDescriptorHandleForHeapStart());
    Stage s = stage_begin(root, pipeline);
    list->SetDescriptorHeaps(1, &heap);
    list->SetGraphicsRootDescriptorTable(
        0, heap->GetGPUDescriptorHandleForHeapStart());
    list->DrawInstanced(3, 1, 0, 0);
    read_target(name, s.target, D3D12_RESOURCE_STATE_RENDER_TARGET);
}

/// A vertex shader reading no input at all, with no input layout, still
/// draws: one point at the center of a pixel.
static void inputless_vertices()
{
    ID3D12RootSignature *root =
        make_root({0, nullptr, 0, nullptr, D3D12_ROOT_SIGNATURE_FLAG_NONE});
    auto vs = compile(R"(
float4 main() : SV_Position { return float4(0.0625, -0.0625, 0, 1); }
)",
                      "vs_5_1");
    auto ps = compile(R"(
float4 main() : SV_Target { return float4(0.25, 0.5, 0.75, 1); }
)",
                      "ps_5_1");
    auto desc = pipeline_desc(root, vs, ps);
    desc.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_POINT;
    ID3D12PipelineState *pipeline = graphics_pipeline(desc);
    Stage s = stage_begin(root, pipeline, 1, D3D_PRIMITIVE_TOPOLOGY_POINTLIST);
    list->DrawInstanced(1, 1, 0, 0);
    read_target("inputless-vertices", s.target,
                D3D12_RESOURCE_STATE_RENDER_TARGET);
}

/// A pixel shader returning early from one branch writes only what that
/// branch wrote.
static void early_return()
{
    ID3D12RootSignature *root =
        make_root({0, nullptr, 0, nullptr, D3D12_ROOT_SIGNATURE_FLAG_NONE});
    auto vs = compile(FULL_VS, "vs_5_1");
    auto ps = compile(R"(
float4 main(float4 p : SV_Position) : SV_Target {
    float4 color = float4(0, 0.5, 0, 1);
    [branch] if (p.x < 8) { return float4(1, 0, 0.25, 1); }
    color.b = p.y / 16;
    return color;
}
)",
                      "ps_5_1");
    auto desc = pipeline_desc(root, vs, ps);
    ID3D12PipelineState *pipeline = graphics_pipeline(desc);
    Stage s = stage_begin(root, pipeline);
    list->DrawInstanced(3, 1, 0, 0);
    read_target("early-return", s.target, D3D12_RESOURCE_STATE_RENDER_TARGET);
}

/// Logic operations on an integer target, keeping to its channels' bits.
static void logic_ops()
{
    ID3D12RootSignature *root =
        make_root({0, nullptr, 0, nullptr, D3D12_ROOT_SIGNATURE_FLAG_NONE});
    auto vs = compile(FULL_VS, "vs_5_1");
    auto ps = compile(R"(
uint4 main(float4 position : SV_Position) : SV_Target {
    return uint4(0xf0, 0x33, 0xaa, 0x0f);
}
)",
                      "ps_5_1");
    const D3D12_LOGIC_OP ops[] = {D3D12_LOGIC_OP_XOR,
                                  D3D12_LOGIC_OP_COPY_INVERTED,
                                  D3D12_LOGIC_OP_NAND, D3D12_LOGIC_OP_SET};
    for (D3D12_LOGIC_OP op : ops) {
        auto desc = pipeline_desc(root, vs, ps);
        desc.BlendState.RenderTarget[0].LogicOpEnable = TRUE;
        desc.BlendState.RenderTarget[0].LogicOp = op;
        desc.RTVFormats[0] = DXGI_FORMAT_R8G8B8A8_UINT;
        ID3D12PipelineState *pipeline = graphics_pipeline(desc);
        ID3D12Resource *target =
            texture(DXGI_FORMAT_R8G8B8A8_UINT, 16,
                    D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                    D3D12_RESOURCE_STATE_RENDER_TARGET);
        ID3D12DescriptorHeap *rtv =
            descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 1});
        D3D12_CPU_DESCRIPTOR_HANDLE handle =
            rtv->GetCPUDescriptorHandleForHeapStart();
        device->CreateRenderTargetView(target, nullptr, handle);
        FLOAT start[4] = {0xcc, 0x55, 0xff, 0x01};
        list->ClearRenderTargetView(handle, start, 0, nullptr);
        list->OMSetRenderTargets(1, &handle, FALSE, nullptr);
        D3D12_VIEWPORT viewport = {0, 0, 16, 16, 0, 1};
        D3D12_RECT scissor = {0, 0, 16, 16};
        list->RSSetViewports(1, &viewport);
        list->RSSetScissorRects(1, &scissor);
        list->SetGraphicsRootSignature(root);
        list->SetPipelineState(pipeline);
        list->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        list->DrawInstanced(3, 1, 0, 0);
        read_target("logic", target, D3D12_RESOURCE_STATE_RENDER_TARGET);
    }
}
