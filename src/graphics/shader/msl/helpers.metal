float4 thufur_sample_position(uint samples, uint index, bool centered)
{
    if (index >= samples || centered || samples <= 1u) {
        return float4(0.0f);
    }
    // Metal's default positions are fixed on programmable-sample devices.
    const short2 positions[] = {
        short2(4, 4),   short2(-4, -4), short2(-2, -6), short2(6, -2),
        short2(-6, 2),  short2(2, 6),   short2(1, -3),  short2(-1, 3),
        short2(5, 1),   short2(-3, -5), short2(-5, 5),  short2(-7, -1),
        short2(3, 7),   short2(7, -7),  short2(1, 1),   short2(-1, -3),
        short2(-3, 2),  short2(4, -1),  short2(-5, -2), short2(2, 5),
        short2(5, 3),   short2(3, -5),  short2(-2, 6),  short2(0, -7),
        short2(-4, -6), short2(-6, 4),  short2(-8, 0),  short2(7, -4),
        short2(6, 7),   short2(-7, -8),
    };
    uint base = samples - 2u;
    return float4(float2(positions[base + index]) / 16.0f, 0.0f, 0.0f);
}

float thufur_depth32(float value, bool ceiling)
{
    if (!(value > 0.0f)) {
        return as_type<float>(0x36800000u);
    }
    if (value >= 1.0f) {
        return 1.0f;
    }
    uint bits = as_type<uint>(value), shift = 150u - ((bits >> 23u) & 255u);
    ulong product = ulong((bits & 0x7fffffu) | 0x800000u) * 0xfffffffful;
    uint word = 0;
    if (shift >= 64u) {
        word = ceiling ? 1u : 0u;
    } else {
        ulong remainder = product & ((1ul << shift) - 1ul);
        word = uint(product >> shift) +
               uint(ceiling ? remainder != 0ul
                            : remainder >= (1ul << (shift - 1u)));
    }
    return thufur_depth32_encode(word);
}

float4 thufur_reconstruct_normal(float4 value, bool enabled)
{
    if (enabled) {
        value.z = sqrt(max(0.0f, 1.0f - dot(value.xy, value.xy)));
    }
    return value;
}

float4 thufur_sample_alpha(float4 value, bool missing)
{
    // Metal preserves missing alpha before programmable border is added.
    if (missing) {
        value.w = 1.0f;
    }
    return value;
}

float thufur_log(float value)
{
    value = abs(value);
    return value == 0.0f ? -MAXFLOAT : log2(value);
}

float4 thufur_nrm(float4 value)
{
    float squared = dot(value.xyz, value.xyz);
    return value * (squared == 0.0f ? MAXFLOAT : rsqrt(squared));
}

float4 thufur_lit(float4 value)
{
    float4 result = float4(1.0f, 0.0f, 0.0f, 1.0f);
    if (value.x > 0.0f) {
        result.y = value.x;
        if (value.y > 0.0f) {
            result.z = pow(value.y, clamp(value.w, -127.9961f, 127.9961f));
        }
    }
    return result;
}

int thufur_address(float value)
{
    if (!(value >= -256.0f && value <= 256.0f)) {
        return 512;
    }
    return int(floor(abs(value) + 0.5f) * sign(value));
}
