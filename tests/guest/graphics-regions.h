#include <stdint.h>
#include "graphics-video.h"
#include "graphics-colors.h"
__declspec(noinline) static void copy_bits_workload(bool warp)
{
    using namespace graphics_formats;
    ID3D11Device *device = nullptr;
    ID3D11DeviceContext *context = nullptr;
    require(create_device11(warp, D3D_FEATURE_LEVEL_10_0, &device, &context));
    const ColorFormat formats[] = {
        {DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8_SINT, 1, 0, 0},
        {DXGI_FORMAT_R16_FLOAT, DXGI_FORMAT_R16_UINT, 2, 0, 0},
        {DXGI_FORMAT_R32_FLOAT, DXGI_FORMAT_R32_UINT, 4, 0, 0},
        {DXGI_FORMAT_R16G16B16A16_UNORM, DXGI_FORMAT_R16G16B16A16_SNORM, 8, 0,
         0},
        {DXGI_FORMAT_R32G32B32_FLOAT, DXGI_FORMAT_R32G32B32_UINT, 12, 0, 0},
        {DXGI_FORMAT_R32G32B32A32_FLOAT, DXGI_FORMAT_R32G32B32A32_UINT, 16, 0,
         0},
    };
    for (const auto &format : formats) {
        BYTE input[3][96], canary[3][96];
        memset(input, 0xcc, sizeof(input));
        memset(canary, 0x42, sizeof(canary));
        for (UINT y = 0; y < 3; y++) {
            for (UINT x = 0; x < 5; x++) {
                UINT index = y * 5 + x;
                const UINT raw[] = {0x7fa17e01 + index, 0x80000000 | index,
                                    ~index, 0x3f800000};
                memcpy(input[y] + x * format.unit, raw, format.unit);
            }
        }
        D3D11_TEXTURE2D_DESC desc = {};
        desc.Width = 5;
        desc.Height = 3;
        desc.MipLevels = desc.ArraySize = desc.SampleDesc.Count = 1;
        ID3D11Texture2D *images[3] = {};
        for (UINT i = 0; i < ARRAYSIZE(images); i++) {
            desc.Format = i == 1 ? format.view : format.resource;
            desc.Usage = i == 2   ? D3D11_USAGE_STAGING
                         : i == 0 ? D3D11_USAGE_IMMUTABLE
                                  : D3D11_USAGE_DEFAULT;
            desc.BindFlags = i == 2 ? 0 : D3D11_BIND_SHADER_RESOURCE;
            desc.CPUAccessFlags = i == 2 ? D3D11_CPU_ACCESS_READ : 0;
            D3D11_SUBRESOURCE_DATA data = {i == 0 ? input : canary, 96,
                                           sizeof(input)};
            require(device->CreateTexture2D(&desc, i == 2 ? nullptr : &data,
                                            &images[i]));
        }
        context->CopyResource(images[1], images[0]);
        for (UINT pass = 0; pass < 2; pass++) {
            if (pass) {
                context->UpdateSubresource(images[1], 0, nullptr, canary, 96,
                                           sizeof(canary));
                D3D11_BOX box = {0, 0, 0, 3, 2, 1};
                context->CopySubresourceRegion(images[1], 0, 1, 1, 0, images[0],
                                               0, &box);
            }
            context->CopyResource(images[2], images[1]);
            D3D11_MAPPED_SUBRESOURCE map = {};
            require(context->Map(images[2], 0, D3D11_MAP_READ, 0, &map));
            for (UINT y = 0; y < 3; y++) {
                const auto *row =
                    static_cast<const BYTE *>(map.pData) + y * map.RowPitch;
                for (UINT x = 0; x < 5; x++) {
                    const BYTE *expected =
                        !pass ? input[y] + x * format.unit
                        : x >= 1 && x < 4 && y >= 1
                            ? input[y - 1] + (x - 1) * format.unit
                            : canary[y] + x * format.unit;
                    for (UINT byte = 0; byte < format.unit; byte++) {
                        if (row[x * format.unit + byte] != expected[byte]) {
                            record("copy-bits-byte", format.resource,
                                   row[x * format.unit + byte], expected[byte],
                                   E_FAIL);
                            require(E_FAIL);
                        }
                    }
                }
            }
            context->Unmap(images[2], 0);
        }
        for (auto *image : images) {
            image->Release();
        }
        record("copy-bits-format", format.resource, format.view,
               30 * format.unit, S_OK);
    }
    require(device->GetDeviceRemovedReason());
    context->Release();
    device->Release();
    record("copy-bits-complete", warp, ARRAYSIZE(formats), 1290, S_OK);
}

static void region_optional_formats(ID3D11Device *device)
{
    const DXGI_FORMAT formats[] = {DXGI_FORMAT_A8P8,
                                   DXGI_FORMAT_AI44,
                                   DXGI_FORMAT_AYUV,
                                   DXGI_FORMAT_IA44,
                                   DXGI_FORMAT_NV11,
                                   DXGI_FORMAT_P010,
                                   DXGI_FORMAT_P016,
                                   DXGI_FORMAT_P8,
                                   DXGI_FORMAT_R10G10B10_XR_BIAS_A2_UNORM,
                                   DXGI_FORMAT_Y210,
                                   DXGI_FORMAT_Y216,
                                   DXGI_FORMAT_Y410,
                                   DXGI_FORMAT_Y416};
    for (DXGI_FORMAT format : formats) {
        UINT support = 0;
        HRESULT queried = device->CheckFormatSupport(format, &support);
        record("optional-format-support", format, support, 0, queried);
        D3D11_TEXTURE2D_DESC desc = {};
        desc.Width = desc.Height = 4;
        desc.MipLevels = desc.ArraySize = desc.SampleDesc.Count = 1;
        desc.Format = format;
        ID3D11Texture2D *image = nullptr;
        HRESULT created = device->CreateTexture2D(&desc, nullptr, &image);
        record("optional-format-create", format, support, 0, created);
        bool advertised =
            SUCCEEDED(queried) && (support & D3D11_FORMAT_SUPPORT_TEXTURE2D);
        require(advertised == SUCCEEDED(created) ? S_OK : E_FAIL);
        if (image) {
            image->Release();
        }
        require(device->GetDeviceRemovedReason());
    }
}

