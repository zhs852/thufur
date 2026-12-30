static void mip_full_view(ID3D11Device *device, ID3D11DeviceContext *context)
{
    UINT initial[21];
    for (UINT i = 0; i < 21; i++) {
        initial[i] = i >= 16 ? 0xff242424 : i & 1 ? 0xfffefefe : 0xff000000;
    }
    D3D11_SUBRESOURCE_DATA data[] = {
        {initial, 16, 64}, {initial + 16, 8, 16}, {initial + 20, 4, 4}};
    D3D11_TEXTURE2D_DESC desc = {};
    desc.Width = desc.Height = 4;
    desc.MipLevels = 3;
    desc.ArraySize = desc.SampleDesc.Count = 1;
    desc.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    desc.BindFlags = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
    desc.MiscFlags = D3D11_RESOURCE_MISC_GENERATE_MIPS;
    ID3D11Texture2D *image = nullptr, *staging = nullptr;
    require(device->CreateTexture2D(&desc, data, &image));
    desc.Usage = D3D11_USAGE_STAGING;
    desc.BindFlags = desc.MiscFlags = 0;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    require(device->CreateTexture2D(&desc, nullptr, &staging));
    ID3D11ShaderResourceView *view = nullptr;
    require(device->CreateShaderResourceView(image, nullptr, &view));
    context->GenerateMips(view);
    context->CopyResource(staging, image);
    D3D11_MAPPED_SUBRESOURCE map = {};
    require(context->Map(staging, 2, D3D11_MAP_READ, 0, &map));
    UINT actual = *static_cast<const UINT *>(map.pData);
    record("mips-api-full-view", actual, 0xff7f7f7f, 0, S_OK);
    require(actual == 0xff7f7f7f ? S_OK : E_FAIL);
    context->Unmap(staging, 2);
    view->Release();
    staging->Release();
    image->Release();
}

