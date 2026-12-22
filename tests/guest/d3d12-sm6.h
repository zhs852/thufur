// Shader model 6: DXIL compiled in the guest, waves, 64-bit atomics, heap
// indexing and view instancing.
/// Shader model 6.6's sampling in compute: a 16x16 texture of five levels,
/// sampled four texels a thread apart, takes level 2, and a sample reads the
/// zeros it was created with.
static void compute_sampling()
{
    D3D12_DESCRIPTOR_RANGE range = {D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 1, 0, 0,
                                    0};
    D3D12_ROOT_PARAMETER parameters[2] = {};
    parameters[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV;
    parameters[0].Descriptor = {0, 0};
    parameters[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
    parameters[1].DescriptorTable = {1, &range};
    D3D12_STATIC_SAMPLER_DESC sampler = {};
    sampler.Filter = D3D12_FILTER_MIN_MAG_MIP_LINEAR;
    sampler.AddressU = sampler.AddressV = sampler.AddressW =
        D3D12_TEXTURE_ADDRESS_MODE_CLAMP;
    sampler.MaxLOD = D3D12_FLOAT32_MAX;
    sampler.ShaderVisibility = D3D12_SHADER_VISIBILITY_ALL;
    D3D12_ROOT_SIGNATURE_DESC root_desc = {2, parameters, 1, &sampler,
                                           D3D12_ROOT_SIGNATURE_FLAG_NONE};
    ID3D12RootSignature *root = make_root(root_desc);
    auto cs = compile(R"(
RWByteAddressBuffer words : register(u0);
Texture2D<float4> image : register(t0);
SamplerState linear_sampler : register(s0);
[numthreads(4, 4, 1)]
void main(uint3 id : SV_GroupThreadID, uint index : SV_GroupIndex) {
    float2 uv = (float2(id.xy) + 0.5f) * 0.25f;
    float lod = image.CalculateLevelOfDetail(linear_sampler, uv);
    float4 sampled = image.Sample(linear_sampler, uv)
        + image.SampleBias(linear_sampler, uv, 1.0f);
    words.Store(4 * index, (abs(lod - 2.0f) < 0.05f ? 1u : 0u)
                | (all(sampled == 0.0f) ? 2u : 0u));
}
)",
                      "cs_5_1");
    ID3D12PipelineState *pipeline = compute_pipeline(root, cs);
    D3D12_HEAP_PROPERTIES local = {D3D12_HEAP_TYPE_DEFAULT};
    D3D12_RESOURCE_DESC shape = {};
    shape.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
    shape.Width = 16;
    shape.Height = 16;
    shape.DepthOrArraySize = 1;
    shape.MipLevels = 5;
    shape.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    shape.SampleDesc.Count = 1;
    ID3D12Resource *image = nullptr;
    T(device->CreateCommittedResource(
        &local, D3D12_HEAP_FLAG_NONE, &shape,
        D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE, nullptr,
        IID_PPV_ARGS(&image)));
    ID3D12DescriptorHeap *heap =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 1,
                         D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE});
    device->CreateShaderResourceView(
        image, nullptr, heap->GetCPUDescriptorHandleForHeapStart());
    ID3D12Resource *out = buffer(D3D12_HEAP_TYPE_DEFAULT, 4096,
                                 D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                                 D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
    list->SetDescriptorHeaps(1, &heap);
    list->SetComputeRootSignature(root);
    list->SetPipelineState(pipeline);
    list->SetComputeRootUnorderedAccessView(0, out->GetGPUVirtualAddress());
    list->SetComputeRootDescriptorTable(
        1, heap->GetGPUDescriptorHandleForHeapStart());
    list->Dispatch(1, 1, 1);
    read_buffer("compute-sampling", out, D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                16);
}

