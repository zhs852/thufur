struct Level111 {
    ID3D11Device1 *device;
    ID3D11DeviceContext1 *context;
    ID3D11VertexShader *fullscreen;
};

static ID3DBlob *level111_code(const char *source, const char *profile)
{
    return compile_shader(source, lstrlenA(source), "main", profile);
}

static ID3D11VertexShader *level111_vertex(Level111 &l, const char *source)
{
    return vertex_shader(l.device, source, lstrlenA(source), "main", "vs_5_0");
}

static ID3D11PixelShader *level111_pixel(Level111 &l, const char *source)
{
    return pixel_shader(l.device, source, lstrlenA(source), "main", "ps_5_0");
}

static void level111_expect(const char *kind, UINT got, UINT expected)
{
    record(kind, 0, got, expected, got == expected ? S_OK : E_FAIL);
    require(got == expected ? S_OK : E_FAIL);
}

static ID3D11Texture2D *level111_target(Level111 &l, DXGI_FORMAT format,
                                        UINT flags = D3D11_BIND_RENDER_TARGET)
{
    D3D11_TEXTURE2D_DESC desc = {};
    desc.Width = desc.Height = 8;
    desc.MipLevels = desc.ArraySize = desc.SampleDesc.Count = 1;
    desc.Format = format;
    desc.BindFlags = flags;
    ID3D11Texture2D *texture = nullptr;
    require(l.device->CreateTexture2D(&desc, nullptr, &texture));
    return texture;
}

static UINT level111_texel(Level111 &l, ID3D11Texture2D *texture, UINT x,
                           UINT y)
{
    D3D11_TEXTURE2D_DESC desc;
    texture->GetDesc(&desc);
    desc.BindFlags = desc.MiscFlags = 0;
    desc.Usage = D3D11_USAGE_STAGING;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    ID3D11Texture2D *staging = nullptr;
    require(l.device->CreateTexture2D(&desc, nullptr, &staging));
    l.context->CopyResource(staging, texture);
    D3D11_MAPPED_SUBRESOURCE mapped;
    require(l.context->Map(staging, 0, D3D11_MAP_READ, 0, &mapped));
    UINT bytes = desc.Format == DXGI_FORMAT_R8G8B8A8_UINT ||
                         desc.Format == DXGI_FORMAT_R8G8B8A8_UNORM
                     ? 4
                     : 2;
    const BYTE *row =
        static_cast<const BYTE *>(mapped.pData) + mapped.RowPitch * y;
    UINT value = 0;
    CopyMemory(&value, row + x * bytes, bytes);
    l.context->Unmap(staging, 0);
    staging->Release();
    return value;
}

static void level111_draw(Level111 &l, ID3D11RenderTargetView *view,
                          ID3D11PixelShader *pixel, UINT size = 8)
{
    D3D11_VIEWPORT viewport = {0, 0, float(size), float(size), 0, 1};
    l.context->RSSetViewports(1, &viewport);
    l.context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    l.context->VSSetShader(l.fullscreen, nullptr, 0);
    l.context->PSSetShader(pixel, nullptr, 0);
    l.context->OMSetRenderTargets(view ? 1 : 0, &view, nullptr);
    l.context->Draw(3, 0);
}

static void level111_logic(Level111 &l)
{
    ID3D11Texture2D *target = level111_target(l, DXGI_FORMAT_R8G8B8A8_UINT);
    ID3D11RenderTargetView *view = nullptr;
    require(l.device->CreateRenderTargetView(target, nullptr, &view));
    D3D11_BLEND_DESC1 desc = {};
    desc.RenderTarget[0].LogicOpEnable = TRUE;
    desc.RenderTarget[0].LogicOp = D3D11_LOGIC_OP_XOR;
    desc.RenderTarget[0].RenderTargetWriteMask = D3D11_COLOR_WRITE_ENABLE_ALL;
    ID3D11BlendState1 *blend = nullptr;
    require(l.device->CreateBlendState1(&desc, &blend));
    ID3D11PixelShader *pixel = level111_pixel(
        l, "uint4 main():SV_Target{return uint4(0xf0,0x0f,0x55,0xaa);}");
    const float clear[4] = {255, 255, 0, 0};
    l.context->ClearRenderTargetView(view, clear);
    l.context->OMSetBlendState(blend, nullptr, ~0u);
    level111_draw(l, view, pixel);
    l.context->OMSetBlendState(nullptr, nullptr, ~0u);
    level111_expect("logic", level111_texel(l, target, 4, 4), 0xaa55f00f);
    pixel->Release();
    blend->Release();
    view->Release();
    target->Release();
}

