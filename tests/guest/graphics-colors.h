#include "graphics-color-formats.h"

static void color_format_bytes(ID3D11DeviceContext *context,
                               ID3D11Texture2D *image,
                               ID3D11Texture2D *readback,
                               const graphics_formats::ColorFormat &format)
{
    context->CopyResource(readback, image);
    D3D11_MAPPED_SUBRESOURCE mapped = {};
    require(context->Map(readback, 0, D3D11_MAP_READ, 0, &mapped));
    UINT64 expected[] = {format.packed, format.high};
    const auto *bytes = reinterpret_cast<const BYTE *>(expected);
    bool opaque = format.view == DXGI_FORMAT_B8G8R8X8_UNORM ||
                  format.view == DXGI_FORMAT_B8G8R8X8_UNORM_SRGB;
    for (UINT y = 0; y < 2; y++) {
        const auto *row =
            static_cast<const BYTE *>(mapped.pData) + y * mapped.RowPitch;
        for (UINT x = 0; x < 2; x++) {
            for (UINT i = 0; i < format.unit; i++) {
                if ((!opaque || i != 3) &&
                    row[x * format.unit + i] != bytes[i]) {
                    record("color-api-bytes", format.view,
                           row[x * format.unit + i], bytes[i], E_FAIL);
                    require(E_FAIL);
                }
            }
        }
    }
    context->Unmap(readback, 0);
}

static void color_format_pixels(ID3D11DeviceContext *context,
                                ID3D11Texture2D *image,
                                ID3D11Texture2D *readback,
                                const graphics_formats::ColorFormat &format,
                                bool blended)
{
    context->CopyResource(readback, image);
    D3D11_MAPPED_SUBRESOURCE mapped = {};
    require(context->Map(readback, 0, D3D11_MAP_READ, 0, &mapped));
    UINT actual = *static_cast<const UINT *>(mapped.pData);
    for (UINT i = 0; i < 4; i++) {
        INT got = (actual >> (i * 8)) & 255;
        INT expected = (format.sampled >> (i * 8)) & 255;
        INT difference = got - expected;
        // Quantized contributions can differ by one UNORM byte.
        if (difference < (blended ? -1 : 0) || difference > (blended ? 1 : 0)) {
            record("color-api-pixels", format.view, actual, format.sampled,
                   E_FAIL);
            require(E_FAIL);
        }
    }
    context->Unmap(readback, 0);
}