/// Shader model 6.6's 64-bit atomics on typed resources, an R32G32 texture
/// and buffer bound through a descriptor table, and on groupshared memory.
/// Every thread of a group adds to the same words, whose low words carry, and
/// marks the original it saw in a groupshared mask, which ends full when the
/// originals all differ; atomics that change nothing read the results back.
static void typed_atomics()
{
    D3D12_FEATURE_DATA_D3D12_OPTIONS9 options = {};
    T(device->CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS9, &options,
                                  sizeof(options)));
    D3D12_FEATURE_DATA_D3D12_OPTIONS11 heaps = {};
    T(device->CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS11, &heaps,
                                  sizeof(heaps)));
    printf("sm66-atomic-caps,%d,%d,%d\n",
           options.AtomicInt64OnTypedResourceSupported,
           options.AtomicInt64OnGroupSharedSupported,
           heaps.AtomicInt64OnDescriptorHeapResourceSupported);
    if (!options.AtomicInt64OnTypedResourceSupported ||
        !options.AtomicInt64OnGroupSharedSupported ||
        !heaps.AtomicInt64OnDescriptorHeapResourceSupported) {
        return;
    }
    D3D12_DESCRIPTOR_RANGE range = {D3D12_DESCRIPTOR_RANGE_TYPE_UAV, 2, 1, 0,
                                    0};
    D3D12_ROOT_PARAMETER parameters[2] = {};
    parameters[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV;
    parameters[0].Descriptor = {0, 0};
    parameters[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
    parameters[1].DescriptorTable = {1, &range};
    D3D12_ROOT_SIGNATURE_DESC root_desc = {2, parameters, 0, nullptr,
                                           D3D12_ROOT_SIGNATURE_FLAG_NONE};
    ID3D12RootSignature *root = make_root(root_desc);
    auto cs = compile(R"(
RWByteAddressBuffer words : register(u0);
RWTexture2D<uint64_t> image : register(u1);
RWBuffer<uint64_t> elements : register(u2);
groupshared uint64_t values[2];
groupshared uint64_t seen[3];
#define BIT(c, k) ((c) ? 1u << (k) : 0u)
[numthreads(8, 8, 1)]
void main(uint index : SV_GroupIndex) {
    const uint64_t step = 0x180000001ull, all = ~0ull;
    if (index < 3) {
        seen[index] = 0;
    }
    if (index < 2) {
        values[index] = 0;
    }
    GroupMemoryBarrierWithGroupSync();
    uint64_t texel, element, shared_original, ignored;
    InterlockedAdd(image[uint2(1, 2)], step, texel);
    InterlockedMax(image[uint2(3, 3)], (uint64_t(index) << 32) | index, ignored);
    InterlockedAdd(elements[5], step, element);
    InterlockedCompareExchange(elements[6], 0ull, (0xabcull << 32) | (index + 1), ignored);
    InterlockedAdd(values[0], step, shared_original);
    InterlockedCompareExchange(values[1], 0ull, (0xdefull << 32) | (index + 1), ignored);
    uint ok = BIT(texel % step == 0 && element % step == 0 && shared_original % step == 0, 0);
    InterlockedOr(seen[0], 1ull << (texel / step % 64), ignored);
    InterlockedOr(seen[1], 1ull << (element / step % 64), ignored);
    InterlockedOr(seen[2], 1ull << (shared_original / step % 64), ignored);
    AllMemoryBarrierWithGroupSync();
    uint64_t sum, maximum, total, claimed, shared_sum, shared_claimed;
    InterlockedOr(image[uint2(1, 2)], 0ull, sum);
    InterlockedOr(image[uint2(3, 3)], 0ull, maximum);
    InterlockedOr(elements[5], 0ull, total);
    InterlockedOr(elements[6], 0ull, claimed);
    InterlockedOr(values[0], 0ull, shared_sum);
    InterlockedOr(values[1], 0ull, shared_claimed);
    uint passed = ok
        | BIT(sum == 64 * step && seen[0] == all, 1)
        | BIT(maximum == ((63ull << 32) | 63), 2)
        | BIT(total == 64 * step && seen[1] == all, 3)
        | BIT(claimed >> 32 == 0xabc && uint(claimed) - 1 < 64, 4)
        | BIT(shared_sum == 64 * step && seen[2] == all, 5)
        | BIT(shared_claimed >> 32 == 0xdef && uint(shared_claimed) - 1 < 64, 6);
    words.Store(4 * index, passed);
}
)",
                      "cs_5_1");
    ID3D12PipelineState *pipeline = compute_pipeline(root, cs);
    ID3D12Resource *image = texture(DXGI_FORMAT_R32G32_UINT, 8,
                                    D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    ID3D12Resource *pairs = buffer(D3D12_HEAP_TYPE_DEFAULT, 4096,
                                   D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                                   D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
    ID3D12DescriptorHeap *heap =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 2,
                         D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE});
    D3D12_UNORDERED_ACCESS_VIEW_DESC texels = {};
    texels.Format = DXGI_FORMAT_R32G32_UINT;
    texels.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE2D;
    D3D12_CPU_DESCRIPTOR_HANDLE cpu =
        heap->GetCPUDescriptorHandleForHeapStart();
    device->CreateUnorderedAccessView(image, nullptr, &texels, cpu);
    D3D12_UNORDERED_ACCESS_VIEW_DESC typed = {};
    typed.Format = DXGI_FORMAT_R32G32_UINT;
    typed.ViewDimension = D3D12_UAV_DIMENSION_BUFFER;
    typed.Buffer.NumElements = 16;
    cpu.ptr += device->GetDescriptorHandleIncrementSize(
        D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    device->CreateUnorderedAccessView(pairs, nullptr, &typed, cpu);
    ID3D12Resource *out = buffer(D3D12_HEAP_TYPE_DEFAULT, 4096,
                                 D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                                 D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
    list->SetDescriptorHeaps(1, &heap);
    list->SetComputeRootSignature(root);
    list->SetPipelineState(pipeline);
    list->SetComputeRootUnorderedAccessView(0, out->GetGPUVirtualAddress());
    list->SetComputeRootDescriptorTable(
        1, heap->GetGPUDescriptorHandleForHeapStart());
    list->Dispatch(1, 1, 1);
    read_buffer("sm66-typed-atomics", out,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS, 64);
}

/// Shader model 6.6's dynamic resources: every kind of view, and samplers,
/// read through the heaps by an index the shader computes from a root
/// constant. Each thread sets a bit for each check it passes, after the UAV
/// stores of all four threads.
static void heap_indexing()
{
    D3D12_FEATURE_DATA_D3D12_OPTIONS options = {};
    T(device->CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS, &options,
                                  sizeof(options)));
    printf("sm66-heap-caps,%d\n",
           options.ResourceBindingTier >= D3D12_RESOURCE_BINDING_TIER_3);
    if (options.ResourceBindingTier < D3D12_RESOURCE_BINDING_TIER_3) {
        return;
    }
    D3D12_ROOT_PARAMETER1 parameters[2] = {};
    parameters[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV;
    parameters[0].Descriptor = {0, 0};
    parameters[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS;
    parameters[1].Constants = {0, 0, 1};
    D3D12_VERSIONED_ROOT_SIGNATURE_DESC root_desc = {};
    root_desc.Version = D3D_ROOT_SIGNATURE_VERSION_1_1;
    root_desc.Desc_1_1 = {
        2, parameters, 0, nullptr,
        D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED |
            D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED};
    ID3D12RootSignature *root = make_versioned_root(root_desc);
    auto cs = compile(R"(
RWByteAddressBuffer words : register(u0);
cbuffer C : register(b0) { uint base; };
struct Data { uint4 v; };
#define BIT(c, k) ((c) ? 1u << (k) : 0u)
[numthreads(4, 1, 1)]
void main(uint index : SV_GroupIndex) {
    ConstantBuffer<Data> constants = ResourceDescriptorHeap[base];
    ByteAddressBuffer raw = ResourceDescriptorHeap[base + 1];
    StructuredBuffer<uint2> pairs = ResourceDescriptorHeap[base + 2];
    Buffer<uint> typed = ResourceDescriptorHeap[base + 3];
    RWByteAddressBuffer raw_out = ResourceDescriptorHeap[base + 4];
    RWStructuredBuffer<uint> pairs_out = ResourceDescriptorHeap[base + 5];
    RWBuffer<uint> typed_out = ResourceDescriptorHeap[base + 6];
    RWTexture2D<uint> image = ResourceDescriptorHeap[base + 7];
    Texture2D<float4> texels = ResourceDescriptorHeap[NonUniformResourceIndex(base + 8 + index / 8)];
    SamplerState nearest = SamplerDescriptorHeap[base + 1];
    raw_out.Store(index * 4, 100 + index);
    pairs_out[index] = 200 + index;
    typed_out[index] = 300 + index;
    image[uint2(index, 0)] = 400 + index;
    uint ignored;
    InterlockedAdd(image[uint2(0, 1)], 1, ignored);
    DeviceMemoryBarrierWithGroupSync();
    uint next = (index + 1) & 3, size;
    raw.GetDimensions(size);
    uint passed = BIT(constants.v.y == 22, 0)
        | BIT(raw.Load(8) == 7, 1)
        | BIT(all(pairs[1] == uint2(7, 8)), 2)
        | BIT(typed[3] == 8, 3)
        | BIT(raw_out.Load(next * 4) == 100 + next, 4)
        | BIT(pairs_out[next] == 200 + next, 5)
        | BIT(typed_out[next] == 300 + next, 6)
        | BIT(image[uint2(next, 0)] == 400 + next, 7)
        | BIT(image[uint2(0, 1)] == 4, 8)
        | BIT(all(texels.SampleLevel(nearest, float2(0.5, 0.5), 0) == float4(0, 0, 0, 0)), 9)
        | BIT(size == 16, 10);
    words.Store(4 * index, passed);
}
)",
                      "cs_6_6");
    ID3D12PipelineState *pipeline = compute_pipeline(root, cs);
    ID3D12Resource *source =
        buffer(D3D12_HEAP_TYPE_UPLOAD, 4096, D3D12_RESOURCE_STATE_GENERIC_READ);
    UINT *words = nullptr;
    T(source->Map(0, nullptr, (void **)&words));
    const UINT values[] = {5, 6, 7, 8};
    memcpy(words, values, sizeof(values));
    const UINT constant[] = {11, 22, 33, 44};
    memcpy(words + 64, constant, sizeof(constant));
    source->Unmap(0, nullptr);
    ID3D12Resource *target = buffer(D3D12_HEAP_TYPE_DEFAULT, 4096,
                                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                                    D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
    ID3D12Resource *image = texture(DXGI_FORMAT_R32_UINT, 4,
                                    D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    ID3D12Resource *texels =
        texture(DXGI_FORMAT_R8G8B8A8_UNORM, 4, D3D12_RESOURCE_FLAG_NONE,
                D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE);
    ID3D12Resource *out = buffer(D3D12_HEAP_TYPE_DEFAULT, 4096,
                                 D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                                 D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
    // Views from the third descriptor on, which the root constant names.
    ID3D12DescriptorHeap *heap =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 12,
                         D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE});
    UINT step = device->GetDescriptorHandleIncrementSize(
        D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    D3D12_CPU_DESCRIPTOR_HANDLE start =
        heap->GetCPUDescriptorHandleForHeapStart();
    auto at = [&](UINT n) {
        D3D12_CPU_DESCRIPTOR_HANDLE cpu = start;
        cpu.ptr += (2 + n) * step;
        return cpu;
    };
    D3D12_CONSTANT_BUFFER_VIEW_DESC cbv = {source->GetGPUVirtualAddress() + 256,
                                           256};
    device->CreateConstantBufferView(&cbv, at(0));
    D3D12_SHADER_RESOURCE_VIEW_DESC srv = {};
    srv.Shader4ComponentMapping = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING;
    srv.ViewDimension = D3D12_SRV_DIMENSION_BUFFER;
    srv.Format = DXGI_FORMAT_R32_TYPELESS;
    srv.Buffer = {0, 4, 0, D3D12_BUFFER_SRV_FLAG_RAW};
    device->CreateShaderResourceView(source, &srv, at(1));
    srv.Format = DXGI_FORMAT_UNKNOWN;
    srv.Buffer = {0, 2, 8, D3D12_BUFFER_SRV_FLAG_NONE};
    device->CreateShaderResourceView(source, &srv, at(2));
    srv.Format = DXGI_FORMAT_R32_UINT;
    srv.Buffer = {0, 4, 0, D3D12_BUFFER_SRV_FLAG_NONE};
    device->CreateShaderResourceView(source, &srv, at(3));
    D3D12_UNORDERED_ACCESS_VIEW_DESC uav = {};
    uav.ViewDimension = D3D12_UAV_DIMENSION_BUFFER;
    uav.Format = DXGI_FORMAT_R32_TYPELESS;
    uav.Buffer = {0, 4, 0, 0, D3D12_BUFFER_UAV_FLAG_RAW};
    device->CreateUnorderedAccessView(target, nullptr, &uav, at(4));
    uav.Format = DXGI_FORMAT_UNKNOWN;
    uav.Buffer = {16, 4, 4, 0, D3D12_BUFFER_UAV_FLAG_NONE};
    device->CreateUnorderedAccessView(target, nullptr, &uav, at(5));
    uav.Format = DXGI_FORMAT_R32_UINT;
    uav.Buffer = {32, 4, 0, 0, D3D12_BUFFER_UAV_FLAG_NONE};
    device->CreateUnorderedAccessView(target, nullptr, &uav, at(6));
    uav.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE2D;
    uav.Texture2D = {};
    device->CreateUnorderedAccessView(image, nullptr, &uav, at(7));
    srv.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    srv.ViewDimension = D3D12_SRV_DIMENSION_TEXTURE2D;
    srv.Texture2D = {0, 1, 0, 0.0f};
    device->CreateShaderResourceView(texels, &srv, at(8));
    ID3D12DescriptorHeap *samplers =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER, 4,
                         D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE});
    D3D12_SAMPLER_DESC point = {};
    point.Filter = D3D12_FILTER_MIN_MAG_MIP_POINT;
    point.AddressU = point.AddressV = point.AddressW =
        D3D12_TEXTURE_ADDRESS_MODE_CLAMP;
    point.MaxLOD = D3D12_FLOAT32_MAX;
    D3D12_CPU_DESCRIPTOR_HANDLE sampler =
        samplers->GetCPUDescriptorHandleForHeapStart();
    sampler.ptr += 3 * device->GetDescriptorHandleIncrementSize(
                           D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER);
    device->CreateSampler(&point, sampler);
    ID3D12DescriptorHeap *both[] = {heap, samplers};
    list->SetDescriptorHeaps(2, both);
    list->SetComputeRootSignature(root);
    list->SetPipelineState(pipeline);
    list->SetComputeRootUnorderedAccessView(0, out->GetGPUVirtualAddress());
    list->SetComputeRoot32BitConstant(1, 2, 0);
    list->Dispatch(1, 1, 1);
    read_buffer("sm66-heap", out, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, 4);
}

/// Shader model 6's 64-bit integers and wave operations, which need DXIL.
/// The 64-bit words are the values themselves; the wave checks give the same
/// bits at any wave size, each lane setting one for each check it passes.
static void shader_model_6()
{
    D3D12_FEATURE_DATA_D3D12_OPTIONS1 options = {};
    T(device->CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS1, &options,
                                  sizeof(options)));
    printf("sm6-caps,%d,%d\n", options.WaveOps, options.Int64ShaderOps);
    D3D12_FEATURE_DATA_D3D12_OPTIONS4 options4 = {};
    T(device->CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS4, &options4,
                                  sizeof(options4)));
    if (options4.Native16BitShaderOpsSupported &&
        model >= D3D_SHADER_MODEL_6_2) {
        // Native 16-bit values from a constant buffer row of halves and of
        // shorts: f16 rounding, overflow to infinity and denormals, i16
        // wraparound and signed shifts, bit casts, and 16-bit stores of
        // neighbouring threads into shared words, read back by others.
        const UINT halves[2] = {0x40003c00, 0x0003fff0};
        sixteen = true;
        dispatch_words("native16", R"(
RWByteAddressBuffer words : register(u0);
cbuffer C : register(b0) { float16_t2 pair; int16_t2 shorts; };
[numthreads(8, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint i = id.x;
    float16_t a = float16_t(i) * pair.x + pair.y;
    float16_t big = float16_t(2048.0) + pair.x * float16_t(i & 1);
    float16_t over = float16_t(60000.0) * pair.y;
    float16_t tiny = float16_t(6.1e-5) * (pair.x / float16_t(4.0));
    int16_t wrapped = int16_t(i) * int16_t(9000);
    int16_t shifted = shorts.x >> int16_t(2);
    uint16_t logical = uint16_t(shorts.x) >> uint16_t(3);
    words.Store<float16_t>(256 + 2 * i, a + tiny);
    words.Store<int16_t>(272 + 2 * i, wrapped);
    DeviceMemoryBarrierWithGroupSync();
    uint at = 32 * i;
    words.Store(at + 0, asuint16(a) | uint(asuint16(big)) << 16);
    words.Store(at + 4, asuint16(over) | uint(asuint16(tiny)) << 16);
    words.Store(at + 8, uint(int(wrapped)));
    words.Store(at + 12, uint(int(shifted)));
    words.Store(at + 16, uint(logical) | uint(shorts.y < int16_t(0)) << 31);
    words.Store(at + 20, asuint16(words.Load<float16_t>(256 + 2 * (7 - i))));
    words.Store(at + 24, uint(int(words.Load<int16_t>(272 + 2 * (7 - i)))));
    words.Store(at + 28, uint(max(shorts.x, wrapped)) & 0xffff);
}
)",
                       64, halves);
        sixteen = false;
    }
    const UINT key[2] = {0x89abcdef, 0x01234567};
    dispatch_words("int64", R"(
RWByteAddressBuffer words : register(u0);
cbuffer C : register(b0) { uint64_t key; };
groupshared uint64_t shared_values[32];
#define BIT(c, k) ((c) ? 1u << (k) : 0u)
void put(uint at, uint64_t v) { words.Store2(at, uint2(uint(v), uint(v >> 32))); }
[numthreads(32, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint i = id.x;
    uint64_t a = (uint64_t(i + 1) << 37) ^ (key * (i + 3));
    uint64_t b = (key >> (i & 7)) + uint64_t(i) * 0x9e3779b9u + 1;
    int64_t s = int64_t(a) - int64_t(0x7000000000000000ull) * int64_t(i & 3);
    int64_t d = int64_t(int(i) - 31 | 1);
    shared_values[i] = a;
    GroupMemoryBarrierWithGroupSync();
    uint64_t neighbour = shared_values[31 - i];
    uint at = 96 * i;
    put(at + 0, a * b);
    put(at + 8, a / b);
    put(at + 16, a % b);
    put(at + 24, a >> i);
    put(at + 32, a << (i + 20));
    put(at + 40, uint64_t(s >> (i + 17)));
    put(at + 48, uint64_t(s / d));
    put(at + 56, uint64_t(s % d));
    put(at + 64, neighbour + min(a, b) - uint64_t(max(s, int64_t(b))));
    words.Store(at + 72, asuint(float(a)));
    words.Store(at + 76, asuint(float(s)));
    put(at + 80, uint64_t(float(i) * 1.0e17f) + uint64_t(int64_t(-float(i) * 3.0e12f)));
    words.Store(at + 88, countbits(a) | firstbithigh(b) << 8 | firstbitlow(a) << 16
                | BIT(a < b, 24) | BIT(s < int64_t(b), 25) | BIT(a == neighbour, 26));
    uint n = WaveGetLaneCount();
    uint lane = WaveGetLaneIndex();
    uint64_t wide = (uint64_t(lane) << 32) | lane;
    uint64_t last = (uint64_t(n - 1) << 32) | (n - 1);
    uint total = n * (n - 1) / 2;
    uint below = lane * (lane - 1) / 2;
    uint passed = BIT(WaveActiveSum(wide) == ((uint64_t(total) << 32) | total), 0)
        | BIT(WavePrefixSum(wide) == ((uint64_t(below) << 32) | below), 1)
        | BIT(WaveActiveMax(int64_t(wide) - int64_t(1ull << 40))
              == int64_t(last) - int64_t(1ull << 40), 2)
        | BIT(WaveActiveMin(wide) == 0, 3)
        | BIT(WaveReadLaneFirst(wide) == 0 && WaveReadLaneAt(wide, n - 1) == last, 4)
        | BIT(WaveActiveBitXor(wide) == uint64_t(WaveActiveBitXor(lane)) * 0x100000001ull, 5)
        | BIT(WaveActiveAllEqual(key), 6)
        | BIT(WaveActiveProduct(lane == 1 ? 1ull << 33 : 1ull) == 1ull << 33, 7);
    words.Store(at + 92, passed);
}
)",
                   768, key);
    dispatch_words("waves", R"(
RWByteAddressBuffer words : register(u0);
#define BIT(c, k) ((c) ? 1u << (k) : 0u)
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint n = WaveGetLaneCount();
    uint lane = WaveGetLaneIndex();
    uint all = n >= 32 ? 0xffffffffu : (1u << n) - 1;
    uint passed = BIT(WaveActiveSum(1u) == n, 0)
        | BIT(WaveReadLaneAt(lane, n - 1) == n - 1, 1)
        | BIT(WavePrefixCountBits(true) == lane, 2)
        | BIT(WaveActiveCountBits(true) == n, 3)
        | BIT(WaveActiveMax(lane) == n - 1 && WaveActiveMin(lane) == 0, 4)
        | BIT(WaveActiveBallot(lane < 3).x == 7, 5)
        | BIT(WaveReadLaneFirst(lane) == 0 && WaveIsFirstLane() == (lane == 0), 6)
        | BIT(WaveActiveAllEqual(5u) && WaveActiveAnyTrue(lane == 1)
              && !WaveActiveAllTrue(lane == 1), 7)
        | BIT(WavePrefixSum(1u) == lane
              && WavePrefixProduct(lane == 2 ? 3u : 1u) == (lane > 2 ? 3u : 1u), 8)
        | BIT(WaveActiveBitOr(1u << (lane & 31)) == all
              && WaveActiveBitAnd(~(1u << (lane & 31))) == ~all
              && WaveActiveBitXor(lane == 1 ? 6u : 0u) == 6u, 9)
        | BIT(WaveActiveSum(1.5f) == 1.5f * n
              && WaveActiveMin(-float(lane)) == 1.0f - n, 10)
        | BIT(WaveActiveMin(int(lane) - 2) == -2
              && WaveActiveMax(int(lane) - 100) == int(n) - 101, 11);
    if (lane & 1) {
        passed |= BIT(WaveActiveSum(1u) == n / 2 && WaveGetLaneIndex() == lane
                      && WavePrefixCountBits(true) == lane / 2, 12);
    } else {
        passed |= 1u << 12;
    }
    words.Store(4 * id.x, passed);
}
)",
                   64, key);
    if (model < D3D_SHADER_MODEL_6_5) {
        return;
    }
    // Shader model 6.4's packed dot products, 6.5's partitioned wave
    // operations and 6.2's 64-bit buffer access.
    dispatch_words("sm65", R"(
RWByteAddressBuffer words : register(u0);
cbuffer C : register(b0) { uint2 key; };
#define BIT(c, k) ((c) ? 1u << (k) : 0u)
int signed_byte(uint word, uint k) { return int(word << (24 - 8 * k)) >> 24; }
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint n = WaveGetLaneCount();
    uint lane = WaveGetLaneIndex();
    uint a = key.x * (lane + 1), b = key.y ^ (lane * 0x01010101u);
    int signed_dot = int(lane);
    uint unsigned_dot = lane;
    for (uint k = 0; k < 4; k++) {
        signed_dot += signed_byte(a, k) * signed_byte(b, k);
        unsigned_dot += ((a >> 8 * k) & 255) * ((b >> 8 * k) & 255);
    }
    uint group = lane % 3;
    uint4 mask = WaveMatch(group);
    uint expected = 0, below = 0, sum = 0, ors = 0, evens = 0;
    for (uint j = 0; j < n; j++) {
        if (j % 3 == group) {
            expected |= 1u << j;
            if (j < lane) {
                sum += j + 1;
                ors |= 1u << j;
                below++;
                evens += (j & 1) == 0 ? 1 : 0;
            }
        }
    }
    uint64_t wide = (uint64_t(lane + 1) << 32) | 1;
    uint passed = BIT(dot4add_i8packed(a, b, int(lane)) == signed_dot, 0)
        | BIT(dot4add_u8packed(a, b, lane) == unsigned_dot, 1)
        | BIT(all(mask == uint4(expected, 0, 0, 0)), 2)
        | BIT(WaveMatch(uint64_t(group) << 40).x == expected
              && WaveMatch(float(group) * 0.5f).x == expected, 3)
        | BIT(WaveMultiPrefixSum(lane + 1, mask) == sum, 4)
        | BIT(WaveMultiPrefixBitOr(1u << lane, mask) == ors
              && WaveMultiPrefixBitAnd(~(1u << lane), mask) == ~ors
              && WaveMultiPrefixBitXor(1u << lane, mask) == ors, 5)
        | BIT(WaveMultiPrefixProduct(2u, mask) == 1u << below, 6)
        | BIT(WaveMultiPrefixCountBits((lane & 1) == 0, mask) == evens, 7)
        | BIT(WaveMultiPrefixSum(1.5f, mask) == 1.5f * below
              && WaveMultiPrefixProduct(2.0f, mask) == float(1u << below), 8)
        | BIT(WaveMultiPrefixSum(wide, mask) == ((uint64_t(sum) << 32) | below), 9);
    uint at = 256 + 32 * id.x;
    uint64_t4 values = uint64_t4(wide, wide << 3, ~wide, wide * wide);
    words.Store<uint64_t4>(at, values);
    passed |= BIT(all(words.Load<uint64_t4>(at) == values), 10);
    words.Store(4 * id.x, passed);
}
)",
                   64, key);
    if (model < D3D_SHADER_MODEL_6_6) {
        return;
    }
    // Shader model 6.6: 64-bit atomics on a root UAV, whose originals must
    // all differ; float compare-exchange; derivatives and quads of 2x2
    // threads in compute; helper lanes; and packing bytes.
    dispatch_words("sm66", R"(
RWByteAddressBuffer words : register(u0);
cbuffer C : register(b0) { uint2 key; };
#define BIT(c, k) ((c) ? 1u << (k) : 0u)
[numthreads(8, 8, 1)]
void main(uint3 id : SV_GroupThreadID, uint index : SV_GroupIndex) {
    const uint64_t step = 0x180000001ull;
    uint64_t original, ignored;
    words.InterlockedAdd64(256, step, original);
    words.InterlockedMax64(264, (uint64_t(index) << 32) | index, ignored);
    words.InterlockedCompareExchange64(272, 0ull, (0xabcull << 32) | (index + 1), ignored);
    float swapped;
    words.InterlockedCompareExchangeFloatBitwise(280, 0.0f, 1.5f, swapped);
    words.Store<uint64_t>(288 + 8 * index, original);
    DeviceMemoryBarrierWithGroupSync();
    uint same = 0;
    for (uint other = 0; other < 64; other++) {
        same += words.Load<uint64_t>(288 + 8 * other) == original ? 1 : 0;
    }
    float x = float(id.x) * 2.0f + float(id.y) * 10.0f;
    int zero = int(key.y >> 31);
    uint passed = BIT(same == 1 && original % step == 0 && original / step < 64, 0)
        | BIT(words.Load<uint64_t>(256) == 64 * step, 1)
        | BIT(words.Load<uint64_t>(264) == ((63ull << 32) | 63), 2)
        | BIT(words.Load<uint64_t>(272) >> 32 == 0xabc, 3)
        | BIT(asfloat(words.Load(280)) == 1.5f, 4)
        | BIT(ddx(x) == 2.0f && ddy(x) == 10.0f && ddx_coarse(x) == 2.0f
              && ddy_fine(x) == 10.0f, 5)
        | BIT(QuadReadAcrossX(id.x) == (id.x ^ 1) && QuadReadAcrossY(id.y) == (id.y ^ 1), 6)
        | BIT(!IsHelperLane(), 7)
        | BIT(all(unpack_s8s32(pack_clamp_s8(int4(-200, 5, 300, -7) + zero))
                  == int4(-128, 5, 127, -7))
              && (uint)pack_u8(uint4(0x1ff, 2, 3, 4) + zero) == 0x040302ffu
              && all(unpack_u8u32((uint8_t4_packed)(0x80ff0102u + zero))
                     == uint4(2, 1, 0xff, 0x80))
              && (uint)pack_clamp_u8(int4(-3, 300, 7, 255) + zero) == 0xff07ff00u, 8);
    words.Store(4 * index, passed);
}
)",
                   64, key);
    compute_sampling();
    typed_atomics();
    heap_indexing();
}

