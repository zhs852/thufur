// Native D3D12 API workloads through SM5.1 root signatures, on every adapter:
// each line must read the same on the adapter and on WARP. With `sm6`, every
// shader is DXIL from dxcompiler.dll beside the program instead, and wave
// operations and 64-bit integers run too.
#include <windows.h>
#include <d3d12.h>
#include <dxgi1_6.h>
#include <d3dcompiler.h>
#include <dxcapi.h>
#include <stdio.h>
#include <stdlib.h>
#include "d3d12-opengl.h"

static ID3D12Device *device;
static ID3D12CommandQueue *queue;
static ID3D12CommandAllocator *pool;
static ID3D12GraphicsCommandList *list;
static ID3D12Fence *fence;
static UINT64 fence_value;
static HANDLE event;

static void fail(const char *what, HRESULT result)
{
    if (FAILED(result)) {
        printf("%s,%08lx,removed=%08lx\n", what, (unsigned long)result,
               device ? (unsigned long)device->GetDeviceRemovedReason() : 0ul);
        ExitProcess(1);
    }
}

#define T(call) fail(#call, call)

static LONG WINAPI crash(EXCEPTION_POINTERS *e)
{
    DWORD code = e->ExceptionRecord->ExceptionCode;
    if (code == 0x40010006 || code == 0x4001000a) {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    if (code == 0xe06d7363) {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    HMODULE module = nullptr;
    char name[260] = "?";
    void *at = e->ExceptionRecord->ExceptionAddress;
    GetModuleHandleExA(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS |
                           GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                       (LPCSTR)at, &module);
    if (module) {
        GetModuleFileNameA(module, name, 260);
    }
    printf("exception,%08lx,%s+%llx", code, name,
           (unsigned long long)((char *)at - (char *)module));
#ifdef _ARM64_
    HMODULE lm = nullptr;
    char lname[260] = "?";
    GetModuleHandleExA(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS |
                           GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                       (LPCSTR)e->ContextRecord->Lr, &lm);
    if (lm) {
        GetModuleFileNameA(lm, lname, 260);
    }
    printf(",lr=%s+%llx", lname,
           (unsigned long long)(e->ContextRecord->Lr - (unsigned long long)lm));
#endif
    putchar('\n');
    return EXCEPTION_CONTINUE_SEARCH;
}

static IDxcCompiler3 *dxc;
/// The highest shader model the device runs, as D3D_SHADER_MODEL has it, up
/// to the newest the workload uses.
static D3D_SHADER_MODEL model = D3D_SHADER_MODEL_6_0;
/// DXC compiles with shader model 6.2's native 16-bit types.
static bool sixteen;

/// DXC and D3D return different blob interfaces. Keep either one alive
/// while pipeline descriptors borrow its bytecode.
class Shader
{
    IUnknown *blob;

  public:
    const D3D12_SHADER_BYTECODE bytes;

    template <class Blob>
    explicit Shader(Blob *code)
        : blob(code), bytes{code->GetBufferPointer(), code->GetBufferSize()}
    {
    }
    Shader(const Shader &) = delete;
    Shader &operator=(const Shader &) = delete;
    ~Shader()
    {
        blob->Release();
    }
};

static Shader compile_dxil(const char *source, const char *target)
{
    wchar_t profile[8] = {};
    for (int i = 0; i < 3; i++) {
        profile[i] = target[i];
    }
    swprintf(profile + 3, 5, L"6_%d", model & 15);
    const wchar_t *arguments[] = {L"-E", L"main", L"-T", profile,
                                  L"-enable-16bit-types"};
    DxcBuffer buffer = {source, strlen(source), DXC_CP_UTF8};
    IDxcResult *result = nullptr;
    T(dxc->Compile(&buffer, arguments, sixteen ? 5 : 4, nullptr,
                   IID_PPV_ARGS(&result)));
    IDxcBlobUtf8 *errors = nullptr;
    result->GetOutput(DXC_OUT_ERRORS, IID_PPV_ARGS(&errors), nullptr);
    if (errors) {
        if (errors->GetStringLength()) {
            printf("%s\n", errors->GetStringPointer());
        }
        errors->Release();
    }
    HRESULT status = E_FAIL;
    result->GetStatus(&status);
    fail("compile", status);
    IDxcBlob *code = nullptr;
    T(result->GetOutput(DXC_OUT_OBJECT, IID_PPV_ARGS(&code), nullptr));
    result->Release();
    return Shader(code);
}

static Shader compile(const char *source, const char *target)
{
    if (dxc) {
        return compile_dxil(source, target);
    }
    ID3DBlob *code = nullptr, *errors = nullptr;
    HRESULT result = D3DCompile(source, strlen(source), nullptr, nullptr,
                                nullptr, "main", target, 0, 0, &code, &errors);
    if (errors) {
        printf("%s\n", (const char *)errors->GetBufferPointer());
        errors->Release();
    }
    fail("compile", result);
    return Shader(code);
}

static void create_list(ID3D12CommandAllocator *&allocator,
                        ID3D12GraphicsCommandList *&commands)
{
    T(device->CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT,
                                     IID_PPV_ARGS(&allocator)));
    T(device->CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, allocator,
                                nullptr, IID_PPV_ARGS(&commands)));
}

static void wait_for_fence(UINT64 value, UINT frame = 0)
{
    T(fence->SetEventOnCompletion(value, event));
    DWORD waited = WaitForSingleObject(event, 5000);
    if (waited == WAIT_TIMEOUT && frame) {
        printf("rate-timeout,%u\n", frame);
    }
    fail("WaitForSingleObject",
         HRESULT_FROM_WIN32(waited == WAIT_FAILED ? GetLastError() : waited));
}

static void submit()
{
    T(list->Close());
    ID3D12CommandList *lists[] = {list};
    queue->ExecuteCommandLists(1, lists);
    T(queue->Signal(fence, ++fence_value));
    wait_for_fence(fence_value);
    T(pool->Reset());
    T(list->Reset(pool, nullptr));
}

static ID3D12DescriptorHeap *
descriptor_heap(const D3D12_DESCRIPTOR_HEAP_DESC &desc)
{
    ID3D12DescriptorHeap *heap = nullptr;
    T(device->CreateDescriptorHeap(&desc, IID_PPV_ARGS(&heap)));
    return heap;
}

static ID3D12Resource *
buffer(D3D12_HEAP_TYPE type, UINT64 bytes, D3D12_RESOURCE_STATES state,
       D3D12_RESOURCE_FLAGS flags = D3D12_RESOURCE_FLAG_NONE)
{
    D3D12_HEAP_PROPERTIES heap = {type};
    D3D12_RESOURCE_DESC desc = {};
    desc.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER;
    desc.Width = bytes;
    desc.Height = 1;
    desc.DepthOrArraySize = 1;
    desc.MipLevels = 1;
    desc.SampleDesc.Count = 1;
    desc.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
    desc.Flags = flags;
    ID3D12Resource *out = nullptr;
    T(device->CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, state,
                                      nullptr, IID_PPV_ARGS(&out)));
    return out;
}

static ID3D12Resource *texture(DXGI_FORMAT format, UINT size,
                               D3D12_RESOURCE_FLAGS flags,
                               D3D12_RESOURCE_STATES state, UINT samples = 1)
{
    D3D12_HEAP_PROPERTIES heap = {D3D12_HEAP_TYPE_DEFAULT};
    D3D12_RESOURCE_DESC desc = {};
    desc.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
    desc.Width = size;
    desc.Height = size;
    desc.DepthOrArraySize = 1;
    desc.MipLevels = 1;
    desc.Format = format;
    desc.SampleDesc.Count = samples;
    desc.Flags = flags;
    ID3D12Resource *out = nullptr;
    T(device->CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, state,
                                      nullptr, IID_PPV_ARGS(&out)));
    return out;
}

static void transition(ID3D12Resource *resource, D3D12_RESOURCE_STATES before,
                       D3D12_RESOURCE_STATES after)
{
    D3D12_RESOURCE_BARRIER barrier = {};
    barrier.Type = D3D12_RESOURCE_BARRIER_TYPE_TRANSITION;
    barrier.Transition.pResource = resource;
    barrier.Transition.StateBefore = before;
    barrier.Transition.StateAfter = after;
    list->ResourceBarrier(1, &barrier);
}

/// Copies a 16x16 RGBA8 target's subresource out and prints two texels.
static void read_target(const char *name, ID3D12Resource *target,
                        D3D12_RESOURCE_STATES state, UINT subresource = 0)
{
    ID3D12Resource *staging = buffer(D3D12_HEAP_TYPE_READBACK, 256 * 16,
                                     D3D12_RESOURCE_STATE_COPY_DEST);
    transition(target, state, D3D12_RESOURCE_STATE_COPY_SOURCE);
    D3D12_TEXTURE_COPY_LOCATION from = {
        target, D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX};
    from.SubresourceIndex = subresource;
    D3D12_TEXTURE_COPY_LOCATION to = {staging,
                                      D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT};
    to.PlacedFootprint.Footprint = {DXGI_FORMAT_R8G8B8A8_UNORM, 16, 16, 1, 256};
    list->CopyTextureRegion(&to, 0, 0, 0, &from, nullptr);
    transition(target, D3D12_RESOURCE_STATE_COPY_SOURCE, state);
    submit();
    unsigned *pixels = nullptr;
    T(staging->Map(0, nullptr, (void **)&pixels));
    printf("%s,%08x,%08x\n", name, pixels[64 * 8 + 8], pixels[64 + 3]);
    staging->Unmap(0, nullptr);
    staging->Release();
}