static void level111_independent(Level111 &l)
{
    ID3D11Texture2D *target = level111_target(l, DXGI_FORMAT_R8G8B8A8_UNORM);
    ID3D11RenderTargetView *view = nullptr;
    require(l.device->CreateRenderTargetView(target, nullptr, &view));
    D3D11_BLEND_DESC1 blend = {};
    blend.RenderTarget[0].BlendEnable = TRUE;
    blend.RenderTarget[0].SrcBlend = D3D11_BLEND_SRC_ALPHA;
    blend.RenderTarget[0].DestBlend = D3D11_BLEND_INV_SRC_ALPHA;
    blend.RenderTarget[0].BlendOp = D3D11_BLEND_OP_ADD;
    blend.RenderTarget[0].SrcBlendAlpha = D3D11_BLEND_ONE;
    blend.RenderTarget[0].DestBlendAlpha = D3D11_BLEND_ZERO;
    blend.RenderTarget[0].BlendOpAlpha = D3D11_BLEND_OP_ADD;
    blend.RenderTarget[0].RenderTargetWriteMask = D3D11_COLOR_WRITE_ENABLE_ALL;
    ID3D11BlendState1 *blending = nullptr;
    require(l.device->CreateBlendState1(&blend, &blending));
    D3D11_RASTERIZER_DESC1 raster = {};
    raster.FillMode = D3D11_FILL_SOLID;
    raster.CullMode = D3D11_CULL_NONE;
    raster.ForcedSampleCount = 4;
    ID3D11RasterizerState1 *state = nullptr;
    require(l.device->CreateRasterizerState1(&raster, &state));
    ID3D11PixelShader *pixel = level111_pixel(
        l, "float4 main():SV_Target{return float4(1,0,0,1./3.);}");
    const float blue[4] = {0, 0, 1, 1};
    l.context->ClearRenderTargetView(view, blue);
    l.context->OMSetBlendState(blending, nullptr, ~0u);
    l.context->RSSetState(state);
    level111_draw(l, view, pixel);
    l.context->RSSetState(nullptr);
    l.context->OMSetBlendState(nullptr, nullptr, ~0u);
    l.context->OMSetRenderTargets(0, nullptr, nullptr);
    level111_expect("independent-blend", level111_texel(l, target, 4, 4),
                    0x55aa0055);
    pixel->Release();
    state->Release();
    blending->Release();
    view->Release();
    target->Release();
}

