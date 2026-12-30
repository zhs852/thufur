#include <d3d11shader.h>
#include <d3d11_1.h>
enum class BindingWorkload { Bindings, Arrays, Constants };

__declspec(noinline) static void
binding_limits(ID3D11Device *device, ID3D11DeviceContext *context,
               BindingWorkload workload = BindingWorkload::Bindings)
{
    constexpr UINT resourceCapacity =
        D3D11_COMMONSHADER_INPUT_RESOURCE_SLOT_COUNT;
    constexpr UINT samplerCapacity = D3D11_COMMONSHADER_SAMPLER_SLOT_COUNT;
    constexpr UINT constantCapacity =
        D3D11_COMMONSHADER_CONSTANT_BUFFER_API_SLOT_COUNT;
    // Leave room for compiler-generated scalar temporaries and vertex
    // positions.
    constexpr UINT arrayElements = D3D11_COMMONSHADER_TEMP_REGISTER_COUNT - 16;
    const bool arrays = workload == BindingWorkload::Arrays;
    const bool wide = workload == BindingWorkload::Constants;
    UINT resources = arrays || wide ? 0 : resourceCapacity;
    UINT samplers = arrays || wide ? 0 : samplerCapacity;
    UINT constants = arrays ? 1 : constantCapacity;
    ID3D11Texture2D *images[resourceCapacity] = {};
    ID3D11ShaderResourceView *views[resourceCapacity] = {};
    ID3D11SamplerState *states[samplerCapacity] = {};
    ID3D11Buffer *buffers[constantCapacity] = {};
    float expected[4] = {};
    UINT constantVectors = 0;
    D3D11_TEXTURE2D_DESC desc = {};
    desc.Width = desc.Height = desc.MipLevels = desc.ArraySize =
        desc.SampleDesc.Count = 1;
    desc.Format = DXGI_FORMAT_R32G32B32A32_FLOAT;
    desc.Usage = D3D11_USAGE_IMMUTABLE;
    desc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
    for (UINT i = 0; i < resources; i++) {
        float value[] = {(i + 1) / 256.f, (i % 8 + 1) / 16.f, .25f, 1};
        D3D11_SUBRESOURCE_DATA initial = {value, sizeof(value), 0};
        require(device->CreateTexture2D(&desc, &initial, &images[i]));
        require(
            device->CreateShaderResourceView(images[i], nullptr, &views[i]));
        for (UINT c = 0; c < 4; c++) {
            expected[c] += value[c] / 256;
        }
    }
    const float first[] = {1 / 256.f, 1 / 16.f, .25f, 1};
    for (UINT i = 0; i < samplers; i++) {
        D3D11_SAMPLER_DESC sampler = {};
        sampler.Filter = D3D11_FILTER_MIN_MAG_MIP_POINT;
        sampler.AddressU = sampler.AddressV = sampler.AddressW =
            D3D11_TEXTURE_ADDRESS_CLAMP;
        sampler.MaxLOD = D3D11_FLOAT32_MAX;
        require(device->CreateSamplerState(&sampler, &states[i]));
        if (i) {
            for (UINT c = 0; c < 4; c++) {
                expected[c] += first[c] / 256;
            }
        }
    }
    for (UINT i = 0; i < constants; i++) {
        static float value[D3D11_REQ_CONSTANT_BUFFER_ELEMENT_COUNT][4];
        UINT vectors =
            wide ? (i ? D3D11_REQ_CONSTANT_BUFFER_ELEMENT_COUNT : 16) : 1;
        for (UINT n = 0; n < vectors; n++) {
            const bool used =
                !wide || n < (i ? 24u : 16u) || i && n == vectors - 1;
            constantVectors += used;
            for (UINT c = 0; c < 4; c++) {
                value[n][c] = wide ? (i + 1) / float(64u << c) +
                                         (n % 32) / float(2048u << c)
                                   : (i + 1) / float(256u << c);
                if (used) {
                    expected[c] += value[n][c] / (wide ? 128 : 256);
                }
            }
        }
        D3D11_BUFFER_DESC buffer = {};
        buffer.ByteWidth = vectors * sizeof(value[0]);
        buffer.Usage = D3D11_USAGE_IMMUTABLE;
        buffer.BindFlags = D3D11_BIND_CONSTANT_BUFFER;
        D3D11_SUBRESOURCE_DATA initial = {value, 0, 0};
        require(device->CreateBuffer(&buffer, &initial, &buffers[i]));
    }
    if (arrays) {
        for (float &value : expected) {
            value = arrayElements * value +
                    arrayElements * (arrayElements - 1) /
                        (2.f * D3D11_COMMONSHADER_TEMP_REGISTER_COUNT * 256);
        }
    }
    record(wide     ? "constants-buffers"
           : arrays ? "arrays-constants"
                    : "bindings-constants",
           0, constants, 0, S_OK);
    auto [target, output, readback] =
        readback_target(device, 1, 1, desc.Format);
    for (UINT stage = 1; stage <= 3; stage++) {
        // The SDK bounds above keep declarations and accesses below 32 KiB.
        static char source[32768];
        source[0] = 0;
        char line[160];
        for (UINT i = 0; i < resources; i++) {
            wsprintfA(line, "Texture2D<float4> t%u:register(t%u);", i, i);
            lstrcatA(source, line);
        }
        for (UINT i = 0; i < samplers; i++) {
            wsprintfA(line, "SamplerState s%u:register(s%u);", i, i);
            lstrcatA(source, line);
        }
        for (UINT i = 0; i < constants; i++) {
            if (wide) {
                wsprintfA(line, "cbuffer C%u:register(b%u){float4 c%u[%u];};",
                          i, i, i,
                          i ? D3D11_REQ_CONSTANT_BUFFER_ELEMENT_COUNT : 16);
            } else {
                wsprintfA(line, "cbuffer C%u:register(b%u){float4 c%u;};", i, i,
                          i);
            }
            lstrcatA(source, line);
        }
        lstrcatA(source, "float4 samples(){float4 sum=0;");
        if (arrays) {
            wsprintfA(line, "float4 a[%u],b[%u],c[%u],d[%u];",
                      arrayElements / 4, arrayElements / 4, arrayElements / 4,
                      arrayElements / 4);
            lstrcatA(source, line);
            wsprintfA(line,
                      "[loop]for(uint i=0;i<%u;i++){float4 v=float(i*4)/%u+c0;"
                      "a[i]=v;b[i]=v+1.0/%u;c[i]=v+2.0/%u;d[i]=v+3.0/%u;}",
                      arrayElements / 4, D3D11_COMMONSHADER_TEMP_REGISTER_COUNT,
                      D3D11_COMMONSHADER_TEMP_REGISTER_COUNT,
                      D3D11_COMMONSHADER_TEMP_REGISTER_COUNT,
                      D3D11_COMMONSHADER_TEMP_REGISTER_COUNT);
            lstrcatA(source, line);
            wsprintfA(line,
                      "[loop]for(uint i=0;i<%u;i++){uint j=%u-i;"
                      "sum+=a[j]+b[j]+c[j]+d[j];}",
                      arrayElements / 4, arrayElements / 4 - 1);
            lstrcatA(source, line);
        } else if (wide) {
            for (UINT i = 0; i < constants; i++) {
                for (UINT n = 0; n < (i ? 24u : 16u); n++) {
                    wsprintfA(line, "sum+=c%u[%u];", i, n);
                    lstrcatA(source, line);
                }
                if (i) {
                    wsprintfA(line, "sum+=c%u[%u];", i,
                              D3D11_REQ_CONSTANT_BUFFER_ELEMENT_COUNT - 1);
                    lstrcatA(source, line);
                }
            }
        } else {
            for (UINT i = 0; i < resources; i++) {
                UINT resource = resources - 1 - i;
                wsprintfA(line, "sum+=t%u.SampleLevel(s%u,float2(.25,.25),0);",
                          resource, resource % samplers);
                lstrcatA(source, line);
            }
            for (UINT i = 1; i < samplers; i++) {
                wsprintfA(line, "sum+=t0.SampleLevel(s%u,float2(.25,.25),0);",
                          i);
                lstrcatA(source, line);
            }
            for (UINT i = 0; i < constants; i++) {
                wsprintfA(line, "sum+=c%u;", i);
                lstrcatA(source, line);
            }
        }
        lstrcatA(source, wide ? "return sum/128;}" : "return sum/256;}");
        lstrcatA(source,
                 "struct V{float4 p:SV_Position;float4 c:COLOR0;};"
                 "V vs(uint id:SV_VertexID){V v;"
                 "float2 p[3]={float2(-1,-1),float2(-1,3),float2(3,-1)};"
                 "v.p=float4(p[id],.5,1);v.c=");
        lstrcatA(source, stage == 1 ? "samples();" : "0;");
        lstrcatA(source, "return v;}float4 ps(V v):SV_Target{return ");
        lstrcatA(source, stage == 2 ? "samples();}" : "v.c;}");
        lstrcatA(source, "[maxvertexcount(3)]void gs(triangle V input[3],"
                         "inout TriangleStream<V> output){"
                         "float4 c=samples();for(uint i=0;i<3;i++){"
                         "V v=input[i];v.c=c;output.Append(v);}}");
        const SIZE_T size = lstrlenA(source);
        ID3DBlob *vs = compile_shader(source, size, "vs", "vs_4_0");
        ID3DBlob *ps = compile_shader(source, size, "ps", "ps_4_0");
        ID3DBlob *gs = nullptr;
        ID3D11VertexShader *vertex = nullptr;
        ID3D11PixelShader *pixel = nullptr;
        ID3D11GeometryShader *geometry = nullptr;
        HRESULT result = device->CreateVertexShader(
            vs->GetBufferPointer(), vs->GetBufferSize(), nullptr, &vertex);
        record(wide     ? "constants-vertex-create"
               : arrays ? "arrays-vertex-create"
                        : "bindings-vertex-create",
               stage, resources, samplers, result);
        require(result);
        result = device->CreatePixelShader(
            ps->GetBufferPointer(), ps->GetBufferSize(), nullptr, &pixel);
        record(wide     ? "constants-pixel-create"
               : arrays ? "arrays-pixel-create"
                        : "bindings-pixel-create",
               stage, resources, samplers, result);
        require(result);
        if (stage == 3) {
            gs = compile_shader(source, size, "gs", "gs_4_0");
            result = device->CreateGeometryShader(gs->GetBufferPointer(),
                                                  gs->GetBufferSize(), nullptr,
                                                  &geometry);
            record(wide     ? "constants-geometry-create"
                   : arrays ? "arrays-geometry-create"
                            : "bindings-geometry-create",
                   stage, resources, samplers, result);
            require(result);
        }
        if (arrays) {
            ID3DBlob *code = stage == 1 ? vs : stage == 2 ? ps : gs;
            ID3D11ShaderReflection *reflection = nullptr;
            require(D3DReflect(code->GetBufferPointer(), code->GetBufferSize(),
                               __uuidof(ID3D11ShaderReflection),
                               reinterpret_cast<void **>(&reflection)));
            D3D11_SHADER_DESC description = {};
            require(reflection->GetDesc(&description));
            record("arrays-compiled", stage, description.TempRegisterCount,
                   description.TempArrayCount, S_OK);
            require(description.TempArrayCount >= arrayElements &&
                            description.TempArrayCount +
                                    description.TempRegisterCount <=
                                D3D11_COMMONSHADER_TEMP_REGISTER_COUNT
                        ? S_OK
                        : E_FAIL);
            reflection->Release();
        }
        context->VSSetShader(vertex, nullptr, 0);
        context->PSSetShader(pixel, nullptr, 0);
        context->GSSetShader(geometry, nullptr, 0);
        if (stage == 1) {
            context->VSSetShaderResources(0, resources, views);
            context->VSSetSamplers(0, samplers, states);
            context->VSSetConstantBuffers(0, constants, buffers);
        } else if (stage == 2) {
            context->PSSetShaderResources(0, resources, views);
            context->PSSetSamplers(0, samplers, states);
            context->PSSetConstantBuffers(0, constants, buffers);
        } else {
            context->GSSetShaderResources(0, resources, views);
            context->GSSetSamplers(0, samplers, states);
            context->GSSetConstantBuffers(0, constants, buffers);
        }
        D3D11_VIEWPORT viewport = {0, 0, 1, 1, 0, 1};
        context->RSSetViewports(1, &viewport);
        context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        context->OMSetRenderTargets(1, &output, nullptr);
        context->Draw(3, 0);
        context->CopyResource(readback, target);
        D3D11_MAPPED_SUBRESOURCE mapped = {};
        require(context->Map(readback, 0, D3D11_MAP_READ, 0, &mapped));
        const auto *actual = static_cast<const float *>(mapped.pData);
        for (UINT c = 0; c < 4; c++) {
            if (actual[c] != expected[c]) {
                UINT actualBits, expectedBits;
                memcpy(&actualBits, &actual[c], sizeof(actualBits));
                memcpy(&expectedBits, &expected[c], sizeof(expectedBits));
                record(wide     ? "constants-bad-channel"
                       : arrays ? "arrays-bad-channel"
                                : "bindings-bad-channel",
                       stage * 4 + c, actualBits, expectedBits, E_FAIL);
                require(E_FAIL);
            }
        }
        context->Unmap(readback, 0);
        record(wide     ? "constants-pixels"
               : arrays ? "arrays-pixels"
                        : "bindings-pixels",
               stage,
               wide     ? constantVectors
               : arrays ? arrayElements
                        : resources,
               arrays || wide ? constants : samplers, S_OK);
        context->ClearState();
        if (geometry) {
            geometry->Release();
        }
        if (gs) {
            gs->Release();
        }
        vertex->Release();
        pixel->Release();
        vs->Release();
        ps->Release();
    }
    output->Release();
    target->Release();
    readback->Release();
    for (UINT i = 0; i < resources; i++) {
        images[i]->Release();
        views[i]->Release();
    }
    for (UINT i = 0; i < samplers; i++) {
        states[i]->Release();
    }
    for (UINT i = 0; i < constants; i++) {
        buffers[i]->Release();
    }
}

