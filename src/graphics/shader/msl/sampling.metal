float thufur_texture_lod(float2 dx, float2 dy, float2 extent)
{
    float magnitude = max(max(abs(dx.x), abs(dx.y)), max(abs(dy.x), abs(dy.y)));
    float2 x = magnitude ? dx / magnitude * extent : float2(0.0f);
    float2 y = magnitude ? dy / magnitude * extent : float2(0.0f);
    return log2(magnitude) + 0.5f * log2(max(dot(x, x), dot(y, y)));
}

float4 thufur_query_lod(float3 dx, float3 dy, float scale, uint levels,
                        float bias, float minLod, float maxLod, uint anisotropy)
{
    float magnitude = max(max(max(abs(dx.x), abs(dx.y)), abs(dx.z)),
                          max(max(abs(dy.x), abs(dy.y)), abs(dy.z)));
    dx = magnitude ? dx / magnitude : float3(0.0f);
    dy = magnitude ? dy / magnitude : float3(0.0f);
    float major = sqrt(max(dot(dx, dx), dot(dy, dy)));
    float minor = major;
    if (anisotropy > 1u && major > 0.0f) {
        float area = abs(dx.x * dy.y - dx.y * dy.x);
        minor = max(area / major, major / float(anisotropy));
    }
    float lod = log2(magnitude) + log2(minor) + scale + bias;
    float clamped =
        clamp(max(minLod, min(maxLod, lod)), 0.0f, float(levels - 1u));
    return float4(clamped, lod, 0.0f, 0.0f);
}

/* Widens gradients so they select at least a level, as a clamp does. */
float4 thufur_lod_clamp(float2 dx, float2 dy, float2 size, float low)
{
    float longest = max(length(dx * size), length(dy * size));
    float wanted = pow(2.0f, low);
    if (longest >= wanted) {
        return float4(dx, dy);
    }
    if (longest <= 0.0f) {
        return float4(wanted / size.x, 0.0f, 0.0f, wanted / size.y);
    }
    return float4(dx, dy) * (wanted / longest);
}

float2 thufur_texture_uv(float2 uv, uint4 state)
{
    return float2(state.z == 5 ? abs(uv.x) : uv.x,
                  state.w == 5 ? abs(uv.y) : uv.y);
}

float thufur_texture_axis(float coordinate, uint address)
{
    return address == 1   ? fract(coordinate)
           : address == 2 ? 1.0f - abs(1.0f - 2.0f * fract(coordinate * 0.5f))
           : address == 4 ? clamp(coordinate, -1.0f, 2.0f)
                          : clamp(coordinate, 0.0f, 1.0f);
}

float2 thufur_cube_uv(float3 direction, uint face)
{
    float2 uv = face == 0   ? float2(-direction.z, -direction.y)
                : face == 1 ? float2(direction.z, -direction.y)
                : face == 2 ? float2(direction.x, direction.z)
                : face == 3 ? float2(direction.x, -direction.z)
                : face == 4 ? float2(direction.x, -direction.y)
                            : float2(-direction.x, -direction.y);
    return uv / abs(direction[face / 2]) * 0.5f + 0.5f;
}

float3 thufur_cube_face(float3 direction)
{
    float3 a = abs(direction);
    uint axis = a.z >= a.x && a.z >= a.y ? 2 : a.y >= a.x ? 1 : 0;
    uint face = axis * 2 + (direction[axis] > 0 ? 0 : 1);
    return float3(thufur_cube_uv(direction, face), float(face));
}

uint thufur_cube_base(float index, uint faces)
{
    return 6u * uint(clamp(isnan(index) ? 0.0f : rint(index), 0.0f,
                           float(max(1u, faces / 6u) - 1u)));
}

float4 thufur_image_read(texture2d<float> image, uint2 position, uint level,
                         uint layer)
{
    return image.read(position, level);
}

float4 thufur_image_read(texture2d_array<float> image, uint2 position,
                         uint level, uint layer)
{
    return image.read(position, layer, level);
}

/* An integer view's texel as the bits a register holds. */
template <typename T>
float4 thufur_image_read(texture2d<T> image, uint2 position, uint level,
                         uint layer)
{
    return as_type<float4>(image.read(position, level));
}

template <typename T>
float4 thufur_image_read(texture2d_array<T> image, uint2 position, uint level,
                         uint layer)
{
    return as_type<float4>(image.read(position, layer, level));
}

