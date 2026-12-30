#include <dxgi1_2.h>

enum class VertexEncoding {
    Float,
    Half,
    Unorm,
    Snorm,
    Uint,
    Sint,
    Unorm10,
    Uint10,
    Float11,
    Bgra,
    Bgrx
};

static void vertex_formats(bool warp)
{
    struct Format {
        DXGI_FORMAT format;
        VertexEncoding encoding;
        UINT components, bits;
    };
    // Required IA rows from the FL10_0 format contract, including Windows 8
    // format additions. Missing components must arrive as (0, 0, 0, 1).
    const Format formats[] = {
        {DXGI_FORMAT_R32G32B32A32_FLOAT, VertexEncoding::Float, 4, 32},
        {DXGI_FORMAT_R32G32B32A32_UINT, VertexEncoding::Uint, 4, 32},
        {DXGI_FORMAT_R32G32B32A32_SINT, VertexEncoding::Sint, 4, 32},
        {DXGI_FORMAT_R32G32B32_FLOAT, VertexEncoding::Float, 3, 32},
        {DXGI_FORMAT_R32G32B32_UINT, VertexEncoding::Uint, 3, 32},
        {DXGI_FORMAT_R32G32B32_SINT, VertexEncoding::Sint, 3, 32},
        {DXGI_FORMAT_R16G16B16A16_FLOAT, VertexEncoding::Half, 4, 16},
        {DXGI_FORMAT_R16G16B16A16_UNORM, VertexEncoding::Unorm, 4, 16},
        {DXGI_FORMAT_R16G16B16A16_UINT, VertexEncoding::Uint, 4, 16},
        {DXGI_FORMAT_R16G16B16A16_SNORM, VertexEncoding::Snorm, 4, 16},
        {DXGI_FORMAT_R16G16B16A16_SINT, VertexEncoding::Sint, 4, 16},
        {DXGI_FORMAT_R32G32_FLOAT, VertexEncoding::Float, 2, 32},
        {DXGI_FORMAT_R32G32_UINT, VertexEncoding::Uint, 2, 32},
        {DXGI_FORMAT_R32G32_SINT, VertexEncoding::Sint, 2, 32},
        {DXGI_FORMAT_R10G10B10A2_UNORM, VertexEncoding::Unorm10, 4, 10},
        {DXGI_FORMAT_R10G10B10A2_UINT, VertexEncoding::Uint10, 4, 10},
        {DXGI_FORMAT_R11G11B10_FLOAT, VertexEncoding::Float11, 3, 11},
        {DXGI_FORMAT_R8G8B8A8_UNORM, VertexEncoding::Unorm, 4, 8},
        {DXGI_FORMAT_R8G8B8A8_UINT, VertexEncoding::Uint, 4, 8},
        {DXGI_FORMAT_R8G8B8A8_SNORM, VertexEncoding::Snorm, 4, 8},
        {DXGI_FORMAT_R8G8B8A8_SINT, VertexEncoding::Sint, 4, 8},
        {DXGI_FORMAT_R16G16_FLOAT, VertexEncoding::Half, 2, 16},
        {DXGI_FORMAT_R16G16_UNORM, VertexEncoding::Unorm, 2, 16},
        {DXGI_FORMAT_R16G16_UINT, VertexEncoding::Uint, 2, 16},
        {DXGI_FORMAT_R16G16_SNORM, VertexEncoding::Snorm, 2, 16},
        {DXGI_FORMAT_R16G16_SINT, VertexEncoding::Sint, 2, 16},
        {DXGI_FORMAT_R32_FLOAT, VertexEncoding::Float, 1, 32},
        {DXGI_FORMAT_R32_UINT, VertexEncoding::Uint, 1, 32},
        {DXGI_FORMAT_R32_SINT, VertexEncoding::Sint, 1, 32},
        {DXGI_FORMAT_R8G8_UNORM, VertexEncoding::Unorm, 2, 8},
        {DXGI_FORMAT_R8G8_UINT, VertexEncoding::Uint, 2, 8},
        {DXGI_FORMAT_R8G8_SNORM, VertexEncoding::Snorm, 2, 8},
        {DXGI_FORMAT_R8G8_SINT, VertexEncoding::Sint, 2, 8},
        {DXGI_FORMAT_R16_FLOAT, VertexEncoding::Half, 1, 16},
        {DXGI_FORMAT_R16_UNORM, VertexEncoding::Unorm, 1, 16},
        {DXGI_FORMAT_R16_UINT, VertexEncoding::Uint, 1, 16},
        {DXGI_FORMAT_R16_SNORM, VertexEncoding::Snorm, 1, 16},
        {DXGI_FORMAT_R16_SINT, VertexEncoding::Sint, 1, 16},
        {DXGI_FORMAT_R8_UNORM, VertexEncoding::Unorm, 1, 8},
        {DXGI_FORMAT_R8_UINT, VertexEncoding::Uint, 1, 8},
        {DXGI_FORMAT_R8_SNORM, VertexEncoding::Snorm, 1, 8},
        {DXGI_FORMAT_R8_SINT, VertexEncoding::Sint, 1, 8},
        {DXGI_FORMAT_B8G8R8A8_UNORM, VertexEncoding::Bgra, 4, 8},
        {DXGI_FORMAT_B8G8R8X8_UNORM, VertexEncoding::Bgrx, 4, 8},
    };
    ID3D11Device *device = nullptr;
    ID3D11DeviceContext *context = nullptr;
    D3D_FEATURE_LEVEL requested = D3D_FEATURE_LEVEL_10_0, actual;
    require(create_device11(warp, requested, &device, &context, &actual));
    require(actual == requested ? S_OK : E_FAIL);
    IDXGIDevice *dxgi = nullptr;
    IDXGIAdapter *adapter = nullptr;
    IDXGIAdapter1 *adapter1 = nullptr;
    require(device->QueryInterface(__uuidof(IDXGIDevice),
                                   reinterpret_cast<void **>(&dxgi)));
    require(dxgi->GetAdapter(&adapter));
    require(adapter->QueryInterface(__uuidof(IDXGIAdapter1),
                                    reinterpret_cast<void **>(&adapter1)));
    DXGI_ADAPTER_DESC1 adapterDescription = {};
    require(adapter1->GetDesc1(&adapterDescription));
    require(!!(adapterDescription.Flags & DXGI_ADAPTER_FLAG_SOFTWARE) == warp
                ? S_OK
                : E_FAIL);
    adapter1->Release();
    adapter->Release();
    dxgi->Release();
    UINT missing = 0;
    for (const auto &format : formats) {
        UINT support = 0;
        HRESULT result = device->CheckFormatSupport(format.format, &support);
        record("vertex-input-support", format.format, support, 0, result);
        require(result);
        missing += !(support & D3D11_FORMAT_SUPPORT_IA_VERTEX_BUFFER);
    }
    record("vertex-input-missing", 0, missing, ARRAYSIZE(formats), S_OK);
    require(missing ? E_FAIL : S_OK);

    const char source[] =
        "struct V{float4 p:SV_Position;nointerpolation float4 c:COLOR0;};"
        "float4 position(uint id){"
        "float2 p[3]={float2(-1,-1),float2(-1,3),float2(3,-1)};"
        "return float4(p[id],0,1);}"
        "V vf(float4 data:DATA,uint id:SV_VertexID){"
        "V v;v.p=position(id);v.c=data;return v;}"
        "V vu(uint4 data:DATA,uint id:SV_VertexID){"
        "V v;v.p=position(id);v.c=float4(data);return v;}"
        "V vi(int4 data:DATA,uint id:SV_VertexID){"
        "V v;v.p=position(id);v.c=float4(data);return v;}"
        "float4 ps(V v):SV_Target{return v.c;}";
    ID3DBlob *blobs[3] = {};
    ID3D11VertexShader *vertices[3] = {};
    const char *entries[] = {"vf", "vu", "vi"};
    for (UINT i = 0; i < 3; i++) {
        blobs[i] =
            compile_shader(source, sizeof(source) - 1, entries[i], "vs_4_0");
        require(device->CreateVertexShader(blobs[i]->GetBufferPointer(),
                                           blobs[i]->GetBufferSize(), nullptr,
                                           &vertices[i]));
    }
    ID3D11PixelShader *pixel =
        pixel_shader(device, source, sizeof(source) - 1, "ps", "ps_4_0");
    D3D11_BUFFER_DESC bufferDescription = {};
    bufferDescription.ByteWidth = 3 * 16;
    bufferDescription.Usage = D3D11_USAGE_DYNAMIC;
    bufferDescription.BindFlags = D3D11_BIND_VERTEX_BUFFER;
    bufferDescription.CPUAccessFlags = D3D11_CPU_ACCESS_WRITE;
    ID3D11Buffer *buffer = nullptr;
    require(device->CreateBuffer(&bufferDescription, nullptr, &buffer));
    auto [target, view, readback] =
        readback_target(device, 1, 1, DXGI_FORMAT_R32G32B32A32_FLOAT);
    context->PSSetShader(pixel, nullptr, 0);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    context->OMSetRenderTargets(1, &view, nullptr);
    D3D11_VIEWPORT viewport = {0, 0, 1, 1, 0, 1};
    context->RSSetViewports(1, &viewport);
    for (const auto &format : formats) {
        BYTE bytes[16] = {};
        float expected[4] = {0, 0, 0, 1};
        UINT shader = format.encoding == VertexEncoding::Uint ||
                              format.encoding == VertexEncoding::Uint10
                          ? 1
                      : format.encoding == VertexEncoding::Sint ? 2
                                                                : 0;
        bool packed = format.encoding == VertexEncoding::Unorm10 ||
                      format.encoding == VertexEncoding::Uint10 ||
                      format.encoding == VertexEncoding::Float11;
        UINT unit = packed ? 4 : format.components * format.bits / 8;
        if (format.encoding == VertexEncoding::Bgra ||
            format.encoding == VertexEncoding::Bgrx) {
            bytes[0] = 0;
            bytes[1] = bytes[2] = 255;
            bytes[3] = format.encoding == VertexEncoding::Bgra ? 255 : 0;
            expected[0] = expected[1] = expected[3] = 1;
        } else if (packed) {
            UINT word = 0, shift = 0;
            for (UINT i = 0; i < format.components; i++) {
                UINT bits = format.encoding == VertexEncoding::Float11
                                ? (i == 2 ? 10 : 11)
                                : (i == 3 ? 2 : 10);
                UINT value = i == 1 ? 0 : (1u << bits) - 1;
                if (format.encoding == VertexEncoding::Float11) {
                    value = 15u << (bits - 5);
                    expected[i] = 1;
                } else {
                    expected[i] = format.encoding == VertexEncoding::Unorm10
                                      ? (value ? 1.f : 0.f)
                                      : static_cast<float>(value);
                }
                word |= value << shift;
                shift += bits;
            }
            memcpy(bytes, &word, sizeof(word));
        } else {
            const float floats[] = {1, -1, .5f, .25f};
            const USHORT halves[] = {0x3c00, 0xbc00, 0x3800, 0x3400};
            for (UINT i = 0; i < format.components; i++) {
                UINT raw = 0;
                UINT maximum =
                    format.bits == 32 ? 0x80000000u : (1u << format.bits) - 1;
                switch (format.encoding) {
                case VertexEncoding::Float:
                    expected[i] = floats[i];
                    memcpy(&raw, &floats[i], sizeof(raw));
                    break;
                case VertexEncoding::Half:
                    raw = halves[i];
                    expected[i] = floats[i];
                    break;
                case VertexEncoding::Unorm:
                    raw = i & 1 ? 0 : maximum;
                    expected[i] = i & 1 ? 0 : 1;
                    break;
                case VertexEncoding::Snorm:
                    raw = i & 1 ? maximum >> 1 : 1u << (format.bits - 1);
                    expected[i] = i & 1 ? 1 : -1;
                    break;
                case VertexEncoding::Uint:
                    raw = i & 1 ? 7 : maximum;
                    expected[i] = static_cast<float>(raw);
                    break;
                case VertexEncoding::Sint:
                    raw = i & 1 ? 7 : 1u << (format.bits - 1);
                    expected[i] = i & 1 ? 7.f : -static_cast<float>(raw);
                    break;
                default:
                    require(E_FAIL);
                }
                memcpy(bytes + i * format.bits / 8, &raw, format.bits / 8);
            }
        }
        D3D11_INPUT_ELEMENT_DESC input = {
            "DATA", 0, format.format, 0, 0, D3D11_INPUT_PER_VERTEX_DATA, 0};
        record("vertex-input-case", format.format, unit, shader, S_OK);
        ID3D11InputLayout *layout = nullptr;
        require(device->CreateInputLayout(
            &input, 1, blobs[shader]->GetBufferPointer(),
            blobs[shader]->GetBufferSize(), &layout));
        D3D11_MAPPED_SUBRESOURCE mapped = {};
        require(context->Map(buffer, 0, D3D11_MAP_WRITE_DISCARD, 0, &mapped));
        for (UINT i = 0; i < 3; i++) {
            memcpy(static_cast<BYTE *>(mapped.pData) + i * unit, bytes, unit);
        }
        context->Unmap(buffer, 0);
        UINT offset = 0;
        context->IASetInputLayout(layout);
        context->IASetVertexBuffers(0, 1, &buffer, &unit, &offset);
        context->VSSetShader(vertices[shader], nullptr, 0);
        const float clear[4] = {};
        context->ClearRenderTargetView(view, clear);
        context->Draw(3, 0);
        context->CopyResource(readback, target);
        require(context->Map(readback, 0, D3D11_MAP_READ, 0, &mapped));
        const auto *values = static_cast<const float *>(mapped.pData);
        for (UINT i = 0; i < 4; i++) {
            if (values[i] != expected[i]) {
                UINT actualBits, expectedBits;
                memcpy(&actualBits, &values[i], sizeof(actualBits));
                memcpy(&expectedBits, &expected[i], sizeof(expectedBits));
                record("vertex-input-mismatch", format.format, i, actualBits,
                       E_FAIL);
                record("vertex-input-expected", format.format, i, expectedBits,
                       E_FAIL);
                require(E_FAIL);
            }
        }
        context->Unmap(readback, 0);
        require(device->GetDeviceRemovedReason());
        context->IASetInputLayout(nullptr);
        layout->Release();
        record("vertex-input-pixels", format.format, unit, shader, S_OK);
    }
    context->ClearState();
    buffer->Release();
    readback->Release();
    view->Release();
    target->Release();
    for (UINT i = 0; i < 3; i++) {
        vertices[i]->Release();
        blobs[i]->Release();
    }
    pixel->Release();
    context->Release();
    device->Release();
    record("vertex-input-complete", 0, ARRAYSIZE(formats), 0, S_OK);
}