static void region_colors(ID3D11Device *device, ID3D11DeviceContext *context)
{
    using namespace graphics_formats;
    context->ClearState();
    const char vertexSource[] =
        "float4 vs(uint id:SV_VertexID):SV_Position {"
        "float2 p[3]={float2(-1,-1),float2(-1,3),float2(3,-1)};"
        "return float4(p[id],0,1);}";
    ID3D11VertexShader *vertex = vertex_shader(
        device, vertexSource, sizeof(vertexSource) - 1, "vs", "vs_4_0");
    ID3D11PixelShader *pixels[3][2] = {}, *filtered = nullptr;
    const char *types[] = {"float4", "uint4", "int4"};
    for (UINT kind = 0; kind < 3; kind++) {
        char source[768];
        int length = wsprintfA(
            source,
            "Texture2D<%s> image:register(t0);SamplerState s:register(s0);"
            "cbuffer C:register(b0){float4 color;}"
            "float4 read_color():SV_Target{return float4(image.Load(int3(0,0,0)))%s;}"
            "%s solid_color():SV_Target{return %s(color);}%s",
            types[kind], kind ? "/255" : "", types[kind], types[kind],
            kind ? ""
                 : "float4 sample_color():SV_Target{return "
                   "image.SampleLevel(s,float2(.5,.5),0);}");
        const char *entries[] = {"read_color", "solid_color", "sample_color"};
        for (UINT pass = 0; pass < (kind ? 2u : 3u); pass++) {
            auto &pixel = pass == 2 ? filtered : pixels[kind][pass];
            pixel =
                pixel_shader(device, source, length, entries[pass], "ps_4_0");
        }
    }
    D3D11_BUFFER_DESC constant = {};
    constant.ByteWidth = 16;
    constant.BindFlags = D3D11_BIND_CONSTANT_BUFFER;
    ID3D11Buffer *values = nullptr;
    require(device->CreateBuffer(&constant, nullptr, &values));
    D3D11_SAMPLER_DESC sampling = {};
    sampling.Filter = D3D11_FILTER_MIN_MAG_MIP_LINEAR;
    sampling.AddressU = sampling.AddressV = sampling.AddressW =
        D3D11_TEXTURE_ADDRESS_CLAMP;
    sampling.MaxAnisotropy = 1;
    sampling.MaxLOD = D3D11_FLOAT32_MAX;
    ID3D11SamplerState *sampler = nullptr;
    require(device->CreateSamplerState(&sampling, &sampler));
    D3D11_BLEND_DESC blending = {};
    auto &blend = blending.RenderTarget[0];
    blend.BlendEnable = TRUE;
    blend.SrcBlend = blend.DestBlend = blend.SrcBlendAlpha =
        blend.DestBlendAlpha = D3D11_BLEND_ONE;
    blend.BlendOp = blend.BlendOpAlpha = D3D11_BLEND_OP_ADD;
    blend.RenderTargetWriteMask = D3D11_COLOR_WRITE_ENABLE_ALL;
    ID3D11BlendState *add = nullptr;
    require(device->CreateBlendState(&blending, &add));
    auto [target, targetView, targetReadback] =
        readback_target(device, 1, 1, DXGI_FORMAT_B8G8R8A8_UNORM);
    context->VSSetShader(vertex, nullptr, 0);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    context->PSSetConstantBuffers(0, 1, &values);
    context->PSSetSamplers(0, 1, &sampler);
    const struct {
        const ColorFormat *data;
        UINT count;
    } groups[] = {{baseColors, ARRAYSIZE(baseColors)},
                  {extendedColors, ARRAYSIZE(extendedColors)},
                  {integerColors, ARRAYSIZE(integerColors)},
                  {packedColors, ARRAYSIZE(packedColors)},
                  {&sharedExponentColor, 1}};
    UINT cases = 0;
    for (const auto &group : groups) {
        for (UINT index = 0; index < group.count; index++) {
            const auto &format = group.data[index];
            UINT support = 0;
            require(device->CheckFormatSupport(format.view, &support));
            record("color-api-support", format.view, support, 0, S_OK);
            require((support & D3D11_FORMAT_SUPPORT_TEXTURE2D) &&
                            (support & D3D11_FORMAT_SUPPORT_SHADER_LOAD)
                        ? S_OK
                        : E_FAIL);
            bool renderable = format.view != DXGI_FORMAT_R9G9B9E5_SHAREDEXP;
            bool snorm = format.view == DXGI_FORMAT_R8_SNORM ||
                         format.view == DXGI_FORMAT_R8G8_SNORM ||
                         format.view == DXGI_FORMAT_R8G8B8A8_SNORM ||
                         format.view == DXGI_FORMAT_R16_SNORM ||
                         format.view == DXGI_FORMAT_R16G16_SNORM ||
                         format.view == DXGI_FORMAT_R16G16B16A16_SNORM;
            bool blendable = support & D3D11_FORMAT_SUPPORT_BLENDABLE;
            require(!!(support & D3D11_FORMAT_SUPPORT_RENDER_TARGET) ==
                                renderable &&
                            (!blendable || (renderable && !format.integer)) &&
                            (!(renderable && !format.integer && !snorm) ||
                             blendable)
                        ? S_OK
                        : E_FAIL);
            if (snorm && !blendable) {
                record("color-api-unadvertised-blend", format.view, 0, 0,
                       S_FALSE);
            }
            DXGI_FORMAT family = format.resource != format.view
                                     ? format.resource
                                     : color_family(format.view);
            for (UINT typeless = 0; typeless < 2; typeless++) {
                if (typeless && family == DXGI_FORMAT_UNKNOWN) {
                    continue;
                }
                D3D11_TEXTURE2D_DESC desc = {};
                desc.Width = desc.Height = 2;
                desc.MipLevels = desc.ArraySize = desc.SampleDesc.Count = 1;
                desc.Format = typeless ? family : format.view;
                desc.BindFlags = D3D11_BIND_SHADER_RESOURCE |
                                 (renderable ? D3D11_BIND_RENDER_TARGET : 0);
                BYTE initial[4 * 16] = {};
                const UINT64 packed[] = {format.packed, format.high};
                for (UINT i = 0; i < 4; i++) {
                    memcpy(initial + i * format.unit, packed, format.unit);
                }
                D3D11_SUBRESOURCE_DATA data = {initial, 2 * format.unit, 0};
                ID3D11Texture2D *image = nullptr, *readback = nullptr;
                ID3D11ShaderResourceView *view = nullptr, *linearView = nullptr;
                ID3D11RenderTargetView *render = nullptr,
                                       *linearRender = nullptr;
                DXGI_FORMAT linear =
                    format.view == DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
                        ? DXGI_FORMAT_B8G8R8A8_UNORM
                    : format.view == DXGI_FORMAT_B8G8R8X8_UNORM_SRGB
                        ? DXGI_FORMAT_B8G8R8X8_UNORM
                    : format.view == DXGI_FORMAT_R8G8B8A8_UNORM_SRGB
                        ? DXGI_FORMAT_R8G8B8A8_UNORM
                        : DXGI_FORMAT_UNKNOWN;
                record("color-api-case", format.view, desc.Format, support,
                       S_OK);
                require(device->CreateTexture2D(&desc, &data, &image));
                D3D11_SHADER_RESOURCE_VIEW_DESC srv = {};
                srv.Format = format.view;
                srv.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE2D;
                srv.Texture2D.MipLevels = 1;
                require(device->CreateShaderResourceView(image, &srv, &view));
                if (renderable) {
                    D3D11_RENDER_TARGET_VIEW_DESC rtv = {};
                    rtv.Format = format.view;
                    rtv.ViewDimension = D3D11_RTV_DIMENSION_TEXTURE2D;
                    require(
                        device->CreateRenderTargetView(image, &rtv, &render));
                    if (typeless && linear != DXGI_FORMAT_UNKNOWN) {
                        rtv.Format = srv.Format = linear;
                        require(device->CreateRenderTargetView(image, &rtv,
                                                               &linearRender));
                        require(device->CreateShaderResourceView(image, &srv,
                                                                 &linearView));
                    }
                }
                desc.Usage = D3D11_USAGE_STAGING;
                desc.BindFlags = 0;
                desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
                require(device->CreateTexture2D(&desc, nullptr, &readback));
                for (UINT pass = 0; pass < (linearView   ? 6u
                                            : renderable ? (blendable ? 4u : 3u)
                                                         : 1u);
                     pass++) {
                    ID3D11ShaderResourceView *empty = nullptr;
                    context->PSSetShaderResources(0, 1, &empty);
                    context->OMSetBlendState(nullptr, nullptr, UINT_MAX);
                    auto destination = pass == 4 ? linearRender : render;
                    context->OMSetRenderTargets(1, &destination, nullptr);
                    D3D11_VIEWPORT viewport = {0, 0, 2, 2, 0, 1};
                    context->RSSetViewports(1, &viewport);
                    float value[4];
                    // A1 cannot retain a half-alpha contribution reliably.
                    float contribution =
                        pass == 3
                            ? (format.view == DXGI_FORMAT_B5G5R5A1_UNORM ? .25f
                                                                         : .5f)
                            : 1.f;
                    for (UINT c = 0; c < 4; c++) {
                        value[c] = format.color[c] * contribution;
                    }
                    if (pass == 1 || pass == 3) {
                        context->ClearRenderTargetView(render, value);
                    }
                    if (pass == 3) {
                        for (UINT c = 0; c < 4; c++) {
                            value[c] = format.color[c] * (1 - contribution);
                        }
                    }
                    context->UpdateSubresource(values, 0, nullptr, value, 0, 0);
                    if (pass >= 2) {
                        if (pass == 3) {
                            context->OMSetBlendState(add, nullptr, UINT_MAX);
                        }
                        context->PSSetShader(pixels[format.integer][1], nullptr,
                                             0);
                        context->Draw(3, 0);
                    }
                    context->OMSetBlendState(nullptr, nullptr, UINT_MAX);
                    context->OMSetRenderTargets(1, &targetView, nullptr);
                    viewport.Width = viewport.Height = 1;
                    context->RSSetViewports(1, &viewport);
                    auto sourceView = pass == 5 ? linearView : view;
                    context->PSSetShaderResources(0, 1, &sourceView);
                    context->PSSetShader(pixels[format.integer][0], nullptr, 0);
                    context->Draw(3, 0);
                    auto expected = format;
                    if (pass == 4) {
                        expected.packed = format.sampled;
                        expected.sampled = 0xff0d0d0d;
                    } else if (pass == 5) {
                        expected.sampled = static_cast<UINT>(format.packed);
                    }
                    if (pass != 3) {
                        color_format_bytes(context, image, readback, expected);
                    }
                    color_format_pixels(context, target, targetReadback,
                                        expected, pass == 3);
                    if (!format.integer &&
                        (support & D3D11_FORMAT_SUPPORT_SHADER_SAMPLE)) {
                        context->PSSetShader(filtered, nullptr, 0);
                        context->Draw(3, 0);
                        color_format_pixels(context, target, targetReadback,
                                            expected, pass == 3);
                    }
                    record("color-api-pass", format.view, typeless, pass, S_OK);
                }
                context->OMSetRenderTargets(0, nullptr, nullptr);
                ID3D11ShaderResourceView *empty = nullptr;
                context->PSSetShaderResources(0, 1, &empty);
                if (render) {
                    render->Release();
                }
                if (linearView) {
                    linearView->Release();
                    linearRender->Release();
                }
                view->Release();
                readback->Release();
                image->Release();
                cases++;
            }
        }
    }
    context->ClearState();
    targetView->Release();
    targetReadback->Release();
    target->Release();
    sampler->Release();
    add->Release();
    values->Release();
    vertex->Release();
    filtered->Release();
    for (auto &kind : pixels) {
        for (auto *shader : kind) {
            shader->Release();
        }
    }
    require(device->GetDeviceRemovedReason());
    record("color-api-complete", cases, 2, 2, S_OK);
}

