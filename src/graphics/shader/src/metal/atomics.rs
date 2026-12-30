//! Buffer and shared atomics preserve scalar return values without adding fences.
use super::memory::memory;
use crate::{bytecode::*, program::Program};
use std::fmt::Write;

pub(super) fn counter(p: &Program, i: Instruction) -> Result<String, Error> {
    let key = i.operands[1].index() as u32;
    let index =
        p.dx.as_ref()
            .and_then(|b| b.buffers.keys().position(|k| *k == key))
            .ok_or_else(super::failure)?;
    let allocate = i.op == Opcode::CounterAllocate;
    let operation = if allocate { "add" } else { "sub" };
    let offset = if allocate { "" } else { " - 1u" };
    Ok(format!(
        "as_type<float4>(uint4({view}.words != 0u ? atomic_fetch_{operation}_explicit(thufur_memory.c{key}{call}, 1u, memory_order_relaxed){offset} : 0u))",
        view = super::memory::view(p, index),
        call = if super::heap::root(p).is_some() {
            "()"
        } else {
            ""
        },
    ))
}

pub(super) fn operation(
    p: &Program,
    i: Instruction,
    at: usize,
    text: &mut String,
) -> Result<String, Error> {
    use Opcode::*;
    let resource = i.operands[1];
    if resource.kind() == 10 {
        return super::uav::atomic(p, i, at, text);
    }
    let m = super::memory::memory_at(p, resource, at, text)?;
    let shared = resource.kind() == SHARED;
    let signed = matches!(i.op, AtomicIMin | AtomicIMax);
    let scalar = if signed { "int" } else { "uint" };
    let space = if shared { "threadgroup" } else { "device" };
    let input = format!("as_type<uint4>(s{at}_2)");
    let typed = p.dx.as_ref().is_some_and(|b| {
        b.buffers
            .get(&(resource.index() as u32))
            .is_some_and(|b| b.typed.is_some())
    });
    let address = if typed {
        format!("ulong({input}.x)")
    } else if m.stride == 0 {
        format!("ulong({input}.x / 4u)")
    } else {
        format!(
            "(ulong({input}.x) * {}ul + ulong({input}.y / 4u))",
            m.stride / 4
        )
    };
    let guard = if m.stride == 0 {
        String::new()
    } else {
        format!("{input}.x < {} && ", m.elements)
    };
    let pointer = format!(
        "reinterpret_cast<{space} atomic_{scalar} *>({} + {address})",
        m.pointer
    );
    let value = format!("as_type<{scalar}4>(s{at}_3).x");
    let result = format!("thufur_atomic{at}");
    writeln!(
        text,
        "{scalar} {result} = 0;\nif ({guard}{address} < {}) {{",
        m.words
    )
    .unwrap();
    if i.op == AtomicCompareExchange {
        writeln!(text, "{result} = {value};\nwhile (!atomic_compare_exchange_weak_explicit({pointer}, &{result}, as_type<uint4>(s{at}_4).x, memory_order_relaxed, memory_order_relaxed) && {result} == {value}) {{}}\n").unwrap();
    } else {
        let operation = match i.op {
            AtomicAdd => "fetch_add",
            AtomicAnd => "fetch_and",
            AtomicOr => "fetch_or",
            AtomicXor => "fetch_xor",
            AtomicExchange => "exchange",
            AtomicIMin | AtomicUMin => "fetch_min",
            AtomicIMax | AtomicUMax => "fetch_max",
            _ => unreachable!(),
        };
        writeln!(
            text,
            "{result} = atomic_{operation}_explicit({pointer}, {value}, memory_order_relaxed);"
        )
        .unwrap();
    }
    text.push_str("}\n");
    Ok(format!("as_type<float4>(uint4(as_type<uint>({result})))"))
}

pub(super) const OP64: &str = "
ulong thufur_op64(uint operation, ulong a, ulong b, ulong compare) {
    switch (operation) {
    case 0u: return a + b;
    case 1u: return a & b;
    case 2u: return a | b;
    case 3u: return a ^ b;
    case 4u: return as_type<ulong>(min(as_type<long>(a), as_type<long>(b)));
    case 5u: return as_type<ulong>(max(as_type<long>(a), as_type<long>(b)));
    case 6u: return min(a, b);
    case 7u: return max(a, b);
    case 8u: return b;
    default: return a == compare ? b : a;
    }
}
";

pub(super) fn wide_atomics(p: &Program) -> bool {
    p.code
        .iter()
        .any(|i| matches!(i.op, Opcode::WideAtomic | Opcode::WideAtomicCompareExchange))
}

pub(super) const GROUP_LOCKS: u32 = 32;

pub(super) fn wide_shared(p: &Program) -> bool {
    p.code.iter().any(|i| {
        matches!(i.op, Opcode::WideAtomic | Opcode::WideAtomicCompareExchange)
            && i.operands[1].kind() == SHARED
    })
}