/// Direct2D's antialiasing: sixteen forced samples into a 16-bit integer
/// target. The clip plane cuts pixel (4,4) half a sample step right of
/// center. Two copies cancel by XOR and the third triangle is culled.
static void level111_coverage(Level111 &l)
{
    ID3D11Texture2D *target = level111_target(l, DXGI_FORMAT_R16_UINT);
    ID3D11RenderTargetView *view = nullptr;
    require(l.device->CreateRenderTargetView(target, nullptr, &view));
    D3D11_BLEND_DESC1 blend = {};
    blend.RenderTarget[0].LogicOpEnable = TRUE;
    blend.RenderTarget[0].LogicOp = D3D11_LOGIC_OP_XOR;
    blend.RenderTarget[0].RenderTargetWriteMask = D3D11_COLOR_WRITE_ENABLE_ALL;
    ID3D11BlendState1 *logic = nullptr;
    require(l.device->CreateBlendState1(&blend, &logic));
    D3D11_RASTERIZER_DESC1 raster = {};
    raster.FillMode = D3D11_FILL_SOLID;
    raster.CullMode = D3D11_CULL_NONE;
    raster.ForcedSampleCount = 16;
    ID3D11RasterizerState1 *state = nullptr;
    require(l.device->CreateRasterizerState1(&raster, &state));
    ID3D11VertexShader *repeated = level111_vertex(
        l, "struct V{float4 p:SV_Position;float4 clip:SV_ClipDistance;"
           "float2 cull:SV_CullDistance;};"
           "V main(uint id:SV_VertexID){"
           "float2 p[3]={float2(-1,-1),float2(-1,3),float2(3,-1)};"
           "V v;v.p=float4(p[id%3],.5,1);"
           "v.clip=float4(1,1,v.p.x-.1328125,1);"
           "v.cull=float2(-v.p.x,id>=6?-1:1);return v;}");
    ID3D11PixelShader *pixel =
        level111_pixel(l, "uint main(uint c:SV_Coverage):SV_Target{return c;}");
    const D3D11_VIEWPORT viewport = {0, 0, 8, 8, 0, 1};
    const float zero[4] = {};
    l.context->RSSetViewports(1, &viewport);
    l.context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    l.context->VSSetShader(repeated, nullptr, 0);
    l.context->PSSetShader(pixel, nullptr, 0);
    l.context->OMSetRenderTargets(1, &view, nullptr);
    l.context->OMSetBlendState(logic, nullptr, ~0u);
    l.context->RSSetState(state);
    const UINT counts[] = {3, 6, 9};
    const UINT expected[] = {0x60e9, 0, 0};
    for (UINT i = 0; i < ARRAYSIZE(counts); i++) {
        l.context->ClearRenderTargetView(view, zero);
        l.context->Draw(counts[i], 0);
        level111_expect("forced-coverage", level111_texel(l, target, 4, 4),
                        expected[i]);
    }
    l.context->RSSetState(nullptr);
    l.context->OMSetBlendState(nullptr, nullptr, ~0u);
    l.context->OMSetRenderTargets(0, nullptr, nullptr);
    pixel->Release();
    repeated->Release();
    state->Release();
    logic->Release();
    view->Release();
    target->Release();
}

static void level111_forced(Level111 &l)
{
    D3D11_BUFFER_DESC desc = {};
    desc.ByteWidth = 512;
    desc.BindFlags = D3D11_BIND_UNORDERED_ACCESS;
    desc.MiscFlags = D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS;
    ID3D11Buffer *buffer = nullptr, *staging = nullptr;
    require(l.device->CreateBuffer(&desc, nullptr, &buffer));
    desc.BindFlags = desc.MiscFlags = 0;
    desc.Usage = D3D11_USAGE_STAGING;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    require(l.device->CreateBuffer(&desc, nullptr, &staging));
    D3D11_UNORDERED_ACCESS_VIEW_DESC view = {};
    view.Format = DXGI_FORMAT_R32_TYPELESS;
    view.ViewDimension = D3D11_UAV_DIMENSION_BUFFER;
    view.Buffer.NumElements = 128;
    view.Buffer.Flags = D3D11_BUFFER_UAV_FLAG_RAW;
    ID3D11UnorderedAccessView *output = nullptr;
    require(l.device->CreateUnorderedAccessView(buffer, &view, &output));
    D3D11_RASTERIZER_DESC1 raster = {};
    raster.FillMode = D3D11_FILL_SOLID;
    raster.CullMode = D3D11_CULL_NONE;
    raster.ForcedSampleCount = 16;
    ID3D11RasterizerState1 *state = nullptr;
    require(l.device->CreateRasterizerState1(&raster, &state));
    ID3D11PixelShader *pixel =
        level111_pixel(l, "RWByteAddressBuffer a:register(u0);"
                          "void main(float4 p:SV_Position,uint c:SV_Coverage){"
                          "uint k=4*(uint(p.y)*8+uint(p.x));a.Store(k,c);"
                          "uint old;a.InterlockedAdd(k+256,1,old);}");
    D3D11_VIEWPORT viewport = {0, 0, 8, 8, 0, 1};
    l.context->RSSetViewports(1, &viewport);
    l.context->RSSetState(state);
    l.context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    l.context->VSSetShader(l.fullscreen, nullptr, 0);
    l.context->PSSetShader(pixel, nullptr, 0);
    l.context->OMSetRenderTargetsAndUnorderedAccessViews(0, nullptr, nullptr, 0,
                                                         1, &output, nullptr);
    l.context->Draw(3, 0);
    l.context->RSSetState(nullptr);
    l.context->OMSetRenderTargets(0, nullptr, nullptr);
    l.context->CopyResource(staging, buffer);
    D3D11_MAPPED_SUBRESOURCE mapped;
    require(l.context->Map(staging, 0, D3D11_MAP_READ, 0, &mapped));
    const UINT *words = static_cast<const UINT *>(mapped.pData);
    UINT coverage = words[4 * 8 + 4], count = words[64 + 4 * 8 + 4];
    l.context->Unmap(staging, 0);
    level111_expect("forced-sixteen-coverage", coverage, 0xffff);
    level111_expect("forced-sixteen-count", count, 1);
    pixel->Release();
    state->Release();
    output->Release();
    staging->Release();
    buffer->Release();
}