static const char *const FULL_VS = R"(
struct Out { float4 position : SV_Position; float2 uv : TEXCOORD; };
Out main(uint id : SV_VertexID) {
    Out o;
    o.uv = float2((id << 1) & 2, id & 2);
    o.position = float4(o.uv * float2(2, -2) + float2(-1, 1), 0, 1);
    return o;
}
)";

static void clear_and_copy()
{
    ID3D12Resource *target = texture(DXGI_FORMAT_R8G8B8A8_UNORM, 16,
                                     D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                                     D3D12_RESOURCE_STATE_RENDER_TARGET);
    ID3D12DescriptorHeap *rtv =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 1});
    D3D12_CPU_DESCRIPTOR_HANDLE handle =
        rtv->GetCPUDescriptorHandleForHeapStart();
    device->CreateRenderTargetView(target, nullptr, handle);
    FLOAT green[4] = {0, 1, 0, 1};
    list->ClearRenderTargetView(handle, green, 0, nullptr);
    read_target("clear", target, D3D12_RESOURCE_STATE_RENDER_TARGET);
    rtv->Release();
    target->Release();
}

static ID3D12RootSignature *create_root(ID3DBlob *blob)
{
    ID3D12RootSignature *root = nullptr;
    T(device->CreateRootSignature(0, blob->GetBufferPointer(),
                                  blob->GetBufferSize(), IID_PPV_ARGS(&root)));
    blob->Release();
    return root;
}

static ID3D12RootSignature *make_root(const D3D12_ROOT_SIGNATURE_DESC &desc)
{
    ID3DBlob *blob = nullptr;
    T(D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &blob,
                                  nullptr));
    return create_root(blob);
}

static ID3D12RootSignature *
make_versioned_root(const D3D12_VERSIONED_ROOT_SIGNATURE_DESC &desc)
{
    // The import library predates the versioned serializer.
    auto serialize =
        (PFN_D3D12_SERIALIZE_VERSIONED_ROOT_SIGNATURE)GetProcAddress(
            GetModuleHandleA("d3d12.dll"),
            "D3D12SerializeVersionedRootSignature");
    fail("serializer", serialize ? S_OK : E_NOINTERFACE);
    ID3DBlob *blob = nullptr;
    T(serialize(&desc, &blob, nullptr));
    return create_root(blob);
}

static D3D12_GRAPHICS_PIPELINE_STATE_DESC
pipeline_desc(ID3D12RootSignature *root, const Shader &vs, const Shader &ps,
              UINT samples = 1)
{
    D3D12_GRAPHICS_PIPELINE_STATE_DESC desc = {};
    desc.pRootSignature = root;
    desc.VS = vs.bytes;
    desc.PS = ps.bytes;
    desc.BlendState.RenderTarget[0].RenderTargetWriteMask = 15;
    desc.SampleMask = UINT_MAX;
    desc.RasterizerState.FillMode = D3D12_FILL_MODE_SOLID;
    desc.RasterizerState.CullMode = D3D12_CULL_MODE_NONE;
    desc.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE;
    desc.NumRenderTargets = 1;
    desc.RTVFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
    desc.SampleDesc.Count = samples;
    return desc;
}

static ID3D12PipelineState *
graphics_pipeline(const D3D12_GRAPHICS_PIPELINE_STATE_DESC &desc)
{
    ID3D12PipelineState *pipeline = nullptr;
    T(device->CreateGraphicsPipelineState(&desc, IID_PPV_ARGS(&pipeline)));
    return pipeline;
}

/// SM5.1: a root CBV, root constants and a table holding a texture array and a
/// static sampler, read at a dynamic index.
static void root_signature_draw(DWORD hold_ms)
{
    D3D12_DESCRIPTOR_RANGE range = {D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 2, 0, 1,
                                    0};
    D3D12_ROOT_PARAMETER parameters[3] = {};
    parameters[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_CBV;
    parameters[0].Descriptor = {0, 0};
    parameters[0].ShaderVisibility = D3D12_SHADER_VISIBILITY_PIXEL;
    parameters[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS;
    parameters[1].Constants = {1, 0, 2};
    parameters[1].ShaderVisibility = D3D12_SHADER_VISIBILITY_PIXEL;
    parameters[2].ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
    parameters[2].DescriptorTable = {1, &range};
    parameters[2].ShaderVisibility = D3D12_SHADER_VISIBILITY_PIXEL;
    D3D12_STATIC_SAMPLER_DESC sampler = {};
    sampler.Filter = D3D12_FILTER_MIN_MAG_MIP_POINT;
    sampler.AddressU = sampler.AddressV = sampler.AddressW =
        D3D12_TEXTURE_ADDRESS_MODE_CLAMP;
    sampler.MaxLOD = D3D12_FLOAT32_MAX;
    sampler.ShaderVisibility = D3D12_SHADER_VISIBILITY_PIXEL;
    D3D12_ROOT_SIGNATURE_DESC root_desc = {3, parameters, 1, &sampler,
                                           D3D12_ROOT_SIGNATURE_FLAG_NONE};
    ID3D12RootSignature *root = make_root(root_desc);

    auto vs = compile(FULL_VS, "vs_5_1");
    auto ps = compile(R"(
cbuffer Tint : register(b0) { float4 tint; };
cbuffer Pick : register(b1) { uint pick; float gain; };
Texture2D<float4> images[2] : register(t0, space1);
SamplerState point_sampler : register(s0);
float4 main(float4 position : SV_Position, float2 uv : TEXCOORD) : SV_Target {
    return images[pick].Sample(point_sampler, uv) * gain + tint;
}
)",
                      "ps_5_1");
    auto desc = pipeline_desc(root, vs, ps);
    desc.RasterizerState.DepthClipEnable = TRUE;
    ID3D12PipelineState *pipeline = graphics_pipeline(desc);

    // Two 2x2 textures, the second all (64, 128, 0, 255), uploaded through a
    // buffer.
    ID3D12Resource *upload = buffer(D3D12_HEAP_TYPE_UPLOAD, 65536,
                                    D3D12_RESOURCE_STATE_GENERIC_READ);
    unsigned char *bytes = nullptr;
    T(upload->Map(0, nullptr, (void **)&bytes));
    memset(bytes, 0, 65536);
    for (int i = 0; i < 4; i++) {
        ((unsigned *)(bytes + 512 * (i / 2)))[i % 2] = 0xff000040;
    }
    for (int i = 0; i < 4; i++) {
        ((unsigned *)(bytes + 1024 + 512 * (i / 2)))[i % 2] = 0xff008040;
    }
    float *constants = (float *)(bytes + 4096);
    constants[0] = 0.25f;
    constants[1] = constants[2] = 0;
    constants[3] = 1;
    upload->Unmap(0, nullptr);
    ID3D12Resource *images[2];
    ID3D12DescriptorHeap *heap =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 4,
                         D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE});
    UINT step = device->GetDescriptorHandleIncrementSize(
        D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    D3D12_CPU_DESCRIPTOR_HANDLE srv =
        heap->GetCPUDescriptorHandleForHeapStart();
    srv.ptr += step;
    for (int i = 0; i < 2; i++) {
        images[i] =
            texture(DXGI_FORMAT_R8G8B8A8_UNORM, 2, D3D12_RESOURCE_FLAG_NONE,
                    D3D12_RESOURCE_STATE_COPY_DEST);
        D3D12_TEXTURE_COPY_LOCATION to = {
            images[i], D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX};
        D3D12_TEXTURE_COPY_LOCATION from = {
            upload, D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT};
        from.PlacedFootprint.Offset = i * 1024;
        from.PlacedFootprint.Footprint = {DXGI_FORMAT_R8G8B8A8_UNORM, 2, 2, 1,
                                          512};
        list->CopyTextureRegion(&to, 0, 0, 0, &from, nullptr);
        transition(images[i], D3D12_RESOURCE_STATE_COPY_DEST,
                   D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE);
        device->CreateShaderResourceView(images[i], nullptr, srv);
        srv.ptr += step;
    }

    ID3D12Resource *target = texture(DXGI_FORMAT_R8G8B8A8_UNORM, 16,
                                     D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                                     D3D12_RESOURCE_STATE_RENDER_TARGET);
    ID3D12DescriptorHeap *rtv =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 1});
    D3D12_CPU_DESCRIPTOR_HANDLE handle =
        rtv->GetCPUDescriptorHandleForHeapStart();
    device->CreateRenderTargetView(target, nullptr, handle);
    auto draw = [&](const char *name) {
        FLOAT black[4] = {0, 0, 0, 1};
        list->ClearRenderTargetView(handle, black, 0, nullptr);
        list->OMSetRenderTargets(1, &handle, FALSE, nullptr);
        D3D12_VIEWPORT viewport = {0, 0, 16, 16, 0, 1};
        D3D12_RECT scissor = {0, 0, 16, 16};
        list->RSSetViewports(1, &viewport);
        list->RSSetScissorRects(1, &scissor);
        list->SetDescriptorHeaps(1, &heap);
        list->SetGraphicsRootSignature(root);
        list->SetPipelineState(pipeline);
        list->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        list->SetGraphicsRootConstantBufferView(
            0, upload->GetGPUVirtualAddress() + 4096);
        UINT pick[2] = {1, 0x3f000000};
        list->SetGraphicsRoot32BitConstants(1, 2, pick, 0);
        D3D12_GPU_DESCRIPTOR_HANDLE table =
            heap->GetGPUDescriptorHandleForHeapStart();
        table.ptr += step;
        list->SetGraphicsRootDescriptorTable(2, table);
        list->DrawInstanced(3, 1, 0, 0);
        read_target(name, target, D3D12_RESOURCE_STATE_RENDER_TARGET);
    };
    draw("root-draw");
    if (hold_ms != 0) {
        // Every object above outlives a suspension the host runs meanwhile.
        printf("holding\n");
        Sleep(hold_ms);
        draw("root-draw");
    }
}