static void region_arrays(ID3D11Device *device, ID3D11DeviceContext *context)
{
    for (unsigned format = 0; format < 2; format++) {
        unsigned unit = format ? 8 : 12;
        D3D11_TEXTURE2D_DESC desc = {};
        desc.Width = 16;
        desc.Height = 8;
        desc.MipLevels = 2;
        desc.ArraySize = 3;
        desc.SampleDesc.Count = 1;
        desc.Format = format ? DXGI_FORMAT_R16G16B16A16_FLOAT
                             : DXGI_FORMAT_R32G32B32_FLOAT;
        desc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
        static const unsigned char zero[16 * 8 * 12] = {};
        D3D11_SUBRESOURCE_DATA initial[6] = {};
        for (auto &sub : initial) {
            sub.pSysMem = zero;
            sub.SysMemPitch = 16 * unit;
        }
        ID3D11Texture2D *image = nullptr, *staging = nullptr;
        require(device->CreateTexture2D(&desc, initial, &image));
        desc.Usage = D3D11_USAGE_STAGING;
        desc.BindFlags = 0;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
        require(device->CreateTexture2D(&desc, nullptr, &staging));
        uint32_t first[12], second[12];
        for (unsigned i = 0; i < 12; i++) {
            first[i] = format ? (i % 2 ? 0x3c003a00 : 0x38003400)
                              : (i % 3 == 0   ? 0x3e800000
                                 : i % 3 == 1 ? 0x3f000000
                                              : 0x3f400000);
            second[i] = format ? (i % 2 ? 0x34003a00 : 0x3c003800)
                               : (i % 3 == 0   ? 0x3f800000
                                  : i % 3 == 1 ? 0x3e800000
                                               : 0x3f000000);
        }
        const D3D11_BOX a = {1, 1, 0, 3, 3, 1}, b = {2, 2, 0, 4, 3, 1};
        context->UpdateSubresource(image, 5, &a, first, 2 * unit, 0);
        context->UpdateSubresource(image, 5, &b, second, 2 * unit, 0);
        context->CopyResource(staging, image);
        for (unsigned sub = 0; sub < 6; sub++) {
            unsigned w = 16 >> (sub % 2), h = 8 >> (sub % 2);
            D3D11_MAPPED_SUBRESOURCE mapped = {};
            require(context->Map(staging, sub, D3D11_MAP_READ, 0, &mapped));
            for (unsigned y = 0; y < h; y++) {
                const auto *row = reinterpret_cast<const uint32_t *>(
                    static_cast<const char *>(mapped.pData) +
                    y * mapped.RowPitch);
                for (unsigned x = 0; x < w; x++) {
                    for (unsigned c = 0; c < unit / 4; c++) {
                        uint32_t expected = 0;
                        if (sub == 5 && y >= 1 && y < 3 && x >= 1 && x < 3) {
                            expected =
                                first[((y - 1) * 2 + x - 1) * (unit / 4) + c];
                        }
                        if (sub == 5 && y == 2 && x >= 2 && x < 4) {
                            expected = second[(x - 2) * (unit / 4) + c];
                        }
                        if (row[x * (unit / 4) + c] != expected) {
                            require(E_FAIL);
                        }
                    }
                }
            }
            context->Unmap(staging, sub);
        }
        record("regions-array", format, unit, 6, S_OK);
        staging->Release();
        image->Release();
    }
}

static void region_volume(ID3D11Device *device, ID3D11DeviceContext *context)
{
    D3D11_TEXTURE3D_DESC desc = {};
    desc.Width = desc.Height = 8;
    desc.Depth = 4;
    desc.MipLevels = 2;
    desc.Format = DXGI_FORMAT_R32G32B32A32_FLOAT;
    desc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
    static const unsigned char zero[8 * 8 * 4 * 16] = {};
    D3D11_SUBRESOURCE_DATA initial[2] = {};
    for (auto &sub : initial) {
        sub.pSysMem = zero;
        sub.SysMemPitch = 8 * 16;
        sub.SysMemSlicePitch = 8 * 8 * 16;
    }
    ID3D11Texture3D *image = nullptr, *staging = nullptr;
    require(device->CreateTexture3D(&desc, initial, &image));
    desc.Usage = D3D11_USAGE_STAGING;
    desc.BindFlags = 0;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    require(device->CreateTexture3D(&desc, nullptr, &staging));
    float values[2 * 2 * 2 * 4];
    for (unsigned i = 0; i < 32; i++) {
        values[i] = .25f * (i % 4 + 1);
    }
    D3D11_BOX box = {1, 1, 0, 3, 3, 2};
    context->UpdateSubresource(image, 1, &box, values, 2 * 16, 2 * 2 * 16);
    context->CopyResource(staging, image);
    for (unsigned sub = 0; sub < 2; sub++) {
        unsigned w = 8 >> sub, h = 8 >> sub, d = 4 >> sub;
        D3D11_MAPPED_SUBRESOURCE mapped = {};
        require(context->Map(staging, sub, D3D11_MAP_READ, 0, &mapped));
        for (unsigned z = 0; z < d; z++) {
            for (unsigned y = 0; y < h; y++) {
                const auto *row = reinterpret_cast<const float *>(
                    static_cast<const char *>(mapped.pData) +
                    z * mapped.DepthPitch + y * mapped.RowPitch);
                for (unsigned x = 0; x < w; x++) {
                    for (unsigned c = 0; c < 4; c++) {
                        float expected =
                            sub == 1 && x >= 1 && x < 3 && y >= 1 && y < 3
                                ? .25f * (c + 1)
                                : 0;
                        if (row[x * 4 + c] != expected) {
                            require(E_FAIL);
                        }
                    }
                }
            }
        }
        context->Unmap(staging, sub);
    }
    record("regions-volume", 0, 16, 2, S_OK);
    staging->Release();
    image->Release();
}

