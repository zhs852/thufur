//! Device and group-shared buffers keep per-component bounds in shader code.
use super::failure;
use crate::{bytecode::*, program::Program};
use std::fmt::Write;

pub(super) fn writes(op: Opcode) -> bool {
    op.atomic()
        || matches!(
            op,
            Opcode::RawStore
                | Opcode::StructuredStore
                | Opcode::TypedStore
                | Opcode::ImageStore
                | Opcode::CounterAllocate
                | Opcode::CounterConsume
        )
}

pub(super) fn fragment_mask(p: &Program) -> bool {
    p.stage == Stage::Fragment
        && p.dx
            .as_ref()
            .is_some_and(|b| b.early_depth_stencil || p.code.iter().any(|i| writes(i.op)))
}

pub(super) fn view(p: &Program, index: usize) -> String {
    if super::heap::root(p).is_some() {
        format!("thufur_view{index}")
    } else {
        format!("thufur_memory.views[{index}]")
    }
}

/// Reads each D3D12 buffer's descriptor once at function entry: a draw's
/// descriptors cannot change while it runs, and re-reading them past stores
/// prevents Metal from merging the reads and severely slows compilation.
pub(super) fn descriptors(p: &Program, text: &mut String) {
    let Some(b) = &p.dx else { return };
    if super::heap::root(p).is_none() {
        return;
    }
    for (index, (&key, _)) in b
        .buffers
        .iter()
        .enumerate()
        .filter(|(_, (_, b))| !b.element)
    {
        writeln!(
            text,
            "auto thufur_b{key} = thufur_memory.b{key}();\nconst MetalMemoryView thufur_view{index} = thufur_memory.view({index}u);"
        )
        .unwrap();
    }
}

pub(super) fn buffer_qualifier(key: u32, coherent: bool) -> &'static str {
    if !(DX_SRVS..CONSTANT_STORAGE_BASE).contains(&key) {
        "const "
    } else if coherent {
        "coherent "
    } else {
        ""
    }
}

pub(super) fn declarations(p: &Program, text: &mut String) {
    let Some(b) = &p.dx else { return };
    if b.buffers.is_empty() {
        return;
    }
    if let Some(root) = super::heap::root(p) {
        super::heap::memory(p, root, text);
        return;
    }
    text.push_str("struct MetalMemoryView { uint elements, words, stride, kind, first, format; };\nstruct MetalMemoryBindings { constant MetalMemoryView *views [[id(0)]];\n");
    let indexed = b.buffers.values().any(|b| b.indexed);
    let mut id = 1;
    if indexed {
        writeln!(text, "const device uint *srvs [[id(1)]] [{DX_SRVS}];").unwrap();
        id += DX_SRVS;
    }
    for (&key, buffer) in &b.buffers {
        if indexed && key < DX_SRVS {
            continue;
        }
        let qualifier = buffer_qualifier(key, buffer.coherent);
        writeln!(text, "{qualifier}device uint *b{key} [[id({id})]];").unwrap();
        id += 1;
        if let Some(returns) = buffer.typed
            && !buffer.typed_read
        {
            let scalar = match returns {
                3 => "int",
                4 => "uint",
                _ => "float",
            };
            writeln!(
                text,
                "texture_buffer<{scalar}, access::write> t{key} [[id({id})]];"
            )
            .unwrap();
            id += 1;
        }
        if buffer.counter != crate::dx::Counter::None {
            writeln!(text, "device atomic_uint *c{key} [[id({id})]];").unwrap();
            id += 1;
        }
    }
    text.push_str("};\n");
    if indexed {
        text.push_str("float4 thufur_buffer_info(constant MetalMemoryBindings &memory, uint slot) {\nif (slot >= 128u) return float4(0.0f);\nMetalMemoryView view = memory.views[slot];\nreturn as_type<float4>(uint4(view.kind == 1u ? view.words * 4u : view.elements));\n}\n");
        text.push_str("float4 thufur_buffer_load(constant MetalMemoryBindings &memory, uint slot, uint element, uint offset, uint stride) {\nif (slot >= 128u) return float4(0.0f);\nMetalMemoryView view = memory.views[slot];\nif (view.kind != (stride == 0u ? 1u : 2u) || view.stride != stride || (stride != 0u && element >= view.elements)) return float4(0.0f);\nconst device uint *buffer = memory.srvs[slot];\nulong address = stride == 0u ? ulong(element / 4u) : ulong(element) * ulong(stride / 4u) + ulong(offset / 4u);\nreturn as_type<float4>(uint4(");
        for lane in 0..4 {
            if lane != 0 {
                text.push_str(", ");
            }
            write!(
                text,
                "address + {lane}ul < view.words ? buffer[address + {lane}ul] : 0u"
            )
            .unwrap();
        }
        text.push_str("));\n}\n");
    }
    if p.code.iter().any(|i| i.op == Opcode::ConstantLoadIndexed) {
        let first = b
            .buffers
            .keys()
            .position(|&key| key == CONSTANT_STORAGE_BASE)
            .unwrap();
        text.push_str("float4 thufur_constant(constant MetalMemoryBindings &memory, uint bank, uint row) {\nif (bank >= 14u) return float4(0.0f);\nconst device uint *banks[14] = {");
        for slot in 0..14 {
            write!(text, "memory.b{},", CONSTANT_STORAGE_BASE + slot).unwrap();
        }
        writeln!(text, "}};\nif (row >= memory.views[{first}u + bank].words / 4u) return float4(0.0f);\nconst device uint *buffer = banks[bank];\nreturn as_type<float4>(uint4(buffer[row * 4u], buffer[row * 4u + 1u], buffer[row * 4u + 2u], buffer[row * 4u + 3u]));\n}}").unwrap();
    }
}