static ID3D12PipelineState *compute_pipeline(ID3D12RootSignature *root,
                                             const Shader &cs)
{
    D3D12_COMPUTE_PIPELINE_STATE_DESC desc = {};
    desc.pRootSignature = root;
    desc.CS = cs.bytes;
    ID3D12PipelineState *pipeline = nullptr;
    T(device->CreateComputePipelineState(&desc, IID_PPV_ARGS(&pipeline)));
    return pipeline;
}

/// Prints the first words a buffer holds after the work so far.
static void read_buffer(const char *name, ID3D12Resource *from,
                        D3D12_RESOURCE_STATES state, UINT words)
{
    ID3D12Resource *staging =
        buffer(D3D12_HEAP_TYPE_READBACK, 4096, D3D12_RESOURCE_STATE_COPY_DEST);
    transition(from, state, D3D12_RESOURCE_STATE_COPY_SOURCE);
    list->CopyBufferRegion(staging, 0, from, 0, words * 4);
    transition(from, D3D12_RESOURCE_STATE_COPY_SOURCE, state);
    submit();
    unsigned *data = nullptr;
    T(staging->Map(0, nullptr, (void **)&data));
    printf("%s", name);
    for (UINT i = 0; i < words; i++) {
        printf(",%08x", data[i]);
    }
    printf("\n");
    staging->Unmap(0, nullptr);
    staging->Release();
}

/// A barrier orders work on either side of a write, whichever list it opens,
/// between a compute writer and a draw that reads what it writes: a slow
/// writer in one list and the draw behind a barrier that starts the next list
/// of the same submission, then a slow draw and the writer behind a
/// read-to-write transition. Each line counts the pixels that saw the wrong
/// write, which overlapping work leaves behind, and names one such value; the
/// software adapter spins less.
static void barrier_order(bool hardware)
{
    D3D12_ROOT_PARAMETER parameters[3] = {};
    parameters[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV;
    parameters[0].Descriptor = {0, 0};
    parameters[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_SRV;
    parameters[1].Descriptor = {0, 0};
    parameters[2].ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS;
    parameters[2].Constants = {0, 0, 2};
    D3D12_ROOT_SIGNATURE_DESC root_desc = {3, parameters, 0, nullptr,
                                           D3D12_ROOT_SIGNATURE_FLAG_NONE};
    ID3D12RootSignature *root = make_root(root_desc);
    auto cs = compile(R"(
RWByteAddressBuffer data : register(u0);
cbuffer C : register(b0) { uint value; uint spin; };
[numthreads(64, 1, 1)] void main(uint3 id : SV_DispatchThreadID) {
    uint x = id.x;
    [loop] for (uint i = 0; i < spin; i++) x = x * 1664525u + 1013904223u;
    data.Store(id.x * 4, value + (x == 0xffffffffu ? 1u : 0u));
}
)",
                      "cs_5_1");
    auto vs = compile(FULL_VS, "vs_5_1");
    auto ps = compile(R"(
ByteAddressBuffer source : register(t0);
cbuffer C : register(b0) { uint value; uint spin; };
uint main(float4 position : SV_Position) : SV_Target {
    uint2 at = uint2(position.xy);
    uint x = at.x;
    [loop] for (uint i = 0; i < spin; i++) x = x * 1664525u + 1013904223u;
    return source.Load((at.y * 64 + at.x) * 4) + (x == 0xffffffffu ? 1u : 0u);
}
)",
                      "ps_5_1");
    ID3D12PipelineState *writer = compute_pipeline(root, cs);
    auto desc = pipeline_desc(root, vs, ps);
    desc.RasterizerState.DepthClipEnable = TRUE;
    desc.RTVFormats[0] = DXGI_FORMAT_R32_UINT;
    ID3D12PipelineState *reader = graphics_pipeline(desc);
    const UINT size = 64, words = size * size;
    ID3D12Resource *data = buffer(D3D12_HEAP_TYPE_DEFAULT, words * 4,
                                  D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                                  D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
    ID3D12Resource *target = texture(DXGI_FORMAT_R32_UINT, size,
                                     D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                                     D3D12_RESOURCE_STATE_RENDER_TARGET);
    ID3D12DescriptorHeap *rtv =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 1});
    D3D12_CPU_DESCRIPTOR_HANDLE handle =
        rtv->GetCPUDescriptorHandleForHeapStart();
    device->CreateRenderTargetView(target, nullptr, handle);
    ID3D12CommandAllocator *second_pool = nullptr;
    ID3D12GraphicsCommandList *second = nullptr;
    create_list(second_pool, second);
    auto write = [&](ID3D12GraphicsCommandList *in, UINT value, UINT spin) {
        in->SetComputeRootSignature(root);
        in->SetPipelineState(writer);
        in->SetComputeRootUnorderedAccessView(0, data->GetGPUVirtualAddress());
        const UINT constants[2] = {value, spin};
        in->SetComputeRoot32BitConstants(2, 2, constants, 0);
        in->Dispatch(words / 64, 1, 1);
    };
    auto read = [&](ID3D12GraphicsCommandList *in, UINT spin) {
        in->SetGraphicsRootSignature(root);
        in->SetPipelineState(reader);
        in->SetGraphicsRootShaderResourceView(1, data->GetGPUVirtualAddress());
        const UINT constants[2] = {0, spin};
        in->SetGraphicsRoot32BitConstants(2, 2, constants, 0);
        in->OMSetRenderTargets(1, &handle, FALSE, nullptr);
        D3D12_VIEWPORT viewport = {0, 0, (float)size, (float)size, 0, 1};
        D3D12_RECT scissor = {0, 0, (LONG)size, (LONG)size};
        in->RSSetViewports(1, &viewport);
        in->RSSetScissorRects(1, &scissor);
        in->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        in->DrawInstanced(3, 1, 0, 0);
    };
    auto between = [&](ID3D12GraphicsCommandList *in, bool reading) {
        D3D12_RESOURCE_BARRIER barrier = {};
        barrier.Type = D3D12_RESOURCE_BARRIER_TYPE_TRANSITION;
        barrier.Transition.pResource = data;
        barrier.Transition.StateBefore =
            reading ? D3D12_RESOURCE_STATE_UNORDERED_ACCESS
                    : D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE;
        barrier.Transition.StateAfter =
            reading ? D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE
                    : D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
        in->ResourceBarrier(1, &barrier);
    };
    auto wrong = [&](const char *name, UINT expected) {
        ID3D12Resource *staging = buffer(D3D12_HEAP_TYPE_READBACK, words * 4,
                                         D3D12_RESOURCE_STATE_COPY_DEST);
        transition(target, D3D12_RESOURCE_STATE_RENDER_TARGET,
                   D3D12_RESOURCE_STATE_COPY_SOURCE);
        D3D12_TEXTURE_COPY_LOCATION from = {
            target, D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX};
        D3D12_TEXTURE_COPY_LOCATION to = {
            staging, D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT};
        to.PlacedFootprint.Footprint = {DXGI_FORMAT_R32_UINT, size, size, 1,
                                        size * 4};
        list->CopyTextureRegion(&to, 0, 0, 0, &from, nullptr);
        transition(target, D3D12_RESOURCE_STATE_COPY_SOURCE,
                   D3D12_RESOURCE_STATE_RENDER_TARGET);
        submit();
        unsigned *pixels = nullptr;
        T(staging->Map(0, nullptr, (void **)&pixels));
        UINT count = 0, seen = expected;
        for (UINT i = 0; i < words; i++) {
            if (pixels[i] != expected) {
                count++;
                seen = pixels[i];
            }
        }
        printf("%s,%u,%u\n", name, count, seen);
        staging->Unmap(0, nullptr);
        staging->Release();
    };
    const UINT slow = hardware ? 200000 : 2000;
    // The host leaves out draws whose pipeline still builds; both pipelines
    // build here, before the cases depend on them.
    read(list, 0);
    write(list, 0, 0);
    submit();
    // Read after write in one list. A draw left out leaves the cleared 7.
    const FLOAT seven[4] = {7, 7, 7, 7};
    list->ClearRenderTargetView(handle, seven, 0, nullptr);
    write(list, 3, slow);
    between(list, true);
    read(list, 0);
    between(list, false);
    wrong("barrier-same-list", 3);
    // Read after write: the draw's list opens with the barrier.
    list->ClearRenderTargetView(handle, seven, 0, nullptr);
    write(list, 1, slow);
    T(list->Close());
    between(second, true);
    read(second, 0);
    between(second, false);
    T(second->Close());
    ID3D12CommandList *both[] = {list, second};
    queue->ExecuteCommandLists(2, both);
    T(list->Reset(pool, nullptr));
    submit();
    wrong("barrier-next-list", 1);
    // Write after read: the writer must wait for the slow draw.
    between(list, true);
    read(list, slow);
    between(list, false);
    write(list, 2, 0);
    wrong("barrier-read-then-write", 1);
    second->Release();
    second_pool->Release();
    rtv->Release();
    target->Release();
    data->Release();
    reader->Release();
    writer->Release();
    root->Release();
}