static void mip_topologies(ID3D11Device *device, ID3D11DeviceContext *context)
{
    struct Shape {
        D3D11_RESOURCE_DIMENSION dimension;
        UINT height, depth, layers, first, count;
        bool cube;
    };
    const Shape shapes[] = {
        {D3D11_RESOURCE_DIMENSION_TEXTURE2D, 8, 1, 4, 1, 2, false},
        {D3D11_RESOURCE_DIMENSION_TEXTURE2D, 8, 1, 6, 0, 6, true},
        {D3D11_RESOURCE_DIMENSION_TEXTURE3D, 8, 4, 1, 0, 1, false},
        {D3D11_RESOURCE_DIMENSION_TEXTURE1D, 1, 1, 1, 0, 1, false},
        {D3D11_RESOURCE_DIMENSION_TEXTURE1D, 1, 1, 4, 1, 2, false},
    };
    UINT checked = 0;
    for (const auto &shape : shapes) {
        static UINT initial[24][4][8][8];
        D3D11_SUBRESOURCE_DATA data[24] = {};
        for (UINT layer = 0; layer < shape.layers; layer++) {
            UINT color =
                0xff000000 | (layer & 1 ? 0xff0000 : 0) | (layer & 2 ? 255 : 0);
            for (UINT mip = 0; mip < 4; mip++) {
                UINT sub = layer * 4 + mip;
                data[sub] = {initial[sub], 32, 256};
                UINT height = shape.height >> mip, depth = shape.depth >> mip;
                height = height ? height : 1;
                depth = depth ? depth : 1;
                for (UINT z = 0; z < depth; z++) {
                    for (UINT y = 0; y < height; y++) {
                        for (UINT x = 0; x < (8u >> mip); x++) {
                            initial[sub][z][y][x] =
                                mip == 0 ? 0xff123456
                                : mip != 1
                                    ? 0xff654321
                                    : color | ((shape.depth > 1 ? z : x & 1)
                                                   ? 0xfe00
                                                   : 0);
                        }
                    }
                }
            }
        }
        ID3D11Resource *images[2] = {};
        for (UINT staging = 0; staging < 2; staging++) {
            D3D11_USAGE usage =
                staging ? D3D11_USAGE_STAGING : D3D11_USAGE_DEFAULT;
            UINT bind =
                staging ? 0
                        : D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
            UINT cpu = staging ? D3D11_CPU_ACCESS_READ : 0;
            UINT misc = staging ? 0 : D3D11_RESOURCE_MISC_GENERATE_MIPS;
            const D3D11_SUBRESOURCE_DATA *input = staging ? nullptr : data;
            if (shape.dimension == D3D11_RESOURCE_DIMENSION_TEXTURE1D) {
                D3D11_TEXTURE1D_DESC desc = {
                    8,     4,    shape.layers, DXGI_FORMAT_R8G8B8A8_TYPELESS,
                    usage, bind, cpu,          misc};
                ID3D11Texture1D *image = nullptr;
                require(device->CreateTexture1D(&desc, input, &image));
                images[staging] = image;
            } else if (shape.dimension == D3D11_RESOURCE_DIMENSION_TEXTURE3D) {
                D3D11_TEXTURE3D_DESC desc = {8,
                                             shape.height,
                                             shape.depth,
                                             4,
                                             DXGI_FORMAT_R8G8B8A8_TYPELESS,
                                             usage,
                                             bind,
                                             cpu,
                                             misc};
                ID3D11Texture3D *image = nullptr;
                require(device->CreateTexture3D(&desc, input, &image));
                images[staging] = image;
            } else {
                D3D11_TEXTURE2D_DESC desc = {};
                desc.Width = 8;
                desc.Height = shape.height;
                desc.MipLevels = 4;
                desc.ArraySize = shape.layers;
                desc.Format = DXGI_FORMAT_R8G8B8A8_TYPELESS;
                desc.SampleDesc.Count = 1;
                desc.Usage = usage;
                desc.BindFlags = bind;
                desc.CPUAccessFlags = cpu;
                desc.MiscFlags = misc | (shape.cube && !staging
                                             ? D3D11_RESOURCE_MISC_TEXTURECUBE
                                             : 0);
                ID3D11Texture2D *image = nullptr;
                require(device->CreateTexture2D(&desc, input, &image));
                images[staging] = image;
            }
        }
        for (UINT pass = 0; pass < 4; pass++) {
            if (pass == 2) {
                for (UINT layer = shape.first;
                     layer < shape.first + shape.count; layer++) {
                    UINT sub = layer * 4 + 1;
                    UINT color = 0xff00ff00 | (layer & 1 ? 0xff0000 : 0) |
                                 (layer & 2 ? 255 : 0);
                    for (auto &slice : initial[sub]) {
                        for (auto &row : slice) {
                            for (auto &pixel : row) {
                                pixel = color;
                            }
                        }
                    }
                    context->UpdateSubresource(images[0], sub, nullptr,
                                               initial[sub], 32, 256);
                }
            } else {
                D3D11_SHADER_RESOURCE_VIEW_DESC srv = {};
                srv.Format = pass ? DXGI_FORMAT_R8G8B8A8_UNORM_SRGB
                                  : DXGI_FORMAT_R8G8B8A8_UNORM;
                UINT first = 1, levels = pass == 3 ? 3 : 2;
                if (shape.dimension == D3D11_RESOURCE_DIMENSION_TEXTURE1D) {
                    if (shape.layers == 1) {
                        srv.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE1D;
                        srv.Texture1D = {first, levels};
                    } else {
                        srv.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE1DARRAY;
                        srv.Texture1DArray = {first, levels, shape.first,
                                              shape.count};
                    }
                } else if (shape.dimension ==
                           D3D11_RESOURCE_DIMENSION_TEXTURE3D) {
                    srv.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE3D;
                    srv.Texture3D = {first, levels};
                } else if (shape.cube) {
                    srv.ViewDimension = D3D11_SRV_DIMENSION_TEXTURECUBE;
                    srv.TextureCube = {first, levels};
                } else {
                    srv.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE2DARRAY;
                    srv.Texture2DArray = {first, levels, shape.first,
                                          shape.count};
                }
                ID3D11ShaderResourceView *view = nullptr;
                require(
                    device->CreateShaderResourceView(images[0], &srv, &view));
                record("mips-api-generate", shape.dimension, shape.layers, pass,
                       S_OK);
                context->GenerateMips(view);
                view->Release();
            }
            context->CopyResource(images[1], images[0]);
            for (UINT layer = 0; layer < shape.layers; layer++) {
                bool selected =
                    layer >= shape.first && layer < shape.first + shape.count;
                UINT color = 0xff000000 | (layer & 1 ? 0xff0000 : 0) |
                             (layer & 2 ? 255 : 0);
                for (UINT mip = 0; mip < 4; mip++) {
                    UINT sub = layer * 4 + mip;
                    D3D11_MAPPED_SUBRESOURCE map = {};
                    require(
                        context->Map(images[1], sub, D3D11_MAP_READ, 0, &map));
                    UINT height = shape.height >> mip,
                         depth = shape.depth >> mip;
                    height = height ? height : 1;
                    depth = depth ? depth : 1;
                    for (UINT z = 0; z < depth; z++) {
                        for (UINT y = 0; y < height; y++) {
                            const auto *row = reinterpret_cast<const UINT *>(
                                static_cast<const BYTE *>(map.pData) +
                                z * map.DepthPitch + y * map.RowPitch);
                            for (UINT x = 0; x < (8u >> mip); x++) {
                                UINT expected = initial[sub][z][y][x];
                                if (selected && mip == 2) {
                                    expected = color | ((pass == 0   ? 127
                                                         : pass == 3 ? 255
                                                                     : 187)
                                                        << 8);
                                } else if (selected && mip == 3 && pass == 3) {
                                    expected = color | 0xff00;
                                }
                                if (row[x] != expected) {
                                    record("mips-api-bytes", sub, row[x],
                                           expected, E_FAIL);
                                    require(E_FAIL);
                                }
                                checked++;
                            }
                        }
                    }
                    context->Unmap(images[1], sub);
                }
            }
            record("mips-api-topology", shape.dimension, shape.layers, pass,
                   S_OK);
        }
        images[1]->Release();
        images[0]->Release();
    }
    record("mips-api-topology-pixels", checked, 5, 0, S_OK);
}