pub(super) fn arguments(p: &Program, plain: &mut String, bound: &mut String, args: &mut String) {
    if p.dx.as_ref().is_some_and(|b| !b.buffers.is_empty()) {
        plain.push_str(", constant MetalMemoryBindings &thufur_memory");
        bound.push_str(", constant MetalMemoryBindings &thufur_memory [[buffer(14)]]");
        args.push_str(", thufur_memory");
    }
}

pub(super) struct Memory {
    pub(super) pointer: String,
    pub(super) words: String,
    pub(super) elements: String,
    pub(super) stride: u32,
}

pub(super) fn memory(p: &Program, resource: Operand) -> Result<Memory, Error> {
    let b = p.dx.as_ref().ok_or_else(failure)?;
    let key = resource.index() as u32;
    if resource.kind() == SHARED {
        let shared = b.compute.shared.get(&key).ok_or_else(failure)?;
        Ok(Memory {
            pointer: format!("g{key}"),
            words: format!("{}u", shared.words),
            elements: format!(
                "{}u",
                (shared.words * 4)
                    .checked_div(shared.stride)
                    .unwrap_or(shared.words)
            ),
            stride: shared.stride,
        })
    } else {
        let index = b
            .buffers
            .keys()
            .position(|k| *k == key)
            .ok_or_else(failure)?;
        let buffer = &b.buffers[&key];
        Ok(Memory {
            pointer: if super::heap::root(p).is_some() {
                format!("thufur_b{key}")
            } else {
                format!("thufur_memory.b{key}")
            },
            words: format!("{}.words", view(p, index)),
            elements: format!("{}.elements", view(p, index)),
            stride: buffer.stride,
        })
    }
}

pub(super) fn memory_at(
    p: &Program,
    resource: Operand,
    at: usize,
    text: &mut String,
) -> Result<Memory, Error> {
    let m = memory(p, resource)?;
    let Some(element) = element(p, resource, at, text)? else {
        return Ok(m);
    };
    let key = resource.index();
    writeln!(
        text,
        "auto thufur_b{key}_{at} = thufur_memory.b{key}({element});\nconst MetalMemoryView thufur_view{key}_{at} = thufur_memory.view{key}({element});"
    )
    .unwrap();
    Ok(Memory {
        pointer: format!("thufur_b{key}_{at}"),
        words: format!("thufur_view{key}_{at}.words"),
        elements: format!("thufur_view{key}_{at}.elements"),
        ..m
    })
}

fn element(
    p: &Program,
    resource: Operand,
    at: usize,
    text: &mut String,
) -> Result<Option<String>, Error> {
    let selected = resource.kind() == STORAGE
        && p.dx.as_ref().is_some_and(|b| {
            b.buffers
                .get(&(resource.index() as u32))
                .is_some_and(|b| b.element)
        });
    if !selected {
        return Ok(None);
    }
    let Some(token) = resource.relative else {
        return Ok(Some("0u".to_owned()));
    };
    let value = super::instructions::source(
        p,
        Operand {
            index: None,
            token,
            relative: None,
        },
        true,
    )?;
    writeln!(text, "uint buffer_element{at} = as_type<uint4>({value}).x;").unwrap();
    Ok(Some(format!("buffer_element{at}")))
}

fn indexed(p: &Program, resource: Operand) -> bool {
    resource.kind() == STORAGE
        && p.dx.as_ref().is_some_and(|b| {
            b.buffers
                .get(&(resource.index() as u32))
                .is_some_and(|b| b.indexed)
        })
}