static void buffer_updates(ID3D11Device *device, ID3D11DeviceContext *context,
                           bool statistics)
{
    const char source[] =
        "cbuffer Constants:register(b0){float4 color;}"
        "float4 vs(uint id:SV_VertexID):SV_Position {"
        "float2 p[3]={float2(-.8,-.8),float2(0,.8),float2(.8,-.8)};"
        "return float4(p[id],0,1);}"
        "float4 ps():SV_Target{return color;}";
    ID3D11VertexShader *vertex =
        vertex_shader(device, source, sizeof(source) - 1, "vs", "vs_4_0");
    ID3D11PixelShader *pixel =
        pixel_shader(device, source, sizeof(source) - 1, "ps", "ps_4_0");
    auto [target, view, readback] =
        readback_target(device, 40, 1, DXGI_FORMAT_R32G32B32A32_FLOAT);
    D3D11_BUFFER_DESC cb = {};
    cb.ByteWidth = 192;
    cb.BindFlags = D3D11_BIND_CONSTANT_BUFFER;
    ID3D11Buffer *constants[2] = {};
    require(device->CreateBuffer(&cb, nullptr, &constants[0]));
    cb.Usage = D3D11_USAGE_DYNAMIC;
    cb.CPUAccessFlags = D3D11_CPU_ACCESS_WRITE;
    require(device->CreateBuffer(&cb, nullptr, &constants[1]));
    context->VSSetShader(vertex, nullptr, 0);
    context->PSSetShader(pixel, nullptr, 0);
    context->PSSetConstantBuffers(0, 1, &constants[0]);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    context->OMSetRenderTargets(1, &view, nullptr);
    ID3D11Query *query = nullptr;
    if (statistics) {
        D3D11_QUERY_DESC desc = {D3D11_QUERY_PIPELINE_STATISTICS, 0};
        HRESULT result = device->CreateQuery(&desc, &query);
        record("pipeline-create", 0, 0, 0, result);
        require(result);
    }
    {
        // Discards of a buffer of the largest size turn the constant ring
        // over before anything is submitted. A buffer that stays bound keeps
        // its bytes through the turn, and the other reads its last write.
        D3D11_BUFFER_DESC wide = cb;
        wide.ByteWidth = 65536;
        ID3D11Buffer *held = nullptr, *spun = nullptr;
        require(device->CreateBuffer(&wide, nullptr, &held));
        require(device->CreateBuffer(&wide, nullptr, &spun));
        long long begin = now();
        auto write = [&](ID3D11Buffer *buffer, float red) {
            D3D11_MAPPED_SUBRESOURCE mapped = {};
            require(
                context->Map(buffer, 0, D3D11_MAP_WRITE_DISCARD, 0, &mapped));
            const float color[4] = {red, .25f, .5f, 1};
            memcpy(mapped.pData, color, sizeof(color));
            context->Unmap(buffer, 0);
        };
        auto draw = [&](ID3D11Buffer *buffer, unsigned x) {
            context->PSSetConstantBuffers(0, 1, &buffer);
            D3D11_VIEWPORT viewport = {static_cast<float>(x), 0, 1, 1, 0, 1};
            context->RSSetViewports(1, &viewport);
            context->Draw(3, 0);
        };
        write(held, .125f);
        draw(held, 0);
        for (unsigned turn = 0; turn < 300; turn++) {
            write(spun, turn / 512.f);
        }
        draw(held, 1);
        draw(spun, 2);
        context->PSSetConstantBuffers(0, 1, &constants[0]);
        held->Release();
        spun->Release();
        context->CopyResource(readback, target);
        D3D11_MAPPED_SUBRESOURCE mapped = {};
        require(context->Map(readback, 0, D3D11_MAP_READ, 0, &mapped));
        auto *row = static_cast<const float *>(mapped.pData);
        if (row[0] != .125f || row[4] != .125f || row[8] != 299 / 512.f) {
            require(E_FAIL);
        }
        context->Unmap(readback, 0);
        record("buffer-lap", 0, begin, now(), S_OK);
    }
    {
        // Small constant buffers share pages, and 300 of them span two. Each
        // keeps its own bytes through draws and copies between neighbours.
        long long begin = now();
        D3D11_BUFFER_DESC tiny = {16, D3D11_USAGE_IMMUTABLE,
                                  D3D11_BIND_CONSTANT_BUFFER};
        ID3D11Buffer *houses[300] = {};
        for (unsigned i = 0; i < 300; i++) {
            const float color[4] = {i / 512.f, .25f, .5f, 1};
            D3D11_SUBRESOURCE_DATA data = {color};
            require(device->CreateBuffer(&tiny, &data, &houses[i]));
        }
        tiny.Usage = D3D11_USAGE_DEFAULT;
        const float color[4] = {.75f, .25f, .5f, 1};
        D3D11_SUBRESOURCE_DATA data = {color};
        ID3D11Buffer *patched = nullptr, *copied = nullptr;
        require(device->CreateBuffer(&tiny, &data, &patched));
        require(device->CreateBuffer(&tiny, nullptr, &copied));
        D3D11_BOX red = {0, 0, 0, 4, 1, 1};
        context->CopySubresourceRegion(patched, 0, 0, 0, 0, houses[100], 0,
                                       &red);
        context->CopyResource(copied, houses[299]);
        ID3D11Buffer *drawn[4] = {houses[0], houses[299], patched, copied};
        for (unsigned x = 0; x < 4; x++) {
            context->PSSetConstantBuffers(0, 1, &drawn[x]);
            D3D11_VIEWPORT viewport = {static_cast<float>(x), 0, 1, 1, 0, 1};
            context->RSSetViewports(1, &viewport);
            context->Draw(3, 0);
        }
        context->PSSetConstantBuffers(0, 1, &constants[0]);
        for (ID3D11Buffer *buffer : houses) {
            buffer->Release();
        }
        patched->Release();
        copied->Release();
        context->CopyResource(readback, target);
        D3D11_MAPPED_SUBRESOURCE mapped = {};
        require(context->Map(readback, 0, D3D11_MAP_READ, 0, &mapped));
        auto *row = static_cast<const float *>(mapped.pData);
        if (row[0] != 0 || row[4] != 299 / 512.f || row[8] != 100 / 512.f ||
            row[9] != .25f || row[12] != 299 / 512.f) {
            require(E_FAIL);
        }
        context->Unmap(readback, 0);
        record("buffer-houses", 0, begin, now(), S_OK);
    }
    for (unsigned pass = 0; pass < 6; pass++) {
        bool discard = pass >= 3;
        unsigned generation = pass % 3;
        if (pass == 3) {
            // Keep the buffer bound across every queued discard generation.
            context->PSSetConstantBuffers(0, 1, &constants[1]);
        }
        long long begin = now();
        if (query) {
            context->Begin(query);
        }
        for (unsigned x = 0; x < 40; x++) {
            float data[48] = {};
            data[0] = (x + 1) / 64.f;
            data[1] = (generation + 1) / 4.f;
            data[2] = .5f;
            data[3] = 1;
            if (discard) {
                D3D11_MAPPED_SUBRESOURCE mapped = {};
                require(context->Map(constants[1], 0, D3D11_MAP_WRITE_DISCARD,
                                     0, &mapped));
                memcpy(mapped.pData, data, sizeof(data));
                context->Unmap(constants[1], 0);
            } else {
                context->UpdateSubresource(constants[0], 0, nullptr, data, 0,
                                           0);
            }
            D3D11_VIEWPORT viewport = {static_cast<float>(x), 0, 1, 1, 0, 1};
            context->RSSetViewports(1, &viewport);
            context->Draw(3, 0);
        }
        if (query) {
            context->End(query);
        }
        if (pass == 5) {
            ID3D11Buffer *unbound = nullptr;
            context->PSSetConstantBuffers(0, 1, &unbound);
            for (auto &buffer : constants) {
                buffer->Release();
                buffer = nullptr;
            }
        }
        context->CopyResource(readback, target);
        if (pass == 5) {
            // Submitted reads outlive the application's last buffer and
            // texture references, including every renamed backing.
            context->OMSetRenderTargets(0, nullptr, nullptr);
            view->Release();
            view = nullptr;
            target->Release();
            target = nullptr;
        }
        D3D11_MAPPED_SUBRESOURCE mapped = {};
        require(context->Map(readback, 0, D3D11_MAP_READ, 0, &mapped));
        auto *row = static_cast<const float *>(mapped.pData);
        for (unsigned x = 0; x < 40; x++) {
            if (row[x * 4] != (x + 1) / 64.f ||
                row[x * 4 + 1] != (generation + 1) / 4.f ||
                row[x * 4 + 2] != .5f || row[x * 4 + 3] != 1) {
                // Which pass and column, and what it held, as hundredths.
                record("buffer-mismatch", pass * 100 + x,
                       static_cast<long long>(row[x * 4] * 6400),
                       static_cast<long long>(row[x * 4 + 1] * 400), E_FAIL);
                require(E_FAIL);
            }
        }
        context->Unmap(readback, 0);
        if (query) {
            D3D11_QUERY_DATA_PIPELINE_STATISTICS result = {};
            HRESULT status = S_FALSE;
            for (unsigned attempt = 0; attempt < 400 && status == S_FALSE;
                 attempt++) {
                status = context->GetData(query, &result, sizeof(result),
                                          D3D11_ASYNC_GETDATA_DONOTFLUSH);
                if (status == S_FALSE) {
                    Sleep(5);
                }
            }
            record("pipeline-data", pass, 0, 0, status);
            if (status != S_OK) {
                record("pipeline-device", pass, 0, 0,
                       device->GetDeviceRemovedReason());
                require(status == S_FALSE ? E_FAIL : status);
            }
            record("pipeline-ia", pass, result.IAVertices, result.IAPrimitives,
                   S_OK);
            record("pipeline-vs-gs", pass, result.VSInvocations,
                   result.GSInvocations, S_OK);
            record("pipeline-gs-clip", pass, result.GSPrimitives,
                   result.CInvocations, S_OK);
            record("pipeline-clip-ps", pass, result.CPrimitives,
                   result.PSInvocations, S_OK);
            if (result.IAVertices != 120 || result.IAPrimitives != 40 ||
                result.VSInvocations != 120 || result.GSInvocations ||
                result.GSPrimitives || result.CInvocations != 40 ||
                result.CPrimitives != 40 || result.PSInvocations < 40 ||
                result.HSInvocations || result.DSInvocations ||
                result.CSInvocations) {
                require(E_FAIL);
            }
        }
        record(discard ? "buffer-discard" : "buffer-updates", generation, begin,
               now(), S_OK);
    }
    if (query) {
        query->Release();
    }
    context->ClearState();
    readback->Release();
    vertex->Release();
    pixel->Release();
}