/// Resources placed in heaps, one copied through a bundle's commands.
/// A pipeline subobject, aligned as a stream lays them out.
template <D3D12_PIPELINE_STATE_SUBOBJECT_TYPE Type, typename Value>
struct alignas(void *) Subobject {
    D3D12_PIPELINE_STATE_SUBOBJECT_TYPE type = Type;
    Value value;
};

/// Two views into the two layers of an array target: view 1's vertices
/// leave the left side and the color says which view drew it, with the mask
/// selecting both. Shader model 6.1 reads SV_ViewID.
static void view_instancing()
{
    D3D12_FEATURE_DATA_D3D12_OPTIONS3 options = {};
    T(device->CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS3, &options,
                                  sizeof(options)));
    printf("view-instancing,%d\n", options.ViewInstancingTier > 0);
    if (options.ViewInstancingTier ==
        D3D12_VIEW_INSTANCING_TIER_NOT_SUPPORTED) {
        return;
    }
    D3D12_ROOT_SIGNATURE_DESC root_desc = {};
    ID3D12RootSignature *root = make_root(root_desc);
    auto vs = compile(R"(
float4 main(uint id : SV_VertexID, uint view : SV_ViewID) : SV_Position {
    float2 p = float2((id << 1) & 2, id & 2) * float2(2, -2) + float2(-1, 1);
    return float4(view == 1 ? p.x + 1 : p.x, p.y, 0, 1);
}
)",
                      "vs_6_1");
    auto ps = compile(R"(
float4 main(float4 p : SV_Position, uint view : SV_ViewID) : SV_Target {
    return float4(view == 0 ? 1 : 0.25, view, 0.5, 1);
}
)",
                      "ps_6_1");
    D3D12_RASTERIZER_DESC raster = {D3D12_FILL_MODE_SOLID,
                                    D3D12_CULL_MODE_NONE};
    raster.DepthClipEnable = TRUE;
    D3D12_DEPTH_STENCIL_DESC depth = {};
    D3D12_RT_FORMAT_ARRAY formats = {{DXGI_FORMAT_R8G8B8A8_UNORM}, 1};
    D3D12_VIEW_INSTANCE_LOCATION locations[2] = {{0, 0}, {0, 1}};
    struct {
        Subobject<D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE,
                  ID3D12RootSignature *>
            root;
        Subobject<D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VS, D3D12_SHADER_BYTECODE>
            vs;
        Subobject<D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS, D3D12_SHADER_BYTECODE>
            ps;
        Subobject<D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER,
                  D3D12_RASTERIZER_DESC>
            raster;
        Subobject<D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL,
                  D3D12_DEPTH_STENCIL_DESC>
            depth;
        Subobject<D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY,
                  D3D12_PRIMITIVE_TOPOLOGY_TYPE>
            topology;
        Subobject<D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS,
                  D3D12_RT_FORMAT_ARRAY>
            formats;
        Subobject<D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VIEW_INSTANCING,
                  D3D12_VIEW_INSTANCING_DESC>
            views;
    } stream = {
        {D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE, root},
        {D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VS, vs.bytes},
        {D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS, ps.bytes},
        {D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER, raster},
        {D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL, depth},
        {D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY,
         D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE},
        {D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS, formats},
        {D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VIEW_INSTANCING,
         {2, locations,
          D3D12_VIEW_INSTANCING_FLAG_ENABLE_VIEW_INSTANCE_MASKING}},
    };
    D3D12_PIPELINE_STATE_STREAM_DESC stream_desc = {sizeof(stream), &stream};
    ID3D12Device2 *device2 = nullptr;
    T(device->QueryInterface(IID_PPV_ARGS(&device2)));
    ID3D12PipelineState *pipeline = nullptr;
    T(device2->CreatePipelineState(&stream_desc, IID_PPV_ARGS(&pipeline)));
    device2->Release();

    D3D12_HEAP_PROPERTIES heap = {D3D12_HEAP_TYPE_DEFAULT};
    D3D12_RESOURCE_DESC desc = {};
    desc.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
    desc.Width = desc.Height = 16;
    desc.DepthOrArraySize = 2;
    desc.MipLevels = 1;
    desc.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    desc.SampleDesc.Count = 1;
    desc.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
    ID3D12Resource *target = nullptr;
    T(device->CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc,
                                      D3D12_RESOURCE_STATE_RENDER_TARGET,
                                      nullptr, IID_PPV_ARGS(&target)));
    ID3D12DescriptorHeap *rtv =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 1});
    D3D12_RENDER_TARGET_VIEW_DESC view = {};
    view.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    view.ViewDimension = D3D12_RTV_DIMENSION_TEXTURE2DARRAY;
    view.Texture2DArray.ArraySize = 2;
    D3D12_CPU_DESCRIPTOR_HANDLE handle =
        rtv->GetCPUDescriptorHandleForHeapStart();
    device->CreateRenderTargetView(target, &view, handle);
    FLOAT black[4] = {0, 0, 0, 1};
    list->ClearRenderTargetView(handle, black, 0, nullptr);
    list->OMSetRenderTargets(1, &handle, FALSE, nullptr);
    D3D12_VIEWPORT viewport = {0, 0, 16, 16, 0, 1};
    D3D12_RECT scissor = {0, 0, 16, 16};
    list->RSSetViewports(1, &viewport);
    list->RSSetScissorRects(1, &scissor);
    list->SetGraphicsRootSignature(root);
    list->SetPipelineState(pipeline);
    list->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    ID3D12GraphicsCommandList1 *list1 = nullptr;
    T(list->QueryInterface(IID_PPV_ARGS(&list1)));
    list1->SetViewInstanceMask(3);
    list->DrawInstanced(3, 1, 0, 0);
    // WARP keeps a list's mask across Reset and applies it to later
    // pipelines without view instancing too, drawing a view per bit: one
    // view, as a draw without view instancing has, is left behind.
    list1->SetViewInstanceMask(1);
    list1->Release();
    read_target("view-instancing-0", target, D3D12_RESOURCE_STATE_RENDER_TARGET,
                0);
    read_target("view-instancing-1", target, D3D12_RESOURCE_STATE_RENDER_TARGET,
                1);
    rtv->Release();
    target->Release();
    pipeline->Release();
}
