// Tiled resources: buffers, textures, residency feedback and LOD clamps.
static ID3D12Resource *reserved(const D3D12_RESOURCE_DESC &desc,
                                D3D12_RESOURCE_STATES state)
{
    ID3D12Resource *out = nullptr;
    T(device->CreateReservedResource(&desc, state, nullptr,
                                     IID_PPV_ARGS(&out)));
    return out;
}

static ID3D12Heap *tile_pool(D3D12_HEAP_FLAGS flags, UINT tiles)
{
    D3D12_HEAP_DESC desc = {};
    desc.SizeInBytes = tiles * D3D12_TILED_RESOURCE_TILE_SIZE_IN_BYTES;
    desc.Properties.Type = D3D12_HEAP_TYPE_DEFAULT;
    desc.Flags = flags;
    ID3D12Heap *heap = nullptr;
    T(device->CreateHeap(&desc, IID_PPV_ARGS(&heap)));
    return heap;
}

/// Maps `count` tiles from a coordinate to a heap's tiles; a flag of NULL or
/// REUSE_SINGLE_TILE acts as in D3D12.
static void map_tiles(ID3D12Resource *resource,
                      D3D12_TILED_RESOURCE_COORDINATE start, UINT count,
                      ID3D12Heap *heap, UINT offset,
                      D3D12_TILE_RANGE_FLAGS flag = D3D12_TILE_RANGE_FLAG_NONE)
{
    D3D12_TILE_REGION_SIZE size = {};
    size.NumTiles = count;
    queue->UpdateTileMappings(resource, 1, &start, &size, heap, 1, &flag,
                              &offset, &count, D3D12_TILE_MAPPING_FLAG_NONE);
}

