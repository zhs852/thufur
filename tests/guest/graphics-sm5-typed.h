// SM5 typed buffer and image UAVs, their formats and casts.
static void sm5_typed_buffers(ID3D11Device *device,
                              ID3D11DeviceContext *context, bool warp)
{
    ID3D11DeviceContext1 *context1 = nullptr;
    require(context->QueryInterface(__uuidof(ID3D11DeviceContext1),
                                    reinterpret_cast<void **>(&context1)));
    const DXGI_FORMAT formats[] = {DXGI_FORMAT_R32_UINT, DXGI_FORMAT_R32_SINT,
                                   DXGI_FORMAT_R32_FLOAT};
    const char *types[] = {"uint", "int", "float"};
    for (UINT kind = 0; kind < ARRAYSIZE(formats); kind++) {
        auto checked = [kind](HRESULT result, UINT step) {
            if (FAILED(result)) {
                record("sm5-typed-buffer-api", kind, step, 0, result);
            }
            require(result);
        };
        UINT initial[16], canary[32];
        for (auto &value : initial) {
            value = 0xdeadbeef;
        }
        for (auto &value : canary) {
            value = 0xdeadbeef;
        }
        const UINT inputs[][4] = {
            {0xf0000000, 0x80000000, 1, 0xffffffff},
            {0x80000000, 0xffffffff, 2, 0x7fffffff},
            {0x3e800000, 0x3f000000, 0x3f400000, 0x3f800000}};
        memcpy(initial + 2, inputs[kind], sizeof(inputs[0]));
        D3D11_BUFFER_DESC desc = {};
        desc.ByteWidth = sizeof(initial);
        desc.BindFlags = D3D11_BIND_UNORDERED_ACCESS;
        D3D11_SUBRESOURCE_DATA data = {initial, 0, 0};
        ID3D11Buffer *source = nullptr, *output = nullptr,
                     *readSource = nullptr, *readOutput = nullptr;
        checked(device->CreateBuffer(&desc, &data, &source), 0);
        desc.ByteWidth = sizeof(canary);
        desc.MiscFlags = D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS;
        data.pSysMem = canary;
        checked(device->CreateBuffer(&desc, &data, &output), 1);
        desc.MiscFlags = desc.BindFlags = 0;
        desc.Usage = D3D11_USAGE_STAGING;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
        checked(device->CreateBuffer(&desc, nullptr, &readOutput), 2);
        desc.ByteWidth = sizeof(initial);
        checked(device->CreateBuffer(&desc, nullptr, &readSource), 3);
        ID3D11UnorderedAccessView *views[2] = {};
        D3D11_UNORDERED_ACCESS_VIEW_DESC view = {};
        view.Format = formats[kind];
        view.ViewDimension = D3D11_UAV_DIMENSION_BUFFER;
        view.Buffer.FirstElement = 2;
        view.Buffer.NumElements = 4;
        checked(device->CreateUnorderedAccessView(source, &view, &views[0]), 4);
        view.Format = DXGI_FORMAT_R32_TYPELESS;
        view.Buffer.FirstElement = 4;
        view.Buffer.NumElements = 24;
        view.Buffer.Flags = D3D11_BUFFER_UAV_FLAG_RAW;
        checked(device->CreateUnorderedAccessView(output, &view, &views[1]), 5);
        const UINT clearBits[4] = {0x7fc12345, 1, 2, 3};
        const float clearFloat[4] = {-0.0f, 2, 3, 4};
        for (UINT pass = 0; pass < (kind == 2 ? 2u : 1u); pass++) {
            if (pass) {
                context->ClearUnorderedAccessViewFloat(views[0], clearFloat);
            } else {
                context->ClearUnorderedAccessViewUint(views[0], clearBits);
            }
            context->CopyResource(readSource, source);
            D3D11_MAPPED_SUBRESOURCE clearMap = {};
            checked(context->Map(readSource, 0, D3D11_MAP_READ, 0, &clearMap),
                    9);
            const auto *cleared = static_cast<const UINT *>(clearMap.pData);
            for (UINT i = 0; i < 16; i++) {
                UINT expected = i >= 2 && i < 6
                                    ? (pass ? 0x80000000 : clearBits[0])
                                    : initial[i];
                if (cleared[i] != expected) {
                    record("sm5-clear-buffer-bits", kind, i, cleared[i],
                           E_FAIL);
                    require(E_FAIL);
                }
            }
            context->Unmap(readSource, 0);
        }
        context->UpdateSubresource(source, 0, nullptr, initial, 0, 0);
        context->ClearUnorderedAccessViewUint(views[1], clearBits);
        context->CopyResource(readOutput, output);
        D3D11_MAPPED_SUBRESOURCE rawClearMap = {};
        checked(context->Map(readOutput, 0, D3D11_MAP_READ, 0, &rawClearMap),
                10);
        const auto *rawClear = static_cast<const UINT *>(rawClearMap.pData);
        for (UINT i = 0; i < 32; i++) {
            UINT expected = i >= 4 && i < 28 ? clearBits[0] : canary[i];
            require(rawClear[i] == expected ? S_OK : E_FAIL);
        }
        context->Unmap(readOutput, 0);
        if (kind == 0) {
            const FLOAT numeric[4] = {7.75f, 99, 100, 101};
            const D3D11_RECT rectangle = {21, 0, 24, 1};
            for (UINT pass = 0; pass < 2; pass++) {
                context1->ClearView(views[1], numeric,
                                    pass ? nullptr : &rectangle, pass ? 0 : 1);
                context->CopyResource(readOutput, output);
                D3D11_MAPPED_SUBRESOURCE mapped = {};
                require(
                    context->Map(readOutput, 0, D3D11_MAP_READ, 0, &mapped));
                const auto *actual = static_cast<const UINT *>(mapped.pData);
                for (UINT i = 0; i < 32; i++) {
                    UINT expected = i < 4 || i >= 28  ? canary[i]
                                    : pass || i >= 25 ? 7
                                                      : clearBits[0];
                    require(actual[i] == expected ? S_OK : E_FAIL);
                }
                context->Unmap(readOutput, 0);
            }
        }
        context->UpdateSubresource(output, 0, nullptr, canary, 0, 0);
        char shaderSource[768];
        int length = wsprintfA(
            shaderSource,
            "RWBuffer<%s> b:register(u0);RWByteAddressBuffer o:register(u1);"
            "[numthreads(6,1,1)]void cs(uint n:SV_DispatchThreadID){uint count;b.GetDimensions(count);"
            "o.Store4(n*16,uint4(asuint(b[n]),count,0,%s));b[n]=%s(%s);}",
            types[kind], kind == 2 ? "0x3f800000" : "1", types[kind],
            kind == 2 ? "float(n)+2" : "n+100");
        ID3DBlob *code = compile_shader(shaderSource, length, "cs", "cs_5_0");
        ID3D11ComputeShader *shader = nullptr;
        HRESULT shaderResult = device->CreateComputeShader(
            code->GetBufferPointer(), code->GetBufferSize(), nullptr, &shader);
        if (FAILED(shaderResult)) {
            sm5_disassemble(code);
        }
        checked(shaderResult, 6);
        context->CSSetShader(shader, nullptr, 0);
        context->CSSetUnorderedAccessViews(0, 2, views, nullptr);
        context->Dispatch(1, 1, 1);
        context->CopyResource(readSource, source);
        context->CopyResource(readOutput, output);
        D3D11_MAPPED_SUBRESOURCE map = {};
        checked(context->Map(readSource, 0, D3D11_MAP_READ, 0, &map), 7);
        const UINT *words = static_cast<const UINT *>(map.pData);
        for (UINT i = 0; i < 16; i++) {
            UINT expected = 0xdeadbeef;
            if (i >= 2 && i < 6) {
                float number = static_cast<float>(i);
                if (kind == 2) {
                    memcpy(&expected, &number, sizeof(expected));
                } else {
                    expected = 100 + i - 2;
                }
            }
            if (words[i] != expected) {
                record("sm5-typed-source-bits", kind, i, words[i], E_FAIL);
                sm5_disassemble(code);
                require(E_FAIL);
            }
        }
        context->Unmap(readSource, 0);
        checked(context->Map(readOutput, 0, D3D11_MAP_READ, 0, &map), 8);
        words = static_cast<const UINT *>(map.pData);
        for (UINT i = 0; i < 32; i++) {
            UINT expected = 0xdeadbeef;
            if (i >= 4 && i < 28) {
                UINT n = (i - 4) / 4, lane = i % 4;
                expected = lane == 0   ? (n < 4 ? inputs[kind][n] : 0)
                           : lane == 1 ? 4
                           : lane == 2 ? 0
                           : kind == 2 ? 0x3f800000
                                       : 1;
            }
            if (words[i] != expected) {
                record("sm5-typed-buffer-bits", kind, i, words[i], E_FAIL);
                sm5_disassemble(code);
                require(E_FAIL);
            }
        }
        context->Unmap(readOutput, 0);
        context->ClearState();
        shader->Release();
        code->Release();
        for (auto *bound : views) {
            bound->Release();
        }
        readOutput->Release();
        readSource->Release();
        output->Release();
        source->Release();
        record("sm5-typed-buffer", kind, warp, formats[kind], S_OK);
    }
    context1->Release();
}

