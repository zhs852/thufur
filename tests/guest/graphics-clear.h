struct ClearViewFormat {
    DXGI_FORMAT resource, view;
    UINT unit;
    UINT64 packed[2];
    FLOAT color[4];
    bool depth = false;
};

static void clear_view_bytes(ID3D11DeviceContext *context,
                             ID3D11Texture2D *image, ID3D11Texture2D *staging,
                             const ClearViewFormat &format, UINT pass)
{
    context->CopyResource(staging, image);
    for (UINT sub = 0; sub < 6; sub++) {
        D3D11_MAPPED_SUBRESOURCE map = {};
        require(context->Map(staging, sub, D3D11_MAP_READ, 0, &map));
        UINT size = sub % 2 ? 4 : 8;
        for (UINT y = 0; y < size; y++) {
            const auto *row =
                static_cast<const BYTE *>(map.pData) + y * map.RowPitch;
            for (UINT x = 0; x < size; x++) {
                UINT64 expected[2];
                memset(expected, format.depth ? 0 : 0x15, sizeof(expected));
                bool selected = sub == 3 || sub == 5;
                bool region = (x < 2 && y >= 1) || (y < 2 && x >= 1) ||
                              (x == 3 && y == 3);
                if (selected && (pass || region) && pass != 5) {
                    memcpy(expected, format.packed, sizeof(expected));
                    if (pass == 4) {
                        memset(expected, 0, sizeof(expected));
                    }
                    if (format.view == DXGI_FORMAT_D32_FLOAT && pass == 4) {
                        UINT nan = 0;
                        memcpy(&nan, row + x * format.unit, 4);
                        require((nan & 0x7f800000) == 0x7f800000 &&
                                        (nan & 0x7fffff)
                                    ? S_OK
                                    : E_FAIL);
                        expected[0] = nan;
                    } else if (format.view == DXGI_FORMAT_R32G32B32A32_FLOAT) {
                        UINT nan = 0;
                        memcpy(&nan, row + x * format.unit + 4, 4);
                        require((nan & 0x7f800000) == 0x7f800000 &&
                                        (nan & 0x7fffff)
                                    ? S_OK
                                    : E_FAIL);
                        memcpy(reinterpret_cast<BYTE *>(expected) + 4, &nan, 4);
                    } else if (format.view == DXGI_FORMAT_R16G16B16A16_FLOAT &&
                               format.color[1] != format.color[1]) {
                        USHORT nan = 0;
                        memcpy(&nan, row + x * format.unit + 2, 2);
                        require((nan & 0x7c00) == 0x7c00 && (nan & 0x3ff)
                                    ? S_OK
                                    : E_FAIL);
                        memcpy(reinterpret_cast<BYTE *>(expected) + 2, &nan, 2);
                    } else if (format.view == DXGI_FORMAT_R11G11B10_FLOAT) {
                        UINT actual = 0;
                        memcpy(&actual, row + x * format.unit, 4);
                        UINT nan = (actual >> 11) & 0x7ff;
                        require((nan & 0x7c0) == 0x7c0 && (nan & 63) ? S_OK
                                                                     : E_FAIL);
                        expected[0] = (expected[0] & ~(0x7ffull << 11)) |
                                      (static_cast<UINT64>(nan) << 11);
                    }
                }
                const auto *bytes = reinterpret_cast<const BYTE *>(expected);
                for (UINT byte = 0; byte < format.unit; byte++) {
                    if (row[x * format.unit + byte] != bytes[byte]) {
                        record("clear-api-bytes", format.view, sub, pass,
                               E_FAIL);
                        record("clear-api-byte", byte,
                               row[x * format.unit + byte], bytes[byte],
                               E_FAIL);
                        require(E_FAIL);
                    }
                }
            }
        }
        context->Unmap(staging, sub);
    }
}