int thufur_texture_address(int position, int size, uint mode)
{
    if (mode == 1u) {
        return (position % size + size) % size;
    }
    if (mode == 2u) {
        position = (position % (2 * size) + 2 * size) % (2 * size);
        return position >= size ? 2 * size - 1 - position : position;
    }
    if (mode == 5u && position < 0) {
        position = -position - 1;
    }
    return clamp(position, 0, size - 1);
}

template <typename Image>
float4 thufur_texture_read(Image image, int2 position, uint2 extent,
                           uint4 state, float4 border, uint layer = 0)
{
    if ((state.z == 4 && (position.x < 0 || position.x >= int(extent.x))) ||
        (state.w == 4 && (position.y < 0 || position.y >= int(extent.y)))) {
        return border;
    }
    position = int2(thufur_texture_address(position.x, int(extent.x), state.z),
                    thufur_texture_address(position.y, int(extent.y), state.w));
    return thufur_image_read(image, uint2(position), state.x, layer);
}

template <typename Image>
float4 thufur_gather_texels(Image image, float2 uv, uint4 state, float4 border,
                            int2 offset, uint layer = 0, uint component = 0)
{
    uint2 extent(image.get_width(), image.get_height());
    float2 limit = 2.0f + 32.0f / float2(extent);
    for (uint axis = 0; axis < 2; axis++) {
        uint mode = state[axis + 2];
        uv[axis] = mode == 1u   ? fract(uv[axis])
                   : mode == 2u ? 2.0f * fract(uv[axis] * 0.5f)
                                : clamp(uv[axis], -limit[axis], limit[axis]);
    }
    int2 base = int2(floor(uv * float2(extent) - 0.5f)) + offset;
    float4 result;
    for (uint i = 0; i < 4; i++) {
        int2 at = base + int2(i == 1u || i == 2u, i < 2u);
        result[i] = thufur_texture_read(image, at, extent, uint4(0u, state.yzw),
                                        border, layer)[component];
    }
    return result;
}

float thufur_shadow_reference(float reference, uint state)
{
    uint precision = state >> 25u;
    bool signedValue = (precision & 64u) != 0u;
    if (!((state >> 20u) & 15u) || ((state & (1u << 24u)) && !signedValue)) {
        reference = clamp(reference, 0.0f, 1.0f);
    }
    if (precision == 1u) {
        return float(half(reference));
    }
    uint bits = precision & 63u;
    if (bits) {
        float scale = exp2(float(bits - (signedValue ? 1u : 0u))) - 1.0f;
        reference =
            rint(clamp(reference, signedValue ? -1.0f : 0.0f, 1.0f) * scale) /
            scale;
    }
    return state & 65536u ? thufur_depth32(reference, true) : reference;
}

float thufur_shadow_compare(float reference, float depth, uint function)
{
    bool pass = function == 2   ? reference < depth
                : function == 3 ? reference == depth
                : function == 5 ? reference > depth
                : function == 6 ? reference != depth
                : function == 7 ? reference >= depth
                : function == 8 ? true
                : function == 1 ? false
                                : reference <= depth;
    return pass ? 1.0f : 0.0f;
}

float4 thufur_gather_compare(float4 values, float reference, uint state)
{
    reference = thufur_shadow_reference(reference, state);
    for (uint i = 0; i < 4; i++) {
        values[i] =
            thufur_shadow_compare(reference, values[i], (state >> 20u) & 15u);
    }
    return values;
}

template <typename Image>
float4 thufur_shadow_texels(Image image, float2 uv, bool minifying, uint4 state,
                            float4 border, uint minFilter, float reference,
                            uint layer = 0, int2 offset = int2(0))
{
    uint2 extent(image.get_width(state.x), image.get_height(state.x));
    if (any(offset != 0)) {
        for (uint axis = 0; axis < 2; axis++) {
            uint mode = state[axis + 2];
            float limit = 2.0f + 32.0f / float(extent[axis]);
            uv[axis] = mode == 1u   ? fract(uv[axis])
                       : mode == 2u ? 2.0f * fract(uv[axis] * 0.5f)
                                    : clamp(uv[axis], -limit, limit);
        }
    } else {
        uv = thufur_texture_uv(uv, state);
        uv = float2(thufur_texture_axis(uv.x, state.z),
                    thufur_texture_axis(uv.y, state.w));
    }
    bool linear = (minifying ? minFilter & 255u : state.y) != 1u;
    float2 at = uv * float2(extent) - (linear ? 0.5f : 0.0f);
    int2 start = int2(floor(at)) + offset;
    float2 weight = fract(at);
    // Bits 20-23 hold a D3D comparison (0 is legacy LESS_EQUAL); legacy and
    // bit 24 clamp the reference for normalized formats.
    uint function = (minFilter >> 20u) & 15u;
    reference = thufur_shadow_reference(reference, minFilter);
    float values[4];
    for (uint i = 0; i < (linear ? 4u : 1u); i++) {
        float depth = thufur_texture_read(image, start + int2(i & 1, i >> 1),
                                          extent, state, border, layer)
                          .r;
        values[i] = thufur_shadow_compare(reference, depth, function);
    }
    float result = linear ? mix(mix(values[0], values[1], weight.x),
                                mix(values[2], values[3], weight.x), weight.y)
                          : values[0];
    return float4(float3(result), 1.0f);
}