static void sm5_typed_images(ID3D11Device *device, ID3D11DeviceContext *context,
                             bool warp)
{
    const DXGI_FORMAT formats[] = {DXGI_FORMAT_R32_UINT, DXGI_FORMAT_R32_SINT,
                                   DXGI_FORMAT_R32_FLOAT, DXGI_FORMAT_R32_UINT,
                                   DXGI_FORMAT_R32_FLOAT};
    const char *resources[] = {"RWTexture1D", "RWTexture1DArray", "RWTexture2D",
                               "RWTexture2DArray",
                               "globallycoherent RWTexture3D"};
    const char *coordinates[] = {
        "uint q=n%3;", "uint2 q=uint2(n%3,n/3);", "uint2 q=uint2(n%3,n/3);",
        "uint3 q=uint3(n%3,1,n/3);", "uint3 q=uint3(n%3,1,n/3);"};
    const char *dimensions[] = {"size.x", "size.x,size.y", "size.x,size.y",
                                "size.x,size.y,size.z", "size.x,size.y,size.z"};
    for (UINT kind = 0; kind < ARRAYSIZE(formats); kind++) {
        auto checked = [kind](HRESULT result, UINT step) {
            if (FAILED(result)) {
                record("sm5-typed-image-api", kind, step, 0, result);
            }
            require(result);
        };
        bool one = kind < 2, array = kind == 1 || kind == 3, volume = kind == 4,
             floating = formats[kind] == DXGI_FORMAT_R32_FLOAT;
        UINT height = one ? 1 : 4, depth = volume ? 8 : 1,
             layers = array ? 3 : 1, threads = kind == 0 ? 3 : 6;
        UINT initial[6][128], canary[36];
        D3D11_SUBRESOURCE_DATA data[6] = {};
        UINT offset = 0;
        for (UINT layer = 0; layer < layers; layer++) {
            for (UINT level = 0; level < 2; level++) {
                UINT sub = layer * 2 + level, w = 4 >> level,
                     h = (height >> level) ? height >> level : 1,
                     z = (depth >> level) ? depth >> level : 1;
                for (UINT i = 0; i < w * h * z; i++) {
                    UINT value = 1000 + offset + i;
                    if (floating) {
                        float number = static_cast<float>(value) / 16;
                        memcpy(&value, &number, sizeof(value));
                    }
                    initial[sub][i] = value;
                }
                offset += w * h * z;
                data[sub] = {initial[sub], w * 4, w * h * 4};
            }
        }
        for (auto &value : canary) {
            value = 0xdeadbeef;
        }
        ID3D11Resource *source = nullptr, *readSource = nullptr;
        if (one) {
            D3D11_TEXTURE1D_DESC desc = {4,
                                         2,
                                         layers,
                                         formats[kind],
                                         D3D11_USAGE_DEFAULT,
                                         D3D11_BIND_UNORDERED_ACCESS,
                                         0,
                                         0};
            checked(
                device->CreateTexture1D(
                    &desc, data, reinterpret_cast<ID3D11Texture1D **>(&source)),
                0);
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
            checked(device->CreateTexture1D(
                        &desc, nullptr,
                        reinterpret_cast<ID3D11Texture1D **>(&readSource)),
                    1);
        } else if (volume) {
            D3D11_TEXTURE3D_DESC desc = {4,
                                         height,
                                         depth,
                                         2,
                                         formats[kind],
                                         D3D11_USAGE_DEFAULT,
                                         D3D11_BIND_UNORDERED_ACCESS,
                                         0,
                                         0};
            checked(
                device->CreateTexture3D(
                    &desc, data, reinterpret_cast<ID3D11Texture3D **>(&source)),
                0);
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
            checked(device->CreateTexture3D(
                        &desc, nullptr,
                        reinterpret_cast<ID3D11Texture3D **>(&readSource)),
                    1);
        } else {
            D3D11_TEXTURE2D_DESC desc = {4,
                                         height,
                                         2,
                                         layers,
                                         formats[kind],
                                         {1, 0},
                                         D3D11_USAGE_DEFAULT,
                                         D3D11_BIND_UNORDERED_ACCESS,
                                         0,
                                         0};
            checked(
                device->CreateTexture2D(
                    &desc, data, reinterpret_cast<ID3D11Texture2D **>(&source)),
                0);
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
            checked(device->CreateTexture2D(
                        &desc, nullptr,
                        reinterpret_cast<ID3D11Texture2D **>(&readSource)),
                    1);
        }
        D3D11_UNORDERED_ACCESS_VIEW_DESC view = {};
        view.Format = formats[kind];
        view.ViewDimension = one ? (array ? D3D11_UAV_DIMENSION_TEXTURE1DARRAY
                                          : D3D11_UAV_DIMENSION_TEXTURE1D)
                             : volume ? D3D11_UAV_DIMENSION_TEXTURE3D
                             : array  ? D3D11_UAV_DIMENSION_TEXTURE2DARRAY
                                      : D3D11_UAV_DIMENSION_TEXTURE2D;
        view.Texture1DArray.MipSlice = 1;
        if (array || volume) {
            view.Texture1DArray.FirstArraySlice = 1;
            view.Texture1DArray.ArraySize = 2;
        }
        ID3D11UnorderedAccessView *views[2] = {};
        checked(device->CreateUnorderedAccessView(source, &view, &views[0]), 2);
        const UINT clearBits[4] = {0x7fc12345, 1, 2, 3};
        const float clearFloat[4] = {-0.0f, 2, 3, 4};
        for (UINT pass = 0; pass < (floating ? 2u : 1u); pass++) {
            if (pass) {
                context->ClearUnorderedAccessViewFloat(views[0], clearFloat);
            } else {
                context->ClearUnorderedAccessViewUint(views[0], clearBits);
            }
            context->CopyResource(readSource, source);
            for (UINT layer = 0; layer < layers; layer++) {
                for (UINT level = 0; level < 2; level++) {
                    UINT sub = layer * 2 + level, w = 4 >> level,
                         h = (height >> level) ? height >> level : 1,
                         zCount = (depth >> level) ? depth >> level : 1;
                    D3D11_MAPPED_SUBRESOURCE clearMap = {};
                    checked(context->Map(readSource, sub, D3D11_MAP_READ, 0,
                                         &clearMap),
                            9);
                    for (UINT z = 0; z < zCount; z++) {
                        for (UINT y = 0; y < h; y++) {
                            const auto *row = reinterpret_cast<const UINT *>(
                                static_cast<const BYTE *>(clearMap.pData) +
                                z * clearMap.DepthPitch +
                                y * clearMap.RowPitch);
                            bool selected =
                                level == 1 && (volume ? z >= 1 && z < 3
                                                      : !array || layer >= 1);
                            for (UINT x = 0; x < w; x++) {
                                UINT index = (z * h + y) * w + x;
                                UINT expected = selected ? (pass ? 0x80000000
                                                                 : clearBits[0])
                                                         : initial[sub][index];
                                if (row[x] != expected) {
                                    record("sm5-clear-image-bits", kind,
                                           sub * 128 + index, row[x], E_FAIL);
                                    require(E_FAIL);
                                }
                            }
                        }
                    }
                    context->Unmap(readSource, sub);
                }
            }
        }
        for (UINT sub = 0; sub < layers * 2; sub++) {
            context->UpdateSubresource(source, sub, nullptr, data[sub].pSysMem,
                                       data[sub].SysMemPitch,
                                       data[sub].SysMemSlicePitch);
        }
        D3D11_BUFFER_DESC buffer = {};
        buffer.ByteWidth = sizeof(canary);
        buffer.BindFlags = D3D11_BIND_UNORDERED_ACCESS;
        buffer.MiscFlags = D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS;
        D3D11_SUBRESOURCE_DATA outputData = {canary, 0, 0};
        ID3D11Buffer *output = nullptr, *readOutput = nullptr;
        checked(device->CreateBuffer(&buffer, &outputData, &output), 3);
        buffer.Usage = D3D11_USAGE_STAGING;
        buffer.BindFlags = buffer.MiscFlags = 0;
        buffer.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
        checked(device->CreateBuffer(&buffer, nullptr, &readOutput), 4);
        view = {};
        view.Format = DXGI_FORMAT_R32_TYPELESS;
        view.ViewDimension = D3D11_UAV_DIMENSION_BUFFER;
        view.Buffer = {4, 28, D3D11_BUFFER_UAV_FLAG_RAW};
        checked(device->CreateUnorderedAccessView(output, &view, &views[1]), 5);
        char shaderSource[2048];
        const char *type = floating ? "float" : kind == 1 ? "int" : "uint";
        int length = wsprintfA(
            shaderSource,
            "%s<%s> b:register(u0);RWByteAddressBuffer o:register(u1);"
            "[numthreads(%u,1,1)]void cs(uint n:SV_DispatchThreadID){%s"
            "o.Store4(n*16,uint4(asuint(b[q]),0,0,%s));"
            "if(n==0){uint4 size=uint4(0,0,0,1);b.GetDimensions(%s);o.Store4(96,size);}"
            "b[q]=%s(%s);}",
            resources[kind], type, threads, coordinates[kind],
            floating ? "0x3f800000" : "1", dimensions[kind], type,
            floating ? "float(n)+2" : "n+100");
        ID3DBlob *code = compile_shader(shaderSource, length, "cs", "cs_5_0");
        ID3D11ComputeShader *shader = nullptr;
        checked(device->CreateComputeShader(code->GetBufferPointer(),
                                            code->GetBufferSize(), nullptr,
                                            &shader),
                6);
        context->CSSetShader(shader, nullptr, 0);
        context->CSSetUnorderedAccessViews(0, 2, views, nullptr);
        context->Dispatch(1, 1, 1);
        context->CopyResource(readOutput, output);
        D3D11_MAPPED_SUBRESOURCE map = {};
        checked(context->Map(readOutput, 0, D3D11_MAP_READ, 0, &map), 7);
        const UINT *words = static_cast<const UINT *>(map.pData);
        for (UINT i = 0; i < ARRAYSIZE(canary); i++) {
            UINT expected = 0xdeadbeef;
            if (i >= 4 && i < 4 + threads * 4) {
                UINT n = (i - 4) / 4, lane = i % 4, x = n % 3, row = n / 3;
                UINT layer = array ? row + 1 : 0, z = volume ? row + 1 : 0,
                     y = one               ? 0
                         : array || volume ? 1
                                           : row;
                expected =
                    lane == 0
                        ? (x < 2 ? initial[layer * 2 + 1]
                                          [(z * (one ? 1 : 2) + y) * 2 + x]
                                 : 0)
                    : lane == 3 ? (floating ? 0x3f800000 : 1)
                                : 0;
            } else if (i >= 28 && i < 32) {
                const UINT size[] = {2, one ? (array ? 2u : 0u) : 2u,
                                     volume          ? 4u
                                     : !one && array ? 2u
                                                     : 0u,
                                     1};
                expected = size[i - 28];
            }
            if (words[i] != expected) {
                record("sm5-typed-image-bits", kind, i, words[i], E_FAIL);
                sm5_disassemble(code);
                require(E_FAIL);
            }
        }
        context->Unmap(readOutput, 0);
        const char *point = one ? (array ? "uint2 q=uint2(0,0);" : "uint q=0;")
                            : array || volume ? "uint3 q=uint3(0,1,0);"
                                              : "uint2 q=uint2(0,0);";
        // Exchange carries uint bits even for an R32_FLOAT UAV.
        length = wsprintfA(
            shaderSource,
            "%s<%s> b:register(u0);RWByteAddressBuffer o:register(u1);"
            "[numthreads(16,1,1)]void cs(uint n:SV_DispatchThreadID){%s%s r;"
            "%s(b[q],%s,r);o.Store(n*4,asuint(r));DeviceMemoryBarrierWithGroupSync();"
            "if(n==0)o.Store4(64,uint4(asuint(b[q]),0,0,%s));}",
            resources[kind], type, point, floating ? "uint" : type,
            floating ? "InterlockedExchange" : "InterlockedAdd",
            floating ? "0x80000000u" : "1", floating ? "0x3f800000" : "1");
        ID3DBlob *atomicCode =
            compile_shader(shaderSource, length, "cs", "cs_5_0");
        ID3D11ComputeShader *atomicShader = nullptr;
        checked(device->CreateComputeShader(atomicCode->GetBufferPointer(),
                                            atomicCode->GetBufferSize(),
                                            nullptr, &atomicShader),
                9);
        context->UpdateSubresource(output, 0, nullptr, canary, 0, 0);
        context->CSSetShader(atomicShader, nullptr, 0);
        context->Dispatch(1, 1, 1);
        context->CopyResource(readOutput, output);
        checked(context->Map(readOutput, 0, D3D11_MAP_READ, 0, &map), 10);
        words = static_cast<const UINT *>(map.pData);
        UINT seen = 0, original = 0;
        for (UINT i = 0; i < 36; i++) {
            UINT expected = 0xdeadbeef;
            if (i >= 4 && i < 20) {
                if (floating) {
                    if (words[i] != 0x40000000 && words[i] != 0x80000000) {
                        record("sm5-texture-atomic-return", kind, i, words[i],
                               E_FAIL);
                        sm5_disassemble(atomicCode);
                        require(E_FAIL);
                    }
                    original += words[i] == 0x40000000;
                } else {
                    require(words[i] >= 100 && words[i] < 116 ? S_OK : E_FAIL);
                    seen |= 1u << (words[i] - 100);
                }
                continue;
            }
            if (i >= 20 && i < 24) {
                const UINT loaded[] = {floating ? 0x80000000u : 116u, 0, 0,
                                       floating ? 0x3f800000u : 1u};
                expected = loaded[i - 20];
            }
            if (words[i] != expected) {
                record("sm5-texture-atomic-bits", kind, i, words[i], E_FAIL);
                sm5_disassemble(atomicCode);
                require(E_FAIL);
            }
        }
        require(floating         ? (original == 1 ? S_OK : E_FAIL)
                : seen == 0xffff ? S_OK
                                 : E_FAIL);
        context->Unmap(readOutput, 0);
        if (!floating) {
            length = wsprintfA(
                shaderSource,
                "%s<%s> b:register(u0);RWByteAddressBuffer o:register(u1);"
                "[numthreads(1,1,1)]void cs(){%s%s r;"
                "InterlockedExchange(b[q],%s,r);o.Store(0,asuint(r));"
                "InterlockedMin(b[q],%s,r);o.Store(4,asuint(r));"
                "InterlockedMin(b[q],1,r);o.Store(8,asuint(r));"
                "InterlockedMax(b[q],17,r);o.Store(12,asuint(r));"
                "InterlockedAnd(b[q],31,r);o.Store(16,asuint(r));"
                "InterlockedOr(b[q],85,r);o.Store(20,asuint(r));"
                "InterlockedXor(b[q],15,r);o.Store(24,asuint(r));"
                "InterlockedCompareExchange(b[q],90,123,r);o.Store(28,asuint(r));"
                "InterlockedCompareExchange(b[q],90,987,r);o.Store(32,asuint(r));}",
                resources[kind], type, point, type,
                kind == 1 ? "asint(0xf0000000)" : "0xf0000000u",
                kind == 1 ? "asint(0x80000000)" : "0x80000000u");
            ID3DBlob *sequenceCode =
                compile_shader(shaderSource, length, "cs", "cs_5_0");
            ID3D11ComputeShader *sequence = nullptr;
            checked(device->CreateComputeShader(
                        sequenceCode->GetBufferPointer(),
                        sequenceCode->GetBufferSize(), nullptr, &sequence),
                    11);
            context->UpdateSubresource(output, 0, nullptr, canary, 0, 0);
            context->CSSetShader(sequence, nullptr, 0);
            context->Dispatch(1, 1, 1);
            context->CopyResource(readOutput, output);
            checked(context->Map(readOutput, 0, D3D11_MAP_READ, 0, &map), 12);
            words = static_cast<const UINT *>(map.pData);
            const UINT expected[] = {
                116, 0xf0000000, 0x80000000, kind == 1 ? 0x80000000u : 1u,
                17,  17,         85,         90,
                123};
            for (UINT i = 0; i < 36; i++) {
                UINT value = i >= 4 && i < 4 + ARRAYSIZE(expected)
                                 ? expected[i - 4]
                                 : 0xdeadbeef;
                if (words[i] != value) {
                    record("sm5-texture-atomic-sequence", kind, i, words[i],
                           E_FAIL);
                    sm5_disassemble(sequenceCode);
                    require(E_FAIL);
                }
            }
            context->Unmap(readOutput, 0);
            sequence->Release();
            sequenceCode->Release();
        }
        atomicShader->Release();
        atomicCode->Release();
        context->CopyResource(readSource, source);
        for (UINT layer = 0; layer < layers; layer++) {
            for (UINT level = 0; level < 2; level++) {
                UINT sub = layer * 2 + level, w = 4 >> level,
                     h = (height >> level) ? height >> level : 1,
                     zs = (depth >> level) ? depth >> level : 1;
                checked(context->Map(readSource, sub, D3D11_MAP_READ, 0, &map),
                        8);
                for (UINT z = 0; z < zs; z++) {
                    for (UINT y = 0; y < h; y++) {
                        words = reinterpret_cast<const UINT *>(
                            static_cast<const BYTE *>(map.pData) +
                            z * map.DepthPitch + y * map.RowPitch);
                        for (UINT x = 0; x < w; x++) {
                            UINT expected = initial[sub][(z * h + y) * w + x];
                            bool selected =
                                level == 1 && (!array || layer >= 1) &&
                                (!volume || (z >= 1 && z < 3)) &&
                                (one || (!array && !volume) || y == 1);
                            if (selected) {
                                UINT row = array    ? layer - 1
                                           : volume ? z - 1
                                           : one    ? 0
                                                    : y,
                                     n = row * 3 + x;
                                expected = n + 100;
                                if (floating) {
                                    float value = static_cast<float>(n + 2);
                                    memcpy(&expected, &value, sizeof(expected));
                                }
                                if (n == 0) {
                                    expected = floating ? 0x80000000 : 123;
                                }
                            }
                            if (words[x] != expected) {
                                record("sm5-typed-image-source", kind, sub,
                                       (z * h + y) * w + x, E_FAIL);
                                require(E_FAIL);
                            }
                        }
                    }
                }
                context->Unmap(readSource, sub);
            }
        }
        context->ClearState();
        shader->Release();
        code->Release();
        for (auto *bound : views) {
            bound->Release();
        }
        readOutput->Release();
        output->Release();
        readSource->Release();
        source->Release();
        record("sm5-typed-image", kind, warp, formats[kind], S_OK);
    }
}