static void level111_stages(Level111 &l)
{
    D3D11_BUFFER_DESC desc = {};
    desc.ByteWidth = 64;
    desc.BindFlags = D3D11_BIND_UNORDERED_ACCESS;
    ID3D11Buffer *typed = nullptr, *raw = nullptr, *last = nullptr,
                 *staging = nullptr;
    require(l.device->CreateBuffer(&desc, nullptr, &typed));
    require(l.device->CreateBuffer(&desc, nullptr, &last));
    desc.MiscFlags = D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS;
    require(l.device->CreateBuffer(&desc, nullptr, &raw));
    desc.BindFlags = desc.MiscFlags = 0;
    desc.Usage = D3D11_USAGE_STAGING;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    require(l.device->CreateBuffer(&desc, nullptr, &staging));
    D3D11_UNORDERED_ACCESS_VIEW_DESC view = {};
    view.Format = DXGI_FORMAT_R32_UINT;
    view.ViewDimension = D3D11_UAV_DIMENSION_BUFFER;
    view.Buffer.NumElements = 16;
    ID3D11UnorderedAccessView *views[3] = {};
    require(l.device->CreateUnorderedAccessView(typed, &view, &views[0]));
    require(l.device->CreateUnorderedAccessView(last, &view, &views[2]));
    view.Format = DXGI_FORMAT_R32_TYPELESS;
    view.Buffer.Flags = D3D11_BUFFER_UAV_FLAG_RAW;
    require(l.device->CreateUnorderedAccessView(raw, &view, &views[1]));
    ID3D11VertexShader *vertex = level111_vertex(
        l, "RWBuffer<uint> t:register(u40);"
           "RWByteAddressBuffer r:register(u41);"
           "float4 main(uint id:SV_VertexID):SV_Position{"
           "t[id]=0x100+id;r.Store(id*4,0x200+id);"
           "float2 p[3]={float2(-1,-1),float2(-1,3),float2(3,-1)};"
           "return float4(p[id],.5,1);}");
    l.context->VSSetShader(vertex, nullptr, 0);
    l.context->PSSetShader(nullptr, nullptr, 0);
    l.context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    l.context->OMSetRenderTargetsAndUnorderedAccessViews(0, nullptr, nullptr,
                                                         40, 2, views, nullptr);
    l.context->Draw(3, 0);
    l.context->OMSetRenderTargets(0, nullptr, nullptr);
    ID3DBlob *code =
        level111_code("RWBuffer<uint> o:register(u63);"
                      "[numthreads(1,1,1)]void main(){o[2]=0x302;}",
                      "cs_5_0");
    ID3D11ComputeShader *compute = nullptr;
    require(l.device->CreateComputeShader(
        code->GetBufferPointer(), code->GetBufferSize(), nullptr, &compute));
    code->Release();
    l.context->CSSetShader(compute, nullptr, 0);
    l.context->CSSetUnorderedAccessViews(63, 1, &views[2], nullptr);
    l.context->Dispatch(1, 1, 1);
    ID3D11Buffer *const buffers[3] = {typed, raw, last};
    const UINT expected[3] = {0x102, 0x202, 0x302};
    static const char *const kinds[3] = {"vertex-typed", "vertex-raw",
                                         "compute-last"};
    for (UINT i = 0; i < 3; i++) {
        l.context->CopyResource(staging, buffers[i]);
        D3D11_MAPPED_SUBRESOURCE mapped;
        require(l.context->Map(staging, 0, D3D11_MAP_READ, 0, &mapped));
        UINT word = static_cast<const UINT *>(mapped.pData)[2];
        l.context->Unmap(staging, 0);
        level111_expect(kinds[i], word, expected[i]);
        buffers[i]->Release();
        views[i]->Release();
    }
    compute->Release();
    vertex->Release();
    staging->Release();
}