/// A 64-bit atomic, which Metal has no instruction for: a lock its words hash
/// to serializes it with every other one on them. One lane of a SIMD group at
/// a time takes a lock and finishes, since lanes spinning on a lock another
/// lane of their own group holds would keep that lane from running on.
pub(super) fn wide(
    p: &Program,
    i: Instruction,
    at: usize,
    text: &mut String,
) -> Result<String, Error> {
    super::heap::root(p).ok_or_else(super::failure)?;
    let resource = i.operands[1];
    let input = format!("as_type<uint4>(s{at}_2)");
    let fence = |flags: &str, scope: &str| {
        format!("atomic_thread_fence({flags}, memory_order_seq_cst, thread_scope_{scope});")
    };
    let (guard, lock, fence, read, write) = if resource.kind() == 10 {
        let index = resource.index();
        if !super::heap::packed(p, index) {
            return Err(super::failure());
        }
        // The descriptor's integer view reads and writes the texels in place.
        let (guard, coordinates) = super::uav::address(p, index, at, 2, "");
        let integer = super::bindings::member(p, &format!("integer{index}"));
        let layout = super::bindings::member(p, &format!("layout{index}"));
        (
            format!("{guard} && {layout} != 0u && thufur_element_bytes({layout}) == 8u"),
            format!("thufur_dx.locks + ({input}.x * 73856093u ^ {input}.y * 19349663u) % 4096u"),
            fence("mem_flags::mem_device | mem_flags::mem_texture", "device"),
            format!("thufur_texel_words({layout}, {integer}.read({coordinates})).xy"),
            format!(
                "{integer}.write(thufur_words_texel({layout}, uint4(thufur_new{at}, 0u, 0u)), {coordinates}); {integer}.fence();"
            ),
        )
    } else {
        let m = memory(p, resource)?;
        let shared = resource.kind() == SHARED;
        let typed = !shared
            && p.dx.as_ref().is_some_and(|b| {
                b.buffers
                    .get(&(resource.index() as u32))
                    .is_some_and(|b| b.typed.is_some())
            });
        let (address, guard) = if typed {
            // An element is two words, as the view's format must have them.
            (
                format!("ulong({input}.x) * 2ul"),
                format!(
                    "{input}.x < {elements} && {elements} * 2u == {words} && ",
                    elements = m.elements,
                    words = m.words
                ),
            )
        } else if m.stride == 0 {
            (format!("ulong({input}.x / 4u)"), String::new())
        } else {
            (
                format!(
                    "(ulong({input}.x) * {}ul + ulong({input}.y / 4u))",
                    m.stride / 4
                ),
                format!("{input}.x < {} && ", m.elements),
            )
        };
        let space = if shared { "threadgroup" } else { "device" };
        let pair = format!(
            "reinterpret_cast<{space} atomic_uint *>({} + {address})",
            m.pointer
        );
        let (lock, fence) = if shared {
            (
                format!("thufur_locks64 + uint({address} >> 1) % {GROUP_LOCKS}u"),
                fence("mem_flags::mem_threadgroup", "threadgroup"),
            )
        } else {
            (
                format!("thufur_memory.locks + uint(ulong({pair}) >> 3) % 4096u"),
                fence("mem_flags::mem_device", "device"),
            )
        };
        (
            format!("{guard}{address} + 1ul < {}", m.words),
            lock,
            fence,
            format!(
                "uint2(atomic_load_explicit({pair}, memory_order_relaxed), atomic_load_explicit({pair} + 1, memory_order_relaxed))"
            ),
            format!(
                "atomic_store_explicit({pair}, thufur_new{at}.x, memory_order_relaxed); atomic_store_explicit({pair} + 1, thufur_new{at}.y, memory_order_relaxed);"
            ),
        )
    };
    // A helper lane's memory operations take no effect, so it could never
    // take the lock.
    let guard = if p.stage == Stage::Fragment {
        format!("!simd_is_helper_thread() && {guard}")
    } else {
        guard
    };
    let (compare, value) = if i.op == Opcode::WideAtomicCompareExchange {
        (
            format!("as_type<uint4>(s{at}_3).xy"),
            format!("as_type<uint4>(s{at}_4).xy"),
        )
    } else {
        (
            "uint2(0u)".to_owned(),
            format!("as_type<uint4>(s{at}_3).xy"),
        )
    };
    writeln!(
        text,
        "uint2 thufur_atomic{at} = uint2(0u);
if ({guard}) {{
auto thufur_lock{at} = {lock};
for (bool thufur_done{at} = false; !thufur_done{at};) {{
if (simd_is_first()) {{
while (atomic_exchange_explicit(thufur_lock{at}, 1u, memory_order_relaxed) != 0u) {{}}
{fence}
thufur_atomic{at} = {read};
uint2 thufur_new{at} = as_type<uint2>(thufur_op64({operation}u, as_type<ulong>(thufur_atomic{at}), as_type<ulong>({value}), as_type<ulong>({compare})));
{write}
{fence}
atomic_store_explicit(thufur_lock{at}, 0u, memory_order_relaxed);
thufur_done{at} = true;
}}
}}
}}",
        operation = (i.token >> 20) & 15,
    )
    .unwrap();
    Ok(format!("as_type<float4>(uint4(thufur_atomic{at}, 0u, 0u))"))
}