/// Indexed geometry from a vertex and an index buffer, depth tested over a
/// nearer quad, with blending and a stencil reference in the pipeline.
static void geometry()
{
    D3D12_ROOT_SIGNATURE_DESC root_desc = {
        0, nullptr, 0, nullptr,
        D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT};
    ID3D12RootSignature *root = make_root(root_desc);
    auto vs = compile(R"(
struct Out { float4 position : SV_Position; float4 color : COLOR; };
Out main(float3 position : POSITION, float4 color : COLOR) {
    Out o;
    o.position = float4(position, 1);
    o.color = color;
    return o;
}
)",
                      "vs_5_1");
    auto ps = compile(
        "float4 main(float4 p : SV_Position, float4 c : COLOR) : SV_Target { return c; }",
        "ps_5_1");
    D3D12_INPUT_ELEMENT_DESC layout[] = {
        {"POSITION", 0, DXGI_FORMAT_R32G32B32_FLOAT, 0, 0,
         D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA, 0},
        {"COLOR", 0, DXGI_FORMAT_R8G8B8A8_UNORM, 0, 12,
         D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA, 0},
    };
    auto desc = pipeline_desc(root, vs, ps);
    desc.InputLayout = {layout, 2};
    desc.RasterizerState.DepthClipEnable = TRUE;
    desc.DepthStencilState.DepthEnable = TRUE;
    desc.DepthStencilState.DepthWriteMask = D3D12_DEPTH_WRITE_MASK_ALL;
    desc.DepthStencilState.DepthFunc = D3D12_COMPARISON_FUNC_LESS;
    desc.DSVFormat = DXGI_FORMAT_D32_FLOAT;
    ID3D12PipelineState *pipeline = graphics_pipeline(desc);

    struct Vertex {
        float x, y, z;
        unsigned color;
    };
    const Vertex vertices[] = {
        {-1, -1, 0.5f, 0xff0000ff},  {-1, 1, 0.5f, 0xff0000ff},
        {1, 1, 0.5f, 0xff0000ff},    {1, -1, 0.5f, 0xff0000ff},
        {-1, -1, 0.75f, 0xff00ff00}, {-1, 1, 0.75f, 0xff00ff00},
        {1, 1, 0.25f, 0xff00ff00},   {1, -1, 0.25f, 0xff00ff00},
    };
    const unsigned short indices[] = {0, 1, 2, 0, 2, 3, 4, 5, 6, 4, 6, 7};
    ID3D12Resource *upload = buffer(D3D12_HEAP_TYPE_UPLOAD, 65536,
                                    D3D12_RESOURCE_STATE_GENERIC_READ);
    unsigned char *bytes = nullptr;
    T(upload->Map(0, nullptr, (void **)&bytes));
    memcpy(bytes, vertices, sizeof vertices);
    memcpy(bytes + 1024, indices, sizeof indices);
    upload->Unmap(0, nullptr);

    ID3D12Resource *target = texture(DXGI_FORMAT_R8G8B8A8_UNORM, 16,
                                     D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                                     D3D12_RESOURCE_STATE_RENDER_TARGET);
    ID3D12Resource *depth = texture(DXGI_FORMAT_D32_FLOAT, 16,
                                    D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL,
                                    D3D12_RESOURCE_STATE_DEPTH_WRITE);
    ID3D12DescriptorHeap *rtv =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 1});
    ID3D12DescriptorHeap *dsv =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_DSV, 1});
    D3D12_CPU_DESCRIPTOR_HANDLE color =
        rtv->GetCPUDescriptorHandleForHeapStart();
    D3D12_CPU_DESCRIPTOR_HANDLE depth_view =
        dsv->GetCPUDescriptorHandleForHeapStart();
    device->CreateRenderTargetView(target, nullptr, color);
    device->CreateDepthStencilView(depth, nullptr, depth_view);
    FLOAT black[4] = {0, 0, 0, 1};
    list->ClearRenderTargetView(color, black, 0, nullptr);
    list->ClearDepthStencilView(depth_view, D3D12_CLEAR_FLAG_DEPTH, 1.0f, 0, 0,
                                nullptr);
    list->OMSetRenderTargets(1, &color, FALSE, &depth_view);
    D3D12_VIEWPORT viewport = {0, 0, 16, 16, 0, 1};
    D3D12_RECT scissor = {0, 0, 16, 16};
    list->RSSetViewports(1, &viewport);
    list->RSSetScissorRects(1, &scissor);
    list->SetGraphicsRootSignature(root);
    list->SetPipelineState(pipeline);
    list->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    D3D12_VERTEX_BUFFER_VIEW vb = {upload->GetGPUVirtualAddress(),
                                   sizeof vertices, sizeof(Vertex)};
    D3D12_INDEX_BUFFER_VIEW ib = {upload->GetGPUVirtualAddress() + 1024,
                                  sizeof indices, DXGI_FORMAT_R16_UINT};
    list->IASetVertexBuffers(0, 1, &vb);
    list->IASetIndexBuffer(&ib);
    list->DrawIndexedInstanced(12, 1, 0, 0, 0);
    read_target("indexed-depth", target, D3D12_RESOURCE_STATE_RENDER_TARGET);
}

/// Compute through a root UAV, a typed texture UAV in a table and root
/// constants, then a copy out of each. The buffer's words pass through group
/// shared memory, a multiply's low word in each.
static void compute()
{
    D3D12_DESCRIPTOR_RANGE range = {D3D12_DESCRIPTOR_RANGE_TYPE_UAV, 1, 1, 0,
                                    0};
    D3D12_ROOT_PARAMETER parameters[3] = {};
    parameters[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV;
    parameters[0].Descriptor = {0, 0};
    parameters[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
    parameters[1].DescriptorTable = {1, &range};
    parameters[2].ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS;
    parameters[2].Constants = {0, 0, 1};
    D3D12_ROOT_SIGNATURE_DESC root_desc = {3, parameters, 0, nullptr,
                                           D3D12_ROOT_SIGNATURE_FLAG_NONE};
    ID3D12RootSignature *root = make_root(root_desc);
    auto cs = compile(R"(
RWByteAddressBuffer words : register(u0);
RWTexture2D<float4> image : register(u1);
cbuffer C : register(b0) { uint base; };
groupshared uint shared_words[64];
[numthreads(4, 4, 1)]
void main(uint3 id : SV_DispatchThreadID, uint index : SV_GroupIndex) {
    // Alone, so that no multiply-add takes the product.
    uint scaled = 7 * index;
    for (uint i = 0; i < 4; i++) {
        shared_words[4 * index + i] = scaled ^ (base + i);
    }
    GroupMemoryBarrierWithGroupSync();
    uint other = 4 * (15 - index);
    words.Store(4 * (id.x + 4 * id.y),
                shared_words[other] + 2 * shared_words[other + 1] +
                    4 * shared_words[other + 2] + 8 * shared_words[other + 3]);
    image[id.xy] = float4(id.x / 3.0, id.y / 3.0, 0.5, 1);
}
)",
                      "cs_5_1");
    ID3D12PipelineState *pipeline = compute_pipeline(root, cs);
    ID3D12Resource *words = buffer(D3D12_HEAP_TYPE_DEFAULT, 4096,
                                   D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                                   D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
    ID3D12Resource *image = texture(DXGI_FORMAT_R8G8B8A8_UNORM, 16,
                                    D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    ID3D12DescriptorHeap *heap =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 1,
                         D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE});
    D3D12_UNORDERED_ACCESS_VIEW_DESC uav = {};
    uav.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    uav.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE2D;
    device->CreateUnorderedAccessView(
        image, nullptr, &uav, heap->GetCPUDescriptorHandleForHeapStart());
    list->SetDescriptorHeaps(1, &heap);
    list->SetComputeRootSignature(root);
    list->SetPipelineState(pipeline);
    list->SetComputeRootUnorderedAccessView(0, words->GetGPUVirtualAddress());
    list->SetComputeRootDescriptorTable(
        1, heap->GetGPUDescriptorHandleForHeapStart());
    list->SetComputeRoot32BitConstant(2, 0x100, 0);
    list->Dispatch(1, 1, 1);
    D3D12_RESOURCE_BARRIER barrier = {};
    barrier.Type = D3D12_RESOURCE_BARRIER_TYPE_UAV;
    barrier.UAV.pResource = nullptr;
    list->ResourceBarrier(1, &barrier);
    read_buffer("compute-buffer", words, D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                6);
    read_target("compute-image", image, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
}

static ID3D12Resource *make_volume(DXGI_FORMAT format,
                                   D3D12_RESOURCE_FLAGS flags,
                                   D3D12_RESOURCE_STATES state)
{
    D3D12_HEAP_PROPERTIES heap = {D3D12_HEAP_TYPE_DEFAULT};
    D3D12_RESOURCE_DESC desc = {};
    desc.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE3D;
    desc.Width = desc.Height = desc.DepthOrArraySize = 4;
    desc.MipLevels = 1;
    desc.Format = format;
    desc.SampleDesc.Count = 1;
    desc.Flags = flags;
    ID3D12Resource *volume = nullptr;
    T(device->CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, state,
                                      nullptr, IID_PPV_ARGS(&volume)));
    return volume;
}

template <size_t N>
static void read_volume(const char *name, ID3D12Resource *volume,
                        DXGI_FORMAT format, D3D12_RESOURCE_STATES state,
                        const UINT (&points)[N][3])
{
    ID3D12Resource *staging =
        buffer(D3D12_HEAP_TYPE_READBACK, 4096, D3D12_RESOURCE_STATE_COPY_DEST);
    transition(volume, state, D3D12_RESOURCE_STATE_COPY_SOURCE);
    D3D12_TEXTURE_COPY_LOCATION from = {
        volume, D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX};
    D3D12_TEXTURE_COPY_LOCATION to = {staging,
                                      D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT};
    to.PlacedFootprint.Footprint = {format, 4, 4, 4, 256};
    list->CopyTextureRegion(&to, 0, 0, 0, &from, nullptr);
    submit();
    unsigned *texels = nullptr;
    T(staging->Map(0, nullptr, (void **)&texels));
    printf("%s", name);
    // The footprint has 64 words per row and 256 per slice.
    for (const auto &[x, y, z] : points) {
        printf(",%08x", texels[z * 256 + y * 64 + x]);
    }
    printf("\n");
    staging->Unmap(0, nullptr);
    staging->Release();
}

/// A clear of a volume render target, whole and then by a rectangle, reaches
/// every W slice: a texel inside the rectangle and one outside, on two slices.
static void volume_clear()
{
    ID3D12Resource *volume = make_volume(
        DXGI_FORMAT_R8G8B8A8_UNORM, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
        D3D12_RESOURCE_STATE_RENDER_TARGET);
    ID3D12DescriptorHeap *rtv =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 1});
    D3D12_CPU_DESCRIPTOR_HANDLE handle =
        rtv->GetCPUDescriptorHandleForHeapStart();
    D3D12_RENDER_TARGET_VIEW_DESC view = {DXGI_FORMAT_R8G8B8A8_UNORM,
                                          D3D12_RTV_DIMENSION_TEXTURE3D};
    view.Texture3D = {0, 0, UINT(-1)};
    device->CreateRenderTargetView(volume, &view, handle);
    const FLOAT blue[4] = {0, 0, 1, 1}, red[4] = {1, 0, 0, 1};
    const D3D12_RECT middle = {1, 1, 3, 3};
    list->ClearRenderTargetView(handle, blue, 0, nullptr);
    list->ClearRenderTargetView(handle, red, 1, &middle);
    read_volume("volume-clear", volume, DXGI_FORMAT_R8G8B8A8_UNORM,
                D3D12_RESOURCE_STATE_RENDER_TARGET,
                {{0, 0, 0}, {2, 2, 0}, {3, 3, 3}, {1, 1, 3}});
}