float thufur_cube_tap(texture2d_array<float> image, int2 at, uint2 extent,
                      uint face, uint level, uint function, float reference,
                      bool comparison = true, uint base = 0, uint component = 0)
{
    bool2 outside = (at < 0) | (at >= int2(extent));
    float2 uv = (float2(at) + 0.5f) / float2(extent) * 2.0f - 1.0f;
    float3 direction = face == 0   ? float3(1.0f, -uv.y, -uv.x)
                       : face == 1 ? float3(-1.0f, -uv.y, uv.x)
                       : face == 2 ? float3(uv.x, 1.0f, uv.y)
                       : face == 3 ? float3(uv.x, -1.0f, -uv.y)
                       : face == 4 ? float3(uv.x, -uv.y, 1.0f)
                                   : float3(-uv.x, -uv.y, -1.0f);
    if (all(outside)) {
        // The missing corner tap shares its weight equally across three faces.
        float3 corner = select(float3(-1.0f), float3(1.0f), direction > 0.0f);
        float result = 0.0f;
        for (uint axis = 0; axis < 3; axis++) {
            uint next = axis * 2 + (corner[axis] > 0.0f ? 0 : 1);
            uint2 pos =
                uint2(clamp(int2(thufur_cube_uv(corner, next) * float2(extent)),
                            int2(0), int2(extent) - 1));
            float value = image.read(pos, base + next, level)[component];
            result += comparison
                          ? thufur_shadow_compare(reference, value, function)
                          : value;
        }
        return result / 3.0f;
    }
    if (any(outside)) {
        float3 next = thufur_cube_face(direction);
        at = clamp(int2(next.xy * float2(extent)), int2(0), int2(extent) - 1);
        face = uint(next.z);
    }
    float value = image.read(uint2(at), base + face, level)[component];
    return comparison ? thufur_shadow_compare(reference, value, function)
                      : value;
}

template <uint Component = 0>
float4 thufur_gather_cube(texture2d_array<float> image, sampler sampling,
                          float3 direction, uint layer = 0, uint function = 0,
                          float reference = 0.0f, bool comparison = false)
{
    float3 face = thufur_cube_face(direction);
    uint2 extent(image.get_width(), image.get_height());
    int2 base = int2(floor(face.xy * float2(extent) - 0.5f));
    if (all(base >= 0) && all(base + 1 < int2(extent))) {
        uint at = layer + uint(face.z);
        float4 result =
            Component == 0
                ? image.gather(sampling, face.xy, at, int2(0), component::x)
            : Component == 1
                ? image.gather(sampling, face.xy, at, int2(0), component::y)
            : Component == 2
                ? image.gather(sampling, face.xy, at, int2(0), component::z)
                : image.gather(sampling, face.xy, at, int2(0), component::w);
        if (comparison) {
            for (uint i = 0; i < 4; i++) {
                result[i] =
                    thufur_shadow_compare(reference, result[i], function);
            }
        }
        return result;
    }
    float4 result;
    for (uint i = 0; i < 4; i++) {
        result[i] =
            thufur_cube_tap(image, base + int2(i == 1u || i == 2u, i < 2u),
                            extent, uint(face.z), 0u, function, reference,
                            comparison, layer, Component);
    }
    return result;
}