static void level111_expansion(Level111 &l)
{
    D3D11_BUFFER_DESC desc = {};
    desc.ByteWidth = 64;
    desc.BindFlags = D3D11_BIND_UNORDERED_ACCESS;
    desc.MiscFlags = D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS;
    D3D11_BUFFER_DESC read = {};
    read.ByteWidth = 64;
    read.Usage = D3D11_USAGE_STAGING;
    read.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    ID3D11Buffer *staging = nullptr;
    require(l.device->CreateBuffer(&read, nullptr, &staging));
    D3D11_UNORDERED_ACCESS_VIEW_DESC view = {};
    view.Format = DXGI_FORMAT_R32_TYPELESS;
    view.ViewDimension = D3D11_UAV_DIMENSION_BUFFER;
    view.Buffer.NumElements = 16;
    view.Buffer.Flags = D3D11_BUFFER_UAV_FLAG_RAW;
    ID3D11Buffer *buffers[3] = {};
    ID3D11UnorderedAccessView *views[3] = {};
    for (UINT i = 0; i < 3; i++) {
        require(l.device->CreateBuffer(&desc, nullptr, &buffers[i]));
        require(
            l.device->CreateUnorderedAccessView(buffers[i], &view, &views[i]));
    }
    ID3D11VertexShader *vertex = level111_vertex(
        l, "struct C{float4 p:POSITION;};"
           "C main(uint id:SV_VertexID){C c;"
           "float2 p[3]={float2(-1,-1),float2(-1,3),float2(3,-1)};"
           "c.p=float4(p[id],.5,1);return c;}");
    ID3DBlob *code = level111_code(
        "struct C{float4 p:POSITION;};"
        "struct F{float e[3]:SV_TessFactor;float i:SV_InsideTessFactor;};"
        "RWByteAddressBuffer h:register(u42);"
        "F patch(InputPatch<C,3> c){h.Store(8,0x401);F f;"
        "f.e[0]=f.e[1]=f.e[2]=f.i=1;return f;}"
        "[domain(\"tri\")][partitioning(\"integer\")]"
        "[outputtopology(\"triangle_cw\")][outputcontrolpoints(3)]"
        "[patchconstantfunc(\"patch\")][maxtessfactor(1)]"
        "C main(InputPatch<C,3> c,uint i:SV_OutputControlPointID){return c[i];}",
        "hs_5_0");
    ID3D11HullShader *hull = nullptr;
    require(l.device->CreateHullShader(code->GetBufferPointer(),
                                       code->GetBufferSize(), nullptr, &hull));
    code->Release();
    code = level111_code(
        "struct C{float4 p:POSITION;};"
        "struct F{float e[3]:SV_TessFactor;float i:SV_InsideTessFactor;};"
        "struct P{float4 p:SV_Position;};"
        "RWByteAddressBuffer d:register(u43);"
        "[domain(\"tri\")]P main(F f,float3 b:SV_DomainLocation,"
        "const OutputPatch<C,3> c){d.Store(8,0x402);P o;"
        "o.p=b.x*c[0].p+b.y*c[1].p+b.z*c[2].p;return o;}",
        "ds_5_0");
    ID3D11DomainShader *domain = nullptr;
    require(l.device->CreateDomainShader(
        code->GetBufferPointer(), code->GetBufferSize(), nullptr, &domain));
    code->Release();
    code = level111_code("struct P{float4 p:SV_Position;};"
                         "RWByteAddressBuffer g:register(u44);"
                         "[maxvertexcount(3)]void main(triangle P i[3],"
                         "inout TriangleStream<P> o){g.Store(8,0x403);"
                         "for(uint k=0;k<3;k++)o.Append(i[k]);}",
                         "gs_5_0");
    ID3D11GeometryShader *geometry = nullptr;
    require(l.device->CreateGeometryShader(
        code->GetBufferPointer(), code->GetBufferSize(), nullptr, &geometry));
    code->Release();
    l.context->VSSetShader(vertex, nullptr, 0);
    l.context->HSSetShader(hull, nullptr, 0);
    l.context->DSSetShader(domain, nullptr, 0);
    l.context->GSSetShader(geometry, nullptr, 0);
    l.context->PSSetShader(nullptr, nullptr, 0);
    l.context->IASetPrimitiveTopology(
        D3D11_PRIMITIVE_TOPOLOGY_3_CONTROL_POINT_PATCHLIST);
    l.context->OMSetRenderTargetsAndUnorderedAccessViews(0, nullptr, nullptr,
                                                         42, 3, views, nullptr);
    l.context->Draw(3, 0);
    l.context->OMSetRenderTargets(0, nullptr, nullptr);
    l.context->HSSetShader(nullptr, nullptr, 0);
    l.context->DSSetShader(nullptr, nullptr, 0);
    l.context->GSSetShader(nullptr, nullptr, 0);
    const UINT expected[3] = {0x401, 0x402, 0x403};
    static const char *const kinds[3] = {"hull-raw", "domain-raw",
                                         "geometry-raw"};
    for (UINT i = 0; i < 3; i++) {
        l.context->CopyResource(staging, buffers[i]);
        D3D11_MAPPED_SUBRESOURCE mapped;
        require(l.context->Map(staging, 0, D3D11_MAP_READ, 0, &mapped));
        UINT word = static_cast<const UINT *>(mapped.pData)[2];
        l.context->Unmap(staging, 0);
        level111_expect(kinds[i], word, expected[i]);
        views[i]->Release();
        buffers[i]->Release();
    }
    geometry->Release();
    domain->Release();
    hull->Release();
    vertex->Release();
    staging->Release();
}