/// A volume's UAV that starts past its first W slice, written by a shader and
/// cleared, leaves the slices outside its window as they were.
static void volume_window()
{
    D3D12_DESCRIPTOR_RANGE range = {D3D12_DESCRIPTOR_RANGE_TYPE_UAV, 1, 0, 0,
                                    0};
    D3D12_ROOT_PARAMETER parameter = {};
    parameter.ParameterType = D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE;
    parameter.DescriptorTable = {1, &range};
    D3D12_ROOT_SIGNATURE_DESC root_desc = {1, &parameter, 0, nullptr,
                                           D3D12_ROOT_SIGNATURE_FLAG_NONE};
    ID3D12RootSignature *root = make_root(root_desc);
    auto cs = compile(R"(
RWTexture3D<uint> volume : register(u0);
[numthreads(4, 4, 2)]
void main(uint3 id : SV_DispatchThreadID) {
    volume[id] = 0x100 * id.z + 4 * id.y + id.x + 1;
}
)",
                      "cs_5_1");
    ID3D12PipelineState *pipeline = compute_pipeline(root, cs);
    ID3D12Resource *volume = make_volume(
        DXGI_FORMAT_R32_UINT, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    ID3D12DescriptorHeap *cpu =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 2});
    ID3D12DescriptorHeap *visible =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 2,
                         D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE});
    UINT step = device->GetDescriptorHandleIncrementSize(
        D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    // Slices 1 and 2 for the shader, slice 3 for the clear.
    D3D12_UNORDERED_ACCESS_VIEW_DESC window = {};
    window.Format = DXGI_FORMAT_R32_UINT;
    window.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE3D;
    window.Texture3D = {0, 1, 2};
    D3D12_CPU_DESCRIPTOR_HANDLE written =
        cpu->GetCPUDescriptorHandleForHeapStart();
    device->CreateUnorderedAccessView(volume, nullptr, &window, written);
    window.Texture3D = {0, 3, UINT_MAX};
    D3D12_CPU_DESCRIPTOR_HANDLE cleared = written;
    cleared.ptr += step;
    device->CreateUnorderedAccessView(volume, nullptr, &window, cleared);
    device->CopyDescriptorsSimple(
        2, visible->GetCPUDescriptorHandleForHeapStart(), written,
        D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    D3D12_GPU_DESCRIPTOR_HANDLE gpu =
        visible->GetGPUDescriptorHandleForHeapStart();
    list->SetDescriptorHeaps(1, &visible);
    list->SetComputeRootSignature(root);
    list->SetPipelineState(pipeline);
    list->SetComputeRootDescriptorTable(0, gpu);
    list->Dispatch(1, 1, 1);
    D3D12_RESOURCE_BARRIER barrier = {};
    barrier.Type = D3D12_RESOURCE_BARRIER_TYPE_UAV;
    list->ResourceBarrier(1, &barrier);
    gpu.ptr += step;
    UINT pattern[4] = {0x77, 0, 0, 0};
    list->ClearUnorderedAccessViewUint(gpu, cleared, volume, pattern, 0,
                                       nullptr);
    read_volume("volume-window", volume, DXGI_FORMAT_R32_UINT,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                {{1, 2, 0}, {1, 2, 1}, {1, 2, 2}, {1, 2, 3}});
}

/// Runs a compute shader of one group over a buffer at u0, with two root
/// constants at b0, and prints the words it leaves.
static void dispatch_words(const char *name, const char *source, UINT words,
                           const UINT constants[2])
{
    D3D12_ROOT_PARAMETER parameters[2] = {};
    parameters[0].ParameterType = D3D12_ROOT_PARAMETER_TYPE_UAV;
    parameters[0].Descriptor = {0, 0};
    parameters[1].ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS;
    parameters[1].Constants = {0, 0, 2};
    D3D12_ROOT_SIGNATURE_DESC root_desc = {2, parameters, 0, nullptr,
                                           D3D12_ROOT_SIGNATURE_FLAG_NONE};
    ID3D12RootSignature *root = make_root(root_desc);
    auto cs = compile(source, "cs_5_1");
    ID3D12PipelineState *pipeline = compute_pipeline(root, cs);
    ID3D12Resource *out = buffer(D3D12_HEAP_TYPE_DEFAULT, 4096,
                                 D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                                 D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
    list->SetComputeRootSignature(root);
    list->SetPipelineState(pipeline);
    list->SetComputeRootUnorderedAccessView(0, out->GetGPUVirtualAddress());
    list->SetComputeRoot32BitConstants(1, 2, constants, 0);
    list->Dispatch(1, 1, 1);
    read_buffer(name, out, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, words);
}

#include "d3d12-sm6.h"

static void placed()
{
    D3D12_HEAP_DESC heap_desc = {};
    heap_desc.SizeInBytes = 1 << 20;
    heap_desc.Properties.Type = D3D12_HEAP_TYPE_DEFAULT;
    heap_desc.Flags = D3D12_HEAP_FLAG_ALLOW_ONLY_RT_DS_TEXTURES;
    ID3D12Heap *heap = nullptr;
    T(device->CreateHeap(&heap_desc, IID_PPV_ARGS(&heap)));
    D3D12_RESOURCE_DESC desc = {};
    desc.Dimension = D3D12_RESOURCE_DIMENSION_TEXTURE2D;
    desc.Width = 16;
    desc.Height = 16;
    desc.DepthOrArraySize = 1;
    desc.MipLevels = 1;
    desc.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    desc.SampleDesc.Count = 1;
    desc.Flags = D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET;
    ID3D12Resource *target = nullptr;
    T(device->CreatePlacedResource(heap, 65536, &desc,
                                   D3D12_RESOURCE_STATE_RENDER_TARGET, nullptr,
                                   IID_PPV_ARGS(&target)));
    ID3D12DescriptorHeap *rtv =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 1});
    D3D12_CPU_DESCRIPTOR_HANDLE handle =
        rtv->GetCPUDescriptorHandleForHeapStart();
    device->CreateRenderTargetView(target, nullptr, handle);
    FLOAT color[4] = {0, 0, 1, 1};
    list->ClearRenderTargetView(handle, color, 0, nullptr);
    D3D12_RECT part = {0, 0, 4, 4};
    FLOAT other[4] = {1, 0, 0, 1};
    list->ClearRenderTargetView(handle, other, 1, &part);
    read_target("placed", target, D3D12_RESOURCE_STATE_RENDER_TARGET);
}

