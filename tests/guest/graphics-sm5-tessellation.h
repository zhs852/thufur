// SM5 tessellation.
static void sm5_tessellation(ID3D11Device *device, ID3D11DeviceContext *context,
                             bool warp, bool indirect = false)
{
    ExecutionArguments arguments;
    if (indirect) {
        arguments.create(device);
    }
    const char vertexSource[] =
        "struct C{float4 p:POSITION;};"
        "C vs(uint id:SV_VertexID){C c;c.p=float4(id,0,0,1);return c;}";
    ID3DBlob *vsCode =
        compile_shader(vertexSource, sizeof(vertexSource) - 1, "vs", "vs_5_0");
    ID3D11VertexShader *vertex = nullptr;
    require(device->CreateVertexShader(
        vsCode->GetBufferPointer(), vsCode->GetBufferSize(), nullptr, &vertex));
    vsCode->Release();
    context->VSSetShader(vertex, nullptr, 0);
    D3D11_BUFFER_DESC desc = {};
    desc.ByteWidth = 16;
    desc.BindFlags = D3D11_BIND_CONSTANT_BUFFER;
    ID3D11Buffer *constants = nullptr, *coefficients = nullptr;
    require(device->CreateBuffer(&desc, nullptr, &constants));
    context->HSSetConstantBuffers(0, 1, &constants);
    context->DSSetConstantBuffers(0, 1, &constants);
    desc.ByteWidth = 4;
    desc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
    const float coefficient = .25f;
    D3D11_SUBRESOURCE_DATA data = {&coefficient, 0, 0};
    require(device->CreateBuffer(&desc, &data, &coefficients));
    D3D11_SHADER_RESOURCE_VIEW_DESC bufferView = {};
    bufferView.Format = DXGI_FORMAT_R32_FLOAT;
    bufferView.ViewDimension = D3D11_SRV_DIMENSION_BUFFER;
    bufferView.Buffer.NumElements = 1;
    ID3D11ShaderResourceView *inputs[4] = {};
    require(device->CreateShaderResourceView(coefficients, &bufferView,
                                             &inputs[0]));
    ID3D11Buffer *storage[2] = {};
    const float storageValues[4] = {.125f, 0, 0, 0};
    for (UINT kind = 0; kind < 2; kind++) {
        desc.ByteWidth = kind ? 4 : 16;
        desc.MiscFlags = kind ? D3D11_RESOURCE_MISC_BUFFER_STRUCTURED
                              : D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS;
        desc.StructureByteStride = kind ? 4 : 0;
        data = {storageValues, 0, 0};
        require(device->CreateBuffer(&desc, &data, &storage[kind]));
        bufferView = {};
        bufferView.Format =
            kind ? DXGI_FORMAT_UNKNOWN : DXGI_FORMAT_R32_TYPELESS;
        bufferView.ViewDimension =
            kind ? D3D11_SRV_DIMENSION_BUFFER : D3D11_SRV_DIMENSION_BUFFEREX;
        bufferView.BufferEx.NumElements = kind ? 1 : 4;
        bufferView.BufferEx.Flags = kind ? 0 : D3D11_BUFFEREX_SRV_FLAG_RAW;
        require(device->CreateShaderResourceView(storage[kind], &bufferView,
                                                 &inputs[kind + 2]));
    }
    D3D11_TEXTURE2D_DESC textureDesc = {};
    textureDesc.Width = textureDesc.Height = textureDesc.MipLevels =
        textureDesc.ArraySize = textureDesc.SampleDesc.Count = 1;
    textureDesc.Format = DXGI_FORMAT_R32_FLOAT;
    textureDesc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
    const float texel = .125f;
    data = {&texel, 4, 4};
    ID3D11Texture2D *texture = nullptr;
    require(device->CreateTexture2D(&textureDesc, &data, &texture));
    require(device->CreateShaderResourceView(texture, nullptr, &inputs[1]));
    context->HSSetShaderResources(0, 4, inputs);
    context->DSSetShaderResources(0, 4, inputs);
    D3D11_SAMPLER_DESC samplerDesc = {};
    samplerDesc.Filter = D3D11_FILTER_MIN_MAG_MIP_POINT;
    samplerDesc.AddressU = samplerDesc.AddressV = samplerDesc.AddressW =
        D3D11_TEXTURE_ADDRESS_CLAMP;
    samplerDesc.MaxLOD = D3D11_FLOAT32_MAX;
    ID3D11SamplerState *sampler = nullptr;
    require(device->CreateSamplerState(&samplerDesc, &sampler));
    context->HSSetSamplers(0, 1, &sampler);
    context->DSSetSamplers(0, 1, &sampler);
    const UINT stride = 32, capacity = 2 * 24576;
    desc = {};
    desc.ByteWidth = stride * capacity;
    desc.BindFlags = D3D11_BIND_STREAM_OUTPUT;
    ID3D11Buffer *stream = nullptr, *readback = nullptr;
    require(device->CreateBuffer(&desc, nullptr, &stream));
    desc.BindFlags = 0;
    desc.Usage = D3D11_USAGE_STAGING;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    require(device->CreateBuffer(&desc, nullptr, &readback));
    D3D11_QUERY_DESC queryDesc = {D3D11_QUERY_SO_STATISTICS, 0};
    ID3D11Query *query = nullptr, *pipeline = nullptr;
    require(device->CreateQuery(&queryDesc, &query));
    queryDesc.Query = D3D11_QUERY_PIPELINE_STATISTICS;
    require(device->CreateQuery(&queryDesc, &pipeline));
    ID3D11ClassLinkage *linkage = nullptr;
    ID3D11ClassInstance *instances[2] = {};
    require(device->CreateClassLinkage(&linkage));
    const float classValues[4] = {.125f, .25f, 0, 0};
    desc = {};
    desc.ByteWidth = sizeof(classValues);
    desc.BindFlags = D3D11_BIND_CONSTANT_BUFFER;
    desc.Usage = D3D11_USAGE_IMMUTABLE;
    data = {classValues, 0, 0};
    ID3D11Buffer *classConstants = nullptr;
    require(device->CreateBuffer(&desc, &data, &classConstants));
    context->HSSetConstantBuffers(1, 1, &classConstants);
    context->DSSetConstantBuffers(1, 1, &classConstants);
    const char *domains[] = {"tri", "quad", "isoline"};
    const char *partitions[] = {"integer", "pow2", "fractional_odd",
                                "fractional_even"};
    UINT index = 0;
    for (UINT domain = 0; domain < 3; domain++) {
        ULONGLONG integerHash = 0;
        for (UINT variant = 0; variant < (domain == 2 ? 5u : 6u); variant++) {
            bool dynamic = domain == 0 && variant == 5;
            const char *coefficientExpression =
                domain == 1 && variant == 5
                    ? "asfloat(rawCoefficients.Load(0))+structuredCoefficients[0]"
                    : "coefficients[0]";
            UINT partition = variant < 4 ? variant : 0;
            bool point = variant == 4;
            const char *topology = point          ? "point"
                                   : domain == 2  ? "line"
                                   : variant == 5 ? "triangle_ccw"
                                                  : "triangle_cw";
            UINT points = variant == 5  ? 32
                          : domain == 0 ? 3
                          : domain == 1 ? 4
                                        : 2;
            UINT inputPoints = domain == 1 && variant == 5 ? 3 : points;
            UINT outputPoints = domain == 0 && variant == 5 ? 3 : points;
            UINT edges = domain == 0 ? 3 : domain == 1 ? 4 : 2;
            UINT inside = domain == 0 ? 1 : domain == 1 ? 2 : 0;
            char source[8192], line[1024];
            wsprintfA(
                source,
                "interface Choice{float Value();};"
                "class First:Choice{float4 values;float Value(){return values.x;}};"
                "class Second:Choice{float4 values;float Value(){return values.y;}};"
                "Choice choice;"
                "cbuffer B:register(b0){float4 controls;}"
                "Buffer<float> coefficients:register(t0);"
                "ByteAddressBuffer rawCoefficients:register(t2);"
                "StructuredBuffer<float> structuredCoefficients:register(t3);"
                "Texture2D<float> image:register(t1);SamplerState filtering:register(s0);"
                "struct C{float4 p:POSITION;};"
                "struct P{float e[%u]:SV_TessFactor;",
                edges);
            if (inside) {
                wsprintfA(line, "float i[%u]:SV_InsideTessFactor;", inside);
                lstrcatA(source, line);
            }
            wsprintfA(line,
                      "float tag:TEXCOORD0;};"
                      "P patch(InputPatch<C,%u> ip,OutputPatch<C,%u> cp){P p;",
                      inputPoints, outputPoints);
            lstrcatA(source, line);
            for (UINT edge = 0; edge < edges; edge++) {
                wsprintfA(line, "p.e[%u]=controls.x+%u.0*controls.z;", edge,
                          edge);
                lstrcatA(source, line);
            }
            for (UINT inner = 0; inner < inside; inner++) {
                wsprintfA(line, "p.i[%u]=controls.x+controls.w;", inner);
                lstrcatA(source, line);
            }
            wsprintfA(
                line,
                "p.tag=cp[%u].p.w+controls.y;return p;}"
                "[domain(\"%s\")][partitioning(\"%s\")]"
                "[outputtopology(\"%s\")][outputcontrolpoints(%u)]"
                "[patchconstantfunc(\"patch\")][maxtessfactor(64)]"
                "C hs(InputPatch<C,%u> p,uint i:SV_OutputControlPointID){"
                "C c=p[i%%%u];c.p.w=%s+image.SampleLevel(filtering,.5,0)+%s;return c;}"
                "struct V{float4 p:SV_Position;float4 uv:TEXCOORD0;float4 meta:TEXCOORD1;};"
                "[domain(\"%s\")]V ds(P pc,float%u uv:SV_DomainLocation,"
                "const OutputPatch<C,%u> cp,uint id:SV_PrimitiveID){V v;"
                "v.p=float4(uv.xy*2-1,.5,1);v.uv=float4(uv.xy,%s,id);"
                "v.meta=float4(cp[%u].p.x,pc.tag+%s+"
                "image.SampleLevel(filtering,.5,0)+%s,cp[%u].p.w,1);return v;}",
                outputPoints - 1, domains[domain], partitions[partition],
                topology, outputPoints, inputPoints, inputPoints,
                coefficientExpression, dynamic ? "choice.Value()" : "0",
                domains[domain], domain == 0 ? 3 : 2, outputPoints,
                domain == 0 ? "uv.z" : "0", outputPoints - 1,
                coefficientExpression, dynamic ? "choice.Value()" : "0",
                outputPoints - 1);
            lstrcatA(source, line);
            ID3DBlob *hsCode = compile_shader(source, lstrlenA(source), "hs",
                                              "hs_5_0"),
                     *dsCode = compile_shader(source, lstrlenA(source), "ds",
                                              "ds_5_0");
            ID3D11HullShader *hull = nullptr;
            ID3D11DomainShader *evaluation = nullptr;
            HRESULT result = device->CreateHullShader(
                hsCode->GetBufferPointer(), hsCode->GetBufferSize(),
                dynamic ? linkage : nullptr, &hull);
            if (FAILED(result)) {
                sm5_disassemble(hsCode);
            }
            require(result);
            result = device->CreateDomainShader(
                dsCode->GetBufferPointer(), dsCode->GetBufferSize(),
                dynamic ? linkage : nullptr, &evaluation);
            if (FAILED(result)) {
                sm5_disassemble(dsCode);
            }
            require(result);
            const D3D11_SO_DECLARATION_ENTRY entries[] = {
                {0, "TEXCOORD", 0, 0, 4, 0}, {0, "TEXCOORD", 1, 0, 4, 0}};
            ID3D11GeometryShader *capture = nullptr;
            require(device->CreateGeometryShaderWithStreamOutput(
                dsCode->GetBufferPointer(), dsCode->GetBufferSize(), entries,
                ARRAYSIZE(entries), &stride, 1, D3D11_SO_NO_RASTERIZED_STREAM,
                nullptr, &capture));
            if (dynamic) {
                require(linkage->CreateClassInstance("First", 1, 0, 0, 0,
                                                     &instances[0]));
                require(linkage->CreateClassInstance("Second", 1, 0, 0, 0,
                                                     &instances[1]));
            }
            context->HSSetShader(hull, dynamic ? &instances[0] : nullptr,
                                 dynamic ? 1 : 0);
            context->DSSetShader(evaluation, dynamic ? &instances[0] : nullptr,
                                 dynamic ? 1 : 0);
            context->GSSetShader(capture, nullptr, 0);
            context->IASetPrimitiveTopology(
                static_cast<D3D11_PRIMITIVE_TOPOLOGY>(
                    D3D11_PRIMITIVE_TOPOLOGY_1_CONTROL_POINT_PATCHLIST +
                    inputPoints - 1));
            UINT width = point ? 1 : domain == 2 ? 2 : 3;
            const float factors[] = {1, 2.5f, 64, 0, -1};
            UINT tests = domain == 0 && variant == 0 ? ARRAYSIZE(factors) : 3;
            for (UINT test = 0; test < tests; test++, index++) {
                record("tessellation-begin", index, domain * 10 + variant, test,
                       S_OK);
                float values[4] = {factors[test], .5f, test == 1 ? .75f : 0,
                                   test == 1 ? 1.25f : 0};
                if (dynamic) {
                    context->HSSetShader(hull, &instances[test == 1 ? 1 : 0],
                                         1);
                    context->DSSetShader(evaluation,
                                         &instances[test == 1 ? 1 : 0], 1);
                }
                float classValue = dynamic ? classValues[test == 1 ? 1 : 0] : 0;
                context->UpdateSubresource(constants, 0, nullptr, values, 0, 0);
                UINT offset = 0;
                context->SOSetTargets(1, &stream, &offset);
                context->Begin(pipeline);
                context->Begin(query);
                if (indirect) {
                    arguments.write(context, inputPoints * 2, 1, 0);
                    context->DrawInstancedIndirect(arguments.buffer, 16);
                } else {
                    context->Draw(inputPoints * 2, 0);
                }
                context->End(query);
                context->End(pipeline);
                D3D11_QUERY_DATA_SO_STATISTICS counts = {};
                context->Flush();
                ULONGLONG deadline = GetTickCount64() + 5000;
                do {
                    result = context->GetData(query, &counts, sizeof(counts),
                                              D3D11_ASYNC_GETDATA_DONOTFLUSH);
                    if (result == S_FALSE) {
                        Sleep(1);
                    }
                } while (result == S_FALSE && GetTickCount64() < deadline);
                if (result != S_OK) {
                    sm5_disassemble(hsCode);
                    sm5_disassemble(dsCode);
                }
                require(result == S_OK   ? S_OK
                        : FAILED(result) ? result
                                         : E_FAIL);
                UINT count =
                    static_cast<UINT>(counts.NumPrimitivesWritten) * width;
                D3D11_QUERY_DATA_PIPELINE_STATISTICS stages = {};
                execution_data(context, pipeline, &stages, sizeof(stages));
                require(
                    stages.IAVertices == inputPoints * 2 &&
                            stages.IAPrimitives == 2 &&
                            stages.HSInvocations == 2 &&
                            stages.CSInvocations == (indirect ? 1 : 0) &&
                            (width == 1
                                 ? stages.DSInvocations == count
                                 : (count ? stages.DSInvocations > 0 &&
                                                stages.DSInvocations <= count
                                          : stages.DSInvocations == 0))
                        ? S_OK
                        : E_FAIL);
                record("tessellation-pipeline", index, stages.HSInvocations,
                       stages.DSInvocations, S_OK);
                require(counts.PrimitivesStorageNeeded ==
                                    counts.NumPrimitivesWritten &&
                                count <= capacity &&
                                ((test < 3) == (count != 0))
                            ? S_OK
                            : E_FAIL);
                context->SOSetTargets(0, nullptr, nullptr);
                context->CopyResource(readback, stream);
                D3D11_MAPPED_SUBRESOURCE mapped = {};
                result = context->Map(readback, 0, D3D11_MAP_READ, 0, &mapped);
                if (FAILED(result)) {
                    sm5_disassemble(hsCode);
                    sm5_disassemble(dsCode);
                }
                require(result);
                const float *vertices =
                    static_cast<const float *>(mapped.pData);
                ULONGLONG hash = 0;
                UINT perPatch[2] = {};
                for (UINT v = 0; v < count; v++) {
                    const float *value = vertices + v * 8;
                    UINT patch = static_cast<UINT>(value[3]);
                    require(patch < 2 && value[3] == patch ? S_OK : E_FAIL);
                    perPatch[patch]++;
                    for (UINT axis = 0; axis < 3; axis++) {
                        require(value[axis] >= 0 && value[axis] <= 1 ? S_OK
                                                                     : E_FAIL);
                    }
                    require((domain != 0 ||
                             (value[0] + value[1] + value[2] > .99999f &&
                              value[0] + value[1] + value[2] < 1.00001f)) &&
                                    value[4] ==
                                        inputPoints * patch +
                                            (outputPoints - 1) % inputPoints &&
                                    value[5] == 1.25f + classValue * 2 &&
                                    value[6] == .375f + classValue &&
                                    value[7] == 1
                                ? S_OK
                                : E_FAIL);
                    // The fixed tessellator uses 16-bit fractional domain
                    // coordinates.
                    ULONGLONG key = static_cast<UINT>(value[0] * 65536 + .5f) |
                                    (static_cast<ULONGLONG>(static_cast<UINT>(
                                         value[1] * 65536 + .5f))
                                     << 17) |
                                    (static_cast<ULONGLONG>(patch) << 34);
                    key = (key ^ (key >> 30)) * 0xbf58476d1ce4e5b9ULL;
                    key = (key ^ (key >> 27)) * 0x94d049bb133111ebULL;
                    hash += key ^ (key >> 31);
                }
                if (width == 3) {
                    for (UINT v = 0; v < count; v += 3) {
                        const float *a = vertices + v * 8, *b = a + 8,
                                    *c = b + 8;
                        float area = (b[0] - a[0]) * (c[1] - a[1]) -
                                     (b[1] - a[1]) * (c[0] - a[0]);
                        require(area == 0 || (area > 0) == (variant != 5)
                                    ? S_OK
                                    : E_FAIL);
                    }
                }
                context->Unmap(readback, 0);
                require(perPatch[0] == perPatch[1] ? S_OK : E_FAIL);
                // The hull shader passes the fractional factors through.
                // Integer and pow2 must therefore produce the same points.
                if (test == 1 && variant == 0) {
                    integerHash = hash;
                } else if (test == 1 && variant == 1) {
                    require(hash == integerHash ? S_OK : E_FAIL);
                }
                record("tessellation-data", index, count,
                       static_cast<long long>(hash), S_OK);
            }
            context->HSSetShader(nullptr, nullptr, 0);
            context->DSSetShader(nullptr, nullptr, 0);
            context->GSSetShader(nullptr, nullptr, 0);
            if (dynamic) {
                instances[0]->Release();
                instances[1]->Release();
            }
            capture->Release();
            evaluation->Release();
            hull->Release();
            dsCode->Release();
            hsCode->Release();
        }
    }
    context->ClearState();
    if (indirect) {
        arguments.release();
    }
    query->Release();
    pipeline->Release();
    readback->Release();
    stream->Release();
    sampler->Release();
    inputs[1]->Release();
    inputs[0]->Release();
    texture->Release();
    coefficients->Release();
    constants->Release();
    vertex->Release();
    for (UINT i = 0; i < 2; i++) {
        inputs[i + 2]->Release();
        storage[i]->Release();
    }
    classConstants->Release();
    linkage->Release();
    record("tessellation-complete", warp, index, 0, S_OK);
}