static void input_pixels(ID3D11DeviceContext *context, ID3D11Texture2D *image,
                         ID3D11Texture2D *staging, UINT wanted, UINT pass)
{
    context->CopyResource(staging, image);
    D3D11_MAPPED_SUBRESOURCE map = {};
    require(context->Map(staging, 0, D3D11_MAP_READ, 0, &map));
    for (UINT y = 0; y < 3; y++) {
        const auto *row = reinterpret_cast<const UINT *>(
            static_cast<const BYTE *>(map.pData) + y * map.RowPitch);
        for (UINT x = 0; x < 13; x++) {
            if (row[x] != wanted) {
                record("input-pixel", pass, row[x], wanted, E_FAIL);
                require(E_FAIL);
            }
        }
    }
    context->Unmap(staging, 0);
}

__declspec(noinline) static void input_workload(bool warp)
{
    ID3D11Device *device = nullptr;
    ID3D11DeviceContext *context = nullptr;
    require(create_device11(warp, D3D_FEATURE_LEVEL_10_0, &device, &context));
    const char source[] =
        "struct V{float4 p:SV_Position;float4 c:COLOR;};"
        "V vf(float2 p:POSITION,float4 c:COLOR){V v;v.p=float4(p,0,1);v.c=c;return v;}"
        "V vi(float2 p:POSITION,int2 c:COLOR){V v;v.p=float4(p,0,1);"
        "v.c=float4(c.x<0,c.y<0,0,1);return v;}"
        "V vm(float2 p:POSITION,float4 c:COLOR,float3 missing:TEXCOORD7){"
        "V v;v.p=float4(p,0,1);v.c=c+float4(missing,0);return v;}"
        "float4 ps(V v):SV_Target{return v.c;}";
    ID3D11VertexShader *vertices[3] = {};
    ID3D11InputLayout *layouts[2] = {};
    const char *entries[] = {"vf", "vi", "vm"};
    for (UINT i = 0; i < 3; i++) {
        ID3DBlob *code =
            compile_shader(source, sizeof(source) - 1, entries[i], "vs_4_0");
        require(device->CreateVertexShader(code->GetBufferPointer(),
                                           code->GetBufferSize(), nullptr,
                                           &vertices[i]));
        D3D11_INPUT_ELEMENT_DESC elements[] = {
            {"POSITION", 0, DXGI_FORMAT_R32G32_FLOAT, 0, 0,
             D3D11_INPUT_PER_VERTEX_DATA, 0},
            {"COLOR", 0,
             i ? DXGI_FORMAT_R16G16_SINT : DXGI_FORMAT_R8G8B8A8_UNORM, 1, 0,
             D3D11_INPUT_PER_INSTANCE_DATA, 1}};
        if (i < 2) {
            require(
                device->CreateInputLayout(elements, 2, code->GetBufferPointer(),
                                          code->GetBufferSize(), &layouts[i]));
        }
        code->Release();
    }
    ID3D11PixelShader *pixel =
        pixel_shader(device, source, sizeof(source) - 1, "ps", "ps_4_0");
    context->PSSetShader(pixel, nullptr, 0);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    D3D11_TEXTURE2D_DESC desc = {};
    desc.Width = 13;
    desc.Height = 3;
    desc.MipLevels = desc.ArraySize = desc.SampleDesc.Count = 1;
    desc.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    desc.BindFlags = D3D11_BIND_RENDER_TARGET;
    ID3D11Texture2D *target = nullptr, *readback = nullptr,
                    *preserved = nullptr;
    require(device->CreateTexture2D(&desc, nullptr, &target));
    ID3D11RenderTargetView *view = nullptr;
    require(device->CreateRenderTargetView(target, nullptr, &view));
    desc.BindFlags = 0;
    desc.Usage = D3D11_USAGE_STAGING;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    require(device->CreateTexture2D(&desc, nullptr, &readback));
    require(device->CreateTexture2D(&desc, nullptr, &preserved));
    context->OMSetRenderTargets(1, &view, nullptr);
    D3D11_VIEWPORT viewport = {0, 0, 13, 3, 0, 1};
    context->RSSetViewports(1, &viewport);
    const FLOAT clear[] = {0, 0, 0, 1};
    const FLOAT positions[][2] = {{9, 9}, {9, 9}, {-1, -1}, {-1, 3}, {3, -1}};
    for (UINT kind = 0; kind < 2; kind++) {
        UINT colors[] = {0xa5a5a5a5, 0xff0000ff, 0xff00ff00};
        BYTE indexBytes[32] = {};
        const UINT indices[] = {0, 1, 2, 3, 4, 5};
        UINT unit = kind ? 4 : 2;
        for (UINT i = 0; i < 6; i++) {
            memcpy(indexBytes + 4 + i * unit, &indices[i], unit);
        }
        ID3D11Buffer *buffers[3] = {};
        for (UINT i = 0; i < 3; i++) {
            D3D11_BUFFER_DESC buffer = {};
            buffer.ByteWidth = i == 0   ? sizeof(positions)
                               : i == 1 ? sizeof(colors)
                                        : 4 + 6 * unit;
            buffer.BindFlags =
                i == 2 ? D3D11_BIND_INDEX_BUFFER : D3D11_BIND_VERTEX_BUFFER;
            buffer.Usage = i ? D3D11_USAGE_DYNAMIC : D3D11_USAGE_IMMUTABLE;
            buffer.CPUAccessFlags = i ? D3D11_CPU_ACCESS_WRITE : 0;
            D3D11_SUBRESOURCE_DATA data = {
                i == 0   ? static_cast<const void *>(positions)
                : i == 1 ? static_cast<const void *>(colors)
                         : static_cast<const void *>(indexBytes),
                0, 0};
            require(device->CreateBuffer(&buffer, &data, &buffers[i]));
        }
        const UINT strides[] = {8, 4}, offsets[] = {8, 4};
        context->IASetVertexBuffers(0, 2, buffers, strides, offsets);
        context->IASetIndexBuffer(
            buffers[2], kind ? DXGI_FORMAT_R32_UINT : DXGI_FORMAT_R16_UINT, 4);
        context->IASetInputLayout(layouts[0]);
        context->VSSetShader(vertices[0], nullptr, 0);
        for (UINT pass = 0; pass < 10; pass++) {
            context->ClearRenderTargetView(view, clear);
            if (pass == 5 || pass == 6) {
                context->DrawIndexedInstanced(3, 1, 0, 1, 1);
                context->CopyResource(preserved, target);
                context->ClearRenderTargetView(view, clear);
                D3D11_MAPPED_SUBRESOURCE map = {};
                require(context->Map(buffers[pass == 5 ? 1 : 2], 0,
                                     D3D11_MAP_WRITE_DISCARD, 0, &map));
                if (pass == 5) {
                    const UINT renamed[] = {0xa5a5a5a5, 0xffff0000, 0xffffffff};
                    memcpy(map.pData, renamed, sizeof(renamed));
                } else {
                    memcpy(map.pData, indexBytes, 4 + 6 * unit);
                    for (UINT i = 0; i < 3; i++) {
                        UINT index = i + 1;
                        memcpy(static_cast<BYTE *>(map.pData) + 4 + i * unit,
                               &index, unit);
                    }
                }
                context->Unmap(buffers[pass == 5 ? 1 : 2], 0);
            } else if (pass == 7) {
                context->IASetInputLayout(layouts[1]);
                context->VSSetShader(vertices[1], nullptr, 0);
                D3D11_MAPPED_SUBRESOURCE map = {};
                require(context->Map(buffers[1], 0, D3D11_MAP_WRITE_DISCARD, 0,
                                     &map));
                const SHORT signedColors[][2] = {
                    {0, 0}, {-32768, 32767}, {32767, -32768}};
                memcpy(map.pData, signedColors, sizeof(signedColors));
                context->Unmap(buffers[1], 0);
            } else if (pass == 9) {
                context->IASetInputLayout(layouts[0]);
                context->VSSetShader(vertices[2], nullptr, 0);
                D3D11_MAPPED_SUBRESOURCE map = {};
                require(context->Map(buffers[1], 0, D3D11_MAP_WRITE_DISCARD, 0,
                                     &map));
                memcpy(map.pData, colors, sizeof(colors));
                context->Unmap(buffers[1], 0);
            }
            if (pass == 0) {
                context->Draw(3, 1);
            } else if (pass == 1 || pass == 5 || pass == 6) {
                context->DrawIndexed(3, 0, pass == 6 ? 0 : 1);
            } else if (pass == 3) {
                context->DrawIndexedInstanced(3, 1, 0, 1, 1);
            } else if (pass == 4) {
                context->DrawIndexed(3, 3, -2);
            } else {
                context->DrawInstanced(3, 1, 1, pass == 7 ? 0 : 1);
            }
            UINT wanted = pass == 5 || pass == 6 ? 0xffff0000
                          : pass == 2 || pass == 3 || pass == 8 || pass == 9
                              ? 0xff00ff00
                              : 0xff0000ff;
            input_pixels(context, target, readback, wanted, pass);
            if (pass == 5 || pass == 6) {
                input_pixels(context, preserved, readback,
                             pass == 5 ? 0xff00ff00 : 0xffffffff, pass);
            }
        }
        for (auto *buffer : buffers) {
            buffer->Release();
        }
        record("input-api-complete", kind, 10, 13 * 3, S_OK);
    }
    context->ClearState();
    view->Release();
    target->Release();
    readback->Release();
    preserved->Release();
    pixel->Release();
    for (UINT i = 0; i < 2; i++) {
        layouts[i]->Release();
    }
    for (UINT i = 0; i < 3; i++) {
        vertices[i]->Release();
    }
    require(device->GetDeviceRemovedReason());
    context->Release();
    device->Release();
}
