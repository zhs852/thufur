static void paired_rgb_bytes(ID3D11DeviceContext *context,
                             ID3D11Texture2D *image, ID3D11Texture2D *staging,
                             const BYTE expected[3][4][16])
{
    context->CopyResource(staging, image);
    for (UINT level = 0; level < 3; level++) {
        D3D11_MAPPED_SUBRESOURCE map = {};
        require(context->Map(staging, level, D3D11_MAP_READ, 0, &map));
        UINT bytes = (((6u >> level) + 1) / 2) * 4;
        require(map.RowPitch >= bytes ? S_OK : E_FAIL);
        for (UINT y = 0; y < (4u >> level); y++) {
            const auto *row =
                static_cast<const BYTE *>(map.pData) + y * map.RowPitch;
            for (UINT x = 0; x < bytes; x++) {
                if (row[x] != expected[level][y][x]) {
                    record("paired-rgb-bytes", level, row[x],
                           expected[level][y][x], E_FAIL);
                    require(E_FAIL);
                }
            }
        }
        context->Unmap(staging, level);
    }
}

static void paired_rgb_case(ID3D11Device *device, ID3D11DeviceContext *context,
                            ID3D11Texture2D *output, ID3D11Texture2D *readback,
                            ID3D11Buffer *control, ID3D11PixelShader *load,
                            ID3D11PixelShader *filter, DXGI_FORMAT format)
{
    UINT support = 0;
    require(device->CheckFormatSupport(format, &support));
    UINT required =
        D3D11_FORMAT_SUPPORT_TEXTURE2D | D3D11_FORMAT_SUPPORT_SHADER_LOAD |
        D3D11_FORMAT_SUPPORT_SHADER_SAMPLE | D3D11_FORMAT_SUPPORT_MIP;
    record("paired-rgb-support", format, support, required, S_OK);
    require((support & required) == required &&
                    !(support & D3D11_FORMAT_SUPPORT_RENDER_TARGET)
                ? S_OK
                : E_FAIL);
    BYTE initial[3][4][16], expected[3][4][16];
    memset(initial, 0xcd, sizeof(initial));
    UINT word = format == DXGI_FORMAT_R8G8_B8G8_UNORM ? 0x60c02040 : 0xc0604020;
    D3D11_SUBRESOURCE_DATA data[3] = {};
    for (UINT level = 0; level < 3; level++) {
        for (UINT y = 0; y < (4u >> level); y++) {
            for (UINT x = 0; x < ((6u >> level) + 1) / 2; x++) {
                memcpy(initial[level][y] + x * 4, &word, 4);
            }
        }
        data[level] = {initial[level], 16, sizeof(initial[level])};
    }
    memcpy(expected, initial, sizeof(expected));
    D3D11_TEXTURE2D_DESC desc = {};
    desc.Width = 6;
    desc.Height = 4;
    desc.MipLevels = 3;
    desc.ArraySize = desc.SampleDesc.Count = 1;
    desc.Format = format;
    ID3D11Texture2D *images[3] = {};
    for (UINT i = 0; i < ARRAYSIZE(images); i++) {
        desc.Usage = i == 1   ? D3D11_USAGE_STAGING
                     : i == 2 ? D3D11_USAGE_IMMUTABLE
                              : D3D11_USAGE_DEFAULT;
        desc.BindFlags = i == 1 ? 0 : D3D11_BIND_SHADER_RESOURCE;
        desc.CPUAccessFlags = i == 1 ? D3D11_CPU_ACCESS_READ : 0;
        require(device->CreateTexture2D(&desc, i == 1 ? nullptr : data,
                                        &images[i]));
    }
    memset(initial, 0xaa, sizeof(initial));
    paired_rgb_bytes(context, images[0], images[1], expected);
    paired_rgb_bytes(context, images[2], images[1], expected);
    for (UINT pass = 0; pass < 2; pass++) {
        if (pass) {
            UINT white = ~0u;
            D3D11_BOX pair = {0, 0, 0, 2, 1, 1};
            context->UpdateSubresource(images[0], 0, &pair, &white, 4, 4);
            context->UpdateSubresource(images[0], 2, nullptr, &white, 4, 4);
            memcpy(expected[0][0], &white, 4);
            memcpy(expected[2][0], &white, 4);
            paired_rgb_bytes(context, images[0], images[1], expected);
            context->CopySubresourceRegion(images[0], 0, 0, 0, 0, images[2], 0,
                                           &pair);
            memcpy(expected[0][0], &word, 4);
            paired_rgb_bytes(context, images[0], images[1], expected);
        }
        const UINT levels[] = {0, 0, 1, 2}, x[] = {0, 1, 1, 0};
        for (UINT sample = 0; sample < ARRAYSIZE(levels); sample++) {
            D3D11_SHADER_RESOURCE_VIEW_DESC srv = {};
            srv.Format = format;
            srv.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE2D;
            srv.Texture2D.MostDetailedMip = levels[sample];
            srv.Texture2D.MipLevels = 1;
            ID3D11ShaderResourceView *view = nullptr;
            require(device->CreateShaderResourceView(images[0], &srv, &view));
            context->PSSetShaderResources(0, 1, &view);
            UINT index[] = {x[sample], 0, 0, 0};
            context->UpdateSubresource(control, 0, nullptr, index, 0, 0);
            context->PSSetShader(load, nullptr, 0);
            context->Draw(3, 0);
            graphics_formats::ColorFormat color = {format, format, 0, 0,
                                                   pass && sample == 3 ? ~0u
                                                   : x[sample] ? 0xff4060c0
                                                               : 0xff4020c0};
            color_format_pixels(context, output, readback, color, false);
            if (!levels[sample] && !x[sample]) {
                context->PSSetShader(filter, nullptr, 0);
                context->Draw(3, 0);
                color.sampled = 0xff4040c0;
                color_format_pixels(context, output, readback, color, false);
            }
            ID3D11ShaderResourceView *empty = nullptr;
            context->PSSetShaderResources(0, 1, &empty);
            view->Release();
        }
    }
    for (auto *image : images) {
        image->Release();
    }
    record("paired-rgb-format", format, 3, 10, S_OK);
}