static D3D11_TEXTURE2D_DESC
region_target(ID3D11Device *device, ID3D11DeviceContext *context,
              ID3D11VertexShader *vertex, ID3D11Texture2D **target,
              ID3D11Texture2D **readback, ID3D11RenderTargetView **rtv)
{
    D3D11_TEXTURE2D_DESC output = {};
    output.Width = output.Height = output.MipLevels = output.ArraySize =
        output.SampleDesc.Count = 1;
    output.Format = DXGI_FORMAT_R32G32B32A32_FLOAT;
    output.BindFlags = D3D11_BIND_RENDER_TARGET;
    require(device->CreateTexture2D(&output, nullptr, target));
    require(device->CreateRenderTargetView(*target, nullptr, rtv));
    output.Usage = D3D11_USAGE_STAGING;
    output.BindFlags = 0;
    output.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    require(device->CreateTexture2D(&output, nullptr, readback));
    context->VSSetShader(vertex, nullptr, 0);
    context->IASetInputLayout(nullptr);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    context->OMSetRenderTargets(1, rtv, nullptr);
    return output;
}

static void region_color_views(ID3D11Device *device,
                               ID3D11DeviceContext *context, bool warp)
{
    const DXGI_FORMAT formats[] = {DXGI_FORMAT_R32G32B32_FLOAT,
                                   DXGI_FORMAT_R32G32B32_UINT,
                                   DXGI_FORMAT_R32G32B32_SINT};
    const char *types[] = {"float4", "uint4", "int4"};
    const char *dimensions[] = {"Texture1DArray", "Texture2DArray", "Texture3D",
                                "Texture2DArray"};
    const char *locations[] = {"int3(1,1,1)", "int4(1,1,1,1)", "int4(1,1,1,1)",
                               "int4(1,1,5,1)"};
    const char vertexSource[] =
        "float4 vs(uint id:SV_VertexID):SV_Position {"
        "float2 p[3]={float2(-1,-1),float2(-1,3),float2(3,-1)};"
        "return float4(p[id],0,1);}";
    ID3D11VertexShader *vertex = vertex_shader(
        device, vertexSource, sizeof(vertexSource) - 1, "vs", "vs_4_0");
    ID3D11Texture2D *target = nullptr, *readback = nullptr;
    ID3D11RenderTargetView *rtv = nullptr;
    region_target(device, context, vertex, &target, &readback, &rtv);
    D3D11_VIEWPORT viewport = {0, 0, 1, 1, 0, 1};
    context->RSSetViewports(1, &viewport);
    for (UINT kind = 0; kind < ARRAYSIZE(formats); kind++) {
        const UINT values[][3] = {{0x3e800000, 0x3f000000, 0x3f400000},
                                  {0x80000000, 128, 64},
                                  {0x80000000, 64, 0xffffffff}};
        const float expected[][4] = {{.25f, .5f, .75f, 1},
                                     {2147483648.f, 128, 64, 1},
                                     {-2147483648.f, 64, -1, 1}};
        for (UINT dimension = 0; dimension < ARRAYSIZE(dimensions);
             dimension++) {
            char source[256];
            int length = wsprintfA(
                source,
                "%s<%s> image:register(t0);float4 ps():SV_Target {"
                "return float4(image.Load(%s));}",
                dimensions[dimension], types[kind], locations[dimension]);
            ID3D11PixelShader *pixel =
                pixel_shader(device, source, length, "ps", "ps_4_0");
            context->PSSetShader(pixel, nullptr, 0);
            for (UINT typeless = 0; typeless < 2; typeless++) {
                DXGI_FORMAT format =
                    typeless ? DXGI_FORMAT_R32G32B32_TYPELESS : formats[kind];
                record("rgb32-case", format, dimension, kind, S_OK);
                UINT support = 0;
                require(device->CheckFormatSupport(format, &support));
                UINT required = D3D11_FORMAT_SUPPORT_TEXTURE1D |
                                D3D11_FORMAT_SUPPORT_TEXTURE2D |
                                D3D11_FORMAT_SUPPORT_TEXTURE3D |
                                D3D11_FORMAT_SUPPORT_TEXTURECUBE |
                                D3D11_FORMAT_SUPPORT_MIP;
                if (!typeless) {
                    required |= D3D11_FORMAT_SUPPORT_SHADER_LOAD;
                }
                require((support & required) == required ? S_OK : E_FAIL);
                static const UINT zero[4 * 4 * 4 * 3] = {};
                D3D11_SUBRESOURCE_DATA initial[12] = {};
                for (auto &sub : initial) {
                    sub.pSysMem = zero;
                    sub.SysMemPitch = 4 * 12;
                    sub.SysMemSlicePitch = 4 * 4 * 12;
                }
                ID3D11Resource *image = nullptr;
                D3D11_SHADER_RESOURCE_VIEW_DESC view = {};
                view.Format = formats[kind];
                if (dimension == 0) {
                    D3D11_TEXTURE1D_DESC desc = {};
                    desc.Width = 4;
                    desc.MipLevels = desc.ArraySize = 2;
                    desc.Format = format;
                    desc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
                    ID3D11Texture1D *texture = nullptr;
                    require(device->CreateTexture1D(&desc, initial, &texture));
                    image = texture;
                    view.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE1DARRAY;
                    view.Texture1DArray.MipLevels = 2;
                    view.Texture1DArray.ArraySize = 2;
                } else if (dimension == 2) {
                    D3D11_TEXTURE3D_DESC desc = {};
                    desc.Width = desc.Height = desc.Depth = 4;
                    desc.MipLevels = 2;
                    desc.Format = format;
                    desc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
                    ID3D11Texture3D *texture = nullptr;
                    require(device->CreateTexture3D(&desc, initial, &texture));
                    image = texture;
                    view.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE3D;
                    view.Texture3D.MipLevels = 2;
                } else {
                    D3D11_TEXTURE2D_DESC desc = {};
                    desc.Width = desc.Height = 4;
                    desc.MipLevels = 2;
                    desc.ArraySize = dimension == 3 ? 6 : 2;
                    desc.Format = format;
                    desc.SampleDesc.Count = 1;
                    desc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
                    desc.MiscFlags =
                        dimension == 3 ? D3D11_RESOURCE_MISC_TEXTURECUBE : 0;
                    ID3D11Texture2D *texture = nullptr;
                    require(device->CreateTexture2D(&desc, initial, &texture));
                    image = texture;
                    view.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE2DARRAY;
                    view.Texture2DArray.MipLevels = 2;
                    view.Texture2DArray.ArraySize = desc.ArraySize;
                    if (dimension == 3) {
                        view = {};
                        view.Format = formats[kind];
                        view.ViewDimension = D3D11_SRV_DIMENSION_TEXTURECUBE;
                        view.TextureCube.MipLevels = 2;
                    }
                }
                ID3D11ShaderResourceView *srv = nullptr;
                require(device->CreateShaderResourceView(image, &view, &srv));
                D3D11_BOX box = {
                    1, dimension == 0 ? 0u : 1u, dimension == 2 ? 1u : 0u,
                    2, dimension == 0 ? 1u : 2u, dimension == 2 ? 2u : 1u};
                UINT subresource = dimension == 2 ? 1 : dimension == 3 ? 11 : 3;
                context->UpdateSubresource(image, subresource, &box,
                                           values[kind], 12, 12);
                if (dimension == 3) {
                    // FL10_0 has no 2D-array SRV over a cube. RGB32 filtered
                    // sampling is optional, so check its face bytes by copy.
                    D3D11_TEXTURE2D_DESC desc = {};
                    desc.Width = desc.Height = 2;
                    desc.MipLevels = desc.ArraySize = desc.SampleDesc.Count = 1;
                    desc.Format = formats[kind];
                    desc.Usage = D3D11_USAGE_STAGING;
                    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
                    ID3D11Texture2D *face = nullptr;
                    require(device->CreateTexture2D(&desc, nullptr, &face));
                    context->CopySubresourceRegion(face, 0, 0, 0, 0, image,
                                                   subresource, nullptr);
                    D3D11_MAPPED_SUBRESOURCE mapped = {};
                    require(context->Map(face, 0, D3D11_MAP_READ, 0, &mapped));
                    const auto *actual = reinterpret_cast<const UINT *>(
                        static_cast<const BYTE *>(mapped.pData) +
                        mapped.RowPitch + 12);
                    for (UINT component = 0; component < 3; component++) {
                        require(actual[component] == values[kind][component]
                                    ? S_OK
                                    : E_FAIL);
                    }
                    context->Unmap(face, 0);
                    require(device->GetDeviceRemovedReason());
                    face->Release();
                    srv->Release();
                    image->Release();
                    record("rgb32-cube-bytes", format, dimension, kind, S_OK);
                    continue;
                }
                context->PSSetShaderResources(0, 1, &srv);
                const float clear[4] = {};
                context->ClearRenderTargetView(rtv, clear);
                context->Draw(3, 0);
                context->CopyResource(readback, target);
                D3D11_MAPPED_SUBRESOURCE mapped = {};
                require(context->Map(readback, 0, D3D11_MAP_READ, 0, &mapped));
                const auto *actual = static_cast<const float *>(mapped.pData);
                for (UINT component = 0; component < 4; component++) {
                    require(actual[component] == expected[kind][component]
                                ? S_OK
                                : E_FAIL);
                }
                context->Unmap(readback, 0);
                require(device->GetDeviceRemovedReason());
                ID3D11ShaderResourceView *empty = nullptr;
                context->PSSetShaderResources(0, 1, &empty);
                srv->Release();
                image->Release();
                record("rgb32-pixels", format, dimension, kind, S_OK);
            }
            context->PSSetShader(nullptr, nullptr, 0);
            pixel->Release();
        }
    }
    region_yuy2(device, context, target, readback);
    region_nv12_views(device, context, target, readback, rtv, warp);
    context->ClearState();
    readback->Release();
    rtv->Release();
    target->Release();
    vertex->Release();
}

