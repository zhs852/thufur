struct SubresourceShape {
    D3D11_RESOURCE_DIMENSION dimension;
    UINT width, height, depth, layers;
    bool cube;
};

static void subresource_bytes(ID3D11DeviceContext *context,
                              ID3D11Resource *image, ID3D11Resource *staging,
                              const SubresourceShape &shape,
                              const UINT expected[24][5][8][16])
{
    context->CopyResource(staging, image);
    for (UINT sub = 0; sub < shape.layers * 4; sub++) {
        UINT mip = sub % 4, height = shape.height >> mip,
             depth = shape.depth >> mip;
        height = height ? height : 1;
        depth = depth ? depth : 1;
        D3D11_MAPPED_SUBRESOURCE map = {};
        require(context->Map(staging, sub, D3D11_MAP_READ, 0, &map));
        for (UINT z = 0; z < depth; z++) {
            for (UINT y = 0; y < height; y++) {
                const auto *row = reinterpret_cast<const UINT *>(
                    static_cast<const BYTE *>(map.pData) + z * map.DepthPitch +
                    y * map.RowPitch);
                for (UINT x = 0; x < (shape.width >> mip); x++) {
                    if (row[x] != expected[sub][z][y][x]) {
                        record("subresource-bytes", sub, row[x],
                               expected[sub][z][y][x], E_FAIL);
                        require(E_FAIL);
                    }
                }
            }
        }
        context->Unmap(staging, sub);
    }
}

static void subresource_sample(ID3D11Device *device,
                               ID3D11DeviceContext *context,
                               ID3D11Resource *image,
                               const SubresourceShape &shape,
                               const UINT expected[24][5][8][16], UINT lod)
{
    bool one = shape.dimension == D3D11_RESOURCE_DIMENSION_TEXTURE1D,
         volume = shape.dimension == D3D11_RESOURCE_DIMENSION_TEXTURE3D;
    UINT count = shape.cube ? 12 : shape.layers > 1 || (volume && !lod) ? 2 : 1;
    const char *type = shape.cube ? "TextureCube"
                       : volume   ? "Texture3D"
                       : one ? shape.layers > 1 ? "Texture1DArray" : "Texture1D"
                             : "Texture2DArray";
    const char *load = volume ? "image.Load(int4(0,0,id,MIP))"
                       : one  ? shape.layers > 1 ? "image.Load(int3(0,id,MIP))"
                                                 : "image.Load(int2(0,MIP))"
                              : "image.Load(int4(0,0,id,MIP))";
    char source[768];
    int size;
    if (shape.cube) {
        size = wsprintfA(
            source,
            "#define MIP %u\n%s<float4> image:register(t0);SamplerState s:register(s0);"
            "float4 ps(float4 p:SV_Position):SV_Target{uint id=(uint)p.x;"
            "float u=(id&1)?.75:-.75;float3 d[6]={float3(1,-u,-u),"
            "float3(-1,-u,u),float3(u,1,u),float3(u,-1,-u),"
            "float3(u,-u,1),float3(-u,-u,-1)};"
            "return image.SampleLevel(s,d[id/2],MIP);}",
            lod, type);
    } else {
        size = wsprintfA(
            source,
            "#define MIP %u\n%s<float4> image:register(t0);"
            "float4 ps(float4 p:SV_Position):SV_Target{uint id=(uint)p.x;return %s;}",
            lod, type, load);
    }
    ID3D11PixelShader *pixel =
        pixel_shader(device, source, size, "ps", "ps_4_0");
    D3D11_SHADER_RESOURCE_VIEW_DESC args = {};
    args.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    if (shape.cube) {
        args.ViewDimension = D3D11_SRV_DIMENSION_TEXTURECUBE;
        args.TextureCube = {1, 3};
    } else if (volume) {
        args.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE3D;
        args.Texture3D = {1, 3};
    } else if (one) {
        args.ViewDimension = shape.layers > 1
                                 ? D3D11_SRV_DIMENSION_TEXTURE1DARRAY
                                 : D3D11_SRV_DIMENSION_TEXTURE1D;
        args.Texture1DArray = {1, 3, shape.layers > 1 ? 1u : 0u,
                               shape.layers > 1 ? 2u : 1u};
    } else {
        args.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE2DARRAY;
        args.Texture2DArray = {1, 3, 1, 2};
    }
    ID3D11ShaderResourceView *view = nullptr;
    require(device->CreateShaderResourceView(image, &args, &view));
    auto [target, rtv, staging] =
        readback_target(device, count, 1, DXGI_FORMAT_R8G8B8A8_UNORM);
    D3D11_SAMPLER_DESC sampling = {};
    sampling.Filter = D3D11_FILTER_MIN_MAG_MIP_POINT;
    sampling.AddressU = sampling.AddressV = sampling.AddressW =
        D3D11_TEXTURE_ADDRESS_CLAMP;
    sampling.ComparisonFunc = D3D11_COMPARISON_NEVER;
    sampling.MaxLOD = D3D11_FLOAT32_MAX;
    ID3D11SamplerState *sampler = nullptr;
    require(device->CreateSamplerState(&sampling, &sampler));
    context->PSSetSamplers(0, 1, &sampler);
    context->PSSetShaderResources(0, 1, &view);
    context->PSSetShader(pixel, nullptr, 0);
    context->OMSetRenderTargets(1, &rtv, nullptr);
    D3D11_VIEWPORT viewport = {0, 0, FLOAT(count), 1, 0, 1};
    context->RSSetViewports(1, &viewport);
    context->Draw(3, 0);
    context->CopyResource(staging, target);
    D3D11_MAPPED_SUBRESOURCE map = {};
    require(context->Map(staging, 0, D3D11_MAP_READ, 0, &map));
    const auto *actual = static_cast<const UINT *>(map.pData);
    for (UINT id = 0; id < count; id++) {
        UINT layer = shape.cube ? id / 2 : shape.layers > 1 ? id + 1 : 0;
        UINT xy = shape.cube && (id & 1) ? (shape.width >> (1 + lod)) - 1 : 0;
        UINT wanted = expected[layer * 4 + 1 + lod][volume ? id : 0][xy][xy];
        if (actual[id] != wanted) {
            record("subresource-sample", id, actual[id], wanted, E_FAIL);
            require(E_FAIL);
        }
    }
    context->Unmap(staging, 0);
    context->OMSetRenderTargets(0, nullptr, nullptr);
    ID3D11ShaderResourceView *empty = nullptr;
    context->PSSetShaderResources(0, 1, &empty);
    pixel->Release();
    sampler->Release();
    view->Release();
    rtv->Release();
    staging->Release();
    target->Release();
}