static void
paired_rgb_topologies(ID3D11Device *device, ID3D11DeviceContext *context,
                      ID3D11Texture2D *output, ID3D11Texture2D *readback,
                      ID3D11PixelShader *const *pixels, DXGI_FORMAT format)
{
    auto sample = [&](ID3D11Resource *image, ID3D11PixelShader *pixel,
                      UINT expected) {
        ID3D11ShaderResourceView *view = nullptr;
        require(device->CreateShaderResourceView(image, nullptr, &view));
        context->PSSetShaderResources(0, 1, &view);
        context->PSSetShader(pixel, nullptr, 0);
        context->Draw(3, 0);
        graphics_formats::ColorFormat color = {format, format, 0, 0, expected};
        color_format_pixels(context, output, readback, color, false);
        ID3D11ShaderResourceView *empty = nullptr;
        context->PSSetShaderResources(0, 1, &empty);
        view->Release();
    };
    UINT word = format == DXGI_FORMAT_R8G8_B8G8_UNORM ? 0x20c02040 : 0xc0204020;
    UINT row[] = {word, word};
    D3D11_SUBRESOURCE_DATA data = {row, sizeof(row), sizeof(row)};
    D3D11_TEXTURE1D_DESC line = {};
    line.Width = 4;
    line.MipLevels = line.ArraySize = 1;
    line.Format = format;
    line.BindFlags = D3D11_BIND_SHADER_RESOURCE;
    ID3D11Texture1D *one = nullptr;
    require(device->CreateTexture1D(&line, &data, &one));
    sample(one, pixels[0], 0xff4020c0);
    one->Release();
    UINT volumeRaw[8];
    for (UINT i = 0; i < ARRAYSIZE(volumeRaw); i++) {
        volumeRaw[i] = i < 4 ? word : ~0u;
    }
    data = {volumeRaw, 8, 16};
    D3D11_TEXTURE3D_DESC volume = {};
    volume.Width = 4;
    volume.Height = volume.Depth = 2;
    volume.MipLevels = 1;
    volume.Format = format;
    volume.BindFlags = D3D11_BIND_SHADER_RESOURCE;
    ID3D11Texture3D *three = nullptr;
    require(device->CreateTexture3D(&volume, &data, &three));
    sample(three, pixels[1], ~0u);
    three->Release();
    UINT cubeRaw[6][8];
    D3D11_SUBRESOURCE_DATA faces[6] = {};
    for (UINT face = 0; face < 6; face++) {
        for (auto &value : cubeRaw[face]) {
            value = face == 5 ? ~0u : word;
        }
        faces[face] = {cubeRaw[face], 8, sizeof(cubeRaw[face])};
    }
    D3D11_TEXTURE2D_DESC cube = {};
    cube.Width = cube.Height = 4;
    cube.MipLevels = cube.SampleDesc.Count = 1;
    cube.ArraySize = 6;
    cube.Format = format;
    cube.BindFlags = D3D11_BIND_SHADER_RESOURCE;
    cube.MiscFlags = D3D11_RESOURCE_MISC_TEXTURECUBE;
    ID3D11Texture2D *six = nullptr;
    require(device->CreateTexture2D(&cube, faces, &six));
    sample(six, pixels[2], ~0u);
    six->Release();
    record("paired-rgb-topologies", format, 3, 0, S_OK);
}

