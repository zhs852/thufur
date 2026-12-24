//! D3D12's binding source. Where a D3D11 stage reads an argument table, a D3D12
//! shader takes the root block and resolves each access in place: a heap offset
//! from a root word, a descriptor the guest wrote in its heap, then a view or a
//! VA through the address space's tables. Guest bytes can change at any time, so
//! every read checks what the descriptor holds, and a mismatch reads as unbound.
use super::textures::{integer_type, load_only, texture_type};
use crate::bytecode::*;
use crate::dx::root::{
    ELEMENT_BITS, ROOT_BLOCK_WORDS, RangeKind, Root, Source, buffer_range, resource_range,
};
use crate::program::Program;
use crate::reflection::ROOT_WORDS_OFFSET;
use std::collections::BTreeSet;
use std::fmt::Write;
use thufur_driver_protocol::dx12::{descriptor, view_class};

pub(super) fn root(p: &Program) -> Option<&Root> {
    p.dx.as_ref().and_then(|b| b.root.as_ref())
}

/// The class a view must have for a declared type: its Metal type and returns.
fn declared_class(p: &Program, slot: usize) -> u32 {
    class_of(p.sampler_types[slot], p.sampler_returns[slot])
}

/// Returns the record `r` if it suits a declared class, as a record for that
/// class; a single layer's descriptor holds a view of each shape.
fn accept(image: u32, class: u32) -> String {
    let wanted = image | class << descriptor::CLASS_SHIFT;
    let single = view_class::single(class).map_or(String::new(), |(single, offset)| {
        format!(
            "if (r.kind == {}u) {{ r.kind = {wanted}u; return in_table(r, {offset}u); }} ",
            image | single << descriptor::CLASS_SHIFT
        )
    });
    format!("{single}return r.kind == {wanted}u ? in_table(r, 0u) : ThufurRecord{{}};")
}

fn class_of(kind: u8, returns: u8) -> u32 {
    let shape = match kind {
        3 | 5 | TEXTURE_CUBE_ARRAY => view_class::ARRAY,
        4 => view_class::VOLUME,
        TEXTURE_2D_MS => view_class::MULTISAMPLE,
        TEXTURE_2D_MS_ARRAY => view_class::MULTISAMPLE_ARRAY,
        _ => view_class::PLANE,
    };
    shape | u32::from(returns) << view_class::RETURNS_SHIFT
}

/// The heap offset of a register's descriptor; `None` for a register the root
/// signature leaves out, which reads as unbound.
fn table_index(root: &Root, kind: RangeKind, id: u32, element: &str) -> Option<String> {
    match root.source(kind, id)? {
        Source::Table { word, offset } => Some(format!("words[{word}] + {offset}u + {element}")),
        // A heap's register is its descriptor's number.
        Source::Heap { .. } => Some(format!("{}u + {element}", root.range(kind, id).lower)),
        _ => None,
    }
}

const COMMON: &str = "
struct ThufurRecord { uint kind, view, bytes, stride; ulong va, counter; };
struct ThufurSamplers { array<sampler, 4096> s; };
struct MetalDXResource { uint flags, elements, shadow, reserved; };
struct MetalDXSampler { uint4 state; float bias; uint addressW, shadow; float minLod, maxLod; uint anisotropy, reserved[2]; float4 border; };
";