__declspec(noinline) static void subresource_case(ID3D11Device *device,
                                                  ID3D11DeviceContext *context,
                                                  const SubresourceShape &shape,
                                                  ID3D11PixelShader *solid)
{
    static UINT initial[24][5][8][16];
    D3D11_SUBRESOURCE_DATA data[24] = {};
    for (UINT sub = 0; sub < shape.layers * 4; sub++) {
        data[sub] = {initial[sub], sizeof(initial[0][0][0]),
                     sizeof(initial[0][0])};
        for (UINT z = 0; z < 5; z++) {
            for (UINT y = 0; y < 8; y++) {
                for (UINT x = 0; x < 16; x++) {
                    initial[sub][z][y][x] =
                        0xff203040 + sub * 0x030507 + z * 0x010203 + y * 13 + x;
                }
            }
        }
    }
    ID3D11Resource *images[3] = {};
    for (UINT i = 0; i < 3; i++) {
        D3D11_USAGE usage = i == 1   ? D3D11_USAGE_STAGING
                            : i == 2 ? D3D11_USAGE_IMMUTABLE
                                     : D3D11_USAGE_DEFAULT;
        UINT bind = i == 1 ? 0
                           : D3D11_BIND_SHADER_RESOURCE |
                                 (i == 0 ? D3D11_BIND_RENDER_TARGET : 0);
        UINT cpu = i == 1 ? D3D11_CPU_ACCESS_READ | D3D11_CPU_ACCESS_WRITE : 0;
        const auto *input = i == 1 ? nullptr : data;
        if (shape.dimension == D3D11_RESOURCE_DIMENSION_TEXTURE1D) {
            D3D11_TEXTURE1D_DESC desc = {
                shape.width, 4,    shape.layers, DXGI_FORMAT_R8G8B8A8_UNORM,
                usage,       bind, cpu,          0};
            ID3D11Texture1D *image = nullptr;
            require(device->CreateTexture1D(&desc, input, &image));
            images[i] = image;
        } else if (shape.dimension == D3D11_RESOURCE_DIMENSION_TEXTURE3D) {
            D3D11_TEXTURE3D_DESC desc = {shape.width,
                                         shape.height,
                                         shape.depth,
                                         4,
                                         DXGI_FORMAT_R8G8B8A8_UNORM,
                                         usage,
                                         bind,
                                         cpu,
                                         0};
            ID3D11Texture3D *image = nullptr;
            require(device->CreateTexture3D(&desc, input, &image));
            images[i] = image;
        } else {
            D3D11_TEXTURE2D_DESC desc = {};
            desc.Width = shape.width;
            desc.Height = shape.height;
            desc.MipLevels = 4;
            desc.ArraySize = shape.layers;
            desc.SampleDesc.Count = 1;
            desc.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
            desc.Usage = usage;
            desc.BindFlags = bind;
            desc.CPUAccessFlags = cpu;
            desc.MiscFlags =
                shape.cube && i != 1 ? D3D11_RESOURCE_MISC_TEXTURECUBE : 0;
            ID3D11Texture2D *image = nullptr;
            require(device->CreateTexture2D(&desc, input, &image));
            images[i] = image;
        }
    }
    subresource_bytes(context, images[0], images[1], shape, initial);
    subresource_bytes(context, images[2], images[1], shape, initial);
    UINT last = shape.layers * 4 - 1;
    D3D11_MAPPED_SUBRESOURCE firstMap = {}, lastMap = {};
    require(context->Map(images[1], 0, D3D11_MAP_READ_WRITE, 0, &firstMap));
    *static_cast<UINT *>(firstMap.pData) = initial[0][0][0][0] = 0xff345678;
    require(context->Map(images[1], last, D3D11_MAP_READ_WRITE, 0, &lastMap));
    require(*static_cast<const UINT *>(firstMap.pData) == initial[0][0][0][0]
                ? S_OK
                : E_FAIL);
    *static_cast<UINT *>(lastMap.pData) = initial[last][0][0][0] = 0xff876543;
    context->Unmap(images[1], 0);
    context->Unmap(images[1], last);
    context->CopyResource(images[0], images[1]);
    subresource_bytes(context, images[0], images[1], shape, initial);
    UINT layer = shape.layers > 1 ? 1 : 0;
    UINT count = shape.layers > 1 ? 2 : 1;
    D3D11_RENDER_TARGET_VIEW_DESC args = {};
    args.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    if (shape.dimension == D3D11_RESOURCE_DIMENSION_TEXTURE1D) {
        args.ViewDimension = shape.layers > 1
                                 ? D3D11_RTV_DIMENSION_TEXTURE1DARRAY
                                 : D3D11_RTV_DIMENSION_TEXTURE1D;
        args.Texture1DArray = {1, layer, count};
    } else if (shape.dimension == D3D11_RESOURCE_DIMENSION_TEXTURE3D) {
        args.ViewDimension = D3D11_RTV_DIMENSION_TEXTURE3D;
        args.Texture3D = {1, 1, 1};
    } else {
        args.ViewDimension = D3D11_RTV_DIMENSION_TEXTURE2DARRAY;
        args.Texture2DArray = {1, layer, count};
    }
    ID3D11RenderTargetView *view = nullptr;
    require(device->CreateRenderTargetView(images[0], &args, &view));
    const FLOAT green[] = {0, 1, 0, 1};
    context->ClearRenderTargetView(view, green);
    context->OMSetRenderTargets(1, &view, nullptr);
    D3D11_VIEWPORT viewport = {0,
                               0,
                               FLOAT(shape.width >> 1),
                               FLOAT(shape.height > 1 ? shape.height >> 1 : 1),
                               0,
                               1};
    context->RSSetViewports(1, &viewport);
    context->PSSetShader(solid, nullptr, 0);
    context->Draw(3, 0);
    context->OMSetRenderTargets(0, nullptr, nullptr);
    for (UINT selected = 0; selected < count; selected++) {
        UINT sub = (layer + selected) * 4 + 1;
        UINT z = shape.depth > 1 ? 1 : 0;
        for (UINT y = 0; y < (shape.height > 1 ? shape.height >> 1 : 1u); y++) {
            for (UINT x = 0; x < (shape.width >> 1); x++) {
                initial[sub][z][y][x] = selected ? 0xff00ff00 : 0xffff0000;
            }
        }
    }
    subresource_bytes(context, images[0], images[1], shape, initial);
    subresource_sample(device, context, images[0], shape, initial, 0);
    subresource_sample(device, context, images[0], shape, initial, 2);
    D3D11_BOX box = {1, 0, 0, 2, 1, 1};
    UINT sub = layer * 4 + 2;
    // Retire and reuse the same upload layout with distinct bytes. Every mip,
    // layer and untouched texel must survive each partial update.
    for (UINT pass = 0; pass < 4; pass++) {
        UINT update = 0xffabcdef + pass;
        context->UpdateSubresource(images[0], sub, &box, &update, 4, 4);
        initial[sub][0][0][1] = update;
        subresource_bytes(context, images[0], images[1], shape, initial);
    }
    context->CopySubresourceRegion(images[0], 0, 2, 0, 0, images[2], 0, &box);
    initial[0][0][0][2] = 0xff203041;
    subresource_bytes(context, images[0], images[1], shape, initial);
    view->Release();
    for (auto *image : images) {
        image->Release();
    }
    record("subresources-complete", shape.dimension, shape.layers, shape.depth,
           S_OK);
}