static void level111_formats(Level111 &l)
{
    static const struct {
        DXGI_FORMAT format;
        UINT clear;
        UINT draw;
        const char *kind;
    } rows[] = {
        {DXGI_FORMAT_B5G6R5_UNORM, 0xf800, 0x07ff, "b5g6r5"},
        {DXGI_FORMAT_B5G5R5A1_UNORM, 0xfc00, 0x83ff, "b5g5r5a1"},
        {DXGI_FORMAT_B4G4R4A4_UNORM, 0xff00, 0xf0ff, "b4g4r4a4"},
    };
    const float red[4] = {1, 0, 0, 1};
    ID3D11PixelShader *pixel =
        level111_pixel(l, "float4 main():SV_Target{return float4(0,1,1,1);}");
    for (const auto &row : rows) {
        UINT support = 0;
        require(l.device->CheckFormatSupport(row.format, &support));
        const UINT wanted = D3D11_FORMAT_SUPPORT_TEXTURE2D |
                            D3D11_FORMAT_SUPPORT_RENDER_TARGET |
                            D3D11_FORMAT_SUPPORT_SHADER_SAMPLE |
                            D3D11_FORMAT_SUPPORT_BLENDABLE;
        require(support & wanted ? S_OK : E_FAIL);
        ID3D11Texture2D *target = level111_target(
            l, row.format,
            D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE);
        ID3D11RenderTargetView *view = nullptr;
        require(l.device->CreateRenderTargetView(target, nullptr, &view));
        l.context->ClearRenderTargetView(view, red);
        level111_expect(row.kind, level111_texel(l, target, 4, 4), row.clear);
        level111_draw(l, view, pixel);
        level111_expect(row.kind, level111_texel(l, target, 4, 4), row.draw);
        l.context->OMSetRenderTargets(0, nullptr, nullptr);
        view->Release();
        target->Release();
    }
    pixel->Release();
}

