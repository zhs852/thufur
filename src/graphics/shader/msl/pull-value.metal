struct PullFormat {
    uint unit, components, bits, kind, flags;
};
struct PullElement {
    device const uchar *buffer;
    PullFormat format;
    uint offset, stride, bytes, instance, minimum;
};
struct PullLayout {
    PullElement elements[32];
    uint count, topology, base_instance;
};

/* `count` is at least one. */
uint thufur_pull_word(device const uchar *p, uint count)
{
    uint value = uint(p[0]);
    if (count > 1u) {
        value |= uint(p[1]) << 8u;
    }
    if (count > 2u) {
        value |= uint(p[2]) << 16u;
    }
    if (count > 3u) {
        value |= uint(p[3]) << 24u;
    }
    return value;
}
/* `words` holds zero past the element's bytes. */
uint thufur_pull_bits(uint4 words, uint offset, uint width)
{
    if (width == 0u || offset >= 128u) {
        return 0u;
    }
    uint index = offset >> 5u, shift = offset & 31u;
    uint value = words[index] >> shift;
    if (shift + width > 32u && index < 3u) {
        value |= words[index + 1u] << (32u - shift);
    }
    return width < 32u ? value & ((1u << width) - 1u) : value;
}
float4 thufur_pull_value(PullElement e, uint vertex_index, uint instance_index)
{
    PullFormat f = e.format;
    if (f.kind == 9u) {
        return as_type<float4>(
            uint4(e.instance != 0u ? instance_index : vertex_index - e.offset,
                  0u, 0u, 0u));
    }
    if (f.unit == 0u) {
        return float4(0.0f, 0.0f, 0.0f, 1.0f);
    }
    if (e.bytes == 0u) {
        return float4(0.0f);
    }
    uint at = e.offset +
              (e.instance != 0u ? instance_index / e.instance : vertex_index) *
                  e.stride;
    /* Read once as four words; per-draw format branches are uniform across
     * vertices. */
    uint4 words = uint4(0u);
    if (at >= e.minimum && ulong(at) + f.unit <= e.bytes) {
        device const uchar *p = e.buffer + ulong(at);
        uint unit = min(f.unit, 16u);
        words.x = thufur_pull_word(p, min(unit, 4u));
        if (unit > 4u) {
            words.y = thufur_pull_word(p + 4, min(unit - 4u, 4u));
        }
        if (unit > 8u) {
            words.z = thufur_pull_word(p + 8, min(unit - 8u, 4u));
        }
        if (unit > 12u) {
            words.w = thufur_pull_word(p + 12, unit - 12u);
        }
    }
    bool integer = f.kind == 5u || f.kind == 7u;
    float4 value =
        float4(0.0f, 0.0f, 0.0f, integer ? as_type<float>(1u) : 1.0f);
    uint packed = words.x;
    if (f.kind == 8u) {
        for (uint lane = 0u; lane < f.components; ++lane) {
            uint mantissa = lane == 2u ? 5u : 6u;
            uint shift = lane == 0u ? 0u : lane == 1u ? 11u : 22u;
            ushort half_bits =
                ushort(((packed >> shift) & ((1u << (mantissa + 5u)) - 1u))
                       << (10u - mantissa));
            value[lane] = float(as_type<half>(half_bits));
        }
        return (f.flags & 2u) != 0u ? value.zyxw : value;
    }
    /* Format is uniform per draw, so width branches are cheap compared to a
     * per-lane loop. */
    uint width = f.bits / 8u * 8u;
    uint4 bits = uint4(f.bits);
    uint4 lanes;
    if (f.kind == 6u || f.kind == 7u) {
        bits = uint4(10u, 10u, 10u, 2u);
        lanes = (uint4(packed) >> uint4(0u, 10u, 20u, 30u)) &
                uint4(1023u, 1023u, 1023u, 3u);
    } else if (width == 32u) {
        lanes = words;
    } else if (width == 16u) {
        lanes =
            uint4(words.x, words.x >> 16u, words.y, words.y >> 16u) & 0xffffu;
    } else if (width == 8u) {
        lanes = (uint4(packed) >> uint4(0u, 8u, 16u, 24u)) & 0xffu;
    } else {
        for (uint lane = 0u; lane < 4u; ++lane) {
            lanes[lane] = thufur_pull_bits(words, lane * width, width);
        }
    }
    float4 decoded;
    if (integer) {
        if ((f.flags & 1u) != 0u && (f.kind == 7u || f.bits < 32u)) {
            lanes = uint4(int4(lanes << (32u - bits)) >> int4(32u - bits));
        }
        decoded = as_type<float4>(lanes);
    } else if (f.kind == 1u) {
        decoded = as_type<float4>(lanes);
    } else if (f.kind == 2u) {
        decoded = float4(as_type<half4>(ushort4(lanes)));
    } else if (f.kind == 4u) {
        int4 signed_lanes = int4(lanes << (32u - bits)) >> int4(32u - bits);
        decoded =
            max(float4(-1.0f),
                float4(signed_lanes) / float4((uint4(1u) << (bits - 1u)) - 1u));
    } else {
        decoded = float4(lanes) / float4((uint4(1u) << bits) - 1u);
    }
    value = select(value, decoded, uint4(0u, 1u, 2u, 3u) < uint4(f.components));
    return (f.flags & 2u) != 0u ? value.zyxw : value;
}