float4 thufur_shadow_texels(texture2d_array<float> image, float3 direction,
                            bool minifying, uint4 state, float4 border,
                            uint minFilter, float reference, uint layer = 0,
                            int2 offset = int2(0))
{
    float3 face = thufur_cube_face(direction);
    uint2 extent(image.get_width(state.x), image.get_height(state.x));
    bool linear = (minifying ? minFilter & 255u : state.y) != 1u;
    float2 at = face.xy * float2(extent) - (linear ? 0.5f : 0.0f);
    int2 start = int2(floor(at));
    if (!linear) {
        start = clamp(start, int2(0), int2(extent) - 1);
    }
    float values[4];
    reference = thufur_shadow_reference(reference, minFilter);
    for (uint i = 0; i < (linear ? 4u : 1u); i++) {
        values[i] = thufur_cube_tap(
            image, start + int2(i & 1, i >> 1), extent, uint(face.z), state.x,
            (minFilter >> 20u) & 15u, reference, true, layer);
    }
    float2 weight = fract(at);
    float result = linear ? mix(mix(values[0], values[1], weight.x),
                                mix(values[2], values[3], weight.x), weight.y)
                          : values[0];
    return float4(float3(result), 1.0f);
}

template <typename Image, typename Coordinates>
float4 thufur_shadow_level(Image image, Coordinates uv, float lod, uint4 state,
                           float4 border, uint minFilter, float reference,
                           bool minifying, float2 lodClamp, uint layer = 0,
                           int2 offset = int2(0))
{
    lod = max(lodClamp.x, min(lodClamp.y, lod));
    if ((minFilter >> 20u) & 15u) {
        minifying = lod > 0.0f;
    }
    uint mip = (minFilter >> 17u) & 3u;
    float selected = mip ? clamp(max(lod, float(state.x)), 0.0f,
                                 float(image.get_num_mip_levels() - 1))
                         : 0.0f;
    state.x = uint(floor(selected + (mip == 1 ? 0.5f : 0.0f)));
    float4 lower = thufur_shadow_texels(image, uv, minifying, state, border,
                                        minFilter, reference, layer, offset);
    if (mip != 2 || fract(selected) == 0.0f) {
        return lower;
    }
    state.x++;
    return mix(lower,
               thufur_shadow_texels(image, uv, minifying, state, border,
                                    minFilter, reference, layer, offset),
               fract(selected));
}

// A depth format compares in hardware where its sampler's state has a Metal
// equivalent; the reference keeps the format's precision either way.
float4 thufur_shadow_compared(depth2d<float> compared, sampler sampling,
                              bool hardware, texture2d<float> image, float2 uv,
                              float lod, uint4 state, float4 border,
                              uint minFilter, float reference, bool minifying,
                              float2 lodClamp)
{
    if (hardware) {
        float passed = compared.sample_compare(
            sampling, uv, thufur_shadow_reference(reference, minFilter),
            level(0.0f));
        return float4(float3(passed), 1.0f);
    }
    return thufur_shadow_level(image, uv, lod, state, border, minFilter,
                               reference, minifying, lodClamp);
}

float4 thufur_mip_mag(texture2d<float> image, float2 uv, float lod, uint4 state,
                      float4 sampled, float4 border)
{
    // MAXMIPLEVEL does not change the original min/mag decision.
    if (!state.x || lod > 0.0f) {
        return sampled;
    }
    uint2 extent(image.get_width(state.x), image.get_height(state.x));
    uv = float2(thufur_texture_axis(uv.x, state.z),
                thufur_texture_axis(uv.y, state.w));
    float2 at = uv * float2(extent);
    if (state.y == 1) {
        return thufur_texture_read(image, int2(floor(at)), extent, state,
                                   border);
    }
    at -= 0.5f;
    int2 start = int2(floor(at));
    float2 weight = fract(at);
    float4 colors[4];
    for (uint i = 0; i < 4; i++) {
        int2 position = start + int2(i & 1, i >> 1);
        colors[i] = thufur_texture_read(image, position, extent, state, border);
    }
    return mix(mix(colors[0], colors[1], weight.x),
               mix(colors[2], colors[3], weight.x), weight.y);
}

/* D3D12's non-normalized coordinates as normalized ones: snapped down to
 * eight subtexel bits and centered in that step, so the division cannot carry
 * a coordinate onto the next texel. */
float2 thufur_unnormalized(texture2d<float> image, float2 uv, uint filter)
{
    if ((filter & 0x10000000u) == 0u) {
        return uv;
    }
    float2 extent(image.get_width(), image.get_height());
    return (floor(uv * 256.0f) + 0.5f) / (256.0f * extent);
}