static void sm5_tessellation_indexing(ID3D11Device *device,
                                      ID3D11DeviceContext *context, bool warp)
{
    const UINT members = warp ? 15 : 31;
    const char shaderSource[] =
        "cbuffer B:register(b0){uint4 index;}"
        "struct C{float4 p:SV_Position;float4 a[%u]:TEXCOORD0;};"
        "C vs(uint id:SV_VertexID){C c;c.p=float4(id,0,0,1);"
        "[unroll]for(uint j=0;j<%u;j++)c.a[j]=float4(j+1,j+2,j+3,64*id)/64;return c;}"
        "struct P{float e[3]:SV_TessFactor;float i:SV_InsideTessFactor;"
        "float4 a[2]:TEXCOORD0;};"
        "P patch(InputPatch<C,3> ip,OutputPatch<C,3> cp){P p;"
        "p.e[0]=p.e[1]=p.e[2]=p.i=1;"
        "p.a[0]=cp[index.y].a[index.x];p.a[1]=cp[(index.y+1)%%3].a[index.x];return p;}"
        "[domain(\"tri\")][partitioning(\"integer\")]"
        "[outputtopology(\"triangle_cw\")][outputcontrolpoints(3)]"
        "[patchconstantfunc(\"patch\")][maxtessfactor(64)]"
        "C hs(InputPatch<C,3> p,uint i:SV_OutputControlPointID){float4 a[%u];"
        "[loop]for(uint j=0;j<%u;j++)a[j]=p[i].a[j];C c;c.p=p[i].p;"
        "[unroll]for(uint j=0;j<%u;j++)c.a[j]=a[j];return c;}"
        "[domain(\"tri\")]C ds(P pc,float3 uv:SV_DomainLocation,const OutputPatch<C,3> cp){"
        "C c;c.p=float4(uv.xy*2-1,.5,1);"
        "float4 value=(cp[index.y].a[index.x]+pc.a[index.z])*.5;"
        "[unroll]for(uint j=0;j<%u;j++)c.a[j]=j==index.w?value:0;return c;}";
    char source[4096];
    wsprintfA(source, shaderSource, members, members, members, members, members,
              members);
    ID3DBlob *vsCode = compile_shader(source, lstrlenA(source), "vs", "vs_5_0"),
             *hsCode = compile_shader(source, lstrlenA(source), "hs", "hs_5_0"),
             *dsCode = compile_shader(source, lstrlenA(source), "ds", "ds_5_0");
    ID3D11VertexShader *vertex = nullptr;
    ID3D11HullShader *hull = nullptr;
    ID3D11DomainShader *domain = nullptr;
    ID3D11GeometryShader *capture = nullptr;
    require(device->CreateVertexShader(
        vsCode->GetBufferPointer(), vsCode->GetBufferSize(), nullptr, &vertex));
    require(device->CreateHullShader(hsCode->GetBufferPointer(),
                                     hsCode->GetBufferSize(), nullptr, &hull));
    require(device->CreateDomainShader(
        dsCode->GetBufferPointer(), dsCode->GetBufferSize(), nullptr, &domain));
    const D3D11_SO_DECLARATION_ENTRY entry = {0, "TEXCOORD", members - 1,
                                              0, 4,          0};
    const UINT stride = 16;
    require(device->CreateGeometryShaderWithStreamOutput(
        dsCode->GetBufferPointer(), dsCode->GetBufferSize(), &entry, 1, &stride,
        1, D3D11_SO_NO_RASTERIZED_STREAM, nullptr, &capture));
    D3D11_BUFFER_DESC desc = {};
    desc.ByteWidth = 16;
    desc.BindFlags = D3D11_BIND_CONSTANT_BUFFER;
    ID3D11Buffer *constants = nullptr, *stream = nullptr, *readback = nullptr;
    require(device->CreateBuffer(&desc, nullptr, &constants));
    execution_buffer_pair(device, 48, D3D11_BIND_STREAM_OUTPUT, 0, nullptr,
                          &stream, &readback);
    D3D11_QUERY_DESC queryDesc = {D3D11_QUERY_SO_STATISTICS, 0};
    ID3D11Query *query = nullptr;
    require(device->CreateQuery(&queryDesc, &query));
    context->VSSetShader(vertex, nullptr, 0);
    context->HSSetShader(hull, nullptr, 0);
    context->DSSetShader(domain, nullptr, 0);
    context->GSSetShader(capture, nullptr, 0);
    context->HSSetConstantBuffers(0, 1, &constants);
    context->DSSetConstantBuffers(0, 1, &constants);
    context->IASetPrimitiveTopology(
        D3D11_PRIMITIVE_TOPOLOGY_3_CONTROL_POINT_PATCHLIST);
    for (UINT selected = 0; selected < 2; selected++) {
        const UINT indices[] = {members - 1, 1, selected, members - 1};
        context->UpdateSubresource(constants, 0, nullptr, indices, 0, 0);
        UINT offset = 0;
        context->SOSetTargets(1, &stream, &offset);
        context->Begin(query);
        context->Draw(3, 0);
        context->End(query);
        D3D11_QUERY_DATA_SO_STATISTICS counts = {};
        execution_data(context, query, &counts, sizeof(counts));
        require(counts.NumPrimitivesWritten == 1 &&
                        counts.PrimitivesStorageNeeded == 1
                    ? S_OK
                    : E_FAIL);
        context->SOSetTargets(0, nullptr, nullptr);
        context->CopyResource(readback, stream);
        D3D11_MAPPED_SUBRESOURCE mapped = {};
        require(context->Map(readback, 0, D3D11_MAP_READ, 0, &mapped));
        const float *values = static_cast<const float *>(mapped.pData);
        for (UINT point = 0; point < 3; point++) {
            const float expected[] = {members / 64.f, (members + 1) / 64.f,
                                      (members + 2) / 64.f,
                                      selected ? 1.5f : 1.f};
            for (UINT lane = 0; lane < 4; lane++) {
                if (values[point * 4 + lane] != expected[lane]) {
                    record("sm5-tessellation-index-mismatch", point, lane,
                           selected, E_FAIL);
                    sm5_disassemble(hsCode);
                    sm5_disassemble(dsCode);
                }
                require(values[point * 4 + lane] == expected[lane] ? S_OK
                                                                   : E_FAIL);
            }
        }
        context->Unmap(readback, 0);
    }
    context->ClearState();
    query->Release();
    readback->Release();
    stream->Release();
    constants->Release();
    capture->Release();
    domain->Release();
    hull->Release();
    vertex->Release();
    dsCode->Release();
    hsCode->Release();
    vsCode->Release();
    record("sm5-tessellation-indexing", warp, members + 1, members, S_OK);
}