__declspec(noinline) static void constant_windows_workload(bool warp)
{
    ID3D11Device *device = nullptr;
    ID3D11DeviceContext *context = nullptr;
    require(create_device11(warp, D3D_FEATURE_LEVEL_10_0, &device, &context));
    ID3D11DeviceContext1 *context1 = nullptr;
    require(context->QueryInterface(__uuidof(ID3D11DeviceContext1),
                                    reinterpret_cast<void **>(&context1)));
    D3D11_FEATURE_DATA_D3D11_OPTIONS options = {};
    require(device->CheckFeatureSupport(D3D11_FEATURE_D3D11_OPTIONS, &options,
                                        sizeof(options)));
    record("constant-offsetting", options.ConstantBufferOffsetting, 0, 0, S_OK);
    require(options.ConstantBufferOffsetting ? S_OK : E_FAIL);
    const char source[] =
        "Texture2D<float4> image:register(t0);SamplerState s:register(s0);"
        "cbuffer C:register(b0){float4 constants[2];}"
        "struct V{float4 p:SV_Position;float4 c:COLOR;};"
        "float4 color(){return image.SampleLevel(s,constants[0].xy,0)*constants[1];}"
        "V vs(uint id:SV_VertexID){float2 p[3]={float2(-1,-1),float2(-1,3),float2(3,-1)};"
        "V v;v.p=float4(p[id],0,1);v.c=0;return v;}"
        "V sampled_vs(uint id:SV_VertexID){V v=vs(id);v.c=color();return v;}"
        "[maxvertexcount(3)]void gs(triangle V v[3],inout TriangleStream<V> o){"
        "for(uint i=0;i<3;i++){v[i].c=color();o.Append(v[i]);}}"
        "float4 ps(V v):SV_Target{return v.c;}"
        "float4 sampled_ps(V v):SV_Target{return color();}";
    ID3D11VertexShader *vertices[2] = {};
    ID3D11PixelShader *pixels[2] = {};
    const char *vertexEntries[] = {"vs", "sampled_vs"};
    const char *pixelEntries[] = {"ps", "sampled_ps"};
    for (UINT i = 0; i < 2; i++) {
        vertices[i] = vertex_shader(device, source, sizeof(source) - 1,
                                    vertexEntries[i], "vs_4_0");
        pixels[i] = pixel_shader(device, source, sizeof(source) - 1,
                                 pixelEntries[i], "ps_4_0");
    }
    ID3DBlob *code = compile_shader(source, sizeof(source) - 1, "gs", "gs_4_0");
    ID3D11GeometryShader *geometry = nullptr;
    require(device->CreateGeometryShader(
        code->GetBufferPointer(), code->GetBufferSize(), nullptr, &geometry));
    code->Release();
    FLOAT constants[18][4] = {};
    constants[0][0] = .375f;
    constants[0][1] = .625f;
    constants[1][0] = constants[1][2] = constants[1][3] = 1;
    constants[16][0] = .875f;
    constants[16][1] = .125f;
    constants[17][1] = constants[17][3] = 1;
    D3D11_BUFFER_DESC bufferDesc = {};
    bufferDesc.ByteWidth = sizeof(constants);
    bufferDesc.BindFlags = D3D11_BIND_CONSTANT_BUFFER;
    bufferDesc.Usage = D3D11_USAGE_IMMUTABLE;
    D3D11_SUBRESOURCE_DATA data = {constants, 0, 0};
    ID3D11Buffer *buffer = nullptr;
    require(device->CreateBuffer(&bufferDesc, &data, &buffer));
    UINT texels[4][6];
    for (UINT y = 0; y < 4; y++) {
        for (UINT x = 0; x < 6; x++) {
            UINT index = y * 4 + x;
            texels[y][x] = x < 4 ? 0xff000000 | (50 + index) << 16 |
                                       (30 + index) << 8 | (10 + index)
                                 : 0xdeadbeef;
        }
    }
    D3D11_TEXTURE2D_DESC desc = {};
    desc.Width = desc.Height = 4;
    desc.MipLevels = desc.ArraySize = desc.SampleDesc.Count = 1;
    desc.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    desc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
    desc.Usage = D3D11_USAGE_IMMUTABLE;
    data = {texels, sizeof(texels[0]), sizeof(texels)};
    ID3D11Texture2D *image = nullptr;
    require(device->CreateTexture2D(&desc, &data, &image));
    ID3D11ShaderResourceView *view = nullptr;
    require(device->CreateShaderResourceView(image, nullptr, &view));
    auto [target, rtv, readback] = readback_target(device, 13, 3, desc.Format);
    D3D11_SAMPLER_DESC sampling = {};
    sampling.Filter = D3D11_FILTER_MIN_MAG_MIP_POINT;
    sampling.AddressU = sampling.AddressV = sampling.AddressW =
        D3D11_TEXTURE_ADDRESS_CLAMP;
    sampling.ComparisonFunc = D3D11_COMPARISON_NEVER;
    sampling.MaxLOD = D3D11_FLOAT32_MAX;
    ID3D11SamplerState *sampler = nullptr;
    require(device->CreateSamplerState(&sampling, &sampler));
    for (UINT stage = 0; stage < 3; stage++) {
        context->ClearState();
        context->VSSetShader(vertices[stage == 0], nullptr, 0);
        context->GSSetShader(stage == 1 ? geometry : nullptr, nullptr, 0);
        context->PSSetShader(pixels[stage == 2], nullptr, 0);
        context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        context->OMSetRenderTargets(1, &rtv, nullptr);
        D3D11_VIEWPORT viewport = {0, 0, 13, 3, 0, 1};
        context->RSSetViewports(1, &viewport);
        if (!stage) {
            context->VSSetShaderResources(0, 1, &view);
            context->VSSetSamplers(0, 1, &sampler);
        } else if (stage == 1) {
            context->GSSetShaderResources(0, 1, &view);
            context->GSSetSamplers(0, 1, &sampler);
        } else {
            context->PSSetShaderResources(0, 1, &view);
            context->PSSetSamplers(0, 1, &sampler);
        }
        for (UINT pass = 0; pass < 5; pass++) {
            UINT first = pass < 3 ? pass * 16 : 0;
            UINT count = pass == 3 ? 0 : 16;
            const UINT *offset = pass == 4 ? nullptr : &first;
            const UINT *length = pass == 4 ? nullptr : &count;
            if (!stage) {
                context1->VSSetConstantBuffers1(0, 1, &buffer, offset, length);
            } else if (stage == 1) {
                context1->GSSetConstantBuffers1(0, 1, &buffer, offset, length);
            } else {
                context1->PSSetConstantBuffers1(0, 1, &buffer, offset, length);
            }
            context->Draw(3, 0);
            input_pixels(context, target, readback,
                         pass == 0 || pass == 4 ? 0xff3b0013
                         : pass == 1            ? 0xff002100
                                                : 0,
                         pass);
        }
        record("constant-windows-stage", stage, 5, 13 * 3, S_OK);
    }
    context->ClearState();
    sampler->Release();
    rtv->Release();
    readback->Release();
    target->Release();
    view->Release();
    image->Release();
    buffer->Release();
    geometry->Release();
    for (UINT i = 0; i < 2; i++) {
        vertices[i]->Release();
        pixels[i]->Release();
    }
    require(device->GetDeviceRemovedReason());
    context1->Release();
    context->Release();
    device->Release();
}