bool thufur_border_enabled(uint4 state, float4 border)
{
    /* Bits, since an integer border's small values are float denormals. */
    return (state.z == 4 || state.w == 4) && any(as_type<uint4>(border) != 0u);
}

// Keep dynamic filtering branches shared when a shader samples many resources.
__attribute__((noinline)) float4 thufur_sample_level(texture2d<float> texture,
                                                     sampler sampling,
                                                     texture2d<float> coverage,
                                                     float2 uv, float lod,
                                                     uint4 state, float4 border)
{
    uv = thufur_texture_uv(uv, state);
    float selected = state.x ? max(lod, float(state.x)) : lod;
    float4 sampled = texture.sample(sampling, uv, level(selected));
    if (thufur_border_enabled(state, border)) {
        sampled +=
            border * (1.0f - coverage.sample(sampling, uv, level(selected)).r);
    }
    return thufur_mip_mag(texture, uv, lod, state, sampled, border);
}

float3 thufur_nd_uv(texture3d<float> image, float3 uv, uint4 state, uint w)
{
    return float3(state.z == 5 ? abs(uv.x) : uv.x,
                  state.w == 5 ? abs(uv.y) : uv.y, w == 5 ? abs(uv.z) : uv.z);
}

float4 thufur_array_mag(texture2d_array<float> image, float3 face, float lod,
                        uint4 state, float4 sampled, float4 border)
{
    if (!state.x || lod > 0) {
        return sampled;
    }
    uint2 extent(image.get_width(state.x), image.get_height(state.x));
    float2 at = face.xy * float2(extent) - (state.y == 1 ? 0.0f : 0.5f);
    int2 start = int2(floor(at));
    float2 weight = fract(at);
    float4 colors[4];
    for (uint i = 0; i < (state.y == 1 ? 1u : 4u); i++) {
        int2 pos = start + int2(i & 1, i >> 1);
        bool outside =
            (state.z == 4 && (pos.x < 0 || pos.x >= int(extent.x))) ||
            (state.w == 4 && (pos.y < 0 || pos.y >= int(extent.y)));
        pos = select(clamp(pos, int2(0), int2(extent) - 1),
                     (pos + int2(extent)) % int2(extent), uint2(state.zw) == 1);
        colors[i] =
            outside ? border : image.read(uint2(pos), uint(face.z), state.x);
    }
    return state.y == 1 ? colors[0]
                        : mix(mix(colors[0], colors[1], weight.x),
                              mix(colors[2], colors[3], weight.x), weight.y);
}

float3 thufur_array_uv(texture2d_array<float> image, float3 uv, uint4 state)
{
    float layer = isnan(uv.z) ? 0.0f : rint(uv.z);
    return float3(thufur_texture_uv(uv.xy, state),
                  clamp(layer, 0.0f, float(image.get_array_size() - 1)));
}

float4 thufur_sample_level_array(texture2d_array<float> texture,
                                 sampler sampling,
                                 texture2d_array<float> coverage, float3 uv,
                                 float lod, uint4 state, float4 border)
{
    uv = thufur_array_uv(texture, uv, state);
    float selected = state.x ? max(lod, float(state.x)) : lod;
    float4 sampled =
        texture.sample(sampling, uv.xy, uint(uv.z), level(selected));
    if (thufur_border_enabled(state, border)) {
        sampled +=
            border *
            (1.0f -
             coverage.sample(sampling, uv.xy, uint(uv.z), level(selected)).r);
    }
    return thufur_array_mag(texture, uv, lod, state, sampled, border);
}

float4 thufur_sample_level_nd(texture2d_array<float> texture, sampler sampling,
                              texture2d_array<float> coverage, float3 uv,
                              float lod, uint4 state, float4 border, uint w,
                              uint layer = 0)
{
    float3 face = thufur_cube_face(uv);
    face.z += layer;
    float selected = state.x ? max(lod, float(state.x)) : lod;
    float4 sampled =
        texture.sample(sampling, face.xy, uint(face.z), level(selected));
    if (thufur_border_enabled(state, border)) {
        sampled += border * (1.0f - coverage
                                        .sample(sampling, face.xy, uint(face.z),
                                                level(selected))
                                        .r);
    }
    return thufur_array_mag(texture, face, lod, state, sampled, border);
}