struct CompressedFormat {
    DXGI_FORMAT resource, view;
    UINT unit, family;
    bool signedChannels;
};

static void compressed_2d_bytes(ID3D11DeviceContext *context,
                                ID3D11Texture2D *image,
                                ID3D11Texture2D *staging, UINT unit,
                                const BYTE expected[4][2][48])
{
    context->CopyResource(staging, image);
    for (UINT mip = 0; mip < 4; mip++) {
        D3D11_MAPPED_SUBRESOURCE map = {};
        require(context->Map(staging, mip, D3D11_MAP_READ, 0, &map));
        UINT width = 12u >> mip, height = 8u >> mip;
        UINT rowBytes = ((width + 3) / 4) * unit;
        require(map.RowPitch >= rowBytes ? S_OK : E_FAIL);
        for (UINT y = 0; y < (height + 3) / 4; y++) {
            const auto *row =
                static_cast<const BYTE *>(map.pData) + y * map.RowPitch;
            for (UINT x = 0; x < rowBytes; x++) {
                if (row[x] != expected[mip][y][x]) {
                    record("bc-2d-bytes", mip, row[x], expected[mip][y][x],
                           E_FAIL);
                    require(E_FAIL);
                }
            }
        }
        context->Unmap(staging, mip);
    }
}