static void sm5_typed_formats(ID3D11Device *device,
                              ID3D11DeviceContext *context, bool warp,
                              bool buffer = false)
{
    context->ClearState();
    ID3D11DeviceContext1 *context1 = nullptr;
    require(context->QueryInterface(__uuidof(ID3D11DeviceContext1),
                                    reinterpret_cast<void **>(&context1)));
    ID3D11ComputeShader *shaders[3] = {};
    const char *types[] = {"float", "uint", "int"};
    for (UINT type = 0; type < 3; type++) {
        char source[384];
        wsprintfA(source,
                  "cbuffer C:register(b0){float4 v;}"
                  "%s<%s4> a:register(u0);"
                  "[numthreads(1,1,1)]void main(){a[%s]=%s4(v);%s}",
                  buffer ? "RWBuffer" : "RWTexture2DArray", types[type],
                  buffer ? "0" : "uint3(0,0,0)", types[type],
                  buffer ? "a[4]=0; a[0xffffffff]=0;" : "");
        ID3DBlob *code =
            compile_shader(source, lstrlenA(source), "main", "cs_5_0");
        require(device->CreateComputeShader(code->GetBufferPointer(),
                                            code->GetBufferSize(), nullptr,
                                            &shaders[type]));
        code->Release();
    }
    D3D11_BUFFER_DESC controlDesc = {};
    controlDesc.ByteWidth = 16;
    controlDesc.BindFlags = D3D11_BIND_CONSTANT_BUFFER;
    ID3D11Buffer *control = nullptr;
    require(device->CreateBuffer(&controlDesc, nullptr, &control));
    context->CSSetConstantBuffers(0, 1, &control);
    char pixelSource[256];
    wsprintfA(pixelSource,
              "cbuffer C:register(b0){float4 v;}"
              "%s<uint4> a:register(u0);"
              "void ps(){a[%s]=uint4(v);}",
              buffer ? "RWBuffer" : "RWTexture2DArray",
              buffer ? "0" : "uint3(0,0,0)");
    ID3D11PixelShader *pixelShader = pixel_shader(
        device, pixelSource, lstrlenA(pixelSource), "ps", "ps_5_0");
    ID3D11VertexShader *vertexShader = sm41_triangle(device, "vs_5_0");
    D3D11_DEPTH_STENCIL_DESC depth = {};
    depth.DepthFunc = D3D11_COMPARISON_ALWAYS;
    ID3D11DepthStencilState *disabled = nullptr;
    require(device->CreateDepthStencilState(&depth, &disabled));
    D3D11_RASTERIZER_DESC raster = {};
    raster.FillMode = D3D11_FILL_SOLID;
    raster.CullMode = D3D11_CULL_NONE;
    raster.DepthClipEnable = TRUE;
    ID3D11RasterizerState *rasterizer = nullptr;
    require(device->CreateRasterizerState(&raster, &rasterizer));
    using graphics_formats::ColorFormat;
    static const ColorFormat rgba = {DXGI_FORMAT_R8G8B8A8_UNORM,
                                     DXGI_FORMAT_R8G8B8A8_UNORM, 4, 0x80bf8040,
                                     0};
    auto run = [&](const ColorFormat &format) {
        BYTE expected[4][256];
        memset(expected, 0xa5, sizeof(expected));
        D3D11_SUBRESOURCE_DATA data[4] = {};
        for (UINT sub = 0; sub < 4; sub++) {
            UINT w = 4 >> (sub % 2);
            data[sub] = {expected[sub], w * format.unit, w * w * format.unit};
        }
        if (buffer && format.view == DXGI_FORMAT_A8_UNORM) {
            return;
        }
        ID3D11Resource *image = nullptr, *staging = nullptr;
        D3D11_UNORDERED_ACCESS_VIEW_DESC view = {};
        view.Format = format.view;
        if (buffer) {
            D3D11_BUFFER_DESC desc = {};
            desc.ByteWidth = 8 * format.unit;
            desc.BindFlags = D3D11_BIND_UNORDERED_ACCESS;
            ID3D11Buffer *resource = nullptr, *readback = nullptr;
            require(device->CreateBuffer(&desc, &data[0], &resource));
            desc.BindFlags = 0;
            desc.Usage = D3D11_USAGE_STAGING;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
            require(device->CreateBuffer(&desc, nullptr, &readback));
            image = resource;
            staging = readback;
            view.ViewDimension = D3D11_UAV_DIMENSION_BUFFER;
            view.Buffer.FirstElement = 1;
            view.Buffer.NumElements = 4;
        } else {
            D3D11_TEXTURE2D_DESC desc = {};
            desc.Width = desc.Height = 4;
            desc.MipLevels = desc.ArraySize = 2;
            desc.Format = format.resource;
            desc.SampleDesc.Count = 1;
            desc.BindFlags = D3D11_BIND_UNORDERED_ACCESS;
            ID3D11Texture2D *resource = nullptr, *readback = nullptr;
            require(device->CreateTexture2D(&desc, data, &resource));
            desc.BindFlags = 0;
            desc.Usage = D3D11_USAGE_STAGING;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
            require(device->CreateTexture2D(&desc, nullptr, &readback));
            image = resource;
            staging = readback;
            view.ViewDimension = D3D11_UAV_DIMENSION_TEXTURE2DARRAY;
            view.Texture2DArray.MipSlice = view.Texture2DArray.FirstArraySlice =
                1;
            view.Texture2DArray.ArraySize = 1;
        }
        BYTE *selected = expected[buffer ? 0 : 3] + (buffer ? format.unit : 0);
        ID3D11UnorderedAccessView *output = nullptr;
        require(device->CreateUnorderedAccessView(image, &view, &output));
        auto check = [&](const char *label) {
            context->CopyResource(staging, image);
            for (UINT sub = 0; sub < (buffer ? 1u : 4u); sub++) {
                UINT w = buffer ? 8 : 4 >> (sub % 2);
                UINT h = buffer ? 1 : w;
                D3D11_MAPPED_SUBRESOURCE mapped = {};
                require(context->Map(staging, sub, D3D11_MAP_READ, 0, &mapped));
                for (UINT y = 0; y < h; y++) {
                    const BYTE *row = static_cast<const BYTE *>(mapped.pData) +
                                      y * mapped.RowPitch;
                    for (UINT x = 0; x < w * format.unit; x++) {
                        BYTE value = expected[sub][y * w * format.unit + x];
                        if (row[x] != value) {
                            record(label, format.view,
                                   sub * 256 + y * w * format.unit + x,
                                   (UINT(row[x]) << 8) | value, E_FAIL);
                            require(E_FAIL);
                        }
                    }
                }
                context->Unmap(staging, sub);
            }
        };
        const UINT ones[4] = {UINT_MAX, UINT_MAX, UINT_MAX, UINT_MAX};
        context->ClearUnorderedAccessViewUint(output, ones);
        memset(selected, 0xff, 4 * format.unit);
        check("sm5-format-uint-clear");
        UINT64 pixel[] = {format.packed, format.high};
        const D3D11_RECT rectangle = {-1, buffer ? 0 : -1, 1, 1};
        context1->ClearView(output, format.color, &rectangle, 1);
        memcpy(selected, pixel, format.unit);
        check("sm5-format-clear-view-rectangle");
        if (format.view == DXGI_FORMAT_R16G16B16A16_UINT) {
            context1->ClearView(output, format.color, nullptr, 0);
            for (UINT i = 0; i < 4; i++) {
                memcpy(selected + i * format.unit, pixel, format.unit);
            }
            check("sm5-format-clear-view-whole");
        }
        context->ClearUnorderedAccessViewUint(output, ones);
        memset(selected, 0xff, 4 * format.unit);
        if (!format.integer) {
            context->ClearUnorderedAccessViewFloat(output, format.color);
            for (UINT i = 0; i < 4; i++) {
                memcpy(selected + i * format.unit, pixel, format.unit);
            }
            check("sm5-format-float-clear");
            context->ClearUnorderedAccessViewUint(output, ones);
            memset(selected, 0xff, 4 * format.unit);
        }
        context->UpdateSubresource(control, 0, nullptr, format.color, 0, 0);
        context->CSSetShader(shaders[format.integer], nullptr, 0);
        context->CSSetUnorderedAccessViews(0, 1, &output, nullptr);
        context->Dispatch(1, 1, 1);
        memcpy(selected, pixel, format.unit);
        check("sm5-format-store");
        ID3D11UnorderedAccessView *unbound = nullptr;
        context->CSSetUnorderedAccessViews(0, 1, &unbound, nullptr);
        if (format.view == DXGI_FORMAT_R16G16B16A16_UINT) {
            context->ClearUnorderedAccessViewUint(output, ones);
            memset(selected, 0xff, 4 * format.unit);
            memcpy(selected, pixel, format.unit);
            context->OMSetRenderTargetsAndUnorderedAccessViews(
                0, nullptr, nullptr, 0, 1, &output, nullptr);
            context->OMSetDepthStencilState(disabled, 0);
            context->OMSetBlendState(nullptr, nullptr, UINT_MAX);
            context->RSSetState(rasterizer);
            D3D11_VIEWPORT viewport = {0, 0, 1, 1, 0, 1};
            context->RSSetViewports(1, &viewport);
            context->IASetPrimitiveTopology(
                D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context->VSSetShader(vertexShader, nullptr, 0);
            context->PSSetShader(pixelShader, nullptr, 0);
            context->PSSetConstantBuffers(0, 1, &control);
            context->Draw(3, 0);
            check("sm5-format-pixel-store");
            context->OMSetRenderTargetsAndUnorderedAccessViews(
                0, nullptr, nullptr, 0, 1, &unbound, nullptr);
        }
        output->Release();
        staging->Release();
        image->Release();
        require(device->GetDeviceRemovedReason());
        record(buffer ? "sm5-typed-buffer-format" : "sm5-typed-format",
               format.view, warp, format.unit, S_OK);
    };
    static_assert(4 + ARRAYSIZE(graphics_formats::extendedColors) +
                          ARRAYSIZE(graphics_formats::integerColors) + 1 ==
                      40,
                  "Required FL11 typed UAV formats");
    for (UINT i = 0; i < 4; i++) {
        run(graphics_formats::baseColors[i]);
    }
    run(rgba);
    for (const auto &format : graphics_formats::extendedColors) {
        run(format);
    }
    for (const auto &format : graphics_formats::integerColors) {
        run(format);
    }
    context->ClearState();
    context1->Release();
    control->Release();
    pixelShader->Release();
    vertexShader->Release();
    disabled->Release();
    rasterizer->Release();
    for (auto *shader : shaders) {
        shader->Release();
    }
}

static void sm5_uav_casts(ID3D11Device *device, ID3D11DeviceContext *context,
                          bool warp)
{
    D3D11_TEXTURE2D_DESC unusedDesc = {};
    unusedDesc.Width = unusedDesc.Height = unusedDesc.MipLevels =
        unusedDesc.ArraySize = unusedDesc.SampleDesc.Count = 1;
    unusedDesc.Format = DXGI_FORMAT_R32_FLOAT;
    unusedDesc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
    ID3D11Texture2D *unused = nullptr;
    ID3D11ShaderResourceView *unusedView = nullptr;
    require(device->CreateTexture2D(&unusedDesc, nullptr, &unused));
    require(device->CreateShaderResourceView(unused, nullptr, &unusedView));
    ID3D11ComputeShader *shaders[2][3] = {};
    const char *types[] = {"uint", "int", "float"};
    for (UINT volume = 0; volume < 2; volume++) {
        for (UINT type = 0; type < 3; type++) {
            char source[512];
            wsprintfA(
                source,
                "RWTexture%s<%s> image:register(u0);"
                "Texture1D<float> skipped:register(t0);"
                "[numthreads(1,1,1)]void cs(uint3 id:SV_DispatchThreadID){"
                "%s value=image[uint3(0,0,0)];%s"
                "[branch]if(id.x==17)value=skipped.Load(0);"
                "image[uint3(1,0,0)]=value;}",
                volume ? "3D" : "2DArray", types[type], types[type],
                type == 2 ? "image[uint3(0,0,0)]=asfloat(asuint(value)+1);"
                          : "InterlockedAdd(image[uint3(0,0,0)],1);");
            ID3DBlob *code =
                compile_shader(source, lstrlenA(source), "cs", "cs_5_0",
                               D3DCOMPILE_SKIP_OPTIMIZATION);
            require(device->CreateComputeShader(code->GetBufferPointer(),
                                                code->GetBufferSize(), nullptr,
                                                &shaders[volume][type]));
            code->Release();
        }
    }
    const DXGI_FORMAT formats[] = {
        DXGI_FORMAT_R10G10B10A2_TYPELESS, DXGI_FORMAT_R8G8B8A8_TYPELESS,
        DXGI_FORMAT_R16G16_TYPELESS,      DXGI_FORMAT_R32_TYPELESS,
        DXGI_FORMAT_B8G8R8A8_TYPELESS,    DXGI_FORMAT_B8G8R8X8_TYPELESS,
        DXGI_FORMAT_R16G16_TYPELESS};
    const DXGI_FORMAT views[] = {DXGI_FORMAT_R32_UINT, DXGI_FORMAT_R32_SINT,
                                 DXGI_FORMAT_R32_FLOAT};
    const UINT seed = 0x3f000000;
    UINT data[128];
    for (auto &value : data) {
        value = seed;
    }
    for (UINT index = 0; index < ARRAYSIZE(formats); index++) {
        bool volume = index == ARRAYSIZE(formats) - 1;
        auto checked = [index](HRESULT result, UINT step) {
            if (FAILED(result)) {
                record("sm5-uav-cast-api", index, step, 0, result);
            }
            require(result);
        };
        ID3D11Resource *image = nullptr, *staging = nullptr;
        if (volume) {
            D3D11_TEXTURE3D_DESC desc = {};
            desc.Width = desc.Height = 4;
            desc.Depth = 8;
            desc.MipLevels = 2;
            desc.Format = formats[index];
            desc.BindFlags =
                D3D11_BIND_UNORDERED_ACCESS | D3D11_BIND_SHADER_RESOURCE;
            D3D11_SUBRESOURCE_DATA initial[] = {{data, 16, 64}, {data, 8, 16}};
            ID3D11Texture3D *texture = nullptr, *readback = nullptr;
            checked(device->CreateTexture3D(&desc, initial, &texture), 0);
            desc.BindFlags = 0;
            desc.Usage = D3D11_USAGE_STAGING;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
            checked(device->CreateTexture3D(&desc, nullptr, &readback), 1);
            image = texture;
            staging = readback;
        } else {
            D3D11_TEXTURE2D_DESC desc = {};
            desc.Width = desc.Height = 4;
            desc.MipLevels = desc.ArraySize = 2;
            desc.SampleDesc.Count = 1;
            desc.Format = formats[index];
            desc.BindFlags =
                D3D11_BIND_UNORDERED_ACCESS | D3D11_BIND_SHADER_RESOURCE;
            D3D11_SUBRESOURCE_DATA initial[] = {
                {data, 16, 0}, {data, 8, 0}, {data, 16, 0}, {data, 8, 0}};
            ID3D11Texture2D *texture = nullptr, *readback = nullptr;
            checked(device->CreateTexture2D(&desc, initial, &texture), 0);
            desc.BindFlags = 0;
            desc.Usage = D3D11_USAGE_STAGING;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
            checked(device->CreateTexture2D(&desc, nullptr, &readback), 1);
            image = texture;
            staging = readback;
        }
        for (UINT type = 0; type < 3; type++) {
            D3D11_UNORDERED_ACCESS_VIEW_DESC view = {};
            view.Format = views[type];
            if (volume) {
                view.ViewDimension = D3D11_UAV_DIMENSION_TEXTURE3D;
                view.Texture3D.MipSlice = 1;
                view.Texture3D.FirstWSlice = 1;
                view.Texture3D.WSize = 1;
            } else {
                view.ViewDimension = D3D11_UAV_DIMENSION_TEXTURE2DARRAY;
                view.Texture2DArray.MipSlice = 1;
                view.Texture2DArray.FirstArraySlice = 1;
                view.Texture2DArray.ArraySize = 1;
            }
            ID3D11UnorderedAccessView *uav = nullptr;
            checked(device->CreateUnorderedAccessView(image, &view, &uav),
                    2 + type);
            context->CSSetShader(shaders[volume][type], nullptr, 0);
            context->CSSetShaderResources(0, 1, &unusedView);
            context->CSSetUnorderedAccessViews(0, 1, &uav, nullptr);
            context->Dispatch(1, 1, 1);
            context->ClearState();
            context->CopyResource(staging, image);
            for (UINT sub = 0; sub < (volume ? 2u : 4u); sub++) {
                D3D11_MAPPED_SUBRESOURCE mapped = {};
                checked(context->Map(staging, sub, D3D11_MAP_READ, 0, &mapped),
                        5);
                UINT mip = sub % 2, width = 4 >> mip,
                     depth = volume ? 8 >> mip : 1;
                for (UINT z = 0; z < depth; z++) {
                    for (UINT y = 0; y < width; y++) {
                        const UINT *row = reinterpret_cast<const UINT *>(
                            static_cast<const BYTE *>(mapped.pData) +
                            z * mapped.DepthPitch + y * mapped.RowPitch);
                        for (UINT x = 0; x < width; x++) {
                            bool selected =
                                volume ? (sub == 1 && z == 1) : sub == 3;
                            UINT expected = seed;
                            if (selected && y == 0) {
                                expected += x == 0 ? type + 1 : type;
                            }
                            if (row[x] != expected) {
                                record("sm5-uav-cast-word", index * 3 + type,
                                       row[x], expected, E_FAIL);
                            }
                            require(row[x] == expected ? S_OK : E_FAIL);
                        }
                    }
                }
                context->Unmap(staging, sub);
            }
            uav->Release();
        }
        staging->Release();
        image->Release();
        record("sm5-uav-cast", index, formats[index], warp, S_OK);
    }
    for (auto &dimension : shaders) {
        for (auto shader : dimension) {
            shader->Release();
        }
    }
    unusedView->Release();
    unused->Release();
}
