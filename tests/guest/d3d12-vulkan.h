// What a Vulkan driver over D3D12 asks for beyond the core.
/// A pipeline state stream, its subobjects aligned as d3dx12 lays them out.
struct Stream {
    alignas(8) unsigned char bytes[1024] = {};
    size_t used = 0;
    template <class T>
    void add(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE type, T value)
    {
        used = (used + 7) & ~size_t(7);
        memcpy(bytes + used, &type, sizeof(type));
        size_t at = (used + sizeof(type) + alignof(T) - 1) & ~(alignof(T) - 1);
        memcpy(bytes + at, &value, sizeof(T));
        used = at + sizeof(T);
    }
    ID3D12PipelineState *create()
    {
        ID3D12Device2 *device2 = nullptr;
        T(device->QueryInterface(IID_PPV_ARGS(&device2)));
        D3D12_PIPELINE_STATE_STREAM_DESC desc = {(used + 7) & ~size_t(7),
                                                 bytes};
        ID3D12PipelineState *out = nullptr;
        T(device2->CreatePipelineState(&desc, IID_PPV_ARGS(&out)));
        device2->Release();
        return out;
    }
};

/// Counts the pixels of a 16x16 RGBA8 target the work so far changed from
/// opaque black, within its `width` by `width` corner.
static unsigned covered(ID3D12Resource *target, UINT width = 16)
{
    ID3D12Resource *staging = buffer(D3D12_HEAP_TYPE_READBACK, 256 * 16,
                                     D3D12_RESOURCE_STATE_COPY_DEST);
    transition(target, D3D12_RESOURCE_STATE_RENDER_TARGET,
               D3D12_RESOURCE_STATE_COPY_SOURCE);
    D3D12_TEXTURE_COPY_LOCATION from = {
        target, D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX};
    D3D12_TEXTURE_COPY_LOCATION to = {staging,
                                      D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT};
    to.PlacedFootprint.Footprint = {DXGI_FORMAT_R8G8B8A8_UNORM, width, width, 1,
                                    256};
    list->CopyTextureRegion(&to, 0, 0, 0, &from, nullptr);
    transition(target, D3D12_RESOURCE_STATE_COPY_SOURCE,
               D3D12_RESOURCE_STATE_RENDER_TARGET);
    submit();
    unsigned *pixels = nullptr, count = 0;
    T(staging->Map(0, nullptr, (void **)&pixels));
    for (UINT y = 0; y < width; y++) {
        for (UINT x = 0; x < width; x++) {
            count += pixels[64 * y + x] != 0xff000000;
        }
    }
    staging->Unmap(0, nullptr);
    staging->Release();
    return count;
}

/// Positions by vertex ID, which a draw's start vertex does not offset: a
/// quad's fan over the left half, two strips about a cut, and vertex 65535,
/// which only a strip without cuts reaches.
static const char *const PLACED_VS = R"(
float4 main(uint id : SV_VertexID) : SV_Position {
    float2 at[10] = {float2(-1, -1), float2(-1, 1), float2(0, 1),
                     float2(0, -1), float2(-1, -1), float2(-1, 1),
                     float2(-0.5, -1), float2(0.5, -1), float2(0.5, 1),
                     float2(1, -1)};
    return float4(id == 65535 ? float2(0, 1) : at[min(id, 9u)], 0.5, 1);
}
)";

