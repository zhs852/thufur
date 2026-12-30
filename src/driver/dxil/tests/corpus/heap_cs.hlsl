RWByteAddressBuffer words : register(u0);
cbuffer C : register(b0) { uint base; };
struct Data { uint4 v; };
#define BIT(c, k) ((c) ? 1u << (k) : 0u)
[numthreads(4, 1, 1)]
void main(uint index : SV_GroupIndex) {
    ConstantBuffer<Data> constants = ResourceDescriptorHeap[base];
    ByteAddressBuffer raw = ResourceDescriptorHeap[base + 1];
    StructuredBuffer<uint2> pairs = ResourceDescriptorHeap[base + 2];
    Buffer<uint> typed = ResourceDescriptorHeap[base + 3];
    RWByteAddressBuffer raw_out = ResourceDescriptorHeap[base + 4];
    RWStructuredBuffer<uint> pairs_out = ResourceDescriptorHeap[base + 5];
    RWBuffer<uint> typed_out = ResourceDescriptorHeap[base + 6];
    RWTexture2D<uint> image = ResourceDescriptorHeap[base + 7];
    Texture2D<float4> texels = ResourceDescriptorHeap[NonUniformResourceIndex(base + 8 + index / 8)];
    SamplerState nearest = SamplerDescriptorHeap[base + 1];
    raw_out.Store(index * 4, 100 + index);
    pairs_out[index] = 200 + index;
    typed_out[index] = 300 + index;
    image[uint2(index, 0)] = 400 + index;
    uint ignored;
    InterlockedAdd(image[uint2(0, 1)], 1, ignored);
    DeviceMemoryBarrierWithGroupSync();
    uint next = (index + 1) & 3, size;
    raw.GetDimensions(size);
    uint passed = BIT(constants.v.y == 22, 0)
        | BIT(raw.Load(8) == 7, 1)
        | BIT(all(pairs[1] == uint2(7, 8)), 2)
        | BIT(typed[3] == 8, 3)
        | BIT(raw_out.Load(next * 4) == 100 + next, 4)
        | BIT(pairs_out[next] == 200 + next, 5)
        | BIT(typed_out[next] == 300 + next, 6)
        | BIT(image[uint2(next, 0)] == 400 + next, 7)
        | BIT(image[uint2(0, 1)] == 4, 8)
        | BIT(all(texels.SampleLevel(nearest, float2(0.5, 0.5), 0) == float4(0, 0, 0, 0)), 9)
        | BIT(size == 16, 10);
    words.Store(4 * index, passed);
}