static void mip_formats(ID3D11Device *device, ID3D11DeviceContext *context,
                        bool warp)
{
    const struct {
        DXGI_FORMAT resource, view;
        UINT unit;
        UINT64 low, high, middle;
    } formats[] = {
        {DXGI_FORMAT_R16G16B16A16_TYPELESS, DXGI_FORMAT_R16G16B16A16_UNORM, 8,
         0, 0xfffefffefffefffeull, 0x7fff7fff7fff7fffull},
        {DXGI_FORMAT_R16G16B16A16_TYPELESS, DXGI_FORMAT_R16G16B16A16_SNORM, 8,
         0x8001800180018001ull, 0x7fff7fff7fff7fffull, 0},
        {DXGI_FORMAT_R16_TYPELESS, DXGI_FORMAT_R16_UNORM, 2, 0, 0xfffe, 0x7fff},
        {DXGI_FORMAT_R8_TYPELESS, DXGI_FORMAT_R8_SNORM, 1, 0x81, 0x7f, 0},
        {DXGI_FORMAT_R16G16B16A16_TYPELESS, DXGI_FORMAT_R16G16B16A16_FLOAT, 8,
         0, 0x3c003c003c003c00ull, 0x3800380038003800ull},
        {DXGI_FORMAT_R32_TYPELESS, DXGI_FORMAT_R32_FLOAT, 4, 0, 0x3f800000,
         0x3f000000},
    };
    for (const auto &format : formats) {
        UINT support = 0;
        require(device->CheckFormatSupport(format.view, &support));
        record("mips-api-format-support", format.view, support, 0, S_OK);
        require(support & D3D11_FORMAT_SUPPORT_MIP_AUTOGEN ? S_OK : E_FAIL);
        for (UINT typeless = 0; typeless < 2; typeless++) {
            BYTE initial[21 * 8];
            memset(initial, 0x42, sizeof(initial));
            for (UINT i = 0; i < 4; i++) {
                UINT64 value = i & 1 ? format.high : format.low;
                memcpy(initial + (16 + i) * format.unit, &value, format.unit);
            }
            memset(initial + 20 * format.unit, 0x24, format.unit);
            D3D11_SUBRESOURCE_DATA data[] = {
                {initial, 4 * format.unit, 16 * format.unit},
                {initial + 16 * format.unit, 2 * format.unit, 4 * format.unit},
                {initial + 20 * format.unit, format.unit, format.unit}};
            D3D11_TEXTURE2D_DESC desc = {};
            desc.Width = desc.Height = warp ? 2 : 4;
            desc.MipLevels = warp ? 2 : 3;
            desc.ArraySize = desc.SampleDesc.Count = 1;
            desc.Format = typeless ? format.resource : format.view;
            desc.BindFlags =
                D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
            desc.MiscFlags = D3D11_RESOURCE_MISC_GENERATE_MIPS;
            ID3D11Texture2D *image = nullptr, *staging = nullptr;
            require(
                device->CreateTexture2D(&desc, warp ? data + 1 : data, &image));
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = desc.MiscFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
            require(device->CreateTexture2D(&desc, nullptr, &staging));
            D3D11_SHADER_RESOURCE_VIEW_DESC srv = {};
            srv.Format = format.view;
            srv.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE2D;
            UINT base = warp ? 0 : 1;
            srv.Texture2D = {base, UINT(-1)};
            ID3D11ShaderResourceView *view = nullptr;
            require(device->CreateShaderResourceView(image, &srv, &view));
            UINT passes = warp ? 2 : 3;
            for (UINT pass = 0; pass < passes; pass++) {
                if (pass == 1) {
                    for (UINT i = 0; i < 4; i++) {
                        memcpy(initial + (16 + i) * format.unit, &format.low,
                               format.unit);
                    }
                    context->UpdateSubresource(
                        image, base, nullptr, initial + 16 * format.unit,
                        2 * format.unit, 4 * format.unit);
                } else if (pass == 2) {
                    view->Release();
                    srv.Texture2D = {0, 3};
                    require(
                        device->CreateShaderResourceView(image, &srv, &view));
                }
                context->GenerateMips(view);
                context->CopyResource(staging, image);
                for (UINT mip = 0; mip < desc.MipLevels; mip++) {
                    D3D11_MAPPED_SUBRESOURCE map = {};
                    require(
                        context->Map(staging, mip, D3D11_MAP_READ, 0, &map));
                    for (UINT y = 0; y < (desc.Width >> mip); y++) {
                        const BYTE *row = static_cast<const BYTE *>(map.pData) +
                                          y * map.RowPitch;
                        for (UINT x = 0; x < (desc.Width >> mip); x++) {
                            UINT level = mip + (warp ? 1 : 0);
                            UINT64 expected =
                                level == 0 || pass == 2 ? 0x4242424242424242ull
                                : level == 1 ? pass || !(x & 1) ? format.low
                                                                : format.high
                                : pass       ? format.low
                                             : format.middle;
                            for (UINT byte = 0; byte < format.unit; byte++) {
                                if (row[x * format.unit + byte] !=
                                    (expected >> (8 * byte) & 255)) {
                                    record("mips-api-format-bytes", format.view,
                                           mip, pass, E_FAIL);
                                    record("mips-api-format-byte", byte,
                                           row[x * format.unit + byte],
                                           UINT(expected >> (8 * byte) & 255),
                                           E_FAIL);
                                    require(E_FAIL);
                                }
                            }
                        }
                    }
                    context->Unmap(staging, mip);
                }
            }
            view->Release();
            staging->Release();
            image->Release();
            record("mips-api-format", format.view, typeless, passes, S_OK);
        }
    }
}

static void mip_workload(bool warp)
{
    ID3D11Device *device = nullptr;
    ID3D11DeviceContext *context = nullptr;
    require(create_device11(warp, D3D_FEATURE_LEVEL_10_0, &device, &context));
    mip_full_view(device, context);
    mip_formats(device, context, warp);
    if (warp) {
        record("mips-api-reference-view-range-mismatch", 1, 0, 0, S_OK);
    } else {
        mip_topologies(device, context);
    }
    require(device->GetDeviceRemovedReason());
    context->Release();
    device->Release();
    record("mips-api-complete", warp, warp ? 0 : 5, 12, S_OK);
}