/// The typed layouts' codec: an element as little-endian words, decoded to
/// register values, where integers are bits, and encoded under D3D's data
/// conversion rules, where an integer out of a narrower format's range clamps
/// to it.
const CODEC: &str = "
uint thufur_element_bytes(uint layout) { return ((layout >> 8) & 255u) * ((layout >> 16) & 255u); }
float4 thufur_unpack(uint layout, uint4 w) {
    uint encoding = layout & 255u, bytes = (layout >> 8) & 255u, count = (layout >> 16) & 255u;
    uint whole = w.x;
    if (encoding == 5u) return float4(float(whole & 1023u) / 1023.0f, float((whole >> 10) & 1023u) / 1023.0f, float((whole >> 20) & 1023u) / 1023.0f, float(whole >> 30) / 3.0f);
    if (encoding == 6u) return as_type<float4>(uint4(whole & 1023u, (whole >> 10) & 1023u, (whole >> 20) & 1023u, whole >> 30));
    if (encoding == 7u) {
        uint3 m = uint3(whole & 63u, (whole >> 11) & 63u, (whole >> 22) & 31u) << uint3(17u, 17u, 18u);
        uint3 e = uint3((whole >> 6) & 31u, (whole >> 17) & 31u, (whole >> 27) & 31u);
        uint3 f = select(((e + 112u) << 23) | m, m & 0u, e == 0u);
        return float4(as_type<float3>(f), 1.0f);
    }
    if (encoding == 8u) return float4(float((whole >> 16) & 255u), float((whole >> 8) & 255u), float(whole & 255u), float(whole >> 24)) / 255.0f;
    float4 value = float4(0.0f, 0.0f, 0.0f, 1.0f);
    uint4 bits = uint4(0u, 0u, 0u, 1u);
    uint width = bytes * 8u;
    for (uint c = 0u; c < count; ++c) {
        uint bit = c * width;
        uint v = w[bit >> 5] >> (bit & 31u);
        if (width < 32u) v &= (1u << width) - 1u;
        int s = width < 32u ? int(v << (32u - width)) >> (32u - width) : int(v);
        switch (encoding) {
        case 0u: value[c] = bytes == 4u ? as_type<float>(v) : float(as_type<half>(ushort(v))); break;
        case 1u: value[c] = float(v) / float((1u << width) - 1u); break;
        case 2u: value[c] = max(float(s) / float((1u << (width - 1u)) - 1u), -1.0f); break;
        case 3u: bits[c] = v; break;
        default: bits[c] = uint(s); break;
        }
    }
    return encoding >= 3u ? as_type<float4>(bits) : value;
}
uint4 thufur_pack(uint layout, float4 value) {
    uint encoding = layout & 255u, bytes = (layout >> 8) & 255u, count = (layout >> 16) & 255u;
    uint4 bits = as_type<uint4>(value);
    if (encoding == 5u) {
        uint4 n = uint4(saturate(value) * float4(1023.0f, 1023.0f, 1023.0f, 3.0f) + 0.5f);
        return uint4(n.x | n.y << 10 | n.z << 20 | n.w << 30, 0u, 0u, 0u);
    }
    if (encoding == 6u) {
        uint4 n = min(bits, uint4(1023u, 1023u, 1023u, 3u));
        return uint4(n.x | n.y << 10 | n.z << 20 | n.w << 30, 0u, 0u, 0u);
    }
    if (encoding == 7u) {
        uint3 f = as_type<uint3>(max(value.xyz, float3(0.0f)));
        uint3 e = (f >> 23) & 255u;
        uint3 small = select((e - 112u) << uint3(6u, 6u, 5u) | (f >> uint3(17u, 17u, 18u)) & uint3(63u, 63u, 31u), uint3(0u), e < 113u);
        return uint4(small.x | small.y << 11 | small.z << 22, 0u, 0u, 0u);
    }
    if (encoding == 8u) {
        uint4 n = uint4(saturate(value) * 255.0f + 0.5f);
        return uint4(n.z | n.y << 8 | n.x << 16 | n.w << 24, 0u, 0u, 0u);
    }
    uint4 w = uint4(0u);
    uint width = bytes * 8u;
    for (uint c = 0u; c < count; ++c) {
        uint v = 0u;
        switch (encoding) {
        case 0u: v = bytes == 4u ? bits[c] : uint(as_type<ushort>(half(value[c]))); break;
        case 1u: v = uint(saturate(value[c]) * float((1u << width) - 1u) + 0.5f); break;
        case 2u: v = uint(int(rint(clamp(value[c], -1.0f, 1.0f) * float((1u << (width - 1u)) - 1u)))); break;
        case 3u: v = width < 32u ? min(bits[c], (1u << width) - 1u) : bits[c]; break;
        default: {
            int limit = width < 32u ? int((1u << (width - 1u)) - 1u) : 0x7fffffff;
            v = uint(clamp(int(bits[c]), -limit - 1, limit));
            break;
        }
        }
        if (width < 32u) v &= (1u << width) - 1u;
        uint bit = c * width;
        w[bit >> 5] |= v << (bit & 31u);
    }
    return w;
}
/* An integer view's texel as an element's words: 64-bit texels are four
 * 16-bit channels, narrower ones a single channel. */