static void subresource_depth(ID3D11Device *device,
                              ID3D11DeviceContext *context,
                              const SubresourceShape &shape)
{
    static const UINT16 zeros[8][16] = {};
    D3D11_SUBRESOURCE_DATA data[24];
    for (auto &sub : data) {
        sub = {zeros, sizeof(zeros[0]), sizeof(zeros)};
    }
    ID3D11Resource *images[2] = {};
    bool one = shape.dimension == D3D11_RESOURCE_DIMENSION_TEXTURE1D;
    for (UINT i = 0; i < 2; i++) {
        D3D11_USAGE usage = i ? D3D11_USAGE_STAGING : D3D11_USAGE_DEFAULT;
        UINT bind = i ? 0 : D3D11_BIND_DEPTH_STENCIL;
        UINT cpu = i ? D3D11_CPU_ACCESS_READ : 0;
        if (one) {
            D3D11_TEXTURE1D_DESC desc = {
                shape.width, 4,    shape.layers, DXGI_FORMAT_D16_UNORM,
                usage,       bind, cpu,          0};
            ID3D11Texture1D *image = nullptr;
            require(device->CreateTexture1D(&desc, i ? nullptr : data, &image));
            images[i] = image;
        } else {
            D3D11_TEXTURE2D_DESC desc = {};
            desc.Width = shape.width;
            desc.Height = shape.height;
            desc.MipLevels = 4;
            desc.ArraySize = shape.layers;
            desc.SampleDesc.Count = 1;
            desc.Format = DXGI_FORMAT_D16_UNORM;
            desc.Usage = usage;
            desc.BindFlags = bind;
            desc.CPUAccessFlags = cpu;
            desc.MiscFlags =
                shape.cube && !i ? D3D11_RESOURCE_MISC_TEXTURECUBE : 0;
            ID3D11Texture2D *image = nullptr;
            require(device->CreateTexture2D(&desc, i ? nullptr : data, &image));
            images[i] = image;
        }
    }
    D3D11_DEPTH_STENCIL_VIEW_DESC args = {};
    args.Format = DXGI_FORMAT_D16_UNORM;
    UINT first = shape.layers > 1 ? 1 : 0, count = shape.layers > 1 ? 2 : 1;
    if (one) {
        args.ViewDimension = shape.layers > 1
                                 ? D3D11_DSV_DIMENSION_TEXTURE1DARRAY
                                 : D3D11_DSV_DIMENSION_TEXTURE1D;
        args.Texture1DArray = {2, first, count};
    } else {
        args.ViewDimension = D3D11_DSV_DIMENSION_TEXTURE2DARRAY;
        args.Texture2DArray = {2, first, count};
    }
    ID3D11DepthStencilView *view = nullptr;
    require(device->CreateDepthStencilView(images[0], &args, &view));
    context->ClearDepthStencilView(view, D3D11_CLEAR_DEPTH, .5f, 0);
    context->CopyResource(images[1], images[0]);
    for (UINT sub = 0; sub < shape.layers * 4; sub++) {
        D3D11_MAPPED_SUBRESOURCE map = {};
        require(context->Map(images[1], sub, D3D11_MAP_READ, 0, &map));
        UINT wanted =
            sub % 4 == 2 && sub / 4 >= first && sub / 4 < first + count ? 32768
                                                                        : 0;
        UINT height = shape.height >> (sub % 4);
        height = height ? height : 1;
        for (UINT y = 0; y < height; y++) {
            const auto *row = reinterpret_cast<const UINT16 *>(
                static_cast<const BYTE *>(map.pData) + y * map.RowPitch);
            for (UINT x = 0; x < (shape.width >> (sub % 4)); x++) {
                require(row[x] == wanted ? S_OK : E_FAIL);
            }
        }
        context->Unmap(images[1], sub);
    }
    view->Release();
    images[1]->Release();
    images[0]->Release();
    record("subresource-depth", shape.dimension, shape.layers, 2, S_OK);
}

