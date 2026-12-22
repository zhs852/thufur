// SM5 dynamic linkage.
static void sm5_linkage_shaders(ID3D11Device *device, const char *source,
                                SIZE_T bytes, ID3D11ClassLinkage **linkage,
                                ID3D11PixelShader **pixel,
                                ID3D11ComputeShader **compute)
{
    require(device->CreateClassLinkage(linkage));
    ID3DBlob *code = compile_shader(source, bytes, "ps", "ps_5_0");
    HRESULT result = device->CreatePixelShader(
        code->GetBufferPointer(), code->GetBufferSize(), *linkage, pixel);
    if (FAILED(result)) {
        sm5_disassemble(code);
    }
    require(result);
    code->Release();
    code = compile_shader(source, bytes, "cs", "cs_5_0");
    result = device->CreateComputeShader(
        code->GetBufferPointer(), code->GetBufferSize(), *linkage, compute);
    if (FAILED(result)) {
        sm5_disassemble(code);
    }
    require(result);
    code->Release();
}

static void sm5_linkage(ID3D11Device *device, ID3D11DeviceContext *context,
                        bool warp, bool cube = false)
{
    context->ClearState();
    static const char body[] =
        "interface Choice{float Value();};"
        "class First:Choice{float4 data;FIRST_TEXTURE image;SamplerState sampling;float Value(){"
        "return data.x*image.SampleLevel(sampling,FIRST_COORD,0);}};"
        "class Second:Choice{float4 pad;float4 data;Texture2DArray<float> image;SamplerState sampling;float Value(){"
        "return data.y*image.SampleLevel(sampling,float3(data.z,0.5,1),0);}};"
        "Choice choice;float ps():SV_Target{return choice.Value();}"
        "RWByteAddressBuffer output:register(u0);[numthreads(1,1,1)]"
        "void cs(){output.Store(0,asuint(choice.Value()));}";
    static const char texturePrefix[] =
        "#define FIRST_TEXTURE Texture2D<float>\n#define FIRST_COORD float2(1.25,0.5)\n";
    static const char cubePrefix[] =
        "#define FIRST_TEXTURE TextureCube<float>\n#define FIRST_COORD float3(1,0,0)\n";
    char source[sizeof(body) + sizeof(texturePrefix) + sizeof(cubePrefix)];
    const size_t prefix =
        cube ? sizeof(cubePrefix) - 1 : sizeof(texturePrefix) - 1;
    memcpy(source, cube ? cubePrefix : texturePrefix, prefix);
    memcpy(source + prefix, body, sizeof(body));
    const size_t bytes = prefix + sizeof(body) - 1;
    ID3D11ClassLinkage *linkage = nullptr;
    ID3D11ClassInstance *instances[4] = {};
    ID3D11PixelShader *pixel = nullptr;
    ID3D11ComputeShader *compute = nullptr;
    sm5_linkage_shaders(device, source, bytes, &linkage, &pixel, &compute);
    require(linkage->CreateClassInstance("First", 1, 1, 5, cube ? 15 : 1,
                                         &instances[0]));
    require(
        linkage->CreateClassInstance("Second", 13, 2, 127, 15, &instances[1]));
    require(linkage->CreateClassInstance("First", 1, 1, 5, 0, &instances[2]));
    require(
        linkage->CreateClassInstance("Second", 1, 1, 127, 15, &instances[3]));
    ID3D11Buffer *constants[2] = {};
    D3D11_BUFFER_DESC constantDesc = {};
    constantDesc.ByteWidth = 64;
    constantDesc.BindFlags = D3D11_BIND_CONSTANT_BUFFER;
    constantDesc.Usage = D3D11_USAGE_IMMUTABLE;
    const float values[2][16] = {
        {0, 0, 0, 0, 1, 0, 0, 0, 0, 2, 0.25f, 0},
        {0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 1.25f, 0},
    };
    for (UINT i = 0; i < 2; i++) {
        D3D11_SUBRESOURCE_DATA initial = {values[i], 0, 0};
        require(device->CreateBuffer(&constantDesc, &initial, &constants[i]));
    }
    context->PSSetConstantBuffers(1, 1, &constants[0]);
    context->PSSetConstantBuffers(13, 1, &constants[1]);
    D3D11_TEXTURE2D_DESC imageDesc = {};
    imageDesc.Width = 2;
    imageDesc.Height = imageDesc.MipLevels = imageDesc.ArraySize =
        imageDesc.SampleDesc.Count = 1;
    imageDesc.Format = DXGI_FORMAT_R32_FLOAT;
    imageDesc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
    imageDesc.Usage = D3D11_USAGE_IMMUTABLE;
    const float texels[2] = {1, 7};
    D3D11_SUBRESOURCE_DATA imageData = {texels, sizeof(texels), 0};
    ID3D11Texture2D *image = nullptr;
    ID3D11ShaderResourceView *resource = nullptr;
    const float cubeBase[4] = {99, 99, 99, 99}, cubeMip = 1;
    D3D11_SUBRESOURCE_DATA cubeData[12] = {};
    D3D11_SHADER_RESOURCE_VIEW_DESC cubeView = {};
    if (cube) {
        imageDesc.Height = imageDesc.MipLevels = 2;
        imageDesc.ArraySize = 6;
        imageDesc.MiscFlags = D3D11_RESOURCE_MISC_TEXTURECUBE;
        for (UINT face = 0; face < 6; face++) {
            cubeData[2 * face] = {cubeBase, 8, 0};
            cubeData[2 * face + 1] = {&cubeMip, 4, 0};
        }
        cubeView.Format = imageDesc.Format;
        cubeView.ViewDimension = D3D11_SRV_DIMENSION_TEXTURECUBE;
        cubeView.TextureCube.MostDetailedMip = cubeView.TextureCube.MipLevels =
            1;
    }
    require(device->CreateTexture2D(&imageDesc, cube ? cubeData : &imageData,
                                    &image));
    require(device->CreateShaderResourceView(image, cube ? &cubeView : nullptr,
                                             &resource));
    imageDesc.Height = imageDesc.MipLevels = 1;
    imageDesc.MiscFlags = 0;
    imageDesc.ArraySize = 2;
    const float arrayTexels[4] = {13, 17, 5, 11};
    D3D11_SUBRESOURCE_DATA arrayData[2] = {{arrayTexels, 8, 0},
                                           {arrayTexels + 2, 8, 0}};
    ID3D11Texture2D *arrayImage = nullptr;
    ID3D11ShaderResourceView *arrayResource = nullptr;
    require(device->CreateTexture2D(&imageDesc, arrayData, &arrayImage));
    require(
        device->CreateShaderResourceView(arrayImage, nullptr, &arrayResource));
    ID3D11SamplerState *samplers[2] = {};
    D3D11_SAMPLER_DESC sampling = {};
    sampling.Filter = D3D11_FILTER_MIN_MAG_MIP_POINT;
    sampling.AddressU = sampling.AddressV = sampling.AddressW =
        D3D11_TEXTURE_ADDRESS_WRAP;
    sampling.ComparisonFunc = D3D11_COMPARISON_ALWAYS;
    sampling.MaxAnisotropy = 1;
    sampling.MaxAnisotropy = 1;
    sampling.ComparisonFunc = D3D11_COMPARISON_NEVER;
    sampling.MaxLOD = D3D11_FLOAT32_MAX;
    require(device->CreateSamplerState(&sampling, &samplers[0]));
    sampling.AddressU = sampling.AddressV = sampling.AddressW =
        D3D11_TEXTURE_ADDRESS_BORDER;
    sampling.BorderColor[0] = 3;
    require(device->CreateSamplerState(&sampling, &samplers[1]));
    context->PSSetShaderResources(5, 1, &resource);
    context->PSSetShaderResources(127, 1, &arrayResource);
    context->PSSetSamplers(1, 1, &samplers[0]);
    context->PSSetSamplers(15, 1, &samplers[1]);
    const float expected[4] = {1, 6, cube ? 1.f : 7.f, 10};
    ID3D11VertexShader *vertex = sm41_triangle(device, "vs_5_0");
    auto [target, view, staging] =
        readback_target(device, 8, 4, DXGI_FORMAT_R32_FLOAT);
    D3D11_RASTERIZER_DESC raster = {};
    raster.FillMode = D3D11_FILL_SOLID;
    raster.CullMode = D3D11_CULL_NONE;
    raster.DepthClipEnable = TRUE;
    ID3D11RasterizerState *rasterizer = nullptr;
    require(device->CreateRasterizerState(&raster, &rasterizer));
    context->RSSetState(rasterizer);
    context->VSSetShader(vertex, nullptr, 0);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    context->OMSetRenderTargets(1, &view, nullptr);
    const float zero[4] = {};
    context->ClearRenderTargetView(view, zero);
    for (UINT i = 0; i < 4; i++) {
        D3D11_VIEWPORT viewport = {float(i * 2), 0, 2, 4, 0, 1};
        context->RSSetViewports(1, &viewport);
        context->PSSetShader(pixel, &instances[i], 1);
        context->Draw(3, 0);
    }
    context->CopyResource(staging, target);
    D3D11_MAPPED_SUBRESOURCE map = {};
    require(context->Map(staging, 0, D3D11_MAP_READ, 0, &map));
    for (UINT y = 0; y < 4; y++) {
        auto *row = reinterpret_cast<const float *>(
            static_cast<const BYTE *>(map.pData) + y * map.RowPitch);
        for (UINT x = 0; x < 8; x++) {
            if (row[x] != expected[x / 2]) {
                UINT bits;
                memcpy(&bits, &row[x], 4);
                record("sm5-linkage-pixel", warp, y * 8 + x, bits, E_FAIL);
                require(E_FAIL);
            }
        }
    }
    context->Unmap(staging, 0);
    context->ClearState();
    D3D11_BUFFER_DESC buffer = {};
    buffer.ByteWidth = 16;
    buffer.BindFlags = D3D11_BIND_UNORDERED_ACCESS;
    buffer.MiscFlags = D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS;
    ID3D11Buffer *output = nullptr, *readback = nullptr;
    require(device->CreateBuffer(&buffer, nullptr, &output));
    buffer.BindFlags = buffer.MiscFlags = 0;
    buffer.Usage = D3D11_USAGE_STAGING;
    buffer.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    require(device->CreateBuffer(&buffer, nullptr, &readback));
    D3D11_UNORDERED_ACCESS_VIEW_DESC raw = {};
    raw.Format = DXGI_FORMAT_R32_TYPELESS;
    raw.ViewDimension = D3D11_UAV_DIMENSION_BUFFER;
    raw.Buffer.NumElements = 4;
    raw.Buffer.Flags = D3D11_BUFFER_UAV_FLAG_RAW;
    ID3D11UnorderedAccessView *uav = nullptr;
    require(device->CreateUnorderedAccessView(output, &raw, &uav));
    context->CSSetUnorderedAccessViews(0, 1, &uav, nullptr);
    context->CSSetConstantBuffers(1, 1, &constants[0]);
    context->CSSetConstantBuffers(13, 1, &constants[1]);
    context->CSSetShaderResources(5, 1, &resource);
    context->CSSetShaderResources(127, 1, &arrayResource);
    context->CSSetSamplers(1, 1, &samplers[0]);
    context->CSSetSamplers(15, 1, &samplers[1]);
    for (UINT i = 0; i < 4; i++) {
        context->CSSetShader(compute, &instances[i], 1);
        context->Dispatch(1, 1, 1);
        context->CopyResource(readback, output);
        require(context->Map(readback, 0, D3D11_MAP_READ, 0, &map));
        require(*static_cast<const float *>(map.pData) == expected[i] ? S_OK
                                                                      : E_FAIL);
        context->Unmap(readback, 0);
    }
    context->ClearState();
    for (auto instance : instances) {
        instance->Release();
    }
    for (auto constant : constants) {
        constant->Release();
    }
    for (auto sampler : samplers) {
        sampler->Release();
    }
    resource->Release();
    image->Release();
    arrayResource->Release();
    arrayImage->Release();
    linkage->Release();
    pixel->Release();
    compute->Release();
    vertex->Release();
    view->Release();
    target->Release();
    staging->Release();
    rasterizer->Release();
    uav->Release();
    output->Release();
    readback->Release();
    record(cube ? "sm5-linkage-cube" : "sm5-linkage", warp, 4, 4, S_OK);
}