__declspec(noinline) static void
compressed_2d(ID3D11Device *device, ID3D11DeviceContext *context,
              const CompressedFormat &format, ID3D11Texture2D *target,
              ID3D11Texture2D *readback, ID3D11PixelShader *const pixels[2])
{
    BYTE input[4][2][64], expected[4][2][48];
    memset(input, 0xcd, sizeof(input));
    memset(expected, 0, sizeof(expected));
    const UINT colors[] = {0xf800, 0x07e0, 0x001f, 0x8410};
    const BYTE channels[] = {32, 64, 96, 127};
    D3D11_SUBRESOURCE_DATA data[4] = {};
    for (UINT mip = 0; mip < 4; mip++) {
        BYTE block[16] = {};
        if (format.family >= 4) {
            block[0] = channels[mip];
            if (format.family == 5) {
                block[8] = format.signedChannels ? BYTE(-channels[mip])
                                                 : channels[mip] / 2;
            }
        } else {
            if (format.family == 2) {
                memset(block, 0x88, 8);
            } else if (format.family == 3) {
                block[0] = 128;
            }
            memcpy(block + format.unit - 8, &colors[mip], 2);
        }
        for (UINT y = 0; y < ((8u >> mip) + 3) / 4; y++) {
            for (UINT x = 0; x < ((12u >> mip) + 3) / 4; x++) {
                BYTE tile[16];
                memcpy(tile, block, format.unit);
                if (!mip && !y && x == 1) {
                    if (format.family >= 4) {
                        tile[0] = channels[1];
                    } else {
                        memcpy(tile + format.unit - 8, &colors[1], 2);
                    }
                }
                memcpy(input[mip][y] + x * format.unit, tile, format.unit);
                memcpy(expected[mip][y] + x * format.unit, tile, format.unit);
            }
        }
        data[mip] = {input[mip], 64, sizeof(input[mip])};
    }
    D3D11_TEXTURE2D_DESC desc = {};
    desc.Width = 12;
    desc.Height = 8;
    desc.MipLevels = 4;
    desc.ArraySize = desc.SampleDesc.Count = 1;
    ID3D11Texture2D *images[3] = {};
    for (UINT i = 0; i < 3; i++) {
        desc.Format = i ? format.view : format.resource;
        desc.Usage = i == 1   ? D3D11_USAGE_STAGING
                     : i == 2 ? D3D11_USAGE_IMMUTABLE
                              : D3D11_USAGE_DEFAULT;
        desc.CPUAccessFlags = i == 1 ? D3D11_CPU_ACCESS_READ : 0;
        desc.BindFlags = i == 1 ? 0 : D3D11_BIND_SHADER_RESOURCE;
        require(device->CreateTexture2D(&desc, i == 1 ? nullptr : data,
                                        &images[i]));
    }
    memset(input, 0xaa, sizeof(input));
    compressed_2d_bytes(context, images[0], images[1], format.unit, expected);
    compressed_2d_bytes(context, images[2], images[1], format.unit, expected);
    BYTE white[16] = {};
    if (format.family >= 4) {
        white[0] = format.signedChannels ? 127 : 255;
        white[8] = white[0];
    } else {
        memset(white, 0xff, format.unit);
        memset(white + format.unit - 4, 0, 4);
    }
    context->UpdateSubresource(images[0], 2, nullptr, white, format.unit, 0);
    memcpy(expected[2][0], white, format.unit);
    D3D11_BOX box = {4, 0, 0, 8, 4, 1};
    context->CopySubresourceRegion(images[0], 0, 8, 4, 0, images[2], 0, &box);
    memcpy(expected[0][1] + 2 * format.unit, expected[0][0] + format.unit,
           format.unit);
    compressed_2d_bytes(context, images[0], images[1], format.unit, expected);
    for (UINT mip = 1; mip < 4; mip++) {
        D3D11_SHADER_RESOURCE_VIEW_DESC args = {};
        args.Format = format.view;
        args.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE2D;
        args.Texture2D.MostDetailedMip = mip;
        args.Texture2D.MipLevels = 1;
        ID3D11ShaderResourceView *view = nullptr;
        require(device->CreateShaderResourceView(images[0], &args, &view));
        context->PSSetShaderResources(0, 1, &view);
        float wanted[4] = {0, 1, 0,
                           format.family == 2   ? 136.f / 255
                           : format.family == 3 ? 128.f / 255
                                                : 1};
        if (format.family >= 4) {
            wanted[0] = channels[mip] / (format.signedChannels ? 127.f : 255.f);
            wanted[1] = format.family == 5 ? format.signedChannels
                                                 ? -wanted[0]
                                                 : (channels[mip] / 2) / 255.f
                                           : 0;
        } else if (mip == 3) {
            bool srgb = format.view == DXGI_FORMAT_BC1_UNORM_SRGB ||
                        format.view == DXGI_FORMAT_BC2_UNORM_SRGB ||
                        format.view == DXGI_FORMAT_BC3_UNORM_SRGB;
            wanted[0] = wanted[2] = srgb ? .23074005f : 132.f / 255;
            wanted[1] = srgb ? .22322796f : 130.f / 255;
        }
        if (mip == 2) {
            wanted[0] = 1;
            wanted[1] = format.family == 4 ? 0 : 1;
            wanted[2] = format.family >= 4 ? 0 : 1;
            wanted[3] = 1;
        }
        for (UINT pass = 0; pass < 2; pass++) {
            context->PSSetShader(pixels[pass], nullptr, 0);
            context->Draw(3, 0);
            context->CopyResource(readback, target);
            D3D11_MAPPED_SUBRESOURCE map = {};
            require(context->Map(readback, 0, D3D11_MAP_READ, 0, &map));
            const auto *actual = static_cast<const float *>(map.pData);
            for (UINT c = 0; c < 4; c++) {
                float difference = actual[c] - wanted[c];
                if (!(difference >= -.001f && difference <= .001f)) {
                    record("bc-2d-pixel", format.view, mip, c, E_FAIL);
                    record("bc-2d-value", pass, INT(actual[c] * 1000000),
                           INT(wanted[c] * 1000000), E_FAIL);
                    require(E_FAIL);
                }
            }
            context->Unmap(readback, 0);
        }
        ID3D11ShaderResourceView *empty = nullptr;
        context->PSSetShaderResources(0, 1, &empty);
        view->Release();
    }
    for (auto *image : images) {
        image->Release();
    }
    record("bc-2d-complete", format.view, 4, 6, S_OK);
}