// More rows than the driver's upload ring holds between two waits for the
// device: every texture keeps those it was created with, and half of them
// those a later update wrote over their lower half.
static void upload_laps(ID3D11Device *device, ID3D11DeviceContext *context)
{
    const UINT size = 512, count = 40;
    static UINT pixels[size * size];
    static ID3D11Texture2D *textures[count];
    D3D11_TEXTURE2D_DESC desc = {};
    desc.Width = desc.Height = size;
    desc.MipLevels = desc.ArraySize = 1;
    desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
    desc.SampleDesc.Count = 1;
    desc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
    auto value = [](UINT texture, UINT y, bool updated) {
        return 0xff000000 | (updated ? 0x800000 : 0) | texture << 12 | y;
    };
    D3D11_SUBRESOURCE_DATA data = {pixels, size * 4, 0};
    for (UINT i = 0; i < count; i++) {
        for (UINT at = 0; at < size * size; at++) {
            pixels[at] = value(i, at / size, false);
        }
        require(device->CreateTexture2D(&desc, &data, &textures[i]));
    }
    const D3D11_BOX lower = {0, size / 2, 0, size, size, 1};
    for (UINT i = 1; i < count; i += 2) {
        for (UINT at = 0; at < size * size / 2; at++) {
            pixels[at] = value(i, size / 2 + at / size, true);
        }
        context->UpdateSubresource(textures[i], 0, &lower, pixels, size * 4, 0);
    }
    desc.Usage = D3D11_USAGE_STAGING;
    desc.BindFlags = 0;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    ID3D11Texture2D *staging = nullptr;
    require(device->CreateTexture2D(&desc, nullptr, &staging));
    for (UINT i = 0; i < count; i++) {
        context->CopyResource(staging, textures[i]);
        D3D11_MAPPED_SUBRESOURCE map = {};
        require(context->Map(staging, 0, D3D11_MAP_READ, 0, &map));
        for (UINT y = 0; y < size; y++) {
            const auto *row = reinterpret_cast<const UINT *>(
                static_cast<const BYTE *>(map.pData) + y * map.RowPitch);
            UINT wanted = value(i, y, i % 2 && y >= size / 2);
            if (row[0] != wanted || row[size - 1] != wanted) {
                record("upload-laps", i, row[0], wanted, E_FAIL);
                require(E_FAIL);
            }
        }
        context->Unmap(staging, 0);
        textures[i]->Release();
    }
    staging->Release();
    record("upload-laps", count, size, 0, S_OK);
}