float4 thufur_nd_mag(texture3d<float> image, float3 uv, float lod, uint4 state,
                     float4 sampled, float4 border, uint w)
{
    if (!state.x || lod > 0) {
        return sampled;
    }
    uint3 extent(image.get_width(state.x), image.get_height(state.x),
                 image.get_depth(state.x));
    uint3 address(state.z, state.w, w);
    uv = float3(thufur_texture_axis(uv.x, address.x),
                thufur_texture_axis(uv.y, address.y),
                thufur_texture_axis(uv.z, address.z));
    float3 at = uv * float3(extent) - (state.y == 1 ? 0.0f : 0.5f);
    int3 start = int3(floor(at));
    float3 weight = fract(at);
    float4 result(0.0f);
    for (uint i = 0; i < (state.y == 1 ? 1u : 8u); i++) {
        int3 delta(i & 1, (i >> 1) & 1, i >> 2), pos = start + delta;
        bool outside =
            any((address == 4) & ((pos < 0) | (pos >= int3(extent))));
        pos = select(clamp(pos, int3(0), int3(extent) - 1),
                     (pos + int3(extent)) % int3(extent), address == 1);
        float4 value = outside ? border : image.read(uint3(pos), state.x);
        float3 factor = select(1.0f - weight, weight, delta != 0);
        result +=
            value * (state.y == 1 ? 1.0f : factor.x * factor.y * factor.z);
    }
    return result;
}

bool thufur_nd_border(texture3d<float> image, uint4 state, uint w)
{
    return state.z == 4 || state.w == 4 || w == 4;
}

template <typename Image>
float4 thufur_sample_level_nd(Image texture, sampler sampling, Image coverage,
                              float3 uv, float lod, uint4 state, float4 border,
                              uint w)
{
    uv = thufur_nd_uv(texture, uv, state, w);
    float selected = state.x ? max(lod, float(state.x)) : lod;
    float4 sampled = texture.sample(sampling, uv, level(selected));
    if (thufur_nd_border(texture, state, w) && any(border != 0.0f)) {
        sampled +=
            border * (1.0f - coverage.sample(sampling, uv, level(selected)).r);
    }
    return thufur_nd_mag(texture, uv, lod, state, sampled, border, w);
}

float2 thufur_texture_gradient(float2 uv, uint4 state)
{
    return float2(state.z == 5 && uv.x < 0.0f ? -1.0f : 1.0f,
                  state.w == 5 && uv.y < 0.0f ? -1.0f : 1.0f);
}

float4 thufur_biased_gradients(float2 dx, float2 dy, float biasValue)
{
    float magnitude = max(max(abs(dx.x), abs(dx.y)), max(abs(dy.x), abs(dy.y)));
    if (magnitude == 0.0f) {
        return float4(0.0f);
    }
    // Bound the scaled footprint; tiny gradients can offset a large bias.
    float scale = exp2(clamp(log2(magnitude) + biasValue, -64.0f, 16.0f));
    return float4(dx / magnitude, dy / magnitude) * scale;
}

float4 thufur_sample_gradient(texture2d<float> texture, sampler sampling,
                              texture2d<float> coverage, float2 uv, float2 dx,
                              float2 dy, float biasValue, uint4 state,
                              float4 border)
{
    float2 extent(texture.get_width(), texture.get_height());
    float lod = thufur_texture_lod(dx, dy, extent) + biasValue;
    float4 gradients = thufur_biased_gradients(dx, dy, biasValue);
    float2 reflection = thufur_texture_gradient(uv, state);
    gradient2d footprint(gradients.xy * reflection, gradients.zw * reflection);
    uv = thufur_texture_uv(uv, state);
    float4 sampled = texture.sample(sampling, uv, footprint);
    if (thufur_border_enabled(state, border)) {
        sampled += border * (1.0f - coverage.sample(sampling, uv, footprint).r);
    }
    return thufur_mip_mag(texture, uv, lod, state, sampled, border);
}

/* Faster than passing the same derivatives in. */
float4 thufur_sample_implicit(texture2d<float> texture, sampler sampling,
                              texture2d<float> coverage, float2 uv, float2 dx,
                              float2 dy, float biasValue, uint4 state,
                              float4 border)
{
    if (biasValue != 0.0f || state.x || state.z == 5 || state.w == 5) {
        return thufur_sample_gradient(texture, sampling, coverage, uv, dx, dy,
                                      biasValue, state, border);
    }
    float4 sampled = texture.sample(sampling, uv);
    if (thufur_border_enabled(state, border)) {
        sampled += border * (1.0f - coverage.sample(sampling, uv).r);
    }
    return sampled;
}