__declspec(noinline) static void paired_rgb_workload(bool warp)
{
    ID3D11Device *device = nullptr;
    ID3D11DeviceContext *context = nullptr;
    require(create_device11(warp, D3D_FEATURE_LEVEL_10_0, &device, &context));
    const char source[] =
        "Texture2D<float4> image:register(t0);SamplerState s:register(s0);"
        "cbuffer C:register(b0){uint index;}"
        "float4 vs(uint id:SV_VertexID):SV_Position{"
        "float2 p[3]={float2(-1,-1),float2(-1,3),float2(3,-1)};return float4(p[id],0,1);}"
        "float4 load():SV_Target{return image.Load(int3(index,0,0));}"
        "float4 filtered():SV_Target{return image.SampleLevel(s,float2(1.0/6,.5/4),0);}";
    ID3D11VertexShader *vertex =
        vertex_shader(device, source, sizeof(source) - 1, "vs", "vs_4_0");
    ID3D11PixelShader *pixels[2] = {};
    const char *entries[] = {"load", "filtered"};
    for (UINT i = 0; i < 2; i++) {
        pixels[i] = pixel_shader(device, source, sizeof(source) - 1, entries[i],
                                 "ps_4_0");
    }
    ID3D11PixelShader *topologies[3] = {};
    const char *kinds[] = {"1D", "3D", "Cube"};
    const char *reads[] = {"image.Load(int2(3,0))", "image.Load(int4(3,1,1,0))",
                           "image.SampleLevel(s,float3(0,0,-1),0)"};
    for (UINT i = 0; i < 3; i++) {
        char program[256];
        int length = wsprintfA(
            program,
            "Texture%s<float4> image:register(t0);SamplerState s:register(s0);"
            "float4 ps():SV_Target{return %s;}",
            kinds[i], reads[i]);
        topologies[i] = pixel_shader(device, program, length, "ps", "ps_4_0");
    }
    auto [output, target, readback] =
        readback_target(device, 1, 1, DXGI_FORMAT_B8G8R8A8_UNORM);
    D3D11_BUFFER_DESC cb = {};
    cb.ByteWidth = 16;
    cb.BindFlags = D3D11_BIND_CONSTANT_BUFFER;
    ID3D11Buffer *control = nullptr;
    require(device->CreateBuffer(&cb, nullptr, &control));
    D3D11_SAMPLER_DESC sampling = {};
    sampling.Filter = D3D11_FILTER_MIN_MAG_MIP_LINEAR;
    sampling.AddressU = sampling.AddressV = sampling.AddressW =
        D3D11_TEXTURE_ADDRESS_CLAMP;
    sampling.MaxAnisotropy = 1;
    sampling.MaxLOD = D3D11_FLOAT32_MAX;
    ID3D11SamplerState *sampler = nullptr;
    require(device->CreateSamplerState(&sampling, &sampler));
    context->PSSetSamplers(0, 1, &sampler);
    context->PSSetConstantBuffers(0, 1, &control);
    context->VSSetShader(vertex, nullptr, 0);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    context->OMSetRenderTargets(1, &target, nullptr);
    D3D11_VIEWPORT viewport = {0, 0, 1, 1, 0, 1};
    context->RSSetViewports(1, &viewport);
    const DXGI_FORMAT formats[] = {DXGI_FORMAT_R8G8_B8G8_UNORM,
                                   DXGI_FORMAT_G8R8_G8B8_UNORM};
    for (auto format : formats) {
        paired_rgb_case(device, context, output, readback, control, pixels[0],
                        pixels[1], format);
        paired_rgb_topologies(device, context, output, readback, topologies,
                              format);
    }
    context->ClearState();
    sampler->Release();
    control->Release();
    target->Release();
    readback->Release();
    output->Release();
    for (auto *pixel : pixels) {
        pixel->Release();
    }
    for (auto *pixel : topologies) {
        pixel->Release();
    }
    vertex->Release();
    require(device->GetDeviceRemovedReason());
    context->Release();
    device->Release();
    record("paired-rgb-complete", warp, 2, 26, S_OK);
}
