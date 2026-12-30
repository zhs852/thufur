static void typed_buffer_case(ID3D11Device *device,
                              ID3D11DeviceContext *context,
                              ID3D11Texture2D *output,
                              ID3D11Texture2D *readback, ID3D11Buffer *control,
                              const graphics_formats::ColorFormat &format,
                              UINT count)
{
    UINT support = 0;
    require(device->CheckFormatSupport(format.view, &support));
    require(support & D3D11_FORMAT_SUPPORT_BUFFER ? S_OK : E_FAIL);
    UINT elements = count + 5, bytes = elements * format.unit;
    auto *initial = static_cast<BYTE *>(HeapAlloc(GetProcessHeap(), 0, bytes));
    require(initial ? S_OK : E_OUTOFMEMORY);
    memset(initial, 0xcc, bytes);
    UINT64 pixel[] = {format.packed, format.high};
    for (UINT i = 2; i < count + 2; i++) {
        memcpy(initial + i * format.unit, pixel, format.unit);
    }
    D3D11_SUBRESOURCE_DATA data = {initial, 0, 0};
    D3D11_BUFFER_DESC desc = {};
    desc.ByteWidth = bytes;
    desc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
    ID3D11Buffer *buffers[3] = {};
    for (UINT i = 0; i < ARRAYSIZE(buffers); i++) {
        desc.Usage = i == 2   ? D3D11_USAGE_STAGING
                     : i == 1 ? D3D11_USAGE_IMMUTABLE
                              : D3D11_USAGE_DEFAULT;
        desc.BindFlags = i == 2 ? 0 : D3D11_BIND_SHADER_RESOURCE;
        desc.CPUAccessFlags = i == 2 ? D3D11_CPU_ACCESS_READ : 0;
        require(
            device->CreateBuffer(&desc, i == 2 ? nullptr : &data, &buffers[i]));
    }
    D3D11_SHADER_RESOURCE_VIEW_DESC srv = {};
    srv.Format = format.view;
    srv.ViewDimension = D3D11_SRV_DIMENSION_BUFFER;
    srv.Buffer.FirstElement = 2;
    srv.Buffer.NumElements = count;
    ID3D11ShaderResourceView *view = nullptr;
    require(device->CreateShaderResourceView(buffers[0], &srv, &view));
    context->PSSetShaderResources(0, 1, &view);
    const UINT indices[] = {0, count - 1, count, ~0u, 0, 0};
    D3D11_BOX box = {2 * format.unit, 0, 0, 3 * format.unit, 1, 1};
    for (UINT pass = 0; pass < ARRAYSIZE(indices); pass++) {
        if (pass == 4) {
            BYTE zero[16] = {};
            context->UpdateSubresource(buffers[0], 0, &box, zero, 0, 0);
        } else if (pass == 5) {
            context->CopySubresourceRegion(buffers[0], 0, box.left, 0, 0,
                                           buffers[1], 0, &box);
        }
        UINT values[] = {indices[pass], 0, 0, 0};
        context->UpdateSubresource(control, 0, nullptr, values, 0, 0);
        context->Draw(3, 0);
        auto expected = format;
        expected.sampled =
            pass >= 2 && pass <= 4
                ? (format.unit == 16 ? 0 : format.sampled & 0xff000000)
                : format.sampled;
        color_format_pixels(context, output, readback, expected, false);
    }
    context->CopyResource(buffers[2], buffers[0]);
    D3D11_MAPPED_SUBRESOURCE mapped = {};
    require(context->Map(buffers[2], 0, D3D11_MAP_READ, 0, &mapped));
    const auto *actual = static_cast<const BYTE *>(mapped.pData);
    for (UINT i = 0; i < bytes; i++) {
        if (actual[i] != initial[i]) {
            record("typed-buffer-bytes", i, actual[i], initial[i], E_FAIL);
            require(E_FAIL);
        }
    }
    context->Unmap(buffers[2], 0);
    ID3D11ShaderResourceView *empty = nullptr;
    context->PSSetShaderResources(0, 1, &empty);
    view->Release();
    for (auto *buffer : buffers) {
        buffer->Release();
    }
    require(HeapFree(GetProcessHeap(), 0, initial) ? S_OK : E_FAIL);
    record("typed-buffer-format", format.view, count, bytes, S_OK);
}