template <typename Image>
float4 thufur_shadow_gradient(Image image, float2 uv, float2 dx, float2 dy,
                              float biasValue, uint4 state, float4 border,
                              uint minFilter, float reference, float2 lodClamp,
                              uint layer = 0)
{
    float lod = thufur_texture_lod(
                    dx, dy, float2(image.get_width(), image.get_height())) +
                biasValue;
    uint count = 1;
    float2 axis(0.0f);
    bool minifying = lod > 0.0f;
    if ((minFilter & 255u) == 3u && minifying) {
        float4 gradients = thufur_biased_gradients(dx, dy, biasValue);
        float2 extent(image.get_width(), image.get_height());
        float2 x = gradients.xy * extent, y = gradients.zw * extent;
        float major = max(length(x), length(y));
        float minor = major > 0.0f ? abs(x.x * y.y - x.y * y.x) / major : 0.0f;
        count = uint(clamp(ceil(major / max(minor, 1.0f)), 1.0f,
                           float(max((minFilter >> 8u) & 255u, 1u))));
        axis = dot(x, x) >= dot(y, y) ? gradients.xy : gradients.zw;
        // Each tap covers only its share of the footprint. Keep the original
        // min/mag decision even when the per-tap LOD reaches magnification.
        lod -= log2(float(count));
    }
    if (((minFilter >> 20u) & 15u) &&
        max(lodClamp.x, min(lodClamp.y, lod)) <= 0.0f) {
        count = 1;
        axis = float2(0.0f);
    }
    float4 result(0.0f);
    for (uint i = 0; i < count; i++) {
        float offset = (float(i) + 0.5f) / float(count) - 0.5f;
        result += thufur_shadow_level(image, uv + axis * offset, lod, state,
                                      border, minFilter, reference, minifying,
                                      lodClamp, layer);
    }
    return result / float(count);
}

float3 thufur_nd_gradient(texture3d<float> image, float3 uv, uint4 state,
                          uint w)
{
    return float3(state.z == 5 && uv.x < 0 ? -1.0f : 1.0f,
                  state.w == 5 && uv.y < 0 ? -1.0f : 1.0f,
                  w == 5 && uv.z < 0 ? -1.0f : 1.0f);
}
gradient3d thufur_footprint(texture3d<float> image, float3 dx, float3 dy)
{
    return gradient3d(dx, dy);
}
float thufur_nd_lod(texture3d<float> image, float3 uv, float3 dx, float3 dy)
{
    float3 extent(image.get_width(), image.get_height(), image.get_depth());
    return 0.5f * log2(max(dot(dx * extent, dx * extent),
                           dot(dy * extent, dy * extent)));
}
float2 thufur_cube_gradient(float3 uv, float3 derivative, uint face)
{
    uint axis = face / 2;
    // The caller supplies a unit-major direction and bounded derivatives.
    float3 d = derivative - uv * (derivative[axis] * sign(uv[axis]));
    float2 projected = face == 0   ? float2(-d.z, -d.y)
                       : face == 1 ? float2(d.z, -d.y)
                       : face == 2 ? float2(d.x, d.z)
                       : face == 3 ? float2(d.x, -d.z)
                       : face == 4 ? float2(d.x, -d.y)
                                   : float2(-d.x, -d.y);
    return projected * 0.5f;
}

