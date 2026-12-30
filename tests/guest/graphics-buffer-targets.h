static void buffer_target_bytes(ID3D11DeviceContext *context,
                                ID3D11Buffer *image, ID3D11Buffer *staging,
                                bool rendered)
{
    context->CopyResource(staging, image);
    D3D11_MAPPED_SUBRESOURCE map = {};
    require(context->Map(staging, 0, D3D11_MAP_READ, 0, &map));
    const auto *pixels = static_cast<const UINT *>(map.pData);
    for (UINT i = 0; i < 8; i++) {
        UINT expected = i < 2 || i >= 6 ? 0xa5a5a5a5
                        : rendered      ? 0xff0b0701 + i - 2
                                        : 0xffff0000;
        if (pixels[i] != expected) {
            record("buffer-target-bytes", i, pixels[i], expected, E_FAIL);
            require(E_FAIL);
        }
    }
    context->Unmap(staging, 0);
}

__declspec(noinline) static void buffer_target_workload(bool warp)
{
    ID3D11Device *device = nullptr;
    ID3D11DeviceContext *context = nullptr;
    require(create_device11(warp, D3D_FEATURE_LEVEL_10_0, &device, &context));
    UINT initial[8];
    memset(initial, 0xa5, sizeof(initial));
    D3D11_SUBRESOURCE_DATA data = {initial, 0, 0};
    D3D11_BUFFER_DESC desc = {};
    desc.ByteWidth = sizeof(initial);
    desc.BindFlags = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
    ID3D11Buffer *image = nullptr, *staging = nullptr;
    HRESULT result = device->CreateBuffer(&desc, &data, &image);
    record("buffer-target-create", sizeof(initial), desc.BindFlags, warp,
           result);
    require(result);
    desc.Usage = D3D11_USAGE_STAGING;
    desc.BindFlags = 0;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    require(device->CreateBuffer(&desc, nullptr, &staging));
    D3D11_RENDER_TARGET_VIEW_DESC rtv = {};
    rtv.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    rtv.ViewDimension = D3D11_RTV_DIMENSION_BUFFER;
    rtv.Buffer.FirstElement = 2;
    rtv.Buffer.NumElements = 4;
    ID3D11RenderTargetView *target = nullptr;
    result = device->CreateRenderTargetView(image, &rtv, &target);
    record("buffer-target-view", 2, 4, warp, result);
    require(result);
    const float blue[] = {0, 0, 1, 1};
    context->ClearRenderTargetView(target, blue);
    buffer_target_bytes(context, image, staging, false);
    const char source[] =
        "Buffer<float4> image:register(t0);"
        "float4 vs(uint id:SV_VertexID):SV_Position {"
        "float2 p[3]={float2(-1,-1),float2(-1,3),float2(3,-1)};"
        "return float4(p[id],0,1);}"
        "float4 write_buffer(float4 p:SV_Position):SV_Target {"
        "return float4((uint)p.x+1,7,11,255)/255;}"
        "float4 read_buffer():SV_Target{return image.Load(0);}";
    ID3D11VertexShader *vertex =
        vertex_shader(device, source, sizeof(source) - 1, "vs", "vs_4_0");
    ID3D11PixelShader *write = pixel_shader(device, source, sizeof(source) - 1,
                                            "write_buffer", "ps_4_0");
    ID3D11PixelShader *read = pixel_shader(device, source, sizeof(source) - 1,
                                           "read_buffer", "ps_4_0");
    D3D11_RASTERIZER_DESC raster = {};
    raster.FillMode = D3D11_FILL_SOLID;
    raster.CullMode = D3D11_CULL_NONE;
    raster.DepthClipEnable = TRUE;
    ID3D11RasterizerState *state = nullptr;
    require(device->CreateRasterizerState(&raster, &state));
    context->RSSetState(state);
    context->VSSetShader(vertex, nullptr, 0);
    context->PSSetShader(write, nullptr, 0);
    context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    D3D11_VIEWPORT viewport = {0, 0, 4, 1, 0, 1};
    context->RSSetViewports(1, &viewport);
    context->OMSetRenderTargets(1, &target, nullptr);
    D3D11_QUERY_DESC queryDesc = {D3D11_QUERY_OCCLUSION, 0};
    ID3D11Query *query = nullptr;
    require(device->CreateQuery(&queryDesc, &query));
    context->Begin(query);
    context->Draw(3, 0);
    context->End(query);
    D3D11_SHADER_RESOURCE_VIEW_DESC srv = {};
    srv.Format = rtv.Format;
    srv.ViewDimension = D3D11_SRV_DIMENSION_BUFFER;
    srv.Buffer.FirstElement = 2;
    srv.Buffer.NumElements = 4;
    ID3D11ShaderResourceView *sampled = nullptr;
    require(device->CreateShaderResourceView(image, &srv, &sampled));
    auto [color, out, readback] = readback_target(device, 1, 1, rtv.Format);
    viewport.Width = 1;
    context->RSSetViewports(1, &viewport);
    context->OMSetRenderTargets(1, &out, nullptr);
    context->PSSetShaderResources(0, 1, &sampled);
    context->PSSetShader(read, nullptr, 0);
    context->Draw(3, 0);
    context->CopyResource(readback, color);
    D3D11_MAPPED_SUBRESOURCE map = {};
    require(context->Map(readback, 0, D3D11_MAP_READ, 0, &map));
    UINT actual = *static_cast<const UINT *>(map.pData);
    record("buffer-target-sampled", actual, 0xff0b0701, warp, S_OK);
    require(actual == 0xff0b0701 ? S_OK : E_FAIL);
    context->Unmap(readback, 0);
    buffer_target_bytes(context, image, staging, true);
    UINT64 count = 0;
    execution_data(context, query, &count, sizeof(count));
    record("buffer-target-occlusion", static_cast<UINT>(count), 4, warp, S_OK);
    require(count == 4 ? S_OK : E_FAIL);
    ID3D11ShaderResourceView *empty = nullptr;
    context->PSSetShaderResources(0, 1, &empty);
    context->OMSetRenderTargets(1, &target, nullptr);
    context->ClearRenderTargetView(target, blue);
    viewport.Width = 2;
    context->RSSetViewports(1, &viewport);
    context->PSSetShader(write, nullptr, 0);
    D3D11_BLEND_DESC blend = {};
    blend.RenderTarget[0].BlendEnable = TRUE;
    blend.RenderTarget[0].SrcBlend = blend.RenderTarget[0].DestBlend =
        D3D11_BLEND_ONE;
    blend.RenderTarget[0].BlendOp = D3D11_BLEND_OP_ADD;
    blend.RenderTarget[0].SrcBlendAlpha = blend.RenderTarget[0].DestBlendAlpha =
        D3D11_BLEND_ONE;
    blend.RenderTarget[0].BlendOpAlpha = D3D11_BLEND_OP_ADD;
    blend.RenderTarget[0].RenderTargetWriteMask =
        D3D11_COLOR_WRITE_ENABLE_GREEN;
    ID3D11BlendState *blendState = nullptr;
    require(device->CreateBlendState(&blend, &blendState));
    context->OMSetBlendState(blendState, nullptr, ~0u);
    context->Draw(3, 0);
    context->Draw(3, 0);
    context->CopyResource(staging, image);
    require(context->Map(staging, 0, D3D11_MAP_READ, 0, &map));
    const auto *pixels = static_cast<const UINT *>(map.pData);
    for (UINT i = 0; i < 8; i++) {
        UINT expected = i < 2 || i >= 6 ? 0xa5a5a5a5
                        : i < 4         ? 0xffff0e00
                                        : 0xffff0000;
        if (pixels[i] != expected) {
            record("buffer-target-partial-blend", i, pixels[i], expected,
                   E_FAIL);
            require(E_FAIL);
        }
    }
    context->Unmap(staging, 0);
    record("buffer-target-partial-blend", 2, 2, warp, S_OK);
    ID3D11DeviceContext1 *context1 = nullptr;
    require(context->QueryInterface(__uuidof(ID3D11DeviceContext1),
                                    reinterpret_cast<void **>(&context1)));
    const float red[] = {1, 0, 0, 1};
    D3D11_RECT rectangle = {1, 0, 3, 1};
    D3D11_FEATURE_DATA_D3D11_OPTIONS options = {};
    require(device->CheckFeatureSupport(D3D11_FEATURE_D3D11_OPTIONS, &options,
                                        sizeof(options)));
    if (options.ClearView) {
        context1->ClearView(target, red, &rectangle, 1);
    }
    context->CopyResource(staging, image);
    require(context->Map(staging, 0, D3D11_MAP_READ, 0, &map));
    pixels = static_cast<const UINT *>(map.pData);
    for (UINT i = 0; i < 8; i++) {
        UINT expected = i < 2 || i >= 6                       ? 0xa5a5a5a5
                        : options.ClearView && i > 2 && i < 5 ? 0xff0000ff
                        : i < 4                               ? 0xffff0e00
                                                              : 0xffff0000;
        if (pixels[i] != expected) {
            record("buffer-target-clear-view", i, pixels[i], expected, E_FAIL);
            require(E_FAIL);
        }
    }
    context->Unmap(staging, 0);
    context1->Release();
    record("buffer-target-clear-view", options.ClearView, 3, warp, S_OK);
    // Reuse the same SRV after GPU writes; its first element has changed.
    context->OMSetBlendState(nullptr, nullptr, ~0u);
    viewport.Width = 1;
    context->RSSetViewports(1, &viewport);
    context->OMSetRenderTargets(1, &out, nullptr);
    context->PSSetShaderResources(0, 1, &sampled);
    context->PSSetShader(read, nullptr, 0);
    context->Draw(3, 0);
    context->CopyResource(readback, color);
    require(context->Map(readback, 0, D3D11_MAP_READ, 0, &map));
    actual = *static_cast<const UINT *>(map.pData);
    record("buffer-target-resampled", actual, 0xffff0e00, warp, S_OK);
    require(actual == 0xffff0e00 ? S_OK : E_FAIL);
    context->Unmap(readback, 0);
    rtv.Buffer.FirstElement = 7;
    rtv.Buffer.NumElements = 2;
    ID3D11RenderTargetView *invalid = nullptr;
    result = device->CreateRenderTargetView(image, &rtv, &invalid);
    record("buffer-target-invalid-range", static_cast<UINT>(result),
           E_INVALIDARG, warp, S_OK);
    require(result == E_INVALIDARG && !invalid ? S_OK : E_FAIL);
    context->ClearState();
    blendState->Release();
    query->Release();
    out->Release();
    readback->Release();
    color->Release();
    sampled->Release();
    state->Release();
    read->Release();
    write->Release();
    vertex->Release();
    target->Release();
    staging->Release();
    image->Release();
    require(device->GetDeviceRemovedReason());
    context->Release();
    device->Release();
    record("buffer-target-complete", warp, 4, 2, S_OK);
}