uint4 thufur_texel_words(uint layout, uint4 t) {
    return thufur_element_bytes(layout) == 8u ? uint4(t.x | t.y << 16, t.z | t.w << 16, 0u, 0u) : uint4(t.x, 0u, 0u, 0u);
}
uint4 thufur_words_texel(uint layout, uint4 w) {
    return thufur_element_bytes(layout) == 8u ? uint4(w.x & 65535u, w.x >> 16, w.y & 65535u, w.y >> 16) : uint4(w.x, 0u, 0u, 0u);
}
";

/// The root block's fields and what reads through them, at the head of both
/// binding structures, which the same bytes back.
const ROOT: &str = "
    device uchar *self_;
    constant ulong *windows;
    constant void *views;
    constant MetalDXResource *view_params;
    constant ThufurSamplers *samplers;
    constant MetalDXSampler *sampler_params;
    device atomic_uint *locks;
    ulong heaps[2];
    uint window_bits, window_count;
    uint view_count, reserved;
    uint words[68];
    device uchar *translate(ulong va) constant {
        uint window = uint(va >> window_bits);
        if (window >= window_count || windows[window] == 0ul) return nullptr;
        return reinterpret_cast<device uchar *>(windows[window] + (va & ((1ul << window_bits) - 1ul)));
    }
    ThufurRecord record(uint heap, uint index) constant {
        ThufurRecord none = {};
        if (heaps[heap] == 0ul) return none;
        device uchar *base = translate(heaps[heap] + ulong(index) * 32ul);
        if (base == nullptr) return none;
        return *reinterpret_cast<device const ThufurRecord *>(base);
    }
    /* A record whose views lie past the table reads as unbound. */
    ThufurRecord in_table(ThufurRecord r, uint offset) constant {
        r.view = addsat(r.view, offset);
        if (r.stride != 0u) r.bytes = addsat(r.bytes, offset);
        return r.view < view_count && (r.stride == 0u || r.bytes < view_count) ? r : ThufurRecord{};
    }
    ulong root_va(uint word) constant { return ulong(words[word]) | ulong(words[word + 1u]) << 32; }
";

/// Decodes an element of a typed buffer SRV from guest memory: the descriptor's
/// view word holds its layout.
const TYPED: &str = "
    float4 typed(ThufurRecord r, uint element) constant {
        if (r.stride == 0u || element >= r.bytes / r.stride) return float4(0.0f);
        device const uchar *p = translate(r.va + ulong(element) * ulong(r.stride));
        if (p == nullptr) return float4(0.0f);
        uint4 w = uint4(0u);
        for (uint b = 0u; b < min(thufur_element_bytes(r.view), 16u); ++b) w[b >> 2] |= uint(p[b]) << (8u * (b & 3u));
        return thufur_unpack(r.view, w);
    }
";

/// Whether a slot is a typed buffer SRV, which reads through its descriptor.
fn typed_slot(p: &Program, slot: usize) -> bool {
    p.code
        .iter()
        .any(|i| i.op == Opcode::BufferLoad && i.operands[2].index() == slot)
}