float4 thufur_shadow_gradient(texture2d_array<float> image, float3 uv,
                              float3 dx, float3 dy, float biasValue,
                              uint4 state, float4 border, uint minFilter,
                              float reference, float2 lodClamp, uint layer = 0)
{
    float3 direction = uv;
    float3 face = thufur_cube_face(uv);
    float major = max(max(abs(uv.x), abs(uv.y)), abs(uv.z));
    float magnitude = max(max(max(abs(dx.x), abs(dx.y)), abs(dx.z)),
                          max(max(abs(dy.x), abs(dy.y)), abs(dy.z)));
    uv /= major;
    dx = magnitude ? dx / magnitude : float3(0.0f);
    dy = magnitude ? dy / magnitude : float3(0.0f);
    float2 x = thufur_cube_gradient(uv, dx, uint(face.z));
    float2 y = thufur_cube_gradient(uv, dy, uint(face.z));
    float lod = thufur_texture_lod(x, y, float2(image.get_width())) +
                biasValue + log2(magnitude) - log2(major);
    // Cube anisotropy may use the specified trilinear footprint.
    return thufur_shadow_level(image, direction, lod, state, border, minFilter,
                               reference, lod > 0.0f, lodClamp, layer);
}
float4 thufur_sample_gradient_array(texture2d_array<float> texture,
                                    sampler sampling,
                                    texture2d_array<float> coverage, float3 uv,
                                    float3 dx, float3 dy, float biasValue,
                                    uint4 state, float4 border)
{
    float lod =
        thufur_texture_lod(dx.xy, dy.xy,
                           float2(texture.get_width(), texture.get_height())) +
        biasValue;
    float4 gradients = thufur_biased_gradients(dx.xy, dy.xy, biasValue);
    float2 reflection = thufur_texture_gradient(uv.xy, state);
    gradient2d footprint(gradients.xy * reflection, gradients.zw * reflection);
    uv = thufur_array_uv(texture, uv, state);
    float4 sampled = texture.sample(sampling, uv.xy, uint(uv.z), footprint);
    if (thufur_border_enabled(state, border)) {
        sampled +=
            border *
            (1.0f - coverage.sample(sampling, uv.xy, uint(uv.z), footprint).r);
    }
    return thufur_array_mag(texture, uv, lod, state, sampled, border);
}

float4 thufur_sample_gradient_nd(texture2d_array<float> texture,
                                 sampler sampling,
                                 texture2d_array<float> coverage, float3 uv,
                                 float3 dx, float3 dy, float biasValue,
                                 uint4 state, float4 border, uint w,
                                 uint layer = 0)
{
    float3 face = thufur_cube_face(uv);
    float major = max(max(abs(uv.x), abs(uv.y)), abs(uv.z));
    float magnitude = max(max(max(abs(dx.x), abs(dx.y)), abs(dx.z)),
                          max(max(abs(dy.x), abs(dy.y)), abs(dy.z)));
    uv /= major;
    dx = magnitude ? dx / magnitude : float3(0.0f);
    dy = magnitude ? dy / magnitude : float3(0.0f);
    biasValue += log2(magnitude) - log2(major);
    float2 x = thufur_cube_gradient(uv, dx, uint(face.z));
    float2 y = thufur_cube_gradient(uv, dy, uint(face.z));
    float lod =
        thufur_texture_lod(x, y, float2(texture.get_width())) + biasValue;
    magnitude = max(max(abs(x.x), abs(x.y)), max(abs(y.x), abs(y.y)));
    float scale =
        magnitude ? exp2(clamp(log2(magnitude) + biasValue, -64.0f, 16.0f)) /
                        magnitude
                  : 0.0f;
    auto footprint = gradient2d(x * scale, y * scale);
    face.z += layer;
    float4 sampled = texture.sample(sampling, face.xy, uint(face.z), footprint);
    if (thufur_border_enabled(state, border)) {
        sampled +=
            border *
            (1.0f -
             coverage.sample(sampling, face.xy, uint(face.z), footprint).r);
    }
    return thufur_array_mag(texture, face, lod, state, sampled, border);
}
template <typename Image>
float4 thufur_sample_gradient_nd(Image texture, sampler sampling,
                                 Image coverage, float3 uv, float3 dx,
                                 float3 dy, float biasValue, uint4 state,
                                 float4 border, uint w)
{
    float magnitude = max(max(max(abs(dx.x), abs(dx.y)), abs(dx.z)),
                          max(max(abs(dy.x), abs(dy.y)), abs(dy.z)));
    dx = magnitude ? dx / magnitude : float3(0.0f);
    dy = magnitude ? dy / magnitude : float3(0.0f);
    biasValue += log2(magnitude);
    float lod = thufur_nd_lod(texture, uv, dx, dy) + biasValue;
    float scale = exp2(clamp(biasValue, -64.0f, 16.0f));
    float3 reflected = thufur_nd_gradient(texture, uv, state, w);
    auto footprint = thufur_footprint(texture, dx * scale * reflected,
                                      dy * scale * reflected);
    uv = thufur_nd_uv(texture, uv, state, w);
    float4 sampled = texture.sample(sampling, uv, footprint);
    if (thufur_nd_border(texture, state, w) && any(border != 0.0f)) {
        sampled += border * (1.0f - coverage.sample(sampling, uv, footprint).r);
    }
    return thufur_nd_mag(texture, uv, lod, state, sampled, border, w);
}