// A view/shader shape mismatch is legal when a uniform branch skips its access.
static void conditional_views_workload(bool warp)
{
    ID3D11Device *device = nullptr;
    ID3D11DeviceContext *context = nullptr;
    require(create_device11(warp, D3D_FEATURE_LEVEL_11_0, &device, &context));
    const char source[] =
        "cbuffer C{uint enabled;}TextureCube<float4> image:register(t0);"
        "SamplerState sampling:register(s0);"
        "float4 vs(uint id:SV_VertexID):SV_Position{"
        "float2 p[3]={float2(-1,-1),float2(-1,3),float2(3,-1)};"
        "return float4(p[id],0,1);}"
        "float4 ps():SV_Target{[branch]if(enabled)"
        "return image.SampleLevel(sampling,float3(1,0,0),0);"
        "return float4(0,1,0,1);}";
    ID3D11VertexShader *vertex =
        vertex_shader(device, source, sizeof(source) - 1, "vs", "vs_4_0");
    ID3D11PixelShader *pixel =
        pixel_shader(device, source, sizeof(source) - 1, "ps", "ps_4_0");
    D3D11_TEXTURE2D_DESC desc = {};
    desc.Width = desc.Height = desc.MipLevels = desc.SampleDesc.Count = 1;
    desc.ArraySize = 6;
    desc.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    desc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
    desc.MiscFlags = D3D11_RESOURCE_MISC_TEXTURECUBE;
    UINT blue = 0xffff0000;
    D3D11_SUBRESOURCE_DATA initial[6];
    for (auto &face : initial) {
        face = {&blue, sizeof(blue), 0};
    }
    ID3D11Texture2D *cube = nullptr, *target = nullptr, *readback = nullptr;
    require(device->CreateTexture2D(&desc, initial, &cube));
    ID3D11ShaderResourceView *views[2] = {};
    D3D11_SHADER_RESOURCE_VIEW_DESC view = {};
    view.Format = desc.Format;
    view.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE2D;
    view.Texture2D.MipLevels = 1;
    require(device->CreateShaderResourceView(cube, &view, &views[0]));
    view.ViewDimension = D3D11_SRV_DIMENSION_TEXTURECUBE;
    require(device->CreateShaderResourceView(cube, &view, &views[1]));
    desc.Width = desc.Height = 4;
    desc.ArraySize = 1;
    desc.MiscFlags = 0;
    desc.BindFlags = D3D11_BIND_RENDER_TARGET;
    require(device->CreateTexture2D(&desc, nullptr, &target));
    desc.BindFlags = 0;
    desc.Usage = D3D11_USAGE_STAGING;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    require(device->CreateTexture2D(&desc, nullptr, &readback));
    ID3D11RenderTargetView *output = nullptr;
    require(device->CreateRenderTargetView(target, nullptr, &output));
    ID3D11Buffer *control = nullptr;
    D3D11_BUFFER_DESC buffer = {};
    buffer.ByteWidth = 16;
    buffer.BindFlags = D3D11_BIND_CONSTANT_BUFFER;
    require(device->CreateBuffer(&buffer, nullptr, &control));
    context->VSSetShader(vertex, nullptr, 0);
    context->PSSetShader(pixel, nullptr, 0);
    context->PSSetConstantBuffers(0, 1, &control);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    D3D11_VIEWPORT viewport = {0, 0, 4, 4, 0, 1};
    context->RSSetViewports(1, &viewport);
    context->OMSetRenderTargets(1, &output, nullptr);
    for (UINT pass = 0; pass < 3; pass++) {
        UINT enabled[4] = {pass == 1, 0, 0, 0};
        context->UpdateSubresource(control, 0, nullptr, enabled, 0, 0);
        context->PSSetShaderResources(0, 1, &views[pass == 1]);
        context->Draw(3, 0);
        context->CopyResource(readback, target);
        D3D11_MAPPED_SUBRESOURCE map = {};
        require(context->Map(readback, 0, D3D11_MAP_READ, 0, &map));
        UINT expected = pass == 1 ? blue : 0xff00ff00;
        for (UINT y = 0; y < 4; y++) {
            const auto *row = reinterpret_cast<const UINT *>(
                static_cast<const BYTE *>(map.pData) + y * map.RowPitch);
            for (UINT x = 0; x < 4; x++) {
                require(row[x] == expected ? S_OK : E_FAIL);
            }
        }
        context->Unmap(readback, 0);
        record("conditional-view-pixels", pass, expected, warp, S_OK);
    }
    context->ClearState();
    context->Flush();
    control->Release();
    output->Release();
    readback->Release();
    target->Release();
    for (auto *input : views) {
        input->Release();
    }
    cube->Release();
    pixel->Release();
    vertex->Release();
    context->Release();
    device->Release();
}