static void level111_buffers(Level111 &l)
{
    float values[64][4] = {};
    values[16][0] = .25f;
    values[32][0] = .5f;
    D3D11_BUFFER_DESC desc = {};
    desc.ByteWidth = sizeof(values);
    desc.BindFlags = D3D11_BIND_CONSTANT_BUFFER;
    D3D11_SUBRESOURCE_DATA data = {values, 0, 0};
    ID3D11Buffer *fixed = nullptr, *dynamic = nullptr, *resource = nullptr;
    require(l.device->CreateBuffer(&desc, &data, &fixed));
    desc.Usage = D3D11_USAGE_DYNAMIC;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_WRITE;
    require(l.device->CreateBuffer(&desc, &data, &dynamic));
    desc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
    require(l.device->CreateBuffer(&desc, &data, &resource));
    D3D11_SHADER_RESOURCE_VIEW_DESC shown = {};
    shown.Format = DXGI_FORMAT_R32G32B32A32_FLOAT;
    shown.ViewDimension = D3D11_SRV_DIMENSION_BUFFER;
    shown.Buffer.NumElements = 64;
    ID3D11ShaderResourceView *view = nullptr;
    require(l.device->CreateShaderResourceView(resource, &shown, &view));
    ID3D11Texture2D *target = level111_target(l, DXGI_FORMAT_R8G8B8A8_UNORM);
    ID3D11RenderTargetView *output = nullptr;
    require(l.device->CreateRenderTargetView(target, nullptr, &output));
    ID3D11PixelShader *pixel = level111_pixel(
        l, "cbuffer C:register(b0){float4 c[16];}"
           "Buffer<float4> t:register(t0);"
           "float4 main():SV_Target{return float4(c[0].x,t[32].x,0,1);}");
    l.context->PSSetShaderResources(0, 1, &view);
    const UINT first[2] = {16, 32}, constants = 16;
    l.context->PSSetConstantBuffers1(0, 1, &fixed, &first[0], &constants);
    level111_draw(l, output, pixel);
    level111_expect("constant-offset", level111_texel(l, target, 4, 4),
                    0xff008040);
    l.context->PSSetConstantBuffers1(0, 1, &fixed, &first[1], &constants);
    level111_draw(l, output, pixel);
    level111_expect("constant-offset-second", level111_texel(l, target, 4, 4),
                    0xff008080);
    const float partial[4] = {.75f, 0, 0, 0};
    const D3D11_BOX box = {16 * 32, 0, 0, 16 * 33, 1, 1};
    l.context->UpdateSubresource1(fixed, 0, &box, partial, 0, 0,
                                  D3D11_COPY_NO_OVERWRITE);
    level111_draw(l, output, pixel);
    level111_expect("constant-partial", level111_texel(l, target, 4, 4),
                    0xff0080bf);
    D3D11_MAPPED_SUBRESOURCE mapped;
    require(
        l.context->Map(dynamic, 0, D3D11_MAP_WRITE_NO_OVERWRITE, 0, &mapped));
    static_cast<float *>(mapped.pData)[48 * 4] = 1;
    l.context->Unmap(dynamic, 0);
    const UINT high = 48;
    l.context->PSSetConstantBuffers1(0, 1, &dynamic, &high, &constants);
    require(
        l.context->Map(resource, 0, D3D11_MAP_WRITE_NO_OVERWRITE, 0, &mapped));
    static_cast<float *>(mapped.pData)[32 * 4] = 1;
    l.context->Unmap(resource, 0);
    level111_draw(l, output, pixel);
    level111_expect("no-overwrite", level111_texel(l, target, 4, 4),
                    0xff00ffff);
    ID3D11Buffer *none = nullptr;
    l.context->PSSetConstantBuffers(0, 1, &none);
    pixel->Release();
    output->Release();
    target->Release();
    view->Release();
    resource->Release();
    dynamic->Release();
    fixed->Release();
}

static void level111_clears(Level111 &l)
{
    ID3D11Texture2D *target = level111_target(l, DXGI_FORMAT_R8G8B8A8_UNORM,
                                              D3D11_BIND_RENDER_TARGET);
    ID3D11RenderTargetView *view = nullptr;
    require(l.device->CreateRenderTargetView(target, nullptr, &view));
    const float black[4] = {0, 0, 0, 1}, green[4] = {0, 1, 0, 1};
    l.context->ClearRenderTargetView(view, black);
    const D3D11_RECT rectangle = {2, 2, 4, 4};
    l.context->ClearView(view, green, &rectangle, 1);
    level111_expect("clear-view-inside", level111_texel(l, target, 3, 3),
                    0xff00ff00);
    level111_expect("clear-view-outside", level111_texel(l, target, 5, 5),
                    0xff000000);
    l.context->DiscardView(view);
    l.context->DiscardResource(target);
    l.context->ClearRenderTargetView(view, green);
    level111_expect("after-discard", level111_texel(l, target, 5, 5),
                    0xff00ff00);
    view->Release();
    target->Release();
}