__declspec(noinline) static void color_states_workload(bool warp)
{
    ID3D11Device *device = nullptr;
    ID3D11DeviceContext *context = nullptr;
    require(create_device11(warp, D3D_FEATURE_LEVEL_10_0, &device, &context));
    const char source[] =
        "float4 vs(uint id:SV_VertexID):SV_Position {"
        "float2 p[3]={float2(-1,-1),float2(-1,3),float2(3,-1)};"
        "return float4(p[id]*2,0,2);}"
        "min16float4 ps(float4 p:SV_Position):SV_Target{"
        "return min16float4(1,0,0,p.w*.25);}";
    ID3D11VertexShader *vertex =
        vertex_shader(device, source, sizeof(source) - 1, "vs", "vs_4_0");
    ID3D11PixelShader *pixel =
        pixel_shader(device, source, sizeof(source) - 1, "ps", "ps_4_0",
                     D3DCOMPILE_ENABLE_STRICTNESS);
    D3D11_TEXTURE2D_DESC desc = {};
    desc.Width = 13;
    desc.Height = 3;
    desc.MipLevels = desc.ArraySize = desc.SampleDesc.Count = 1;
    desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
    desc.BindFlags = D3D11_BIND_RENDER_TARGET;
    ID3D11Texture2D *image = nullptr, *readback = nullptr;
    require(device->CreateTexture2D(&desc, nullptr, &image));
    desc.BindFlags = 0;
    desc.Usage = D3D11_USAGE_STAGING;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    require(device->CreateTexture2D(&desc, nullptr, &readback));
    ID3D11RenderTargetView *view = nullptr;
    require(device->CreateRenderTargetView(image, nullptr, &view));
    D3D11_RASTERIZER_DESC raster = {};
    raster.FillMode = D3D11_FILL_SOLID;
    raster.CullMode = D3D11_CULL_NONE;
    raster.DepthClipEnable = TRUE;
    ID3D11RasterizerState *rasterizers[2] = {};
    require(device->CreateRasterizerState(&raster, &rasterizers[0]));
    raster.ScissorEnable = TRUE;
    require(device->CreateRasterizerState(&raster, &rasterizers[1]));
    D3D11_BLEND_DESC blend = {};
    auto &target = blend.RenderTarget[0];
    target.BlendEnable = TRUE;
    target.SrcBlend = D3D11_BLEND_SRC_ALPHA;
    target.DestBlend = D3D11_BLEND_INV_SRC_ALPHA;
    target.BlendOp = target.BlendOpAlpha = D3D11_BLEND_OP_ADD;
    target.SrcBlendAlpha = D3D11_BLEND_ONE;
    target.DestBlendAlpha = D3D11_BLEND_ZERO;
    target.RenderTargetWriteMask = D3D11_COLOR_WRITE_ENABLE_ALL;
    ID3D11BlendState *blends[2] = {};
    require(device->CreateBlendState(&blend, &blends[0]));
    target.RenderTargetWriteMask = D3D11_COLOR_WRITE_ENABLE_RED;
    require(device->CreateBlendState(&blend, &blends[1]));
    context->VSSetShader(vertex, nullptr, 0);
    context->PSSetShader(pixel, nullptr, 0);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    context->OMSetRenderTargets(1, &view, nullptr);
    D3D11_VIEWPORT viewport = {0, 0, 13, 3, 0, 1};
    context->RSSetViewports(1, &viewport);
    D3D11_RECT rect = {2, 1, 9, 2};
    context->RSSetScissorRects(1, &rect);
    const FLOAT blue[] = {0, 0, 1, 1};
    for (UINT pass = 0; pass < 4; pass++) {
        bool clipped = pass == 1 || pass == 2, masked = pass == 2;
        context->ClearRenderTargetView(view, blue);
        context->RSSetState(rasterizers[clipped]);
        context->OMSetBlendState(blends[masked], nullptr, UINT_MAX);
        context->Draw(3, 0);
        context->CopyResource(readback, image);
        D3D11_MAPPED_SUBRESOURCE map = {};
        require(context->Map(readback, 0, D3D11_MAP_READ, 0, &map));
        for (UINT y = 0; y < 3; y++) {
            const auto *row = reinterpret_cast<const UINT *>(
                static_cast<const BYTE *>(map.pData) + y * map.RowPitch);
            for (UINT x = 0; x < 13; x++) {
                bool drawn = !clipped || (y == 1 && x >= 2 && x < 9);
                UINT expected =
                    drawn ? masked ? 0xff8000ff : 0x80800080 : 0xff0000ff;
                for (UINT c = 0; c < 4; c++) {
                    INT difference = INT((row[x] >> (c * 8)) & 255) -
                                     INT((expected >> (c * 8)) & 255);
                    INT tolerance =
                        drawn && (c == 2 || (!masked && c != 1)) ? 1 : 0;
                    if (difference < -tolerance || difference > tolerance) {
                        record("color-states-pixel", pass, row[x], expected,
                               E_FAIL);
                        require(E_FAIL);
                    }
                }
            }
        }
        context->Unmap(readback, 0);
    }
    const char dualSource[] =
        "struct Colors{float4 first:SV_Target0;float4 second:SV_Target1;};"
        "Colors ps(){Colors c={float4(1,0,0,1),float4(.5,0,0,.25)};return c;}";
    ID3D11PixelShader *dual = pixel_shader(
        device, dualSource, sizeof(dualSource) - 1, "ps", "ps_4_0");
    /* The blend factor scales red and leaves the half alpha; the second
     * source's color and alpha scale the first source separately. */
    const struct {
        D3D11_BLEND color, alpha;
        ID3D11PixelShader *shader;
        UINT expected;
    } factors[] = {
        {D3D11_BLEND_BLEND_FACTOR, D3D11_BLEND_BLEND_FACTOR, pixel, 0x80400000},
        {D3D11_BLEND_SRC1_COLOR, D3D11_BLEND_SRC1_ALPHA, dual, 0x40800000},
    };
    const FLOAT blendFactor[] = {.25f, .5f, .75f, 1};
    context->RSSetState(rasterizers[0]);
    for (const auto &factor : factors) {
        target.SrcBlend = factor.color;
        target.SrcBlendAlpha = factor.alpha;
        target.DestBlend = target.DestBlendAlpha = D3D11_BLEND_ZERO;
        target.RenderTargetWriteMask = D3D11_COLOR_WRITE_ENABLE_ALL;
        ID3D11BlendState *state = nullptr;
        require(device->CreateBlendState(&blend, &state));
        context->ClearRenderTargetView(view, blue);
        context->OMSetBlendState(state, blendFactor, UINT_MAX);
        context->PSSetShader(factor.shader, nullptr, 0);
        context->Draw(3, 0);
        state->Release();
        context->CopyResource(readback, image);
        D3D11_MAPPED_SUBRESOURCE map = {};
        require(context->Map(readback, 0, D3D11_MAP_READ, 0, &map));
        UINT actual = *static_cast<const UINT *>(map.pData);
        context->Unmap(readback, 0);
        for (UINT c = 0; c < 4; c++) {
            INT difference = INT((actual >> (c * 8)) & 255) -
                             INT((factor.expected >> (c * 8)) & 255);
            if (difference < -1 || difference > 1) {
                record("color-states-factor", factor.color, actual,
                       factor.expected, E_FAIL);
                require(E_FAIL);
            }
        }
    }
    dual->Release();
    context->ClearState();
    for (auto *state : rasterizers) {
        state->Release();
    }
    for (auto *state : blends) {
        state->Release();
    }
    view->Release();
    readback->Release();
    image->Release();
    pixel->Release();
    vertex->Release();
    require(device->GetDeviceRemovedReason());
    context->Release();
    device->Release();
    record("color-states-complete", 4, 13, 3, S_OK);
}