static void sm5_linkage_buffers(ID3D11Device *device,
                                ID3D11DeviceContext *context, bool warp)
{
    context->ClearState();
    // FXC rejects relative SAMPLE_INFO/POS. WARP faults on class buffer reads,
    // so its fixed-slot reads provide independent bytes for the native classes.
    static const char body[] =
        "interface Data{uint4 Value();};"
        "ByteAddressBuffer rawInfo:register(t1);"
        "StructuredBuffer<uint4> structuredInfo:register(t127);"
        "Buffer<uint4> typedInfo:register(t63);"
        "Texture2DMS<float> samples:register(t5);"
        "Texture2DMSArray<float> sampleArray:register(t126);"
        "class Raw:Data{ByteAddressBuffer b;uint4 Value(){uint n;VIEW(b,rawInfo).GetDimensions(n);"
        "return uint4(VIEW(b,rawInfo).Load3(16),n);}};"
        "class Structured:Data{StructuredBuffer<uint4> b;uint4 Value(){uint n,s;"
        "VIEW(b,structuredInfo).GetDimensions(n,s);return uint4(VIEW(b,structuredInfo)[1].xyz,n);}};"
        "class Typed:Data{Buffer<uint4> b;uint4 Value(){uint n;VIEW(b,typedInfo).GetDimensions(n);"
        "return uint4(VIEW(b,typedInfo).Load(1).xyz,n);}};"
        "class Samples:Data{Texture2DMS<float> b;uint4 Value(){uint w,h,n;"
        "samples.GetDimensions(w,h,n);float2 p=samples.GetSamplePosition(1);"
        "return uint4(uint(VIEW(b,samples).Load(int2(0,0),1)),asuint(p),n);}};"
        "class SampleArray:Data{Texture2DMSArray<float> b;uint4 Value(){uint w,h,a,n;"
        "sampleArray.GetDimensions(w,h,a,n);float2 p=sampleArray.GetSamplePosition(1);"
        "return uint4(uint(VIEW(b,sampleArray).Load(int3(0,0,1),1)),asuint(p),n);}};"
        "Data choice;uint4 ps():SV_Target{return choice.Value();}"
        "RWByteAddressBuffer output:register(u0);[numthreads(1,1,1)]"
        "void cs(){output.Store4(0,choice.Value());}";
    const char *prefix = warp ? "#define VIEW(member,fixed) fixed\n"
                              : "#define VIEW(member,fixed) member\n";
    const size_t prefixBytes = lstrlenA(prefix);
    char source[sizeof(body) + 64];
    memcpy(source, prefix, prefixBytes);
    memcpy(source + prefixBytes, body, sizeof(body));
    const size_t bytes = prefixBytes + sizeof(body) - 1;
    ID3D11ClassLinkage *linkage = nullptr;
    ID3D11PixelShader *pixel = nullptr;
    ID3D11ComputeShader *compute = nullptr;
    sm5_linkage_shaders(device, source, bytes, &linkage, &pixel, &compute);
    const char *names[] = {"Raw", "Structured", "Typed", "Samples",
                           "SampleArray"};
    const UINT slots[] = {1, 127, 63, 5, 126};
    const UINT expected[5][4] = {{7, 8, 9, 32},
                                 {7, 8, 9, 2},
                                 {7, 8, 9, 2},
                                 {7, 0x3ec00000, 0xbe000000, 4},
                                 {7, 0x3ec00000, 0xbe000000, 4}};
    ID3D11ClassInstance *instances[5] = {};
    ID3D11ShaderResourceView *resources[5] = {};
    for (UINT i = 0; i < 5; i++) {
        require(linkage->CreateClassInstance(names[i], 0, 0, slots[i], 0,
                                             &instances[i]));
        if (i < 3) {
            const UINT values[8] = {1, 2, 3, 4, 7, 8, 9, 10};
            D3D11_BUFFER_DESC desc = {};
            desc.ByteWidth = sizeof(values);
            desc.Usage = D3D11_USAGE_IMMUTABLE;
            desc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
            desc.MiscFlags = i == 0 ? D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS
                             : i == 1 ? D3D11_RESOURCE_MISC_BUFFER_STRUCTURED
                                      : 0;
            desc.StructureByteStride = i == 1 ? 16 : 0;
            D3D11_SUBRESOURCE_DATA initial = {values, 0, 0};
            ID3D11Buffer *buffer = nullptr;
            require(device->CreateBuffer(&desc, &initial, &buffer));
            D3D11_SHADER_RESOURCE_VIEW_DESC view = {};
            view.Format = i == 0   ? DXGI_FORMAT_R32_TYPELESS
                          : i == 1 ? DXGI_FORMAT_UNKNOWN
                                   : DXGI_FORMAT_R32G32B32A32_UINT;
            view.ViewDimension = i == 0 ? D3D11_SRV_DIMENSION_BUFFEREX
                                        : D3D11_SRV_DIMENSION_BUFFER;
            view.BufferEx.NumElements = i == 0 ? 8 : 2;
            view.BufferEx.Flags = i == 0 ? D3D11_BUFFEREX_SRV_FLAG_RAW : 0;
            require(
                device->CreateShaderResourceView(buffer, &view, &resources[i]));
            buffer->Release();
        } else {
            D3D11_TEXTURE2D_DESC desc = {};
            desc.Width = desc.Height = desc.MipLevels = 1;
            desc.ArraySize = i == 3 ? 1 : 2;
            desc.Format = DXGI_FORMAT_R32_FLOAT;
            desc.SampleDesc.Count = 4;
            desc.SampleDesc.Quality = D3D11_STANDARD_MULTISAMPLE_PATTERN;
            desc.BindFlags =
                D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET;
            ID3D11Texture2D *image = nullptr;
            ID3D11RenderTargetView *view = nullptr;
            require(device->CreateTexture2D(&desc, nullptr, &image));
            require(device->CreateShaderResourceView(image, nullptr,
                                                     &resources[i]));
            require(device->CreateRenderTargetView(image, nullptr, &view));
            const float clear[4] = {7, 0, 0, 0};
            context->ClearRenderTargetView(view, clear);
            view->Release();
            image->Release();
        }
        context->PSSetShaderResources(slots[i], 1, &resources[i]);
    }
    ID3D11VertexShader *vertex = sm41_triangle(device, "vs_5_0");
    auto [target, view, staging] =
        readback_target(device, 5, 1, DXGI_FORMAT_R32G32B32A32_UINT);
    context->VSSetShader(vertex, nullptr, 0);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    context->OMSetRenderTargets(1, &view, nullptr);
    for (UINT i = 0; i < 5; i++) {
        D3D11_VIEWPORT viewport = {float(i), 0, 1, 1, 0, 1};
        context->RSSetViewports(1, &viewport);
        context->PSSetShader(pixel, &instances[i], 1);
        context->Draw(3, 0);
    }
    context->CopyResource(staging, target);
    D3D11_MAPPED_SUBRESOURCE map = {};
    require(context->Map(staging, 0, D3D11_MAP_READ, 0, &map));
    const auto *pixels = static_cast<const UINT *>(map.pData);
    for (UINT i = 0; i < 5; i++) {
        for (UINT lane = 0; lane < 4; lane++) {
            if (pixels[i * 4 + lane] != expected[i][lane]) {
                record("sm5-linkage-buffer-pixel", warp, i * 4 + lane,
                       pixels[i * 4 + lane], E_FAIL);
                require(E_FAIL);
            }
        }
    }
    context->Unmap(staging, 0);
    context->ClearState();
    D3D11_BUFFER_DESC buffer = {};
    buffer.ByteWidth = 16;
    buffer.BindFlags = D3D11_BIND_UNORDERED_ACCESS;
    buffer.MiscFlags = D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS;
    ID3D11Buffer *output = nullptr, *readback = nullptr;
    ID3D11UnorderedAccessView *uav = nullptr;
    require(device->CreateBuffer(&buffer, nullptr, &output));
    D3D11_UNORDERED_ACCESS_VIEW_DESC raw = {};
    raw.Format = DXGI_FORMAT_R32_TYPELESS;
    raw.ViewDimension = D3D11_UAV_DIMENSION_BUFFER;
    raw.Buffer.NumElements = 4;
    raw.Buffer.Flags = D3D11_BUFFER_UAV_FLAG_RAW;
    require(device->CreateUnorderedAccessView(output, &raw, &uav));
    buffer.BindFlags = buffer.MiscFlags = 0;
    buffer.Usage = D3D11_USAGE_STAGING;
    buffer.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    require(device->CreateBuffer(&buffer, nullptr, &readback));
    context->CSSetUnorderedAccessViews(0, 1, &uav, nullptr);
    for (UINT i = 0; i < 5; i++) {
        context->CSSetShaderResources(slots[i], 1, &resources[i]);
    }
    for (UINT i = 0; i < 5; i++) {
        context->CSSetShader(compute, &instances[i], 1);
        context->Dispatch(1, 1, 1);
        context->CopyResource(readback, output);
        require(context->Map(readback, 0, D3D11_MAP_READ, 0, &map));
        const auto *words = static_cast<const UINT *>(map.pData);
        for (UINT lane = 0; lane < 4; lane++) {
            if (words[lane] != expected[i][lane]) {
                record("sm5-linkage-buffer-compute", warp, i * 4 + lane,
                       words[lane], E_FAIL);
                require(E_FAIL);
            }
        }
        context->Unmap(readback, 0);
    }
    context->ClearState();
    for (auto instance : instances) {
        instance->Release();
    }
    for (auto resource : resources) {
        resource->Release();
    }
    linkage->Release();
    pixel->Release();
    compute->Release();
    vertex->Release();
    view->Release();
    target->Release();
    staging->Release();
    output->Release();
    readback->Release();
    uav->Release();
    record("sm5-linkage-buffers", warp, 5, 5, S_OK);
}