static void region_compressed(ID3D11Device *device,
                              ID3D11DeviceContext *context)
{
    const CompressedFormat formats[] = {
        {DXGI_FORMAT_BC1_TYPELESS, DXGI_FORMAT_BC1_UNORM, 8, 1, false},
        {DXGI_FORMAT_BC1_TYPELESS, DXGI_FORMAT_BC1_UNORM_SRGB, 8, 1, false},
        {DXGI_FORMAT_BC2_TYPELESS, DXGI_FORMAT_BC2_UNORM, 16, 2, false},
        {DXGI_FORMAT_BC2_TYPELESS, DXGI_FORMAT_BC2_UNORM_SRGB, 16, 2, false},
        {DXGI_FORMAT_BC3_TYPELESS, DXGI_FORMAT_BC3_UNORM, 16, 3, false},
        {DXGI_FORMAT_BC3_TYPELESS, DXGI_FORMAT_BC3_UNORM_SRGB, 16, 3, false},
        {DXGI_FORMAT_BC4_TYPELESS, DXGI_FORMAT_BC4_UNORM, 8, 4, false},
        {DXGI_FORMAT_BC4_TYPELESS, DXGI_FORMAT_BC4_SNORM, 8, 4, true},
        {DXGI_FORMAT_BC5_TYPELESS, DXGI_FORMAT_BC5_UNORM, 16, 5, false},
        {DXGI_FORMAT_BC5_TYPELESS, DXGI_FORMAT_BC5_SNORM, 16, 5, true},
    };
    const char source[] =
        "Texture3D<float4> image:register(t0);SamplerState sampling:register(s0);"
        "float4 vs(uint id:SV_VertexID):SV_Position {"
        "float2 p[3]={float2(-1,-1),float2(-1,3),float2(3,-1)};"
        "return float4(p[id],0,1);}"
        "float4 loaded():SV_Target{return image.Load(int4(1,1,1,0));}"
        "float4 filtered():SV_Target {"
        "return image.SampleLevel(sampling,float3(.75,.75,.75),0);}";
    ID3D11VertexShader *vertex =
        vertex_shader(device, source, sizeof(source) - 1, "vs", "vs_4_0");
    const char *entries[] = {"loaded", "filtered"};
    ID3D11PixelShader *pixels[2] = {};
    for (UINT i = 0; i < ARRAYSIZE(pixels); i++) {
        pixels[i] = pixel_shader(device, source, sizeof(source) - 1, entries[i],
                                 "ps_4_0");
    }
    const char source2d[] =
        "Texture2D<float4> image:register(t0);SamplerState s:register(s0);"
        "float4 loaded():SV_Target{return image.Load(int3(0,0,0));}"
        "float4 filtered():SV_Target{return image.SampleLevel(s,float2(.5,.5),0);}";
    ID3D11PixelShader *pixels2d[2] = {};
    for (UINT i = 0; i < ARRAYSIZE(pixels2d); i++) {
        pixels2d[i] = pixel_shader(device, source2d, sizeof(source2d) - 1,
                                   entries[i], "ps_4_0");
    }
    D3D11_SAMPLER_DESC sampling = {};
    sampling.Filter = D3D11_FILTER_MIN_MAG_MIP_POINT;
    sampling.AddressU = sampling.AddressV = sampling.AddressW =
        D3D11_TEXTURE_ADDRESS_CLAMP;
    sampling.ComparisonFunc = D3D11_COMPARISON_NEVER;
    sampling.MaxLOD = D3D11_FLOAT32_MAX;
    ID3D11SamplerState *sampler = nullptr;
    require(device->CreateSamplerState(&sampling, &sampler));
    sampling.Filter = D3D11_FILTER_MIN_MAG_MIP_LINEAR;
    ID3D11SamplerState *linear = nullptr;
    require(device->CreateSamplerState(&sampling, &linear));
    ID3D11Texture2D *target = nullptr, *readback = nullptr;
    ID3D11RenderTargetView *rtv = nullptr;
    D3D11_TEXTURE2D_DESC output =
        region_target(device, context, vertex, &target, &readback, &rtv);
    context->PSSetSamplers(0, 1, &sampler);
    ID3D11Texture2D *preserved = nullptr;
    require(device->CreateTexture2D(&output, nullptr, &preserved));
    D3D11_VIEWPORT viewport = {0, 0, 1, 1, 0, 1};
    context->RSSetViewports(1, &viewport);
    D3D11_TEXTURE1D_DESC invalid = {};
    invalid.Width = 4;
    invalid.MipLevels = invalid.ArraySize = 1;
    invalid.Format = DXGI_FORMAT_BC1_UNORM;
    invalid.BindFlags = D3D11_BIND_SHADER_RESOURCE;
    ID3D11Texture1D *rejected = nullptr;
    HRESULT result = device->CreateTexture1D(&invalid, nullptr, &rejected);
    record("bc-1d-rejected", invalid.Format, 0, 0, result);
    require(result == E_INVALIDARG && !rejected ? S_OK : E_FAIL);
    require(device->GetDeviceRemovedReason());
    auto *slices = static_cast<BYTE *>(HeapAlloc(
        GetProcessHeap(), 0, D3D11_REQ_TEXTURE3D_U_V_OR_W_DIMENSION / 2 * 16));
    require(slices ? S_OK : E_OUTOFMEMORY);
    enum class Storage { Typed, Typeless, Dynamic };
    const Storage storage[] = {Storage::Typed, Storage::Typeless,
                               Storage::Dynamic};
    for (const auto &format : formats) {
        context->PSSetSamplers(0, 1, &linear);
        compressed_2d(device, context, format, target, readback, pixels2d);
        context->PSSetSamplers(0, 1, &sampler);
        BYTE block[16] = {};
        float expected[4] = {1, 0, 0, 1};
        if (format.family >= 4) {
            block[0] = format.signedChannels ? 0x80 : 0xff;
            expected[0] = format.signedChannels ? -1.f : 1.f;
            if (format.family == 5) {
                block[8] = block[0];
                expected[1] = expected[0];
            }
        } else {
            block[format.unit - 7] = 0xf8;
            if (format.family == 2) {
                memset(block, 0xff, 8);
            } else if (format.family == 3) {
                block[0] = 0xff;
            }
        }
        for (Storage mode : storage) {
            bool dynamic = mode == Storage::Dynamic;
            bool typeless = mode == Storage::Typeless;
            D3D11_TEXTURE3D_DESC desc = {};
            desc.Width = desc.Height = dynamic ? 4 : 8;
            desc.Depth =
                format.view == DXGI_FORMAT_BC5_SNORM && mode == Storage::Typed
                    ? D3D11_REQ_TEXTURE3D_U_V_OR_W_DIMENSION
                : dynamic ? 2
                          : 4;
            desc.MipLevels = dynamic ? 1 : 2;
            desc.Format = typeless ? format.resource : format.view;
            desc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
            desc.Usage = dynamic ? D3D11_USAGE_DYNAMIC : D3D11_USAGE_DEFAULT;
            desc.CPUAccessFlags = dynamic ? D3D11_CPU_ACCESS_WRITE : 0;
            record(dynamic ? "bc-dynamic-volume-case" : "bc-volume-case",
                   desc.Format, format.view, desc.Depth, S_OK);
            static const BYTE zero[256] = {};
            D3D11_SUBRESOURCE_DATA initial[2] = {};
            for (auto &sub : initial) {
                sub.pSysMem = zero;
                sub.SysMemPitch = 2 * format.unit;
                sub.SysMemSlicePitch = 4 * format.unit;
            }
            ID3D11Texture3D *image = nullptr;
            require(device->CreateTexture3D(
                &desc, desc.Depth == 4 ? initial : nullptr, &image));
            D3D11_SHADER_RESOURCE_VIEW_DESC view = {};
            view.Format = format.view;
            view.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE3D;
            view.Texture3D.MostDetailedMip = dynamic ? 0 : 1;
            view.Texture3D.MipLevels = 1;
            ID3D11ShaderResourceView *srv = nullptr;
            require(device->CreateShaderResourceView(image, &view, &srv));
            if (dynamic) {
                D3D11_MAPPED_SUBRESOURCE mapped = {};
                require(context->Map(image, 0, D3D11_MAP_WRITE_DISCARD, 0,
                                     &mapped));
                for (UINT z = 0; z < desc.Depth; z++) {
                    memcpy(static_cast<BYTE *>(mapped.pData) +
                               z * mapped.DepthPitch,
                           block, format.unit);
                }
                context->Unmap(image, 0);
            } else {
                for (UINT z = 0; z < desc.Depth / 2; z++) {
                    memcpy(slices + z * format.unit, block, format.unit);
                }
                const D3D11_BOX box = {0, 0, 0, 4, 4, desc.Depth / 2};
                context->UpdateSubresource(image, 1, &box, slices, format.unit,
                                           format.unit);
            }
            context->PSSetShaderResources(0, 1, &srv);
            const float clear[4] = {.125f, .25f, .5f, .75f};
            for (UINT pass = 0; pass < (dynamic ? 3u : 2u); pass++) {
                if (pass == 2) {
                    context->ClearRenderTargetView(rtv, clear);
                    context->Draw(3, 0);
                    context->CopyResource(preserved, target);
                    D3D11_MAPPED_SUBRESOURCE mapped = {};
                    require(context->Map(image, 0, D3D11_MAP_WRITE_DISCARD, 0,
                                         &mapped));
                    for (UINT z = 0; z < desc.Depth; z++) {
                        memset(static_cast<BYTE *>(mapped.pData) +
                                   z * mapped.DepthPitch,
                               0, format.unit);
                    }
                    context->Unmap(image, 0);
                }
                const float empty[4] = {
                    0, 0, 0,
                    format.family == 2 || format.family == 3 ? 0.f : 1.f};
                const float *wanted = pass == 2 ? empty : expected;
                context->PSSetShader(pixels[pass == 2 ? 0 : pass], nullptr, 0);
                context->ClearRenderTargetView(rtv, clear);
                context->Draw(3, 0);
                context->CopyResource(readback, target);
                D3D11_MAPPED_SUBRESOURCE mapped = {};
                require(context->Map(readback, 0, D3D11_MAP_READ, 0, &mapped));
                const auto *actual = static_cast<const float *>(mapped.pData);
                for (UINT component = 0; component < 4; component++) {
                    require(actual[component] == wanted[component] ? S_OK
                                                                   : E_FAIL);
                }
                context->Unmap(readback, 0);
                require(device->GetDeviceRemovedReason());
                if (pass == 2) {
                    require(
                        context->Map(preserved, 0, D3D11_MAP_READ, 0, &mapped));
                    actual = static_cast<const float *>(mapped.pData);
                    for (UINT component = 0; component < 4; component++) {
                        require(actual[component] == expected[component]
                                    ? S_OK
                                    : E_FAIL);
                    }
                    context->Unmap(preserved, 0);
                    record("bc-dynamic-retained-pixels", desc.Format,
                           format.view, pass, S_OK);
                }
                record(dynamic ? "bc-dynamic-volume-pixels"
                               : "bc-volume-pixels",
                       desc.Format, format.view, pass, S_OK);
            }
            ID3D11ShaderResourceView *empty = nullptr;
            context->PSSetShaderResources(0, 1, &empty);
            srv->Release();
            image->Release();
        }
        if (format.view == DXGI_FORMAT_BC3_UNORM) {
            D3D11_TEXTURE2D_DESC desc = {};
            desc.Width = desc.Height = 4;
            desc.MipLevels = desc.ArraySize = desc.SampleDesc.Count = 1;
            desc.Format = format.view;
            desc.Usage = D3D11_USAGE_DYNAMIC;
            desc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_WRITE;
            ID3D11Texture2D *dynamicImage = nullptr, *stagingImage = nullptr;
            require(device->CreateTexture2D(&desc, nullptr, &dynamicImage));
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
            require(device->CreateTexture2D(&desc, nullptr, &stagingImage));
            const BYTE zero[16] = {};
            for (UINT generation = 0; generation < 2; generation++) {
                const BYTE *wanted = generation ? zero : block;
                D3D11_MAPPED_SUBRESOURCE mapped = {};
                require(context->Map(dynamicImage, 0, D3D11_MAP_WRITE_DISCARD,
                                     0, &mapped));
                memcpy(mapped.pData, wanted, format.unit);
                context->Unmap(dynamicImage, 0);
                context->CopyResource(stagingImage, dynamicImage);
                require(
                    context->Map(stagingImage, 0, D3D11_MAP_READ, 0, &mapped));
                const auto *actual = static_cast<const BYTE *>(mapped.pData);
                for (UINT byte = 0; byte < format.unit; byte++) {
                    require(actual[byte] == wanted[byte] ? S_OK : E_FAIL);
                }
                context->Unmap(stagingImage, 0);
                require(device->GetDeviceRemovedReason());
                record("bc-dynamic-2d-bytes", format.view, generation,
                       format.unit, S_OK);
            }
            stagingImage->Release();
            dynamicImage->Release();
        }
    }
    context->ClearState();
    readback->Release();
    rtv->Release();
    target->Release();
    linear->Release();
    sampler->Release();
    preserved->Release();
    require(HeapFree(GetProcessHeap(), 0, slices) ? S_OK : E_FAIL);
    for (auto *pixel : pixels2d) {
        pixel->Release();
    }
    for (auto *pixel : pixels) {
        pixel->Release();
    }
    vertex->Release();
}

__declspec(noinline) static void compressed_workload(bool warp)
{
    ID3D11Device *device = nullptr;
    ID3D11DeviceContext *context = nullptr;
    require(create_device11(warp, D3D_FEATURE_LEVEL_10_0, &device, &context));
    region_compressed(device, context);
    require(device->GetDeviceRemovedReason());
    context->Release();
    device->Release();
}