/// ExecuteIndirect, plain and changing root constants, with a count buffer,
/// and clears of a buffer and an image through their UAV descriptors.
static void indirect()
{
    D3D12_ROOT_PARAMETER parameter = {};
    parameter.ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS;
    parameter.Constants = {0, 0, 1};
    parameter.ShaderVisibility = D3D12_SHADER_VISIBILITY_PIXEL;
    D3D12_ROOT_SIGNATURE_DESC root_desc = {1, &parameter, 0, nullptr,
                                           D3D12_ROOT_SIGNATURE_FLAG_NONE};
    ID3D12RootSignature *root = make_root(root_desc);
    auto vs = compile(FULL_VS, "vs_5_1");
    auto ps = compile(R"(
cbuffer C : register(b0) { float red; };
float4 main(float4 p : SV_Position, float2 uv : TEXCOORD) : SV_Target { return float4(red, 0.5, 0, 1); }
)",
                      "ps_5_1");
    auto desc = pipeline_desc(root, vs, ps);
    ID3D12PipelineState *pipeline = graphics_pipeline(desc);

    D3D12_INDIRECT_ARGUMENT_DESC plain = {D3D12_INDIRECT_ARGUMENT_TYPE_DRAW};
    D3D12_COMMAND_SIGNATURE_DESC plain_desc = {16, 1, &plain, 0};
    ID3D12CommandSignature *draws = nullptr;
    T(device->CreateCommandSignature(&plain_desc, nullptr,
                                     IID_PPV_ARGS(&draws)));
    D3D12_INDIRECT_ARGUMENT_DESC changing[2] = {};
    changing[0].Type = D3D12_INDIRECT_ARGUMENT_TYPE_CONSTANT;
    changing[0].Constant = {0, 0, 1};
    changing[1].Type = D3D12_INDIRECT_ARGUMENT_TYPE_DRAW;
    D3D12_COMMAND_SIGNATURE_DESC changing_desc = {20, 2, changing, 0};
    ID3D12CommandSignature *constants = nullptr;
    T(device->CreateCommandSignature(&changing_desc, root,
                                     IID_PPV_ARGS(&constants)));

    ID3D12Resource *upload =
        buffer(D3D12_HEAP_TYPE_UPLOAD, 4096, D3D12_RESOURCE_STATE_GENERIC_READ);
    unsigned *data = nullptr;
    T(upload->Map(0, nullptr, (void **)&data));
    unsigned arguments[] = {3, 1, 0, 0};
    memcpy(data, arguments, sizeof arguments);
    unsigned half = 0x3f000000, three_quarters = 0x3f400000;
    unsigned more[] = {half, 3, 1, 0, 0, three_quarters, 3, 1, 0, 0,
                       half, 3, 1, 0, 0};
    memcpy(data + 64, more, sizeof more);
    data[128] = 2;
    upload->Unmap(0, nullptr);

    ID3D12Resource *target = texture(DXGI_FORMAT_R8G8B8A8_UNORM, 16,
                                     D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                                     D3D12_RESOURCE_STATE_RENDER_TARGET);
    ID3D12DescriptorHeap *rtv =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 1});
    D3D12_CPU_DESCRIPTOR_HANDLE handle =
        rtv->GetCPUDescriptorHandleForHeapStart();
    device->CreateRenderTargetView(target, nullptr, handle);
    FLOAT black[4] = {0, 0, 0, 1};
    list->ClearRenderTargetView(handle, black, 0, nullptr);
    list->OMSetRenderTargets(1, &handle, FALSE, nullptr);
    D3D12_VIEWPORT viewport = {0, 0, 16, 16, 0, 1};
    D3D12_RECT scissor = {0, 0, 16, 16};
    list->RSSetViewports(1, &viewport);
    list->RSSetScissorRects(1, &scissor);
    list->SetGraphicsRootSignature(root);
    list->SetPipelineState(pipeline);
    list->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    list->SetGraphicsRoot32BitConstant(0, 0x3e800000, 0);
    list->ExecuteIndirect(draws, 1, upload, 0, nullptr, 0);
    read_target("indirect-plain", target, D3D12_RESOURCE_STATE_RENDER_TARGET);
    list->OMSetRenderTargets(1, &handle, FALSE, nullptr);
    list->RSSetViewports(1, &viewport);
    list->RSSetScissorRects(1, &scissor);
    list->SetGraphicsRootSignature(root);
    list->SetPipelineState(pipeline);
    list->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    list->ExecuteIndirect(constants, 3, upload, 256, upload, 512);
    read_target("indirect-constants", target,
                D3D12_RESOURCE_STATE_RENDER_TARGET);

    ID3D12Resource *words = buffer(D3D12_HEAP_TYPE_DEFAULT, 4096,
                                   D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                                   D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
    ID3D12Resource *image = texture(DXGI_FORMAT_R8G8B8A8_UNORM, 16,
                                    D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    ID3D12DescriptorHeap *visible =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 4,
                         D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE});
    ID3D12DescriptorHeap *hidden =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, 4});
    UINT step = device->GetDescriptorHandleIncrementSize(
        D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    D3D12_UNORDERED_ACCESS_VIEW_DESC raw = {};
    raw.Format = DXGI_FORMAT_R32_TYPELESS;
    raw.ViewDimension = D3D12_UAV_DIMENSION_BUFFER;
    raw.Buffer.NumElements = 16;
    raw.Buffer.Flags = D3D12_BUFFER_UAV_FLAG_RAW;
    D3D12_CPU_DESCRIPTOR_HANDLE cpu =
        hidden->GetCPUDescriptorHandleForHeapStart();
    device->CreateUnorderedAccessView(words, nullptr, &raw, cpu);
    D3D12_UNORDERED_ACCESS_VIEW_DESC typed = {};
    typed.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    typed.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE2D;
    D3D12_CPU_DESCRIPTOR_HANDLE second = cpu;
    second.ptr += step;
    device->CreateUnorderedAccessView(image, nullptr, &typed, second);
    ID3D12Resource *texels = buffer(D3D12_HEAP_TYPE_DEFAULT, 4096,
                                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                                    D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
    D3D12_UNORDERED_ACCESS_VIEW_DESC elements = {};
    elements.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    elements.ViewDimension = D3D12_UAV_DIMENSION_BUFFER;
    elements.Buffer.NumElements = 8;
    D3D12_CPU_DESCRIPTOR_HANDLE third = second;
    third.ptr += step;
    device->CreateUnorderedAccessView(texels, nullptr, &elements, third);
    ID3D12Resource *volume = make_volume(
        DXGI_FORMAT_R32_UINT, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    D3D12_UNORDERED_ACCESS_VIEW_DESC slices = {};
    slices.Format = DXGI_FORMAT_R32_UINT;
    slices.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE3D;
    slices.Texture3D.WSize = UINT_MAX;
    D3D12_CPU_DESCRIPTOR_HANDLE fourth = third;
    fourth.ptr += step;
    device->CreateUnorderedAccessView(volume, nullptr, &slices, fourth);
    device->CopyDescriptorsSimple(4,
                                  visible->GetCPUDescriptorHandleForHeapStart(),
                                  cpu, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
    list->SetDescriptorHeaps(1, &visible);
    D3D12_GPU_DESCRIPTOR_HANDLE gpu =
        visible->GetGPUDescriptorHandleForHeapStart();
    UINT values[4] = {0x12345678, 0, 0, 0};
    list->ClearUnorderedAccessViewUint(gpu, cpu, words, values, 0, nullptr);
    gpu.ptr += step;
    FLOAT color[4] = {0, 1, 1, 1};
    list->ClearUnorderedAccessViewFloat(gpu, second, image, color, 0, nullptr);
    read_buffer("clear-uav-buffer", words,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS, 2);
    read_target("clear-uav-image", image,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS);

    // The same clears by rectangle, and through a typed buffer view.
    D3D12_GPU_DESCRIPTOR_HANDLE first =
        visible->GetGPUDescriptorHandleForHeapStart();
    D3D12_RECT run = {2, 0, 5, 1};
    UINT other[4] = {0xabcd0123, 0, 0, 0};
    list->ClearUnorderedAccessViewUint(first, cpu, words, other, 1, &run);
    D3D12_RECT corner = {0, 0, 4, 4};
    FLOAT red[4] = {1, 0, 0, 1};
    list->ClearUnorderedAccessViewFloat(gpu, second, image, red, 1, &corner);
    gpu.ptr += step;
    FLOAT gray[4] = {0.25f, 0.5f, 0.75f, 1};
    list->ClearUnorderedAccessViewFloat(gpu, third, texels, gray, 0, nullptr);
    D3D12_RECT part = {1, 0, 3, 1};
    FLOAT blue[4] = {0, 0, 1, 1};
    list->ClearUnorderedAccessViewFloat(gpu, third, texels, blue, 1, &part);
    read_buffer("rect-uav-buffer", words, D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                6);
    read_target("rect-uav-image", image, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    read_buffer("typed-uav-clear", texels,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS, 5);

    // A volume's clear reaches every W slice.
    gpu.ptr += step;
    UINT pattern[4] = {0x5a5a1234, 0, 0, 0};
    list->ClearUnorderedAccessViewUint(gpu, fourth, volume, pattern, 0,
                                       nullptr);
    read_volume("clear-uav-volume", volume, DXGI_FORMAT_R32_UINT,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS, {{0, 0, 0}, {3, 3, 3}});
    volume->Release();
}

#include "d3d12-views.h"

#include "d3d12-features.h"

#include "d3d12-tiled.h"

/// Stream output with and without a geometry shader, appending across draws,
/// with its fill counters in a buffer.
static void stream_output()
{
    ID3D12RootSignature *root =
        make_root({0, nullptr, 0, nullptr,
                   D3D12_ROOT_SIGNATURE_FLAG_ALLOW_STREAM_OUTPUT});
    auto vs = compile(R"(
struct V { float4 position : SV_Position; float4 color : COLOR; };
V main(uint id : SV_VertexID) {
    V v;
    v.position = float4(id, id + 10, id + 20, 1);
    v.color = float4(id * 2, 0, 0, 1);
    return v;
}
)",
                      "vs_5_1");
    auto gs = compile(R"(
struct V { float4 position : SV_Position; float4 color : COLOR; };
[maxvertexcount(6)]
void main(triangle V input[3], inout TriangleStream<V> out_stream) {
    for (int twice = 0; twice < 2; twice++) {
        for (int i = 0; i < 3; i++) {
            V v = input[i];
            v.color.y = twice + 1;
            out_stream.Append(v);
        }
        out_stream.RestartStrip();
    }
}
)",
                      "gs_5_1");
    D3D12_SO_DECLARATION_ENTRY entries[2] = {
        {0, "SV_Position", 0, 0, 4, 0},
        {0, "COLOR", 0, 0, 2, 1},
    };
    UINT strides[2] = {16, 8};
    D3D12_GRAPHICS_PIPELINE_STATE_DESC desc = {};
    desc.pRootSignature = root;
    desc.VS = vs.bytes;
    desc.StreamOutput = {entries, 1, strides, 1, D3D12_SO_NO_RASTERIZED_STREAM};
    desc.BlendState.RenderTarget[0].RenderTargetWriteMask = 15;
    desc.SampleMask = UINT_MAX;
    desc.RasterizerState.FillMode = D3D12_FILL_MODE_SOLID;
    desc.RasterizerState.CullMode = D3D12_CULL_MODE_NONE;
    desc.PrimitiveTopologyType = D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE;
    desc.SampleDesc.Count = 1;
    ID3D12PipelineState *plain = graphics_pipeline(desc);
    desc.GS = gs.bytes;
    desc.StreamOutput = {entries, 2, strides, 2, D3D12_SO_NO_RASTERIZED_STREAM};
    ID3D12PipelineState *amplified = graphics_pipeline(desc);

    ID3D12Resource *upload =
        buffer(D3D12_HEAP_TYPE_UPLOAD, 256, D3D12_RESOURCE_STATE_GENERIC_READ);
    void *bytes = nullptr;
    T(upload->Map(0, nullptr, &bytes));
    memset(bytes, 0, 256);
    upload->Unmap(0, nullptr);
    ID3D12Resource *counters =
        buffer(D3D12_HEAP_TYPE_DEFAULT, 256, D3D12_RESOURCE_STATE_COPY_DEST);
    list->CopyBufferRegion(counters, 0, upload, 0, 256);
    transition(counters, D3D12_RESOURCE_STATE_COPY_DEST,
               D3D12_RESOURCE_STATE_STREAM_OUT);
    ID3D12Resource *first =
        buffer(D3D12_HEAP_TYPE_DEFAULT, 512, D3D12_RESOURCE_STATE_STREAM_OUT);
    ID3D12Resource *second =
        buffer(D3D12_HEAP_TYPE_DEFAULT, 128, D3D12_RESOURCE_STATE_STREAM_OUT);
    D3D12_STREAM_OUTPUT_BUFFER_VIEW views[2] = {
        {first->GetGPUVirtualAddress(), 512, counters->GetGPUVirtualAddress()},
        {second->GetGPUVirtualAddress(), 128,
         counters->GetGPUVirtualAddress() + 16},
    };
    list->SetGraphicsRootSignature(root);
    list->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    list->SOSetTargets(0, 1, views);
    list->SetPipelineState(plain);
    list->DrawInstanced(3, 1, 0, 0);
    list->DrawInstanced(3, 1, 0, 0);
    list->SOSetTargets(0, 2, views);
    list->SetPipelineState(amplified);
    list->DrawInstanced(3, 1, 0, 0);
    list->SOSetTargets(0, 2, nullptr);
    read_buffer("stream-counters", counters, D3D12_RESOURCE_STATE_STREAM_OUT,
                8);
    read_buffer("stream-first", first, D3D12_RESOURCE_STATE_STREAM_OUT, 48);
    read_buffer("stream-second", second, D3D12_RESOURCE_STATE_STREAM_OUT, 12);
}

#include "d3d12-vulkan.h"

static void open_device(IDXGIAdapter1 *adapter)
{
    T(D3D12CreateDevice(adapter, D3D_FEATURE_LEVEL_11_0,
                        IID_PPV_ARGS(&device)));
    D3D12_COMMAND_QUEUE_DESC q = {};
    T(device->CreateCommandQueue(&q, IID_PPV_ARGS(&queue)));
    T(device->CreateFence(0, D3D12_FENCE_FLAG_NONE, IID_PPV_ARGS(&fence)));
    fence_value = 0;
    event = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    fail("CreateEventW", event ? S_OK : HRESULT_FROM_WIN32(GetLastError()));
    create_list(pool, list);
}

static void close_device()
{
    list->Release();
    pool->Release();
    fence->Release();
    CloseHandle(event);
    queue->Release();
    device->Release();
    device = nullptr;
}

/// Submission throughput: frames of `lists` command lists, each submitted on
/// its own so each is its own DMA buffer, `draws` draws in all of a
/// triangle over a size x size target with a root constant of its own, and
/// two frames in flight. Prints milliseconds per frame after warmup.
static void rate(int count, char **arguments)
{
    constexpr UINT warmup = 10;
    char *tail;
    const auto frames = strtoll(count > 5 ? arguments[5] : "", &tail, 10);
    if (*tail || frames <= warmup || frames > UINT_MAX) {
        printf("rate LISTS DRAWS SIZE FRAMES requires FRAMES > %u\n", warmup);
        ExitProcess(1);
    }
    UINT lists = atoi(arguments[2]), draws = atoi(arguments[3]),
         size = atoi(arguments[4]);
    D3D12_ROOT_PARAMETER parameter = {};
    parameter.ParameterType = D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS;
    parameter.Constants = {0, 0, 1};
    parameter.ShaderVisibility = D3D12_SHADER_VISIBILITY_PIXEL;
    ID3D12RootSignature *root =
        make_root({1, &parameter, 0, nullptr, D3D12_ROOT_SIGNATURE_FLAG_NONE});
    auto vs = compile(FULL_VS, "vs_5_1");
    auto ps = compile(R"(
cbuffer c : register(b0) { uint k; };
float4 main(float4 p : SV_Position) : SV_Target {
    return float4((k & 255) / 255.0, 0, 0, 1);
}
)",
                      "ps_5_1");
    auto desc = pipeline_desc(root, vs, ps);
    ID3D12PipelineState *pipeline = graphics_pipeline(desc);
    ID3D12Resource *target = texture(DXGI_FORMAT_R8G8B8A8_UNORM, size,
                                     D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                                     D3D12_RESOURCE_STATE_RENDER_TARGET);
    ID3D12DescriptorHeap *rtv =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 1});
    D3D12_CPU_DESCRIPTOR_HANDLE handle =
        rtv->GetCPUDescriptorHandleForHeapStart();
    device->CreateRenderTargetView(target, nullptr, handle);
    // Two sets, one a frame in flight.
    ID3D12CommandAllocator *allocators[2][64] = {};
    ID3D12GraphicsCommandList *recorded[2][64] = {};
    lists = lists < 1 ? 1 : lists > 64 ? 64 : lists;
    for (UINT set = 0; set < 2; set++) {
        for (UINT l = 0; l < lists; l++) {
            create_list(allocators[set][l], recorded[set][l]);
            T(recorded[set][l]->Close());
        }
    }
    D3D12_VIEWPORT viewport = {0, 0, (float)size, (float)size, 0, 1};
    D3D12_RECT scissor = {0, 0, (LONG)size, (LONG)size};
    LARGE_INTEGER frequency, begin = {}, end;
    QueryPerformanceFrequency(&frequency);
    for (UINT frame = 0; frame < frames; frame++) {
        if (frame == warmup) {
            QueryPerformanceCounter(&begin);
        }
        if (frame >= 2) {
            wait_for_fence(fence_value - 1, frame);
        }
        UINT set = frame & 1;
        for (UINT l = 0; l < lists; l++) {
            ID3D12GraphicsCommandList *c = recorded[set][l];
            T(allocators[set][l]->Reset());
            T(c->Reset(allocators[set][l], pipeline));
            c->OMSetRenderTargets(1, &handle, FALSE, nullptr);
            c->RSSetViewports(1, &viewport);
            c->RSSetScissorRects(1, &scissor);
            c->SetGraphicsRootSignature(root);
            c->IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            for (UINT d = l; d < draws; d += lists) {
                c->SetGraphicsRoot32BitConstant(0, d, 0);
                c->DrawInstanced(3, 1, 0, 0);
            }
            T(c->Close());
            ID3D12CommandList *one[] = {c};
            queue->ExecuteCommandLists(1, one);
        }
        T(queue->Signal(fence, ++fence_value));
    }
    wait_for_fence(fence_value, static_cast<UINT>(frames));
    QueryPerformanceCounter(&end);
    T(device->GetDeviceRemovedReason());
    double ms = (end.QuadPart - begin.QuadPart) * 1000.0 / frequency.QuadPart /
                (frames - warmup);
    printf("rate,%u,%u,%u,%.3f\n", lists, draws, size, ms);
    for (UINT set = 0; set < 2; set++) {
        for (UINT l = 0; l < lists; l++) {
            recorded[set][l]->Release();
            allocators[set][l]->Release();
        }
    }
    rtv->Release();
    target->Release();
    pipeline->Release();
    root->Release();
}