fn srv_index(p: &Program, resource: Operand) -> Result<String, Error> {
    let base = resource.index();
    if let Some(token) = resource.relative {
        Ok(format!(
            "{base}u + as_type<uint4>({}).x",
            super::instructions::source(
                p,
                Operand {
                    index: None,
                    token,
                    relative: None
                },
                true
            )?
        ))
    } else {
        Ok(format!("{base}u"))
    }
}

pub(super) fn info(
    p: &Program,
    resource: Operand,
    at: usize,
    text: &mut String,
) -> Result<String, Error> {
    if indexed(p, resource) {
        return Ok(format!(
            "thufur_buffer_info(thufur_memory, {})",
            srv_index(p, resource)?
        ));
    }
    let count = if resource.kind() == 10 {
        format!(
            "{}.elements",
            super::bindings::resource_params(p, &resource.index().to_string())
        )
    } else {
        let memory = memory_at(p, resource, at, text)?;
        if memory.stride == 0
            && p.dx.as_ref().unwrap().buffers[&(resource.index() as u32)]
                .typed
                .is_none()
        {
            format!("({} * 4u)", memory.words)
        } else {
            memory.elements
        }
    };
    Ok(format!("as_type<float4>(uint4({count}))"))
}

pub(super) fn load(
    p: &Program,
    i: Instruction,
    at: usize,
    text: &mut String,
) -> Result<String, Error> {
    if i.op == Opcode::TypedLoad {
        let resource = i.operands[2];
        let address = format!("as_type<uint4>(s{at}_1).x");
        if super::heap::root(p).is_some() {
            let swizzle: String = (0..4)
                .map(|n| b"xyzw"[((resource.swizzle() >> (2 * n)) & 3) as usize] as char)
                .collect();
            let element = element(p, resource, at, text)?.map_or(String::new(), |e| e + ", ");
            return Ok(format!(
                "thufur_memory.load{}({element}{address}).{swizzle}",
                resource.index()
            ));
        }
        let m = memory(p, resource)?;
        let float = p.dx.as_ref().unwrap().buffers[&(resource.index() as u32)].typed == Some(5);
        let alpha = if float { "0x3f800000u" } else { "1u" };
        let value = format!(
            "as_type<float4>(uint4({address} < {} ? {}[{address}] : 0u, 0u, 0u, {alpha}))",
            m.words, m.pointer
        );
        let swizzle: String = (0..4)
            .map(|n| b"xyzw"[((resource.swizzle() >> (2 * n)) & 3) as usize] as char)
            .collect();
        return Ok(format!(
            "({} != 0u ? {value} : float4(0.0f)).{swizzle}",
            m.words
        ));
    }
    let structured = i.op == Opcode::StructuredLoad;
    let resource = i.operands[if structured { 3 } else { 2 }];
    if indexed(p, resource) {
        let stride = i.memory_stride.ok_or_else(failure)?;
        let offset = if structured {
            format!("as_type<uint4>(s{at}_2).x")
        } else {
            "0u".into()
        };
        let swizzle: String = (0..4)
            .map(|lane| b"xyzw"[((resource.swizzle() >> (lane * 2)) & 3) as usize] as char)
            .collect();
        return Ok(format!(
            "thufur_buffer_load(thufur_memory, {}, as_type<uint4>(s{at}_1).x, {offset}, {stride}u).{swizzle}",
            srv_index(p, resource)?
        ));
    }
    let m = memory_at(p, resource, at, text)?;
    let mut values = Vec::new();
    for lane in 0..4 {
        let component = (resource.swizzle() >> (2 * lane)) & 3;
        let offset = if structured {
            format!("as_type<uint4>(s{at}_2).x / 4u")
        } else {
            format!("as_type<uint4>(s{at}_1).x / 4u")
        };
        let address = if structured {
            format!(
                "(ulong(as_type<uint4>(s{at}_1).x) * {}ul + ulong({offset}) + {component}ul)",
                m.stride / 4
            )
        } else {
            format!("(ulong({offset}) + {component}ul)")
        };
        let guard = if structured {
            format!("as_type<uint4>(s{at}_1).x < {} && ", m.elements)
        } else {
            String::new()
        };
        values.push(format!(
            "({guard}{address} < {} ? {}[{address}] : 0u)",
            m.words, m.pointer
        ));
    }
    Ok(format!("as_type<float4>(uint4({}))", values.join(", ")))
}