/// Whether a UAV slot loads and stores, so a descriptor may give it an integer
/// view to read and write a format through that Metal cannot read in place.
pub(super) fn packed(p: &Program, slot: usize) -> bool {
    use crate::dx::{RESOURCE_ATOMIC, RESOURCE_READ, RESOURCE_WRITE};
    root(p).is_some()
        && p.dx.as_ref().is_some_and(|b| {
            let r = &b.resources[slot];
            r.index >= 128
                && r.access & (RESOURCE_READ | RESOURCE_WRITE | RESOURCE_ATOMIC)
                    == RESOURCE_READ | RESOURCE_WRITE
        })
}

/// Encodes an element of a typed buffer UAV into guest memory.
const TYPED_STORE: &str = "
    void typed_store(ThufurRecord r, uint element, float4 value) constant {
        if (r.stride == 0u || element >= r.bytes / r.stride) return;
        device uchar *p = translate(r.va + ulong(element) * ulong(r.stride));
        if (p == nullptr) return;
        uint4 w = thufur_pack(r.view, value);
        for (uint b = 0u; b < min(thufur_element_bytes(r.view), 16u); ++b) p[b] = uchar(w[b >> 2] >> (8u * (b & 3u)));
    }
";

/// Declares the resources a stage table would hold, as members that resolve
/// them.
pub(super) fn resources(p: &Program, root: &Root, text: &mut String) {
    text.push_str(COMMON);
    text.push_str(CODEC);
    let bindings = p.dx.as_ref().unwrap();
    let mut types: BTreeSet<String> = BTreeSet::new();
    // Dynamic indexing replaces the first 128 slots with one array per shape.
    let direct =
        |slot: &usize| bindings.indexed_shapes == 0 || bindings.resources[*slot].index >= 128;
    for slot in (0..bindings.resources.len()).filter(direct) {
        types.insert(texture_type(p, slot as u8));
        if packed(p, slot) {
            types.insert(integer_type(p, slot as u8));
        }
        if !load_only(p, slot as u8) {
            types.insert(coverage_type(p, slot));
        }
    }
    for shape in super::indexing::shapes(p) {
        types.insert(super::indexing::texture_type(shape));
    }
    let types: Vec<_> = types.into_iter().collect();
    for (n, ty) in types.iter().enumerate() {
        writeln!(text, "struct ThufurViews{n} {{ array<{ty}, 1048576> t; }};").unwrap();
    }
    let table = |ty: &str| types.iter().position(|t| t == ty).unwrap();
    text.push_str("struct MetalDXBindings {\n");
    text.push_str(ROOT);
    text.push_str(TYPED);
    for slot in (0..bindings.resources.len()).filter(direct) {
        let binding = &bindings.resources[slot];
        let ty = texture_type(p, slot as u8);
        let (kind, id) = resource_range(u32::from(binding.index));
        let image = if kind == RangeKind::Uav {
            descriptor::UAV_IMAGE
        } else {
            descriptor::SRV_IMAGE
        };
        // A UAV array whose element a register selects takes it as `e`.
        let indexed = binding.access & crate::dx::RESOURCE_INDEXED != 0;
        let (parameter, argument) = if indexed { ("uint e", "e") } else { ("", "") };
        let index = table_index(root, kind, id, if indexed { "e" } else { "0u" });
        let typed = typed_slot(p, slot);
        let accepted = if typed {
            format!(
                "return (r.kind & 255u) == {}u ? r : ThufurRecord{{}};",
                descriptor::SRV_TYPED
            )
        } else {
            accept(image, declared_class(p, slot))
        };
        writeln!(
            text,
            "ThufurRecord r{slot}({parameter}) constant {{ ThufurRecord r = {{}}; {} {accepted} }}",
            index.map_or(String::new(), |index| format!("r = record(0u, {index});")),
        )
        .unwrap();
        if indexed {
            writeln!(
                text,
                "MetalDXResource resource{slot}(uint e) constant {{ ThufurRecord r = r{slot}(e); MetalDXResource none = {{}}; return r.kind == 0u ? none : view_params[r.view]; }}"
            )
            .unwrap();
        }
        if typed {
            writeln!(
                text,
                "float4 typed{slot}(uint element) constant {{ return typed(r{slot}(), element); }}"
            )
            .unwrap();
        }
        let view = if typed {
            format!("return {ty}();")
        } else {
            format!(
                "ThufurRecord r = r{slot}({argument}); if (r.kind == 0u) return {ty}(); return reinterpret_cast<constant ThufurViews{} *>(views)->t[r.view];",
                table(&ty)
            )
        };
        writeln!(text, "{ty} t{slot}({parameter}) constant {{ {view} }}").unwrap();
        if packed(p, slot) {
            let ty = integer_type(p, slot as u8);
            writeln!(
                text,
                "uint layout{slot}({parameter}) constant {{ return r{slot}({argument}).stride; }}\n{ty} integer{slot}({parameter}) constant {{ ThufurRecord r = r{slot}({argument}); if (r.stride == 0u) return {ty}(); return reinterpret_cast<constant ThufurViews{} *>(views)->t[r.bytes]; }}",
                table(&ty)
            )
            .unwrap();
        }
        if !load_only(p, slot as u8) {
            let ty = coverage_type(p, slot);
            writeln!(
                text,
                "{ty} coverage{slot}({parameter}) constant {{ ThufurRecord r = r{slot}({argument}); if (r.kind == 0u) return {ty}(); return reinterpret_cast<constant ThufurViews{} *>(views)->t[r.view]; }}",
                table(&ty)
            )
            .unwrap();
        }
    }
    text.push_str("MetalDXResource resource(uint slot) constant {\nMetalDXResource none = {};\nswitch (slot) {\n");
    for slot in (0..bindings.resources.len()).filter(direct) {
        if typed_slot(p, slot) {
            writeln!(
                text,
                "case {slot}u: {{ ThufurRecord r = r{slot}(); if (r.kind == 0u || r.stride == 0u) return none; MetalDXResource typed = {{1u, r.bytes / r.stride, 0u, 0u}}; return typed; }}"
            )
            .unwrap();
        } else if bindings.resources[slot].access & crate::dx::RESOURCE_INDEXED != 0 {
            writeln!(text, "case {slot}u: return resource{slot}(0u);").unwrap();
        } else {
            writeln!(
                text,
                "case {slot}u: {{ ThufurRecord r = r{slot}(); return r.kind == 0u ? none : view_params[r.view]; }}"
            )
            .unwrap();
        }
    }
    text.push_str("default: return none;\n}\n}\n");
    // A sampler by its range, or by an array's packed range and element.
    writeln!(
        text,
        "ThufurRecord sampler_record(uint index) constant {{\nThufurRecord none = {{}};\nuint range = index >> {ELEMENT_BITS}u, element = range == 0u ? 0u : index & {}u;\nswitch (range == 0u ? index : range - 1u) {{",
        (1u32 << ELEMENT_BITS) - 1
    )
    .unwrap();
    let used = bindings
        .resources
        .iter()
        .fold(0u32, |mask, r| mask | u32::from(r.samplers));
    let ranges = root
        .ranges
        .keys()
        .filter(|(kind, _)| *kind == RangeKind::Sampler);
    let ids: BTreeSet<u32> = (0..16)
        .filter(|s| used & (1 << s) != 0)
        .chain(ranges.map(|&(_, id)| id))
        .collect();
    for sampler in ids {
        if let Some(Source::Static { index }) = root.source(RangeKind::Sampler, sampler) {
            writeln!(
                text,
                "case {sampler}u: {{ if (element != 0u) return none; ThufurRecord r = {{}}; r.kind = {}u; r.view = {index}u; return r; }}",
                descriptor::SAMPLER
            )
            .unwrap();
        } else if let Some(index) = table_index(root, RangeKind::Sampler, sampler, "element") {
            writeln!(text, "case {sampler}u: return record(1u, {index});").unwrap();
        }
    }
    text.push_str("default: return none;\n}\n}\n");
    writeln!(
        text,
        "sampler sampler_at(uint index) constant {{ ThufurRecord r = sampler_record(index); return samplers->s[r.kind == {}u && r.view < 4096u ? r.view : 0u]; }}",
        descriptor::SAMPLER
    )
    .unwrap();
    writeln!(
        text,
        "MetalDXSampler sampler_state(uint slot) constant {{ ThufurRecord r = sampler_record(slot); MetalDXSampler none = {{}}; return r.kind == {}u && r.view < 4096u ? sampler_params[r.view] : none; }}",
        descriptor::SAMPLER
    )
    .unwrap();
    for sampler in (0..16).filter(|s| used & (1 << s) != 0) {
        writeln!(
            text,
            "sampler s{sampler}() constant {{ ThufurRecord r = sampler_record({sampler}u); return samplers->s[r.kind == {}u && r.view < 4096u ? r.view : 0u]; }}",
            descriptor::SAMPLER
        )
        .unwrap();
    }
    indexed_views(p, root, text, &table);
    text.push_str("};\n");
}