static void level111_overlap(Level111 &l)
{
    UINT words[16];
    for (UINT i = 0; i < 16; i++) {
        words[i] = i + 1;
    }
    D3D11_BUFFER_DESC desc = {};
    desc.ByteWidth = sizeof(words);
    D3D11_SUBRESOURCE_DATA data = {words, 0, 0};
    ID3D11Buffer *buffer = nullptr, *staging = nullptr;
    require(l.device->CreateBuffer(&desc, &data, &buffer));
    desc.Usage = D3D11_USAGE_STAGING;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    require(l.device->CreateBuffer(&desc, nullptr, &staging));
    const D3D11_BOX box = {0, 0, 0, 32, 1, 1};
    l.context->CopySubresourceRegion1(buffer, 0, 4, 0, 0, buffer, 0, &box,
                                      D3D11_COPY_NO_OVERWRITE);
    l.context->CopyResource(staging, buffer);
    D3D11_MAPPED_SUBRESOURCE mapped;
    require(l.context->Map(staging, 0, D3D11_MAP_READ, 0, &mapped));
    UINT moved = static_cast<const UINT *>(mapped.pData)[8];
    l.context->Unmap(staging, 0);
    level111_expect("overlap-buffer", moved, 8);
    staging->Release();
    buffer->Release();
    ID3D11Texture2D *target = level111_target(l, DXGI_FORMAT_R8G8B8A8_UNORM);
    ID3D11RenderTargetView *view = nullptr;
    require(l.device->CreateRenderTargetView(target, nullptr, &view));
    const float colors[2][4] = {{1, 0, 0, 1}, {0, 0, 1, 1}};
    l.context->ClearRenderTargetView(view, colors[0]);
    const D3D11_RECT half = {0, 0, 2, 8};
    l.context->ClearView(view, colors[1], &half, 1);
    const D3D11_BOX image = {0, 0, 0, 6, 8, 1};
    l.context->CopySubresourceRegion1(target, 0, 2, 0, 0, target, 0, &image,
                                      D3D11_COPY_NO_OVERWRITE);
    level111_expect("overlap-texture", level111_texel(l, target, 3, 4),
                    0xffff0000);
    view->Release();
    target->Release();
}

static void level111_workload(bool warp)
{
    D3D_FEATURE_LEVEL level = D3D_FEATURE_LEVEL_11_1, actual;
    ID3D11Device *device = nullptr;
    ID3D11DeviceContext *context = nullptr;
    require(create_device11(warp, level, &device, &context, &actual));
    require(actual == level ? S_OK : E_FAIL);
    record("feature-level", 0, actual, warp, S_OK);
    D3D11_FEATURE_DATA_D3D11_OPTIONS options = {};
    require(device->CheckFeatureSupport(D3D11_FEATURE_D3D11_OPTIONS, &options,
                                        sizeof(options)));
    const BOOL reported[] = {options.OutputMergerLogicOp,
                             options.UAVOnlyRenderingForcedSampleCount,
                             options.DiscardAPIsSeenByDriver,
                             options.FlagsForUpdateAndCopySeenByDriver,
                             options.ClearView,
                             options.CopyWithOverlap,
                             options.ConstantBufferPartialUpdate,
                             options.ConstantBufferOffsetting,
                             options.MapNoOverwriteOnDynamicConstantBuffer,
                             options.MapNoOverwriteOnDynamicBufferSRV,
                             options.MultisampleRTVWithForcedSampleCountOne};
    for (BOOL value : reported) {
        level111_expect("option", value, TRUE);
    }
    Level111 l = {};
    require(device->QueryInterface(__uuidof(ID3D11Device1),
                                   reinterpret_cast<void **>(&l.device)));
    require(context->QueryInterface(__uuidof(ID3D11DeviceContext1),
                                    reinterpret_cast<void **>(&l.context)));
    l.fullscreen = level111_vertex(
        l, "float4 main(uint id:SV_VertexID):SV_Position{"
           "float2 p[3]={float2(-1,-1),float2(-1,3),float2(3,-1)};"
           "return float4(p[id],.5,1);}");
    level111_logic(l);
    level111_independent(l);
    level111_coverage(l);
    level111_forced(l);
    level111_stages(l);
    level111_expansion(l);
    level111_formats(l);
    level111_buffers(l);
    level111_clears(l);
    level111_overlap(l);
    l.fullscreen->Release();
    l.context->Release();
    l.device->Release();
    context->Release();
    device->Release();
}