pub(super) fn constant(p: &Program, i: Instruction, at: usize) -> Result<String, Error> {
    if i.op == Opcode::ConstantLoadIndexed {
        return Ok(format!(
            "thufur_constant(thufur_memory, as_type<uint4>(s{at}_1).x + as_type<uint4>(s{at}_3).x, as_type<uint4>(s{at}_2).x + as_type<uint4>(s{at}_3).y)"
        ));
    }
    let m = memory(p, i.operands[2])?;
    let vector = format!("(as_type<uint4>(s{at}_1).x + as_type<uint4>(s{at}_3).x)");
    let values = (0..4)
        .map(|lane| format!("{}[({vector}) * 4u + {lane}u]", m.pointer))
        .collect::<Vec<_>>()
        .join(", ");
    Ok(format!(
        "(({vector}) < {} / 4u ? as_type<float4>(uint4({values})) : float4(0.0f))",
        m.words
    ))
}

pub(super) fn store(
    p: &Program,
    i: Instruction,
    at: usize,
    text: &mut String,
) -> Result<(), Error> {
    let structured = i.op == Opcode::StructuredStore;
    if i.op == Opcode::TypedStore && super::heap::root(p).is_some() {
        let key = i.operands[0].index();
        let element = element(p, i.operands[0], at, text)?.map_or(String::new(), |e| e + ", ");
        writeln!(
            text,
            "thufur_memory.store{key}({element}as_type<uint4>(s{at}_1).x, s{at}_2);"
        )
        .unwrap();
        return Ok(());
    }
    let m = memory_at(p, i.operands[0], at, text)?;
    if i.op == Opcode::TypedStore {
        let bindings = p.dx.as_ref().unwrap();
        let key = i.operands[0].index() as u32;
        let index = bindings.buffers.keys().position(|&k| k == key).unwrap();
        let view = view(p, index);
        let buffer = &bindings.buffers[&key];
        writeln!(text, "if (as_type<uint4>(s{at}_1).x < {}) {{", m.elements).unwrap();
        if !buffer.typed_read {
            writeln!(
                text,
                "if ({view}.format != 77u && {view}.format != 78u && {view}.format != 131u) {{"
            )
            .unwrap();
            let value = match buffer.typed {
                Some(3) => format!("as_type<int4>(s{at}_2)"),
                Some(4) => format!("as_type<uint4>(s{at}_2)"),
                _ => format!("s{at}_2"),
            };
            writeln!(text, "thufur_memory.t{key}.write({value}, {view}.first + as_type<uint4>(s{at}_1).x);\n}} else {{").unwrap();
        }
        writeln!(
            text,
            "{}[as_type<uint4>(s{at}_1).x] = as_type<uint4>(s{at}_2).x;",
            m.pointer
        )
        .unwrap();
        if !buffer.typed_read {
            text.push_str("}\n");
        }
        text.push_str("}\n");
        return Ok(());
    }
    let value = if structured { 3 } else { 2 };
    for lane in 0..4 {
        if i.operands[0].mask() & (1 << lane) == 0 {
            continue;
        }
        let offset = if structured {
            format!("as_type<uint4>(s{at}_2).x / 4u")
        } else {
            format!("as_type<uint4>(s{at}_1).x / 4u")
        };
        let address = if structured {
            format!(
                "(ulong(as_type<uint4>(s{at}_1).x) * {}ul + ulong({offset}) + {lane}ul)",
                m.stride / 4
            )
        } else {
            format!("(ulong({offset}) + {lane}ul)")
        };
        let guard = if structured {
            format!("as_type<uint4>(s{at}_1).x < {} && ", m.elements)
        } else {
            String::new()
        };
        writeln!(
            text,
            "if ({guard}{address} < {}) {}[{address}] = as_type<uint4>(s{at}_{value}).{};",
            m.words, m.pointer, b"xyzw"[lane] as char
        )
        .unwrap();
    }
    Ok(())
}

pub(super) fn barrier(i: Instruction, text: &mut String) {
    let mut flags = Vec::new();
    if i.token & 0x1000 != 0 {
        flags.push("mem_flags::mem_threadgroup");
    }
    if i.token & 0x6000 != 0 {
        flags.push("mem_flags::mem_device | mem_flags::mem_texture");
    }
    let flags = if flags.is_empty() {
        "mem_flags::mem_none".into()
    } else {
        flags.join(" | ")
    };
    if i.token & 0x800 == 0 || i.token & 0x6000 != 0 {
        let scope = if i.token & 0x4000 != 0 {
            "device"
        } else {
            "threadgroup"
        };
        writeln!(
            text,
            "atomic_thread_fence({flags}, memory_order_seq_cst, thread_scope_{scope});"
        )
        .unwrap();
    }
    if i.token & 0x800 != 0 {
        writeln!(text, "threadgroup_barrier({flags});").unwrap();
    }
}