/// A function that finds the record of a dynamic index: a range and an element
/// the rewriter packed, or a plain register, which `registers` adds.
fn indexed_record(
    root: &Root,
    text: &mut String,
    name: &str,
    kind: RangeKind,
    registers: impl IntoIterator<Item = u32>,
) {
    writeln!(
        text,
        "ThufurRecord {name}(uint index) constant {{\nuint range = index >> {ELEMENT_BITS}u, element = range == 0u ? 0u : index & {}u;\nuint id = range == 0u ? index : range - 1u;\nswitch (id) {{",
        (1u32 << ELEMENT_BITS) - 1
    )
    .unwrap();
    let ranges = root.ranges.keys().filter(|(each, _)| *each == kind);
    let ids: BTreeSet<u32> = ranges.map(|&(_, id)| id).chain(registers).collect();
    for id in ids {
        if let Some(index) = table_index(root, kind, id, "element") {
            writeln!(text, "case {id}u: return record(0u, {index});").unwrap();
        }
    }
    text.push_str("default: { ThufurRecord none = {}; return none; }\n}\n}\n");
}

/// Dynamic SRV arrays.
fn indexed_views(p: &Program, root: &Root, text: &mut String, table: &dyn Fn(&str) -> usize) {
    let bindings = p.dx.as_ref().unwrap();
    if bindings.indexed_shapes == 0 {
        return;
    }
    let registers = bindings.resources.iter().filter(|r| r.index < 128);
    let registers = registers.map(|r| u32::from(r.index));
    indexed_record(root, text, "indexed_record", RangeKind::Srv, registers);
    for shape in super::indexing::shapes(p) {
        let id = shape.index();
        let ty = super::indexing::texture_type(shape);
        let class = class_of(shape.kind(), shape.returns);
        let accepted = accept(descriptor::SRV_IMAGE, class);
        writeln!(
            text,
            "ThufurRecord indexed_view{id}(uint index) constant {{ ThufurRecord r = indexed_record(index); {accepted} }}\n{ty} indexed{id}(uint index) constant {{ ThufurRecord r = indexed_view{id}(index); if (r.kind == 0u) return {ty}(); return reinterpret_cast<constant ThufurViews{} *>(views)->t[r.view]; }}\nMetalDXResource indexed_resource{id}(uint index) constant {{ ThufurRecord r = indexed_view{id}(index); MetalDXResource none = {{}}; return r.kind != 0u ? view_params[r.view] : none; }}",
            table(&ty)
        )
        .unwrap();
    }
}