__declspec(noinline) static void typed_buffer_workload(bool warp)
{
    using namespace graphics_formats;
    ID3D11Device *device = nullptr;
    ID3D11DeviceContext *context = nullptr;
    require(create_device11(warp, D3D_FEATURE_LEVEL_10_0, &device, &context));
    const char vertexSource[] =
        "float4 vs(uint id:SV_VertexID):SV_Position{"
        "float2 p[3]={float2(-1,-1),float2(-1,3),float2(3,-1)};"
        "return float4(p[id],0,1);}";
    ID3D11VertexShader *vertex = vertex_shader(
        device, vertexSource, sizeof(vertexSource) - 1, "vs", "vs_4_0");
    ID3D11PixelShader *pixels[3] = {};
    const char *types[] = {"float4", "uint4", "int4"};
    for (UINT kind = 0; kind < 3; kind++) {
        char source[512];
        int length = wsprintfA(source,
                               "Buffer<%s> image:register(t0);"
                               "cbuffer C:register(b0){uint index;}"
                               "float4 ps():SV_Target{"
                               "return float4(image.Load(index))%s;}",
                               types[kind], kind ? "/255" : "");
        ID3DBlob *code = nullptr, *errors = nullptr;
        HRESULT result = D3DCompile(source, length, nullptr, nullptr, nullptr,
                                    "ps", "ps_4_0", 0, 0, &code, &errors);
        record("typed-buffer-compile", kind, 0, 0, result);
        if (errors) {
            if (FAILED(result)) {
                DWORD written;
                WriteFile(GetStdHandle(STD_OUTPUT_HANDLE),
                          errors->GetBufferPointer(),
                          static_cast<DWORD>(errors->GetBufferSize() < 4096
                                                 ? errors->GetBufferSize()
                                                 : 4096),
                          &written, nullptr);
            }
            errors->Release();
        }
        require(result);
        result = device->CreatePixelShader(code->GetBufferPointer(),
                                           code->GetBufferSize(), nullptr,
                                           &pixels[kind]);
        record("typed-buffer-shader", kind, 0, 0, result);
        require(result);
        code->Release();
    }
    auto [output, target, readback] =
        readback_target(device, 1, 1, DXGI_FORMAT_B8G8R8A8_UNORM);
    D3D11_BUFFER_DESC cb = {};
    cb.ByteWidth = 16;
    cb.BindFlags = D3D11_BIND_CONSTANT_BUFFER;
    ID3D11Buffer *control = nullptr;
    require(device->CreateBuffer(&cb, nullptr, &control));
    context->PSSetConstantBuffers(0, 1, &control);
    context->VSSetShader(vertex, nullptr, 0);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    context->OMSetRenderTargets(1, &target, nullptr);
    D3D11_VIEWPORT viewport = {0, 0, 1, 1, 0, 1};
    context->RSSetViewports(1, &viewport);
    const ColorFormat formats[] = {
        {DXGI_FORMAT_UNKNOWN, DXGI_FORMAT_R8_UNORM, 1, 0x40, 0xff400000},
        {DXGI_FORMAT_UNKNOWN, DXGI_FORMAT_R16_FLOAT, 2, 0x3400, 0xff400000},
        {DXGI_FORMAT_UNKNOWN, DXGI_FORMAT_R32_FLOAT, 4, 0x3e800000, 0xff400000},
        {DXGI_FORMAT_UNKNOWN, DXGI_FORMAT_R32G32_FLOAT, 8,
         0x3f0000003e800000ull, 0xff408000},
        {DXGI_FORMAT_UNKNOWN, DXGI_FORMAT_R32G32B32A32_FLOAT, 16,
         0x3f0000003e800000ull, 0xff4080bf, 0x3f8000003f400000ull},
        {DXGI_FORMAT_UNKNOWN,
         DXGI_FORMAT_R32_UINT,
         4,
         0x80000000,
         0x01ff0000,
         0,
         {},
         1},
        {DXGI_FORMAT_UNKNOWN,
         DXGI_FORMAT_R32G32B32A32_SINT,
         16,
         0x0000002080000000ull,
         0x01002000,
         0x00000001ffffffffull,
         {},
         2},
    };
    const struct {
        const ColorFormat *data;
        UINT count;
    } groups[] = {{formats, ARRAYSIZE(formats)},
                  {rgbColors, ARRAYSIZE(rgbColors)}};
    for (const auto &group : groups) {
        for (UINT i = 0; i < group.count; i++) {
            const auto &format = group.data[i];
            context->PSSetShader(pixels[format.integer], nullptr, 0);
            typed_buffer_case(device, context, output, readback, control,
                              format, 3);
        }
    }
    context->PSSetShader(pixels[0], nullptr, 0);
    typed_buffer_case(device, context, output, readback, control, formats[2],
                      8193);
    typed_buffer_case(device, context, output, readback, control, formats[4],
                      65537);
    context->ClearState();
    control->Release();
    target->Release();
    readback->Release();
    output->Release();
    for (auto *pixel : pixels) {
        pixel->Release();
    }
    vertex->Release();
    require(device->GetDeviceRemovedReason());
    context->Release();
    device->Release();
    record("typed-buffer-complete", warp, 12, 72, S_OK);
}