__declspec(noinline) static void clear_view_workload(bool warp)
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
    require(options.ClearView ? S_OK : E_FAIL);
    D3D11_FEATURE_DATA_D3D11_OPTIONS1 options1 = {};
    HRESULT optionResult = device->CheckFeatureSupport(
        D3D11_FEATURE_D3D11_OPTIONS1, &options1, sizeof(options1));
    record("clear-api-options", options.ClearView,
           options1.ClearViewAlsoSupportsDepthOnlyFormats, warp, optionResult);
    require(optionResult);
    UINT infBits = 0x7f800000, nanBits = 0x7fc00000;
    FLOAT inf, nan;
    memcpy(&inf, &infBits, 4);
    memcpy(&nan, &nanBits, 4);
    const ClearViewFormat formats[] = {
        {DXGI_FORMAT_B8G8R8A8_UNORM,
         DXGI_FORMAT_B8G8R8A8_UNORM,
         4,
         {0xffff0000, 0},
         {inf, nan, -3, 2}},
        {DXGI_FORMAT_R8G8B8A8_TYPELESS,
         DXGI_FORMAT_R8G8B8A8_UNORM_SRGB,
         4,
         {0x80e1bc89, 0},
         {.25f, .5f, .75f, .5f}},
        {DXGI_FORMAT_R8G8B8A8_SNORM,
         DXGI_FORMAT_R8G8B8A8_SNORM,
         4,
         {0xc081007f, 0},
         {inf, nan, -inf, -.5f}},
        {DXGI_FORMAT_R32G32B32A32_FLOAT,
         DXGI_FORMAT_R32G32B32A32_FLOAT,
         16,
         {0x7fc000007f800000ull, 0x40000000ff800000ull},
         {inf, nan, -inf, 2}},
        {DXGI_FORMAT_R16G16B16A16_FLOAT,
         DXGI_FORMAT_R16G16B16A16_FLOAT,
         8,
         {0x4000fc007e007c00ull, 0},
         {inf, nan, -inf, 2}},
        {DXGI_FORMAT_R8G8B8A8_UINT,
         DXGI_FORMAT_R8G8B8A8_UINT,
         4,
         {0xeb0000ff, 0},
         {inf, nan, -3, 235.9f}},
        {DXGI_FORMAT_R8G8B8A8_SINT,
         DXGI_FORMAT_R8G8B8A8_SINT,
         4,
         {0xf480007f, 0},
         {inf, nan, -inf, -12.9f}},
        {DXGI_FORMAT_R32_UINT,
         DXGI_FORMAT_R32_UINT,
         4,
         {0xffffffff, 0},
         {inf, 0, 0, 0}},
        {DXGI_FORMAT_R11G11B10_FLOAT,
         DXGI_FORMAT_R11G11B10_FLOAT,
         4,
         {0x3f07c0, 0},
         {inf, nan, -inf, 1}},
        {DXGI_FORMAT_R16G16B16A16_FLOAT,
         DXGI_FORMAT_R16G16B16A16_FLOAT,
         8,
         {0x80010001bc003c00ull, 0},
         {1.000732421875f, -1.000732421875f, 0.00000010430812835693359375f,
          -0.00000010430812835693359375f}},
        {DXGI_FORMAT_R11G11B10_FLOAT,
         DXGI_FORMAT_R11G11B10_FLOAT,
         4,
         {0x783f03c0, 0},
         {1.01171875f, nan, 1.0234375f, 1}},
        {DXGI_FORMAT_D16_UNORM,
         DXGI_FORMAT_D16_UNORM,
         2,
         {65535, 0},
         {inf, 0, 0, 0},
         true},
        {DXGI_FORMAT_D32_FLOAT,
         DXGI_FORMAT_D32_FLOAT,
         4,
         {0x7f800000, 0},
         {inf, 0, 0, 0},
         true},
    };
    D3D11_QUERY_DESC queryDesc = {D3D11_QUERY_OCCLUSION, 0};
    ID3D11Query *query = nullptr;
    ID3D11Predicate *predicate = nullptr;
    require(device->CreateQuery(&queryDesc, &query));
    queryDesc.Query = D3D11_QUERY_OCCLUSION_PREDICATE;
    require(device->CreatePredicate(&queryDesc, &predicate));
    context->Begin(predicate);
    context->End(predicate);
    BOOL result = TRUE;
    execution_data(context, predicate, &result, sizeof(result));
    require(!result ? S_OK : E_FAIL);
    for (const auto &format : formats) {
        record("clear-api-case", format.view, format.unit, warp, S_OK);
        static BYTE initial[8][128];
        memset(initial, 0x15, sizeof(initial));
        D3D11_TEXTURE2D_DESC desc = {};
        desc.Width = desc.Height = 8;
        desc.MipLevels = 2;
        desc.ArraySize = 3;
        desc.SampleDesc.Count = 1;
        desc.Format = format.resource;
        desc.BindFlags =
            format.depth ? D3D11_BIND_DEPTH_STENCIL : D3D11_BIND_RENDER_TARGET;
        ID3D11Texture2D *image = nullptr, *staging = nullptr;
        require(device->CreateTexture2D(&desc, nullptr, &image));
        desc.Usage = D3D11_USAGE_STAGING;
        desc.BindFlags = 0;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
        if (format.depth) {
            desc.Format = format.unit == 2 ? DXGI_FORMAT_R16_TYPELESS
                                           : DXGI_FORMAT_R32_TYPELESS;
        }
        require(device->CreateTexture2D(&desc, nullptr, &staging));
        ID3D11View *view = nullptr;
        if (format.depth) {
            D3D11_DEPTH_STENCIL_VIEW_DESC dsv = {};
            dsv.Format = format.view;
            dsv.ViewDimension = D3D11_DSV_DIMENSION_TEXTURE2DARRAY;
            dsv.Texture2DArray.MipSlice = 1;
            dsv.Texture2DArray.FirstArraySlice = 1;
            dsv.Texture2DArray.ArraySize = 2;
            ID3D11DepthStencilView *selected = nullptr;
            require(device->CreateDepthStencilView(image, &dsv, &selected));
            view = selected;
        } else {
            D3D11_RENDER_TARGET_VIEW_DESC rtv = {};
            rtv.Format = format.view;
            rtv.ViewDimension = D3D11_RTV_DIMENSION_TEXTURE2DARRAY;
            rtv.Texture2DArray = {1, 1, 2};
            ID3D11RenderTargetView *selected = nullptr;
            require(device->CreateRenderTargetView(image, &rtv, &selected));
            view = selected;
        }
        const D3D11_RECT discarded = {0, 0, 1, 1};
        context1->DiscardResource(image);
        context1->DiscardView1(view, &discarded, 1);
        if (format.depth) {
            D3D11_DEPTH_STENCIL_VIEW_DESC dsv = {};
            dsv.Format = format.view;
            dsv.ViewDimension = D3D11_DSV_DIMENSION_TEXTURE2DARRAY;
            dsv.Texture2DArray.ArraySize = 3;
            for (UINT mip = 0; mip < 2; mip++) {
                dsv.Texture2DArray.MipSlice = mip;
                ID3D11DepthStencilView *whole = nullptr;
                require(device->CreateDepthStencilView(image, &dsv, &whole));
                context->ClearDepthStencilView(whole, D3D11_CLEAR_DEPTH, 0, 0);
                whole->Release();
            }
        } else {
            for (UINT sub = 0; sub < 6; sub++) {
                context->UpdateSubresource(image, sub, nullptr, initial,
                                           8 * format.unit, 64 * format.unit);
            }
        }
        static D3D11_RECT rectangles[260];
        rectangles[0] = {0, 1, 2, 4};
        rectangles[1] = {1, 0, 4, 2};
        rectangles[2] = {2, 0, 2, 4};
        for (UINT i = 3; i < ARRAYSIZE(rectangles); i++) {
            rectangles[i] = {3, 3, 4, 4};
        }
        if (format.depth && !options1.ClearViewAlsoSupportsDepthOnlyFormats) {
            context1->ClearView(view, format.color, rectangles,
                                ARRAYSIZE(rectangles));
            clear_view_bytes(context, image, staging, format, 5);
            view->Release();
            staging->Release();
            image->Release();
            record("clear-api-depth-unadvertised", format.view, 0, 0, S_OK);
            continue;
        }
        context->Begin(query);
        context1->ClearView(view, format.color, rectangles,
                            ARRAYSIZE(rectangles));
        context->End(query);
        UINT64 count = 1;
        execution_data(context, query, &count, sizeof(count));
        require(!count ? S_OK : E_FAIL);
        clear_view_bytes(context, image, staging, format, 0);
        context1->ClearView(view, format.color, nullptr, 0);
        clear_view_bytes(context, image, staging, format, 1);
        D3D11_RECT empty[] = {{1, 1, 1, 4}, {0, 2, 4, 2}};
        context1->ClearView(view, format.color, empty, ARRAYSIZE(empty));
        clear_view_bytes(context, image, staging, format, 2);
        FLOAT zero[4] = {};
        context->SetPredication(predicate, FALSE);
        context1->ClearView(view, zero, nullptr, 0);
        context->SetPredication(nullptr, FALSE);
        clear_view_bytes(context, image, staging, format, 3);
        if (format.depth) {
            FLOAT values[4] = {nan, 0, 0, 0};
            context1->ClearView(view, values, nullptr, 0);
            clear_view_bytes(context, image, staging, format, 4);
        }
        view->Release();
        staging->Release();
        image->Release();
        record("clear-api-format", format.view, 6, format.depth ? 5 : 4, S_OK);
    }
    predicate->Release();
    query->Release();
    require(device->GetDeviceRemovedReason());
    context1->Release();
    context->Release();
    device->Release();
    record("clear-api-complete", warp, ARRAYSIZE(formats), 0, S_OK);
}