/// Tier 2's rules on a reserved buffer: unmapped tiles read zero and drop
/// writes, tiles can alias, and a single tile can back a run.
static void tiled_buffer()
{
    D3D12_ROOT_PARAMETER parameters[3] = {};
    parameters[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV;
    parameters[0].Descriptor = {0, 0};
    parameters[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV;
    parameters[1].Descriptor = {1, 0};
    parameters[2].ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS;
    parameters[2].Constants = {0, 0, 1};
    D3D12_ROOT_SIGNATURE_DESC root_desc = {3, parameters, 0, nullptr,
                                           D3D12_ROOT_SIGNATURE_FLAG_NONE};
    ID3D12RootSignature *root = make_root(root_desc);
    auto cs = compile(R"(
RWByteAddressBuffer tiles : register(u0);
RWByteAddressBuffer output : register(u1);
cbuffer C : register(b0) { uint value; };
[numthreads(1, 1, 1)] void main() {
    if (value != 0) {
        for (uint t = 0; t < 4; t++) tiles.Store(t * 65536 + 16, value & 1 ? value : value + t);
    } else {
        for (uint t = 0; t < 4; t++) output.Store(t * 4, tiles.Load(t * 65536 + 16));
    }
}
)",
                      "cs_5_1");
    ID3D12PipelineState *pipeline = compute_pipeline(root, cs);
    D3D12_RESOURCE_DESC resource = {};
    resource.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER;
    resource.Width = 4 * D3D12_TILED_RESOURCE_TILE_SIZE_IN_BYTES;
    resource.Height = 1;
    resource.DepthOrArraySize = 1;
    resource.MipLevels = 1;
    resource.SampleDesc.Count = 1;
    resource.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
    resource.Flags = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
    ID3D12Resource *tiles =
        reserved(resource, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    ID3D12Resource *other =
        reserved(resource, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    ID3D12Heap *heap = tile_pool(D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS, 8);
    ID3D12Resource *output = buffer(D3D12_HEAP_TYPE_DEFAULT, 4096,
                                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                                    D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
    auto run = [&](const char *name, ID3D12Resource *which, UINT value) {
        list->SetComputeRootSignature(root);
        list->SetPipelineState(pipeline);
        list->SetComputeRootUnorderedAccessView(0,
                                                which->GetGPUVirtualAddress());
        list->SetComputeRootUnorderedAccessView(1,
                                                output->GetGPUVirtualAddress());
        D3D12_RESOURCE_BARRIER barrier = {};
        barrier.Type = D3D12_RESOURCE_BARRIER_TYPE_UAV;
        if (value != 0) {
            list->SetComputeRoot32BitConstant(2, value, 0);
            list->Dispatch(1, 1, 1);
            list->ResourceBarrier(1, &barrier);
            submit();
            list->SetComputeRootSignature(root);
            list->SetPipelineState(pipeline);
            list->SetComputeRootUnorderedAccessView(
                0, which->GetGPUVirtualAddress());
            list->SetComputeRootUnorderedAccessView(
                1, output->GetGPUVirtualAddress());
        }
        list->SetComputeRoot32BitConstant(2, 0, 0);
        list->Dispatch(1, 1, 1);
        list->ResourceBarrier(1, &barrier);
        read_buffer(name, output, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, 4);
    };
    // Tiles 1 and 2 are mapped; 0 and 3 stay unmapped through a write.
    map_tiles(tiles, {1, 0, 0, 0}, 2, heap, 3);
    run("tiled-buffer-partly-mapped", tiles, 0x100);
    // Tile 0 aliases what tile 1 holds, with no new write.
    map_tiles(tiles, {0, 0, 0, 0}, 1, heap, 3);
    run("tiled-buffer-alias", tiles, 0);
    // Tile 1 is unmapped after use: it reads zero and drops a write that the
    // heap would otherwise show through tile 0.
    map_tiles(tiles, {1, 0, 0, 0}, 1, nullptr, 0, D3D12_TILE_RANGE_FLAG_NULL);
    run("tiled-buffer-unmapped", tiles, 0);
    run("tiled-buffer-unmapped-write", tiles, 0x200);
    // One tile behind two.
    map_tiles(tiles, {2, 0, 0, 0}, 2, heap, 5,
              D3D12_TILE_RANGE_FLAG_REUSE_SINGLE_TILE);
    run("tiled-buffer-repeated", tiles, 0x301);
    // Another resource takes the same tiles.
    D3D12_TILED_RESOURCE_COORDINATE from = {0, 0, 0, 0}, to = {0, 0, 0, 0};
    D3D12_TILE_REGION_SIZE four = {};
    four.NumTiles = 4;
    queue->CopyTileMappings(other, &to, tiles, &from, &four,
                            D3D12_TILE_MAPPING_FLAG_NONE);
    run("tiled-buffer-copied-mappings", other, 0);
}

static D3D12_RESOURCE_DESC tiled_image_desc(UINT16 levels)
{
    D3D12_RESOURCE_DESC desc = {};
    desc.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
    desc.Width = desc.Height = 512;
    desc.DepthOrArraySize = 1;
    desc.MipLevels = levels;
    desc.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    desc.SampleDesc.Count = 1;
    desc.Layout = D3D12_TEXTURE_LAYOUT_64KB_UNDEFINED_SWIZZLE;
    desc.Flags = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
    return desc;
}

/// The same on a reserved texture, whose tiles lie in levels, with a packed
/// tail and copies through a buffer.
static void tiled_texture()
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
    auto cs = compile(R"(
RWTexture2D<float4> top : register(u0);
RWTexture2D<float4> packed : register(u1);
RWByteAddressBuffer output : register(u2);
[numthreads(1, 1, 1)] void main() {
    // A pixel in each of tiles (0,0), (1,1) and (2,2), then the packed level.
    output.Store4(0, asuint(top[uint2(5, 5)]));
    output.Store4(16, asuint(top[uint2(133, 133)]));
    output.Store4(32, asuint(top[uint2(261, 261)]));
    output.Store4(48, asuint(packed[uint2(0, 0)]));
}
)",
                      "cs_5_1");
    ID3D12PipelineState *pipeline = compute_pipeline(root, cs);
    D3D12_RESOURCE_DESC desc = tiled_image_desc(10);
    ID3D12Resource *image =
        reserved(desc, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    UINT total = 0, subresources = desc.MipLevels;
    D3D12_PACKED_MIP_INFO packed = {};
    D3D12_TILE_SHAPE shape = {};
    D3D12_SUBRESOURCE_TILING tilings[10] = {};
    device->GetResourceTiling(image, &total, &packed, &shape, &subresources, 0,
                              tilings);
    printf("debug,tiling,%u,%u,%u,%u,%u,%u\n", total, packed.NumStandardMips,
           packed.NumPackedMips, packed.NumTilesForPackedMips,
           shape.WidthInTexels, shape.HeightInTexels);
    ID3D12Heap *heap =
        tile_pool(D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES, 8);
    ID3D12DescriptorHeap *visible =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 2,
                         D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE});
    ID3D12DescriptorHeap *cpu_heap =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 2});
    UINT step = device->GetDescriptorHandleIncrementSize(
        D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    D3D12_UNORDERED_ACCESS_VIEW_DESC view = {};
    view.Format = desc.Format;
    view.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE2D;
    D3D12_CPU_DESCRIPTOR_HANDLE cpu =
        cpu_heap->GetCPUDescriptorHandleForHeapStart();
    device->CreateUnorderedAccessView(image, nullptr, &view, cpu);
    D3D12_CPU_DESCRIPTOR_HANDLE cpu_packed = cpu;
    cpu_packed.ptr += step;
    const UINT smallest = packed.NumPackedMips ? packed.NumStandardMips : 9;
    view.Texture2D.MipSlice = smallest;
    device->CreateUnorderedAccessView(image, nullptr, &view, cpu_packed);
    device->CopyDescriptorsSimple(2,
                                  visible->GetCPUDescriptorHandleForHeapStart(),
                                  cpu, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    D3D12_GPU_DESCRIPTOR_HANDLE gpu =
        visible->GetGPUDescriptorHandleForHeapStart();
    D3D12_GPU_DESCRIPTOR_HANDLE gpu_packed = gpu;
    gpu_packed.ptr += step;
    ID3D12Resource *output = buffer(D3D12_HEAP_TYPE_DEFAULT, 4096,
                                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                                    D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
    auto run = [&](const char *name) {
        list->SetDescriptorHeaps(1, &visible);
        list->SetComputeRootSignature(root);
        list->SetPipelineState(pipeline);
        list->SetComputeRootDescriptorTable(0, gpu);
        list->SetComputeRootUnorderedAccessView(1,
                                                output->GetGPUVirtualAddress());
        list->Dispatch(1, 1, 1);
        D3D12_RESOURCE_BARRIER barrier = {};
        barrier.Type = D3D12_RESOURCE_BARRIER_TYPE_UAV;
        list->ResourceBarrier(1, &barrier);
        read_buffer(name, output, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, 16);
    };
    // Tile (1,1) and tile (2,2) of the top level, and the smallest level.
    map_tiles(image, {1, 1, 0, 0}, 1, heap, 0);
    map_tiles(image, {2, 2, 0, 0}, 1, heap, 1);
    map_tiles(image, {0, 0, 0, smallest}, 1, heap, 2);
    list->SetDescriptorHeaps(1, &visible);
    FLOAT red[4] = {1, 0, 0, 1}, green[4] = {0, 1, 0, 1};
    list->ClearUnorderedAccessViewFloat(gpu, cpu, image, red, 0, nullptr);
    list->ClearUnorderedAccessViewFloat(gpu_packed, cpu_packed, image, green, 0,
                                        nullptr);
    D3D12_RESOURCE_BARRIER barrier = {};
    barrier.Type = D3D12_RESOURCE_BARRIER_TYPE_UAV;
    list->ResourceBarrier(1, &barrier);
    run("tiled-texture-mapped");
    // Unmapped after use.
    map_tiles(image, {1, 1, 0, 0}, 1, nullptr, 0, D3D12_TILE_RANGE_FLAG_NULL);
    run("tiled-texture-unmapped");
    list->SetDescriptorHeaps(1, &visible);
    list->ClearUnorderedAccessViewFloat(gpu, cpu, image, green, 0, nullptr);
    list->ResourceBarrier(1, &barrier);
    submit();
    // That clear reached tile (2,2) only, and the heap tile behind (1,1) kept
    // its red.
    map_tiles(image, {1, 1, 0, 0}, 1, heap, 0);
    run("tiled-texture-remapped");
    // Tile (1,1) now shows what tile (2,2) holds.
    map_tiles(image, {1, 1, 0, 0}, 1, heap, 1);
    run("tiled-texture-alias");
    // A tile through a buffer and back.
    ID3D12Resource *upload = buffer(D3D12_HEAP_TYPE_UPLOAD, 65536,
                                    D3D12_RESOURCE_STATE_GENERIC_READ);
    unsigned *words = nullptr;
    T(upload->Map(0, nullptr, (void **)&words));
    for (UINT i = 0; i < 16384; i++) {
        words[i] = 0xff000000 | i;
    }
    upload->Unmap(0, nullptr);
    D3D12_TILED_RESOURCE_COORDINATE tile = {1, 1, 0, 0};
    D3D12_TILE_REGION_SIZE one = {};
    one.NumTiles = 1;
    transition(image, D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
               D3D12_RESOURCE_STATE_COPY_DEST);
    list->CopyTiles(
        image, &tile, &one, upload, 0,
        D3D12_TILE_COPY_FLAG_LINEAR_BUFFER_TO_SWIZZLED_TILED_RESOURCE);
    transition(image, D3D12_RESOURCE_STATE_COPY_DEST,
               D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    run("tiled-texture-copied-in");
    ID3D12Resource *back =
        buffer(D3D12_HEAP_TYPE_DEFAULT, 65536, D3D12_RESOURCE_STATE_COPY_DEST);
    transition(image, D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
               D3D12_RESOURCE_STATE_COPY_SOURCE);
    list->CopyTiles(
        image, &tile, &one, back, 0,
        D3D12_TILE_COPY_FLAG_SWIZZLED_TILED_RESOURCE_TO_LINEAR_BUFFER);
    transition(image, D3D12_RESOURCE_STATE_COPY_SOURCE,
               D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    read_buffer("tiled-texture-copied-out", back,
                D3D12_RESOURCE_STATE_COPY_DEST, 4);
}

/// Tiled resource feedback and level of detail clamps on a reserved texture,
/// with a tile mapped in the top level and in a level below it.
static void tiled_feedback(DWORD hold_ms)
{
    D3D12_DESCRIPTOR_RANGE range = {D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 1, 0, 0,
                                    0};
    D3D12_ROOT_PARAMETER parameters[2] = {};
    parameters[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
    parameters[0].DescriptorTable = {1, &range};
    parameters[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV;
    parameters[1].Descriptor = {0, 0};
    D3D12_STATIC_SAMPLER_DESC sampler = {};
    sampler.Filter = D3D12_FILTER_MIN_MAG_MIP_POINT;
    sampler.AddressU = sampler.AddressV = sampler.AddressW =
        D3D12_TEXTURE_ADDRESS_MODE_CLAMP;
    sampler.MaxLOD = D3D12_FLOAT32_MAX;
    D3D12_ROOT_SIGNATURE_DESC root_desc = {2, parameters, 1, &sampler,
                                           D3D12_ROOT_SIGNATURE_FLAG_NONE};
    ID3D12RootSignature *root = make_root(root_desc);
    auto cs = compile(R"(
Texture2D<float4> image : register(t0);
SamplerState point_sampler : register(s0);
RWByteAddressBuffer output : register(u0);
[numthreads(1, 1, 1)] void main() {
    uint at = 0;
    uint status;
    // A pixel of each mapped tile, of an unmapped one, and of the next level.
    const float2 places[3] = {float2(133, 133) / 512, float2(5, 5) / 512, float2(70, 70) / 512};
    for (uint n = 0; n < 3; n++) {
        float4 color = image.SampleLevel(point_sampler, places[n], n == 2 ? 1 : 0, int2(0, 0), status);
        output.Store(at, asuint(color.r));
        output.Store(at + 4, CheckAccessFullyMapped(status) ? 1 : 0);
        at += 8;
        color = image.Load(int3(places[n] * 512 / (n == 2 ? 2 : 1), n == 2 ? 1 : 0), int2(0, 0), status);
        output.Store(at, asuint(color.r));
        output.Store(at + 4, CheckAccessFullyMapped(status) ? 1 : 0);
        at += 8;
    }
}
)",
                      "cs_5_1");
    ID3D12PipelineState *pipeline = compute_pipeline(root, cs);
    D3D12_RESOURCE_DESC desc = tiled_image_desc(2);
    ID3D12Resource *image =
        reserved(desc, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    ID3D12Heap *heap =
        tile_pool(D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES, 4);
    map_tiles(image, {1, 1, 0, 0}, 1, heap, 0);
    map_tiles(image, {0, 0, 0, 1}, 1, heap, 1);
    ID3D12DescriptorHeap *visible =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 3,
                         D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE});
    ID3D12DescriptorHeap *cpu_heap =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 2});
    UINT step = device->GetDescriptorHandleIncrementSize(
        D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    D3D12_UNORDERED_ACCESS_VIEW_DESC view = {};
    view.Format = desc.Format;
    view.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE2D;
    D3D12_CPU_DESCRIPTOR_HANDLE cpu =
        cpu_heap->GetCPUDescriptorHandleForHeapStart();
    device->CreateUnorderedAccessView(image, nullptr, &view, cpu);
    D3D12_CPU_DESCRIPTOR_HANDLE cpu_second = cpu;
    cpu_second.ptr += step;
    view.Texture2D.MipSlice = 1;
    device->CreateUnorderedAccessView(image, nullptr, &view, cpu_second);
    D3D12_CPU_DESCRIPTOR_HANDLE to =
        visible->GetCPUDescriptorHandleForHeapStart();
    device->CopyDescriptorsSimple(2, to, cpu,
                                  D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    to.ptr += 2 * step;
    device->CreateShaderResourceView(image, nullptr, to);
    D3D12_GPU_DESCRIPTOR_HANDLE gpu =
        visible->GetGPUDescriptorHandleForHeapStart();
    D3D12_GPU_DESCRIPTOR_HANDLE gpu_second = gpu;
    gpu_second.ptr += step;
    D3D12_GPU_DESCRIPTOR_HANDLE gpu_view = gpu;
    gpu_view.ptr += 2 * step;
    list->SetDescriptorHeaps(1, &visible);
    FLOAT red[4] = {1, 0, 0, 1}, half[4] = {0.5f, 0, 0, 1};
    list->ClearUnorderedAccessViewFloat(gpu, cpu, image, red, 0, nullptr);
    list->ClearUnorderedAccessViewFloat(gpu_second, cpu_second, image, half, 0,
                                        nullptr);
    transition(image, D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
               D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE);
    ID3D12Resource *output = buffer(D3D12_HEAP_TYPE_DEFAULT, 4096,
                                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                                    D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
    list->SetComputeRootSignature(root);
    list->SetPipelineState(pipeline);
    list->SetComputeRootDescriptorTable(0, gpu_view);
    list->SetComputeRootUnorderedAccessView(1, output->GetGPUVirtualAddress());
    list->Dispatch(1, 1, 1);
    read_buffer("tiled-feedback", output, D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                12);
    if (hold_ms != 0) {
        // A saved state keeps the mapped tiles and what they hold.
        printf("holding\n");
        Sleep(hold_ms);
        list->SetDescriptorHeaps(1, &visible);
        list->SetComputeRootSignature(root);
        list->SetPipelineState(pipeline);
        list->SetComputeRootDescriptorTable(0, gpu_view);
        list->SetComputeRootUnorderedAccessView(1,
                                                output->GetGPUVirtualAddress());
        list->Dispatch(1, 1, 1);
        read_buffer("tiled-feedback-held", output,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS, 12);
    }
}

/// Level of detail clamps in a pixel shader, through every level of a texture
/// whose levels each hold their own color.
static void lod_clamps()
{
    D3D12_DESCRIPTOR_RANGE range = {D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 1, 0, 0,
                                    0};
    D3D12_ROOT_PARAMETER parameter = {};
    parameter.ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
    parameter.DescriptorTable = {1, &range};
    D3D12_STATIC_SAMPLER_DESC sampler = {};
    sampler.Filter = D3D12_FILTER_MIN_MAG_MIP_POINT;
    sampler.AddressU = sampler.AddressV = sampler.AddressW =
        D3D12_TEXTURE_ADDRESS_MODE_CLAMP;
    sampler.MaxLOD = D3D12_FLOAT32_MAX;
    D3D12_ROOT_SIGNATURE_DESC root_desc = {1, &parameter, 1, &sampler,
                                           D3D12_ROOT_SIGNATURE_FLAG_NONE};
    ID3D12RootSignature *root = make_root(root_desc);
    auto vs = compile(FULL_VS, "vs_5_1");
    auto ps = compile(R"(
Texture2D<float4> image : register(t0);
SamplerState point_sampler : register(s0);
float4 main(float4 p : SV_Position, float2 uv : TEXCOORD) : SV_Target {
    uint status;
    float a = image.Sample(point_sampler, uv, int2(0, 0), 2.0, status).r;
    float b = image.SampleBias(point_sampler, uv, 0.0, int2(0, 0), 1.0, status).r;
    float c = image.SampleGrad(point_sampler, uv, float2(0, 0), float2(0, 0), int2(0, 0), 3.0, status).r;
    return float4(a, b, c, CheckAccessFullyMapped(status) ? 1 : 0);
}
)",
                      "ps_5_1");
    auto desc = pipeline_desc(root, vs, ps);
    ID3D12PipelineState *pipeline = graphics_pipeline(desc);
    D3D12_HEAP_PROPERTIES heap = {D3D12_HEAP_TYPE_DEFAULT};
    D3D12_RESOURCE_DESC image_desc = {};
    image_desc.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
    image_desc.Width = image_desc.Height = 16;
    image_desc.DepthOrArraySize = 1;
    image_desc.MipLevels = 5;
    image_desc.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    image_desc.SampleDesc.Count = 1;
    image_desc.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
    ID3D12Resource *image = nullptr;
    T(device->CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &image_desc,
                                      D3D12_RESOURCE_STATE_RENDER_TARGET,
                                      nullptr, IID_PPV_ARGS(&image)));
    ID3D12DescriptorHeap *targets =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 5});
    D3D12_CPU_DESCRIPTOR_HANDLE target =
        targets->GetCPUDescriptorHandleForHeapStart();
    UINT step = device->GetDescriptorHandleIncrementSize(
        D3D12_DESCRIPTOR_HEAP_TYPE_RTV);
    for (UINT level = 0; level < 5; level++) {
        D3D12_RENDER_TARGET_VIEW_DESC view = {};
        view.Format = image_desc.Format;
        view.ViewDimension = D3D12_RTV_DIMENSION_TEXTURE2D;
        view.Texture2D.MipSlice = level;
        device->CreateRenderTargetView(image, &view, target);
        FLOAT color[4] = {(level + 1) * 40 / 255.f, 0, 0, 1};
        list->ClearRenderTargetView(target, color, 0, nullptr);
        target.ptr += step;
    }
    transition(image, D3D12_RESOURCE_STATE_RENDER_TARGET,
               D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE);
    ID3D12DescriptorHeap *views =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 1,
                         D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE});
    device->CreateShaderResourceView(
        image, nullptr, views->GetCPUDescriptorHandleForHeapStart());
    Stage s = stage_begin(root, pipeline);
    list->SetDescriptorHeaps(1, &views);
    list->SetGraphicsRootDescriptorTable(
        0, views->GetGPUDescriptorHandleForHeapStart());
    list->DrawInstanced(3, 1, 0, 0);
    read_target("lod-clamps", s.target, D3D12_RESOURCE_STATE_RENDER_TARGET);
}