fn coverage_type(p: &Program, slot: usize) -> String {
    let kind = match p.sampler_types[slot] {
        3 | 5 | TEXTURE_CUBE_ARRAY => "2d_array",
        4 => "3d",
        _ => "2d",
    };
    format!("texture{kind}<float>")
}

/// Declares buffers as members that resolve their VAs and bounds.
pub(super) fn memory(p: &Program, root: &Root, text: &mut String) {
    let b = p.dx.as_ref().unwrap();
    text.push_str("struct MetalMemoryView { uint elements, words, stride, kind, first, format; };\nstruct MetalMemoryBindings {\n");
    text.push_str(ROOT);
    text.push_str(TYPED);
    text.push_str(TYPED_STORE);
    writeln!(
        text,
        "MetalMemoryView describe(ThufurRecord r, uint wanted) constant {{\nMetalMemoryView view = {{}};\nif (r.kind == 0u || (r.kind & 255u) != wanted) return view;\nview.words = r.bytes / 4u;\nview.stride = (wanted == {} || wanted == {}) ? r.stride : 0u;\nview.elements = view.stride != 0u ? r.bytes / view.stride : wanted == {} && r.stride != 0u ? r.bytes / r.stride : view.words;\nview.kind = view.stride != 0u ? 2u : 1u;\nreturn view;\n}}",
        descriptor::SRV_STRUCTURED,
        descriptor::UAV_STRUCTURED,
        descriptor::UAV_TYPED,
    )
    .unwrap();
    text.push_str("MetalMemoryView root_view(uint words) constant { MetalMemoryView view = {}; view.words = words; view.elements = view.words; view.kind = 1u; return view; }\n");
    let mut views = String::new();
    for (index, (&key, buffer)) in b.buffers.iter().enumerate() {
        let (kind, id) = buffer_range(key);
        let source = root.source(kind, id);
        let wanted = match (kind, buffer.stride != 0, buffer.typed.is_some()) {
            (RangeKind::Cbv, ..) => descriptor::CBV,
            (RangeKind::Srv, true, _) => descriptor::SRV_STRUCTURED,
            (RangeKind::Srv, false, _) => descriptor::SRV_RAW,
            (_, _, true) => descriptor::UAV_TYPED,
            (_, true, _) => descriptor::UAV_STRUCTURED,
            _ => descriptor::UAV_RAW,
        };
        let qualifier = super::memory::buffer_qualifier(key, buffer.coherent);
        // A UAV array whose element a register selects takes it as `e`.
        let (parameter, element) = if buffer.element {
            ("uint e", "e")
        } else {
            ("", "0u")
        };
        let table = table_index(root, kind, id, element);
        let (pointer, view) = match source {
            Some(Source::Table { .. } | Source::Heap { .. }) => {
                let index = table.as_deref().unwrap_or("0u");
                (
                    format!(
                        "ThufurRecord r = record(0u, {index}); if ((r.kind & 255u) != {wanted}u) return nullptr; return reinterpret_cast<{qualifier}device uint *>(translate(r.va));"
                    ),
                    format!("return describe(record(0u, {index}), {wanted}u);"),
                )
            }
            Some(Source::Descriptor { word }) => (
                format!(
                    "return reinterpret_cast<{qualifier}device uint *>(translate(root_va({word}u)));"
                ),
                "return root_view(0x3ffffffcu);".to_owned(),
            ),
            Some(Source::Constants { word }) => (
                format!(
                    "return reinterpret_cast<{qualifier}device uint *>(self_) + {}u + {word}u;",
                    ROOT_WORDS_OFFSET / 4
                ),
                format!("return root_view({}u);", ROOT_BLOCK_WORDS - word),
            ),
            Some(Source::Static { .. }) | None => (
                "return nullptr;".to_owned(),
                "MetalMemoryView none = {}; return none;".to_owned(),
            ),
        };
        writeln!(
            text,
            "{qualifier}device uint *b{key}({parameter}) constant {{ {pointer} }}"
        )
        .unwrap();
        if buffer.element {
            writeln!(
                text,
                "MetalMemoryView view{key}(uint e) constant {{ {view} }}"
            )
            .unwrap();
        } else {
            writeln!(views, "case {index}u: {{ {view} }}").unwrap();
        }
        let parameter = if buffer.element { "uint e, " } else { "" };
        if buffer.typed.is_some() {
            let store = match &table {
                Some(index) => format!("typed_store(record(0u, {index}), element, value);"),
                None => String::new(),
            };
            writeln!(
                text,
                "void store{key}({parameter}uint element, float4 value) constant {{ {store} }}"
            )
            .unwrap();
            let load = match &table {
                Some(index) => format!("return typed(record(0u, {index}), element);"),
                None => "return float4(0.0f);".to_string(),
            };
            writeln!(
                text,
                "float4 load{key}({parameter}uint element) constant {{ {load} }}"
            )
            .unwrap();
        }
        if buffer.counter != crate::dx::Counter::None {
            writeln!(
                text,
                "device atomic_uint *c{key}() constant {{ {} }}",
                match table_index(root, kind, id, "0u") {
                    Some(index) => format!(
                        "ThufurRecord r = record(0u, {index}); return reinterpret_cast<device atomic_uint *>(translate(r.counter));"
                    ),
                    None => "return nullptr;".to_owned(),
                }
            )
            .unwrap();
        }
    }
    writeln!(
        text,
        "MetalMemoryView view(uint index) constant {{\nswitch (index) {{\n{views}default: {{ MetalMemoryView none = {{}}; return none; }}\n}}\n}}"
    )
    .unwrap();
    if p.code.iter().any(|i| i.op == Opcode::ConstantLoadIndexed) {
        indexed_record(root, text, "constant_record", RangeKind::Cbv, []);
    }
    if b.buffers.values().any(|b| b.indexed) {
        indexed_record(root, text, "srv_record", RangeKind::Srv, []);
    }
    text.push_str("};\n");
    if p.code.iter().any(|i| i.op == Opcode::ConstantLoadIndexed) {
        writeln!(
            text,
            "float4 thufur_constant(constant MetalMemoryBindings &memory, uint bank, uint row) {{\nThufurRecord r = memory.constant_record(bank);\nif ((r.kind & 255u) != {}u || row >= r.bytes / 16u) return float4(0.0f);\ndevice const uint *buffer = reinterpret_cast<device const uint *>(memory.translate(r.va));\nif (buffer == nullptr) return float4(0.0f);\nreturn as_type<float4>(uint4(buffer[row * 4u], buffer[row * 4u + 1u], buffer[row * 4u + 2u], buffer[row * 4u + 3u]));\n}}",
            descriptor::CBV
        )
        .unwrap();
    }
    if b.buffers.values().any(|b| b.indexed) {
        writeln!(
            text,
            "float4 thufur_buffer_info(constant MetalMemoryBindings &memory, uint slot) {{\nThufurRecord r = memory.srv_record(slot);\nuint kind = r.kind & 255u;\nreturn as_type<float4>(uint4(kind == {raw}u ? r.bytes : (kind == {structured}u || kind == {typed}u) && r.stride != 0u ? r.bytes / r.stride : 0u));\n}}\nfloat4 thufur_buffer_load(constant MetalMemoryBindings &memory, uint slot, uint element, uint offset, uint stride) {{\nThufurRecord r = memory.srv_record(slot);\nif ((r.kind & 255u) != (stride == 0u ? {raw}u : {structured}u) || stride != 0u && r.stride != stride) return float4(0.0f);\nuint words = r.bytes / 4u;\nulong at = stride == 0u ? ulong(element / 4u) : ulong(element) * ulong(stride / 4u) + ulong(offset / 4u);\ndevice const uint *buffer = reinterpret_cast<device const uint *>(memory.translate(r.va));\nif (buffer == nullptr) return float4(0.0f);\nreturn as_type<float4>(uint4(at < words ? buffer[at] : 0u, at + 1ul < words ? buffer[at + 1ul] : 0u, at + 2ul < words ? buffer[at + 2ul] : 0u, at + 3ul < words ? buffer[at + 3ul] : 0u));\n}}",
            raw = descriptor::SRV_RAW,
            structured = descriptor::SRV_STRUCTURED,
            typed = descriptor::SRV_TYPED,
        )
        .unwrap();
    }
}