/// A removed device rejects new work, and once all of it is gone the adapter
/// opens a working one.
static void removal(IDXGIAdapter1 *adapter)
{
    ID3D12Device5 *removing = nullptr;
    T(device->QueryInterface(IID_PPV_ARGS(&removing)));
    removing->RemoveDevice();
    HRESULT reason = device->GetDeviceRemovedReason();
    ID3D12Resource *late = nullptr;
    D3D12_HEAP_PROPERTIES heap = {D3D12_HEAP_TYPE_DEFAULT};
    D3D12_RESOURCE_DESC desc = {};
    desc.Dimension = D3D12_RESOURCE_DIMENSION_BUFFER;
    desc.Width = 65536;
    desc.Height = desc.DepthOrArraySize = desc.MipLevels = 1;
    desc.SampleDesc.Count = 1;
    desc.Layout = D3D12_TEXTURE_LAYOUT_ROW_MAJOR;
    HRESULT creation = device->CreateCommittedResource(
        &heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COMMON,
        nullptr, IID_PPV_ARGS(&late));
    printf("removal,%08lx,%08lx\n", (unsigned long)reason,
           (unsigned long)creation);
    if (late) {
        late->Release();
    }
    removing->Release();
    close_device();
    open_device(adapter);
    clear_and_copy();
    printf("removal-replacement,%08lx\n",
           (unsigned long)device->GetDeviceRemovedReason());
}