static void subresource_workload(bool warp)
{
    ID3D11Device *device = nullptr;
    ID3D11DeviceContext *context = nullptr;
    require(create_device11(warp, D3D_FEATURE_LEVEL_10_0, &device, &context));
    const char source[] =
        "float4 vs(uint id:SV_VertexID):SV_Position {"
        "float2 p[3]={float2(-1,-1),float2(-1,3),float2(3,-1)};"
        "return float4(p[id],0,1);}"
        "float4 ps():SV_Target{return float4(0,0,1,1);}";
    ID3D11VertexShader *vertex =
        vertex_shader(device, source, sizeof(source) - 1, "vs", "vs_4_0");
    ID3D11PixelShader *pixel =
        pixel_shader(device, source, sizeof(source) - 1, "ps", "ps_4_0");
    context->VSSetShader(vertex, nullptr, 0);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    const SubresourceShape shapes[] = {
        {D3D11_RESOURCE_DIMENSION_TEXTURE1D, 13, 1, 1, 1, false},
        {D3D11_RESOURCE_DIMENSION_TEXTURE1D, 13, 1, 1, 4, false},
        {D3D11_RESOURCE_DIMENSION_TEXTURE2D, 13, 7, 1, 4, false},
        {D3D11_RESOURCE_DIMENSION_TEXTURE2D, 8, 8, 1, 6, true},
        {D3D11_RESOURCE_DIMENSION_TEXTURE3D, 13, 7, 5, 1, false},
    };
    for (const auto &shape : shapes) {
        subresource_case(device, context, shape, pixel);
        if (shape.dimension != D3D11_RESOURCE_DIMENSION_TEXTURE3D) {
            subresource_depth(device, context, shape);
        }
    }
    upload_laps(device, context);
    context->ClearState();
    pixel->Release();
    vertex->Release();
    require(device->GetDeviceRemovedReason());
    context->Release();
    device->Release();
}