/// DDI 0102's Vulkan-compatibility features, where the runtime reports
/// them: options, sample-frequency shading without targets, fans, strip cuts
/// set by the pipeline and the list, independent stencil faces, float and
/// dynamic depth bias, non-normalized and integer-border samplers in a heap
/// of 4000, A4B4G4R4, anisotropic filtering with a point mip, targets of
/// different sizes and narrow quadrilateral lines.
static void vulkan_compat()
{
    D3D12_FEATURE_DATA_D3D12_OPTIONS19 o19 = {};
    if (FAILED(device->CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS19, &o19,
                                           sizeof(o19))) ||
        o19.SupportedSampleCountsWithNoOutputs <= 1) {
        printf("vulkan-compat,none\n");
        return;
    }
    D3D12_FEATURE_DATA_D3D12_OPTIONS14 o14 = {};
    D3D12_FEATURE_DATA_D3D12_OPTIONS15 o15 = {};
    D3D12_FEATURE_DATA_D3D12_OPTIONS16 o16 = {};
    D3D12_FEATURE_DATA_D3D12_OPTIONS17 o17 = {};
    T(device->CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS14, &o14,
                                  sizeof(o14)));
    T(device->CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS15, &o15,
                                  sizeof(o15)));
    T(device->CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS16, &o16,
                                  sizeof(o16)));
    T(device->CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS17, &o17,
                                  sizeof(o17)));
    printf("vulkan-options,%d,%d,%d,%d,%d,%d,%x,%d,%d,%d,%d,%u,%u,%u\n",
           o14.IndependentFrontAndBackStencilRefMaskSupported,
           o15.TriangleFanSupported, o15.DynamicIndexBufferStripCutSupported,
           o16.DynamicDepthBiasSupported,
           o17.NonNormalizedCoordinateSamplersSupported,
           o19.MismatchingOutputDimensionsSupported,
           o19.SupportedSampleCountsWithNoOutputs,
           o19.PointSamplingAddressesNeverRoundUp, o19.RasterizerDesc2Supported,
           o19.NarrowQuadrilateralLinesSupported,
           o19.AnisoFilterWithPointMipSupported,
           o19.MaxSamplerDescriptorHeapSize,
           o19.MaxSamplerDescriptorHeapSizeWithStaticSamplers,
           o19.MaxViewDescriptorHeapSize);
    ID3D12GraphicsCommandList9 *list9 = nullptr;
    T(list->QueryInterface(IID_PPV_ARGS(&list9)));
    D3D12_VIEWPORT viewport = {0, 0, 16, 16, 0, 1};
    D3D12_RECT scissor = {0, 0, 16, 16};

    // Sample-frequency shading at every count with no outputs, and a
    // pixel-frequency shader once a pixel at four, each pixel's samples and
    // invocations counted in a UAV.
    D3D12_ROOT_PARAMETER uav = {};
    uav.ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV;
    ID3D12RootSignature *uav_root =
        make_root({1, &uav, 0, nullptr, D3D12_ROOT_SIGNATURE_FLAG_NONE});
    auto full = compile(FULL_VS, "vs_5_1");
    auto per_sample = compile(R"(
RWByteAddressBuffer o : register(u0);
void main(float4 p : SV_Position, uint s : SV_SampleIndex) {
    uint at = (uint(p.y) * 16 + uint(p.x)) * 8, old;
    o.InterlockedOr(at, 1u << s, old);
    o.InterlockedAdd(at + 4, 1, old);
}
)",
                              "ps_5_1");
    auto per_pixel = compile(R"(
RWByteAddressBuffer o : register(u0);
void main(float4 p : SV_Position, uint mask : SV_Coverage) {
    uint at = (uint(p.y) * 16 + uint(p.x)) * 8, old;
    o.InterlockedOr(at, mask, old);
    o.InterlockedAdd(at + 4, 1, old);
}
)",
                             "ps_5_1");
    for (UINT samples = 2; samples <= 16; samples *= 2) {
        if (!(o19.SupportedSampleCountsWithNoOutputs & samples)) {
            continue;
        }
        UINT count = 1u << (samples == 2   ? 1
                            : samples == 4 ? 2
                            : samples == 8 ? 3
                                           : 4);
        const Shader *shaders[] = {&per_sample, &per_pixel};
        for (const Shader *ps : shaders) {
            auto desc = pipeline_desc(uav_root, full, *ps, count);
            desc.NumRenderTargets = 0;
            desc.RTVFormats[0] = DXGI_FORMAT_UNKNOWN;
            ID3D12PipelineState *pipeline = graphics_pipeline(desc);
            ID3D12Resource *words =
                buffer(D3D12_HEAP_TYPE_DEFAULT, 4096,
                       D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                       D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
            list->OMSetRenderTargets(0, nullptr, FALSE, nullptr);
            list->RSSetViewports(1, &viewport);
            list->RSSetScissorRects(1, &scissor);
            list->SetGraphicsRootSignature(uav_root);
            list->SetPipelineState(pipeline);
            list->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            list->SetGraphicsRootUnorderedAccessView(
                0, words->GetGPUVirtualAddress());
            list->DrawInstanced(3, 1, 0, 0);
            char name[64];
            snprintf(name, sizeof(name), "no-output-%s-%u",
                     ps == &per_sample ? "samples" : "pixels", count);
            // Pixel (5, 5): its mask and invocation count.
            ID3D12Resource *staging = buffer(D3D12_HEAP_TYPE_READBACK, 4096,
                                             D3D12_RESOURCE_STATE_COPY_DEST);
            transition(words, D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                       D3D12_RESOURCE_STATE_COPY_SOURCE);
            list->CopyBufferRegion(staging, 0, words, 0, 4096);
            submit();
            unsigned *data = nullptr;
            T(staging->Map(0, nullptr, (void **)&data));
            printf("%s,%x,%u\n", name, data[(5 * 16 + 5) * 2],
                   data[(5 * 16 + 5) * 2 + 1]);
            staging->Unmap(0, nullptr);
        }
    }

    // A fan over the left half; strips about index 65535 cut by the
    // pipeline, by the list, and not at all.
    D3D12_ROOT_SIGNATURE_DESC empty_desc = {
        0, nullptr, 0, nullptr,
        D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT};
    ID3D12RootSignature *empty = make_root(empty_desc);
    auto placed_vs = compile(PLACED_VS, "vs_5_1");
    auto white = compile(R"(
float4 main() : SV_Target { return float4(1, 1, 1, 1); }
)",
                         "ps_5_1");
    auto plain = pipeline_desc(empty, placed_vs, white);
    ID3D12PipelineState *fan = graphics_pipeline(plain);
    Stage s = stage_begin(empty, fan, 1, D3D_PRIMITIVE_TOPOLOGY_TRIANGLEFAN);
    list->DrawInstanced(4, 1, 0, 0);
    printf("triangle-fan,%u\n", covered(s.target));
    ID3D12Resource *indices =
        buffer(D3D12_HEAP_TYPE_UPLOAD, 256, D3D12_RESOURCE_STATE_GENERIC_READ);
    unsigned short *index = nullptr;
    T(indices->Map(0, nullptr, (void **)&index));
    const unsigned short strip[] = {4, 5, 6, 65535, 7, 8, 9};
    memcpy(index, strip, sizeof(strip));
    indices->Unmap(0, nullptr);
    D3D12_INDEX_BUFFER_VIEW ib = {indices->GetGPUVirtualAddress(),
                                  sizeof(strip), DXGI_FORMAT_R16_UINT};
    auto cut_desc = plain;
    cut_desc.IBStripCutValue = D3D12_INDEX_BUFFER_STRIP_CUT_VALUE_0xFFFF;
    auto dynamic_desc = plain;
    dynamic_desc.Flags =
        D3D12_PIPELINE_STATE_FLAG_DYNAMIC_INDEX_BUFFER_STRIP_CUT;
    ID3D12PipelineState *cut = graphics_pipeline(cut_desc);
    ID3D12PipelineState *dynamic = graphics_pipeline(dynamic_desc);
    unsigned strips[3];
    for (int way = 0; way < 3; way++) {
        Stage t = stage_begin(empty, way == 0 ? cut : dynamic, 1,
                              D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
        list->IASetIndexBuffer(&ib);
        if (way == 1) {
            list9->IASetIndexBufferStripCutValue(
                D3D12_INDEX_BUFFER_STRIP_CUT_VALUE_0xFFFF);
        }
        list->DrawIndexedInstanced(7, 1, 0, 0, 0);
        strips[way] = covered(t.target);
    }
    printf("strip-cut,%u,%u,%u\n", strips[0], strips[1], strips[2]);

    // Front faces keep the low nibble of their reference, back faces the
    // high one, by their own write masks.
    auto faces_vs = compile(R"(
float4 main(uint id : SV_VertexID) : SV_Position {
    float2 at[6] = {float2(-1, -1), float2(-1, 1), float2(0, -1),
                    float2(0, -1), float2(1, 1), float2(1, -1)};
    return float4(at[id].x, at[id].y * (id < 3 ? 1 : -1), 0.5, 1);
}
)",
                            "vs_5_1");
    D3D12_DEPTH_STENCIL_DESC2 faces = {};
    faces.StencilEnable = TRUE;
    faces.FrontFace = {D3D12_STENCIL_OP_KEEP,
                       D3D12_STENCIL_OP_KEEP,
                       D3D12_STENCIL_OP_REPLACE,
                       D3D12_COMPARISON_FUNC_ALWAYS,
                       0xff,
                       0x0f};
    faces.BackFace = faces.FrontFace;
    faces.BackFace.StencilWriteMask = 0xf0;
    D3D12_RASTERIZER_DESC raster = plain.RasterizerState;
    D3D12_RT_FORMAT_ARRAY formats = {{DXGI_FORMAT_R8G8B8A8_UNORM}, 1};
    DXGI_SAMPLE_DESC one = {1, 0};
    Stream stencil;
    stencil.add(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE, empty);
    stencil.add(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VS, faces_vs.bytes);
    stencil.add(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS, white.bytes);
    stencil.add(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER, raster);
    stencil.add(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND, plain.BlendState);
    stencil.add(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_MASK, UINT_MAX);
    stencil.add(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL2, faces);
    stencil.add(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL_FORMAT,
                DXGI_FORMAT_D24_UNORM_S8_UINT);
    stencil.add(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS,
                formats);
    stencil.add(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY,
                D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE);
    stencil.add(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC, one);
    ID3D12PipelineState *stencil_pipeline = stencil.create();
    ID3D12Resource *depth = texture(DXGI_FORMAT_D24_UNORM_S8_UINT, 16,
                                    D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL,
                                    D3D12_RESOURCE_STATE_DEPTH_WRITE);
    ID3D12DescriptorHeap *dsv =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_DSV, 1});
    D3D12_CPU_DESCRIPTOR_HANDLE ds = dsv->GetCPUDescriptorHandleForHeapStart();
    device->CreateDepthStencilView(depth, nullptr, ds);
    Stage f = stage_begin(empty, stencil_pipeline);
    list->ClearDepthStencilView(ds, D3D12_CLEAR_FLAG_STENCIL, 1, 0, 0, nullptr);
    list->OMSetRenderTargets(1, &f.handle, FALSE, &ds);
    list9->OMSetFrontAndBackStencilRef(0x5a, 0xa5);
    list->DrawInstanced(6, 1, 0, 0);
    ID3D12Resource *planes = buffer(D3D12_HEAP_TYPE_READBACK, 256 * 16,
                                    D3D12_RESOURCE_STATE_COPY_DEST);
    transition(depth, D3D12_RESOURCE_STATE_DEPTH_WRITE,
               D3D12_RESOURCE_STATE_COPY_SOURCE);
    D3D12_TEXTURE_COPY_LOCATION plane = {
        depth, D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX};
    plane.SubresourceIndex = 1;
    D3D12_TEXTURE_COPY_LOCATION bytes_at = {
        planes, D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT};
    bytes_at.PlacedFootprint.Footprint = {DXGI_FORMAT_R8_TYPELESS, 16, 16, 1,
                                          256};
    list->CopyTextureRegion(&bytes_at, 0, 0, 0, &plane, nullptr);
    submit();
    unsigned char *stencil_bytes = nullptr;
    T(planes->Map(0, nullptr, (void **)&stencil_bytes));
    printf("stencil-faces,%02x,%02x\n", stencil_bytes[256 * 8 + 3],
           stencil_bytes[256 * 8 + 12]);
    planes->Unmap(0, nullptr);

    // A fractional depth bias, from the pipeline and from the list.
    auto mid_vs = compile(R"(
float4 main(uint id : SV_VertexID) : SV_Position {
    float2 uv = float2((id << 1) & 2, id & 2);
    return float4(uv * float2(2, -2) + float2(-1, 1), 0.5, 1);
}
)",
                          "vs_5_1");
    D3D12_DEPTH_STENCIL_DESC1 always = {};
    always.DepthEnable = TRUE;
    always.DepthWriteMask = D3D12_DEPTH_WRITE_MASK_ALL;
    always.DepthFunc = D3D12_COMPARISON_FUNC_ALWAYS;
    unsigned biased[2];
    for (int way = 0; way < 2; way++) {
        D3D12_RASTERIZER_DESC1 biasing = {};
        biasing.FillMode = D3D12_FILL_MODE_SOLID;
        biasing.CullMode = D3D12_CULL_MODE_NONE;
        biasing.DepthClipEnable = TRUE;
        biasing.DepthBias = way == 0 ? 1000.5f : 0.0f;
        Stream bias;
        bias.add(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE, empty);
        bias.add(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VS, mid_vs.bytes);
        bias.add(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER1, biasing);
        bias.add(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL1, always);
        bias.add(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL_FORMAT,
                 DXGI_FORMAT_D32_FLOAT);
        bias.add(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY,
                 D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE);
        bias.add(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC, one);
        bias.add(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_FLAGS,
                 way == 0 ? D3D12_PIPELINE_STATE_FLAG_NONE
                          : D3D12_PIPELINE_STATE_FLAG_DYNAMIC_DEPTH_BIAS);
        ID3D12PipelineState *pipeline = bias.create();
        ID3D12Resource *target = texture(
            DXGI_FORMAT_D32_FLOAT, 16, D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL,
            D3D12_RESOURCE_STATE_DEPTH_WRITE);
        device->CreateDepthStencilView(target, nullptr, ds);
        list->ClearDepthStencilView(ds, D3D12_CLEAR_FLAG_DEPTH, 1, 0, 0,
                                    nullptr);
        list->OMSetRenderTargets(0, nullptr, FALSE, &ds);
        list->RSSetViewports(1, &viewport);
        list->RSSetScissorRects(1, &scissor);
        list->SetGraphicsRootSignature(empty);
        list->SetPipelineState(pipeline);
        if (way == 1) {
            list9->RSSetDepthBias(1000.5f, 0, 0);
        }
        list->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        list->DrawInstanced(3, 1, 0, 0);
        transition(target, D3D12_RESOURCE_STATE_DEPTH_WRITE,
                   D3D12_RESOURCE_STATE_COPY_SOURCE);
        D3D12_TEXTURE_COPY_LOCATION from = {
            target, D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX};
        bytes_at.PlacedFootprint.Footprint = {DXGI_FORMAT_R32_TYPELESS, 16, 16,
                                              1, 256};
        list->CopyTextureRegion(&bytes_at, 0, 0, 0, &from, nullptr);
        submit();
        unsigned *values = nullptr;
        T(planes->Map(0, nullptr, (void **)&values));
        biased[way] = values[64 * 8 + 8];
        planes->Unmap(0, nullptr);
    }
    printf("depth-bias,%08x,%08x\n", biased[0], biased[1]);
    // The last depth target, whole, to a buffer at an offset and a pitch
    // only its texels align, as Dozen copies depth where the runtime allows.
    D3D12_FEATURE_DATA_D3D12_OPTIONS13 o13 = {};
    T(device->CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS13, &o13,
                                  sizeof(o13)));
    if (o13.UnrestrictedBufferTextureCopyPitchSupported) {
        ID3D12Resource *depth_last = texture(
            DXGI_FORMAT_D32_FLOAT, 16, D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL,
            D3D12_RESOURCE_STATE_DEPTH_WRITE);
        device->CreateDepthStencilView(depth_last, nullptr, ds);
        list->ClearDepthStencilView(ds, D3D12_CLEAR_FLAG_DEPTH, 0.25f, 0, 0,
                                    nullptr);
        transition(depth_last, D3D12_RESOURCE_STATE_DEPTH_WRITE,
                   D3D12_RESOURCE_STATE_COPY_SOURCE);
        D3D12_TEXTURE_COPY_LOCATION from = {
            depth_last, D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX};
        D3D12_TEXTURE_COPY_LOCATION packed_at = {
            planes, D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT};
        packed_at.PlacedFootprint.Offset = 4;
        packed_at.PlacedFootprint.Footprint = {DXGI_FORMAT_R32_TYPELESS, 16, 16,
                                               1, 64};
        list->CopyTextureRegion(&packed_at, 0, 0, 0, &from, nullptr);
        submit();
        unsigned *values = nullptr;
        T(planes->Map(0, nullptr, (void **)&values));
        printf("unrestricted-copy,%08x,%08x\n", values[1],
               values[1 + 16 * 15 + 15]);
        planes->Unmap(0, nullptr);
    }

    // Samplers: non-normalized at the last slot of a heap of 4000 and as a
    // static sampler of root signature 1.2, an integer border, A4B4G4R4
    // loaded and gathered, and an anisotropic filter with a point mip. The
    // runtime takes sampler flags only from shader model 6.7 on; below it
    // the same samplers run without them.
    const bool flagged = model >= D3D_SHADER_MODEL_6_7;
    ID3D12Device11 *device11 = nullptr;
    T(device->QueryInterface(IID_PPV_ARGS(&device11)));
    ID3D12Resource *upload = buffer(D3D12_HEAP_TYPE_UPLOAD, 65536,
                                    D3D12_RESOURCE_STATE_GENERIC_READ);
    unsigned char *staged = nullptr;
    T(upload->Map(0, nullptr, (void **)&staged));
    UINT64 at = 0;
    auto make = [&](DXGI_FORMAT format, UINT width, UINT height, UINT mips,
                    const void *data, UINT bytes) {
        D3D12_RESOURCE_DESC d = {};
        d.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
        d.Width = width;
        d.Height = height;
        d.DepthOrArraySize = 1;
        d.MipLevels = (UINT16)mips;
        d.Format = format;
        d.SampleDesc.Count = 1;
        D3D12_HEAP_PROPERTIES hp = {D3D12_HEAP_TYPE_DEFAULT};
        ID3D12Resource *out = nullptr;
        T(device->CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &d,
                                          D3D12_RESOURCE_STATE_COPY_DEST,
                                          nullptr, IID_PPV_ARGS(&out)));
        const char *texels = (const char *)data;
        for (UINT mip = 0; mip < mips; mip++) {
            UINT w = max(width >> mip, 1u), h = max(height >> mip, 1u);
            for (UINT y = 0; y < h; y++, texels += w * bytes) {
                memcpy(staged + at + 256 * y, texels, w * bytes);
            }
            D3D12_TEXTURE_COPY_LOCATION to = {
                out, D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX};
            to.SubresourceIndex = mip;
            D3D12_TEXTURE_COPY_LOCATION from = {
                upload, D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT};
            from.PlacedFootprint.Offset = at;
            from.PlacedFootprint.Footprint = {format, w, h, 1, 256};
            list->CopyTextureRegion(&to, 0, 0, 0, &from, nullptr);
            at += 4096;
        }
        transition(out, D3D12_RESOURCE_STATE_COPY_DEST,
                   D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE);
        return out;
    };
    const unsigned char ramp_texels[] = {10, 20, 30, 40};
    const unsigned ints_texels[] = {1, 2, 3, 4};
    const unsigned short packed_texels[] = {0x1234, 0xabcd};
    const unsigned char mip_texels[] = {0, 0, 0, 0, 255};
    ID3D12Resource *textures[] = {
        make(DXGI_FORMAT_R8_UNORM, 4, 1, 1, ramp_texels, 1),
        make(DXGI_FORMAT_R32_UINT, 2, 2, 1, ints_texels, 4),
        make(DXGI_FORMAT_A4B4G4R4_UNORM, 2, 1, 1, packed_texels, 2),
        make(DXGI_FORMAT_R8_UNORM, 2, 2, 2, mip_texels, 1),
    };
    upload->Unmap(0, nullptr);
    ID3D12DescriptorHeap *views =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 4,
                         D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE});
    ID3D12DescriptorHeap *samplers =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER, 4000,
                         D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE});
    UINT view_step = device->GetDescriptorHandleIncrementSize(
        D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    UINT sampler_step = device->GetDescriptorHandleIncrementSize(
        D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER);
    for (UINT i = 0; i < 4; i++) {
        D3D12_CPU_DESCRIPTOR_HANDLE h =
            views->GetCPUDescriptorHandleForHeapStart();
        h.ptr += i * view_step;
        device->CreateShaderResourceView(textures[i], nullptr, h);
    }
    auto sampler_at = [&](UINT slot) {
        D3D12_CPU_DESCRIPTOR_HANDLE h =
            samplers->GetCPUDescriptorHandleForHeapStart();
        h.ptr += slot * sampler_step;
        return h;
    };
    D3D12_SAMPLER_DESC2 texels = {};
    texels.Filter = D3D12_FILTER_MIN_MAG_MIP_POINT;
    texels.AddressU = texels.AddressV = texels.AddressW =
        D3D12_TEXTURE_ADDRESS_MODE_CLAMP;
    texels.Flags = flagged ? D3D12_SAMPLER_FLAG_NON_NORMALIZED_COORDINATES
                           : D3D12_SAMPLER_FLAG_NONE;
    device11->CreateSampler2(&texels, sampler_at(3999));
    D3D12_SAMPLER_DESC2 border = {};
    border.Filter = D3D12_FILTER_MIN_MAG_MIP_POINT;
    border.AddressU = border.AddressV = border.AddressW =
        D3D12_TEXTURE_ADDRESS_MODE_BORDER;
    border.UintBorderColor[0] = 7;
    border.UintBorderColor[1] = 8;
    border.UintBorderColor[2] = 9;
    border.UintBorderColor[3] = 10;
    border.MaxLOD = D3D12_FLOAT32_MAX;
    border.Flags = flagged ? D3D12_SAMPLER_FLAG_UINT_BORDER_COLOR
                           : D3D12_SAMPLER_FLAG_NONE;
    device11->CreateSampler2(&border, sampler_at(1));
    D3D12_SAMPLER_DESC2 aniso = {};
    aniso.Filter = D3D12_FILTER_MIN_MAG_ANISOTROPIC_MIP_POINT;
    aniso.AddressU = aniso.AddressV = aniso.AddressW =
        D3D12_TEXTURE_ADDRESS_MODE_CLAMP;
    aniso.MaxAnisotropy = 4;
    aniso.MaxLOD = D3D12_FLOAT32_MAX;
    device11->CreateSampler2(&aniso, sampler_at(2));
    D3D12_DESCRIPTOR_RANGE1 ranges[4] = {
        {D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 4, 0, 0},
        {D3D12_DESCRIPTOR_RANGE_TYPE_SAMPLER, 1, 0, 0},
        {D3D12_DESCRIPTOR_RANGE_TYPE_SAMPLER, 1, 1, 0},
        {D3D12_DESCRIPTOR_RANGE_TYPE_SAMPLER, 1, 2, 0},
    };
    D3D12_ROOT_PARAMETER1 parameters[5] = {};
    for (int i = 0; i < 4; i++) {
        parameters[i].ParameterType =
            D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
        parameters[i].DescriptorTable = {1, &ranges[i]};
    }
    parameters[4].ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV;
    D3D12_STATIC_SAMPLER_DESC1 statics = {};
    statics.Filter = D3D12_FILTER_MIN_MAG_MIP_POINT;
    statics.AddressU = statics.AddressV = statics.AddressW =
        D3D12_TEXTURE_ADDRESS_MODE_CLAMP;
    statics.ShaderRegister = 3;
    statics.Flags = flagged ? D3D12_SAMPLER_FLAG_NON_NORMALIZED_COORDINATES
                            : D3D12_SAMPLER_FLAG_NONE;
    D3D12_VERSIONED_ROOT_SIGNATURE_DESC root_desc = {};
    root_desc.Version = D3D_ROOT_SIGNATURE_VERSION_1_2;
    root_desc.Desc_1_2 = {5, parameters, 1, &statics,
                          D3D12_ROOT_SIGNATURE_FLAG_NONE};
    ID3D12RootSignature *root = make_versioned_root(root_desc);
    auto cs = compile(R"(
Texture2D<float> ramp : register(t0);
Texture2D<uint> ints : register(t1);
Texture2D<float4> packed : register(t2);
Texture2D<float> mips : register(t3);
SamplerState texels : register(s0);
SamplerState border : register(s1);
SamplerState aniso : register(s2);
SamplerState statics : register(s3);
RWByteAddressBuffer o : register(u0);
[numthreads(1, 1, 1)] void main() {
    const float u[4] = {0.5, 2.0, 3.99, 2.5};
    [unroll] for (uint i = 0; i < 4; i++) {
        float2 at = float2(u[i], 0.5);
        o.Store(i * 4, uint(round(ramp.SampleLevel(texels, at, 0) * 255)));
        o.Store(16 + i * 4,
                uint(round(ramp.SampleLevel(statics, at, 0) * 255)));
    }
    o.Store4(32, ints.GatherRed(border, float2(-1, -1)));
    o.Store4(48, uint4(round(packed.Load(int3(0, 0, 0)) * 15)));
    o.Store4(64, uint4(round(packed.GatherRed(border, float2(0.5, 0.5)) * 15)));
    o.Store(80, uint(round(mips.SampleGrad(aniso, float2(0.5, 0.5),
                                           float2(0.75, 0), float2(0, 0.75)) * 255)));
}
)",
                      "cs_5_1");
    ID3D12PipelineState *sampling = compute_pipeline(root, cs);
    ID3D12Resource *results = buffer(
        D3D12_HEAP_TYPE_DEFAULT, 4096, D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
    ID3D12DescriptorHeap *both[] = {views, samplers};
    list->SetDescriptorHeaps(2, both);
    list->SetComputeRootSignature(root);
    list->SetPipelineState(sampling);
    list->SetComputeRootDescriptorTable(
        0, views->GetGPUDescriptorHandleForHeapStart());
    for (UINT i = 0; i < 3; i++) {
        D3D12_GPU_DESCRIPTOR_HANDLE h =
            samplers->GetGPUDescriptorHandleForHeapStart();
        h.ptr += (i == 0 ? 3999 : i) * sampler_step;
        list->SetComputeRootDescriptorTable(1 + i, h);
    }
    list->SetComputeRootUnorderedAccessView(4, results->GetGPUVirtualAddress());
    list->Dispatch(1, 1, 1);
    read_buffer(flagged ? "vulkan-sampling" : "vulkan-sampling-unflagged",
                results, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, 21);

    // Two targets of different sizes, drawn within the smaller.
    auto two = compile(R"(
struct Out { float4 a : SV_Target0; float4 b : SV_Target1; };
Out main() { Out o = {float4(1, 0, 0, 1), float4(0, 1, 0, 1)}; return o; }
)",
                       "ps_5_1");
    auto two_desc = pipeline_desc(empty, full, two);
    two_desc.NumRenderTargets = 2;
    two_desc.RTVFormats[1] = DXGI_FORMAT_R8G8B8A8_UNORM;
    two_desc.BlendState.RenderTarget[1].RenderTargetWriteMask = 15;
    ID3D12PipelineState *two_pipeline = graphics_pipeline(two_desc);
    Stage big = stage_begin(empty, two_pipeline);
    ID3D12Resource *quarter = texture(DXGI_FORMAT_R8G8B8A8_UNORM, 8,
                                      D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                                      D3D12_RESOURCE_STATE_RENDER_TARGET);
    ID3D12DescriptorHeap *rtv =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 1});
    D3D12_CPU_DESCRIPTOR_HANDLE targets[2] = {
        big.handle, rtv->GetCPUDescriptorHandleForHeapStart()};
    device->CreateRenderTargetView(quarter, nullptr, targets[1]);
    FLOAT black[4] = {0, 0, 0, 1};
    list->ClearRenderTargetView(targets[1], black, 0, nullptr);
    list->OMSetRenderTargets(2, targets, FALSE, nullptr);
    D3D12_VIEWPORT eight = {0, 0, 8, 8, 0, 1};
    D3D12_RECT eight_scissor = {0, 0, 8, 8};
    list->RSSetViewports(1, &eight);
    list->RSSetScissorRects(1, &eight_scissor);
    list->DrawInstanced(3, 1, 0, 0);
    unsigned first = covered(big.target);
    printf("mismatched-targets,%u,%u\n", first, covered(quarter, 8));

    // A narrow quadrilateral line across row 7.
    auto line_vs = compile(R"(
float4 main(uint id : SV_VertexID) : SV_Position {
    return float4(id == 0 ? -0.8125 : 0.8125, 0.0625, 0.5, 1);
}
)",
                           "vs_5_1");
    D3D12_RASTERIZER_DESC2 narrow = {};
    narrow.FillMode = D3D12_FILL_MODE_SOLID;
    narrow.CullMode = D3D12_CULL_MODE_NONE;
    narrow.DepthClipEnable = TRUE;
    narrow.LineRasterizationMode =
        o19.NarrowQuadrilateralLinesSupported
            ? D3D12_LINE_RASTERIZATION_MODE_QUADRILATERAL_NARROW
            : D3D12_LINE_RASTERIZATION_MODE_ALIASED;
    Stream lines;
    lines.add(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE, empty);
    lines.add(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VS, line_vs.bytes);
    lines.add(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS, white.bytes);
    lines.add(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER2, narrow);
    lines.add(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND, plain.BlendState);
    lines.add(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_MASK, UINT_MAX);
    lines.add(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS,
              formats);
    lines.add(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY,
              D3D12_PRIMITIVE_TOPOLOGY_TYPE_LINE);
    lines.add(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC, one);
    Stage l =
        stage_begin(empty, lines.create(), 1, D3D_PRIMITIVE_TOPOLOGY_LINELIST);
    list->DrawInstanced(2, 1, 0, 0);
    printf("narrow-line,%u\n", covered(l.target));
    list9->Release();
    device11->Release();
}