static void present(IDXGIFactory4 *factory)
{
    WNDCLASSW type = {};
    type.lpfnWndProc = DefWindowProcW;
    type.hInstance = GetModuleHandleW(nullptr);
    type.lpszClassName = L"d3d12-workload";
    RegisterClassW(&type);
    HWND window =
        CreateWindowW(type.lpszClassName, L"D3D12", WS_POPUP | WS_VISIBLE, 100,
                      100, 256, 256, nullptr, nullptr, type.hInstance, nullptr);
    ShowWindow(window, SW_SHOWNORMAL);
    ShowWindow(window, SW_SHOWNORMAL);
    SetWindowPos(window, HWND_TOPMOST, 100, 100, 256, 256, SWP_SHOWWINDOW);
    DXGI_SWAP_CHAIN_DESC1 desc = {};
    desc.Width = 256;
    desc.Height = 256;
    desc.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    desc.SampleDesc.Count = 1;
    desc.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT;
    desc.BufferCount = 2;
    desc.SwapEffect = DXGI_SWAP_EFFECT_FLIP_DISCARD;
    IDXGISwapChain1 *one = nullptr;
    T(factory->CreateSwapChainForHwnd(queue, window, &desc, nullptr, nullptr,
                                      &one));
    IDXGISwapChain3 *chain = nullptr;
    T(one->QueryInterface(IID_PPV_ARGS(&chain)));
    one->Release();
    ID3D12DescriptorHeap *rtv =
        descriptor_heap({D3D12_DESCRIPTOR_HEAP_TYPE_RTV, 2});
    UINT step = device->GetDescriptorHandleIncrementSize(
        D3D12_DESCRIPTOR_HEAP_TYPE_RTV);
    ID3D12Resource *buffers[2];
    D3D12_CPU_DESCRIPTOR_HANDLE handles[2];
    for (UINT i = 0; i < 2; i++) {
        T(chain->GetBuffer(i, IID_PPV_ARGS(&buffers[i])));
        handles[i] = rtv->GetCPUDescriptorHandleForHeapStart();
        handles[i].ptr += i * step;
        device->CreateRenderTargetView(buffers[i], nullptr, handles[i]);
    }
    for (int frame = 0; frame < 60; frame++) {
        MSG message;
        while (PeekMessageW(&message, nullptr, 0, 0, PM_REMOVE)) {
            DispatchMessageW(&message);
        }
        UINT at = chain->GetCurrentBackBufferIndex();
        transition(buffers[at], D3D12_RESOURCE_STATE_PRESENT,
                   D3D12_RESOURCE_STATE_RENDER_TARGET);
        FLOAT color[4] = {1, 0, 1, 1};
        list->ClearRenderTargetView(handles[at], color, 0, nullptr);
        transition(buffers[at], D3D12_RESOURCE_STATE_RENDER_TARGET,
                   D3D12_RESOURCE_STATE_PRESENT);
        submit();
        fail("present", chain->Present(1, 0));
        Sleep(16);
    }
    printf("present,done\n");
    Sleep(15000);
    for (auto *buffer : buffers) {
        buffer->Release();
    }
    rtv->Release();
    chain->Release();
    DestroyWindow(window);
}

int main(int count, char **arguments)
{
    setvbuf(stdout, nullptr, _IONBF, 0);
    AddVectoredExceptionHandler(1, crash);
    const char *mode = count > 1 ? arguments[1] : "";
    if (!strcmp(mode, "opengl")) {
        opengl();
    }
    const DWORD hold_ms =
        count > 2 && !strcmp(mode, "hold") ? atoi(arguments[2]) : 0;
    const DWORD hold_tiled_ms =
        count > 2 && !strcmp(mode, "hold-tiled") ? atoi(arguments[2]) : 0;
    if (!strcmp(mode, "sm6")) {
        HMODULE library = LoadLibraryA("dxcompiler.dll");
        auto create = library ? (DxcCreateInstanceProc)GetProcAddress(
                                    library, "DxcCreateInstance")
                              : nullptr;
        fail("dxcompiler", create ? S_OK : E_NOINTERFACE);
        T(create(CLSID_DxcCompiler, IID_PPV_ARGS(&dxc)));
    }
    const bool benchmark = !strcmp(mode, "rate");
    const bool remove = !strcmp(mode, "removal");
    bool eleven_one = false;
    IDXGIFactory4 *factory = nullptr;
    T(CreateDXGIFactory2(0, IID_PPV_ARGS(&factory)));
    IDXGIAdapter1 *adapter = nullptr;
    for (UINT i = 0; factory->EnumAdapters1(i, &adapter) == S_OK; i++) {
        DXGI_ADAPTER_DESC1 desc;
        adapter->GetDesc1(&desc);
        printf("adapter,%u,%ls,%llu\n", i, desc.Description,
               (unsigned long long)desc.DedicatedVideoMemory);
        if (benchmark || remove) {
            if (i == 0) {
                open_device(adapter);
                if (remove) {
                    removal(adapter);
                } else {
                    rate(count, arguments);
                }
                close_device();
            }
            adapter->Release();
            continue;
        }
        open_device(adapter);
        D3D12_FEATURE_DATA_SHADER_MODEL highest = {D3D_SHADER_MODEL_6_6};
        T(device->CheckFeatureSupport(D3D12_FEATURE_SHADER_MODEL, &highest,
                                      sizeof(highest)));
        model = highest.HighestShaderModel;
        printf("shader-model,%x\n", model);
        // Sixteen forced samples take FL11_1, which the first adapter decides.
        const D3D_FEATURE_LEVEL levels[] = {D3D_FEATURE_LEVEL_11_0,
                                            D3D_FEATURE_LEVEL_11_1,
                                            D3D_FEATURE_LEVEL_12_0};
        D3D12_FEATURE_DATA_FEATURE_LEVELS query = {3, levels};
        T(device->CheckFeatureSupport(D3D12_FEATURE_FEATURE_LEVELS, &query,
                                      sizeof(query)));
        if (i == 0) {
            eleven_one =
                query.MaxSupportedFeatureLevel >= D3D_FEATURE_LEVEL_11_1;
        }
        clear_and_copy();
        root_signature_draw(hold_ms);
        geometry();
        compute();
        volume_window();
        volume_clear();
        if (dxc && model >= D3D_SHADER_MODEL_6_0) {
            shader_model_6();
            view_instancing();
        }
        barrier_order(i == 0);
        placed();
        indirect();
        typed_unordered();
        buffer_views();
        image_views();
        multisample();
        stages();
        queries();
        stream_output();
        depth_and_mapping(DXGI_FORMAT_R24G8_TYPELESS,
                          DXGI_FORMAT_D24_UNORM_S8_UINT, "depth-and-mapping");
        depth_and_mapping(DXGI_FORMAT_R32_TYPELESS, DXGI_FORMAT_D32_FLOAT,
                          "depth-and-mapping-d32");
        texture_reads(DXGI_FORMAT_A8_UNORM, DXGI_FORMAT_A8_UNORM,
                      DXGI_FORMAT_A8_UNORM, "alpha-only");
        texture_reads(DXGI_FORMAT_R8G8B8A8_TYPELESS, DXGI_FORMAT_R8G8B8A8_UNORM,
                      DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, "srgb-view");
        inputless_vertices();
        early_return();
        logic_ops();
        relaxed_casting();
        independent_rasterization(i == 0);
        vulkan_compat();
        if (eleven_one) {
            forced_sixteen(i == 0);
            vertex_writes();
            typed_loads();
            D3D12_FEATURE_DATA_D3D12_OPTIONS options = {};
            T(device->CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS, &options,
                                          sizeof(options)));
            printf("tiled-tier,%d\n", options.TiledResourcesTier >= 2);
            printf("feature-level-12-0,%d\n",
                   query.MaxSupportedFeatureLevel >= D3D_FEATURE_LEVEL_12_0);
            if (options.TiledResourcesTier >= 2) {
                min_max_filtering();
                tiled_buffer();
                tiled_texture();
                tiled_feedback(i == 0 ? hold_tiled_ms : 0);
                lod_clamps();
            }
        }
        if (i == 0 && !strcmp(mode, "present")) {
            present(factory);
        }
        close_device();
        adapter->Release();
    }
    factory->Release();
    if (dxc) {
        dxc->Release();
    }
    return 0;
}
