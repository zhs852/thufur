const OPCODES: &[(&str, u32, usize)] = &[
    ("add", 0, 1),
    ("and", 1, 1),
    ("break", 2, 0),
    ("breakc", 3, 0),
    ("cut", 9, 0),
    ("cut_stream", 118, 0),
    ("discard", 13, 0),
    ("div", 14, 1),
    ("dp4", 17, 1),
    ("else", 18, 0),
    ("emit", 19, 0),
    ("emit_stream", 117, 0),
    ("endif", 21, 0),
    ("endloop", 22, 0),
    ("eq", 24, 1),
    ("ftoi", 27, 1),
    ("ftou", 28, 1),
    ("ge", 29, 1),
    ("iadd", 30, 1),
    ("if", 31, 0),
    ("ieq", 32, 1),
    ("ige", 33, 1),
    ("ilt", 34, 1),
    ("imad", 35, 1),
    ("ine", 39, 1),
    ("ishl", 41, 1),
    ("itof", 43, 1),
    ("ld", 45, 1),
    ("ld_s", 223, 2),
    ("check_access_fully_mapped", 234, 1),
    ("lod", 108, 1),
    ("loop", 48, 0),
    ("lt", 49, 1),
    ("mad", 50, 1),
    ("mov", 54, 1),
    ("movc", 55, 1),
    ("mul", 56, 1),
    ("ne", 57, 1),
    ("or", 60, 1),
    ("ret", 62, 0),
    ("sample", 69, 1),
    ("sample_pos", 110, 1),
    ("sample_info", 111, 1),
    ("sample_c_lz", 71, 1),
    ("sample_b", 74, 1),
    ("sample_d", 73, 1),
    ("gather4", 109, 1),
    ("gather4_c", 126, 1),
    ("sample_l", 72, 1),
    ("udiv", 78, 2),
    ("ushr", 85, 1),
    ("utof", 86, 1),
    ("xor", 87, 1),
    ("deriv_rtx", 11, 1),
    ("deriv_rty", 12, 1),
    ("eval_snapped", 203, 1),
    ("eval_sample_index", 204, 1),
    ("eval_centroid", 205, 1),
    ("countbits", 134, 1),
    ("firstbit_hi", 135, 1),
    ("bfrev", 141, 1),
    ("ld_uav_typed", 163, 1),
    ("store_uav_typed", 164, 1),
    ("ld_raw", 165, 1),
    ("store_raw", 166, 1),
    ("ld_structured", 167, 1),
    ("store_structured", 168, 1),
    ("atomic_or", 170, 1),
    ("atomic_iadd", 173, 1),
    ("imm_atomic_iadd", 180, 2),
    ("sync", 190, 0),
    ("hs_decls", 113, 0),
    ("hs_control_point_phase", 114, 0),
    ("hs_fork_phase", 115, 0),
    ("hs_join_phase", 116, 0),
    // Thufur's private wave opcode, its operation in bits 14 to 18.
    ("wave_lane_index", 0x400 | 1 << 14, 1),
    ("wave_any", 0x400 | 2 << 14, 1),
    ("wave_all_equal", 0x400 | 4 << 14, 1),
    ("wave_ballot", 0x400 | 6 << 14, 1),
    ("wave_read_first", 0x400 | 7 << 14, 1),
    ("wave_read_lane", 0x400 | 8 << 14, 1),
    ("wave_sum", 0x400 | 10 << 14, 1),
    ("wave_umax", 0x400 | 18 << 14, 1),
    ("wave_prefix_sum", 0x400 | 23 << 14, 1),
    ("wave_prefix_count", 0x400 | 26 << 14, 1),
    ("quad_swap_x", 0x400 | 28 << 14, 1),
    ("wave_is_helper", 0x400 | 31 << 14, 1),
    // Its 64-bit atomics, the operation in bits 14 to 17.
    ("atomic64_add", 0x401, 2),
    ("atomic64_umax", 0x401 | 7 << 14, 2),
    ("atomic64_cmp_exch", 0x401 | 9 << 14, 2),
    ("atomic64_unknown", 0x401 | 10 << 14, 2),
];
const SEMANTICS: &[&str] = &[
    "undefined",
    "position",
    "clip_distance",
    "cull_distance",
    "rendertarget_array_index",
    "viewport_array_index",
    "vertex_id",
    "primitive_id",
    "instance_id",
    "is_front_face",
    "sample_index",
    "finalQuadUeq0EdgeTessFactor",
    "finalQuadVeq0EdgeTessFactor",
    "finalQuadUeq1EdgeTessFactor",
    "finalQuadVeq1EdgeTessFactor",
    "finalQuadUInsideTessFactor",
    "finalQuadVInsideTessFactor",
    "finalTriUeq0EdgeTessFactor",
    "finalTriVeq0EdgeTessFactor",
    "finalTriWeq0EdgeTessFactor",
    "finalTriInsideTessFactor",
    "finalLineDetailTessFactor",
    "finalLineDensityTessFactor",
];
const DIMENSIONS: &[&str] = &[
    "unknown",
    "buffer",
    "texture1d",
    "texture2d",
    "texture2dms",
    "texture3d",
    "texturecube",
    "texture1darray",
    "texture2darray",
];
const INTERPOLATION: &[(&str, u32)] =
    &[("constant", 1), ("linear noperspective", 4), ("linear", 2)];
const OPERAND_TYPES: &[(&str, u32)] = &[
    ("r", 0),
    ("v", 1),
    ("o", 2),
    ("s", 6),
    ("t", 7),
    ("cb", 8),
    ("u", 30),
    ("g", 31),
    ("vicp", 25),
    ("vocp", 26),
    ("vpc", 27),
    ("x", 3),
    ("m", 16),
];
const SYSTEM: &[(&str, u32, &str)] = &[
    ("rasterizer", 14, "xyzw"),
    // One component, as fxc encodes it.
    ("vCoverage", 35, ""),
    ("vPrim", 11, ""),
    ("vGSInstanceID", 37, ""),
    ("vOutputControlPointID", 22, ""),
    ("vForkInstanceID", 23, ""),
    ("vJoinInstanceID", 24, ""),
    ("vDomain", 28, "xyz"),
    ("vThreadIDInGroupFlattened", 36, "x"),
    ("vThreadIDInGroup", 34, "xyz"),
    ("vThreadGroupID", 33, "xyz"),
    ("vThreadID", 32, "xyz"),
];
const IMMEDIATE: u32 = 4 << 12;
const NULL: u32 = 13 << 12;
const EXTENDED: u32 = 1 << 31;

/// How an operand names components: sources by swizzle, the others by
/// mask.
#[derive(Clone, Copy, PartialEq)]
enum Role {
    Source,
    Destination,
    /// Declarations, and the memory atomics name.
    Declaration,
}

fn lookup<T: Copy>(table: &[(&str, T)], name: &str) -> T {
    table
        .iter()
        .find(|(key, _)| *key == name)
        .unwrap_or_else(|| panic!("unsupported: {name}"))
        .1
}

fn position(table: &[&str], name: &str) -> u32 {
    table
        .iter()
        .position(|&key| key == name)
        .unwrap_or_else(|| panic!("unsupported: {name}")) as u32
}

fn number(text: &str) -> u32 {
    let text = text.trim();
    match text.strip_prefix("0x") {
        Some(hex) => u32::from_str_radix(hex, 16).unwrap(),
        None => text
            .parse()
            .unwrap_or_else(|_| panic!("not a number: {text}")),
    }
}

fn literal(text: &str) -> u32 {
    let text = text.trim();
    if let Some(hex) = text.strip_prefix("0x") {
        u32::from_str_radix(hex, 16).unwrap()
    } else if text.contains(['.', 'e', 'E']) {
        text.parse::<f32>().unwrap().to_bits()
    } else {
        text.parse::<i64>()
            .unwrap_or_else(|_| panic!("bad literal {text}")) as u32
    }
}

fn components(components: &str, role: Role) -> u32 {
    let index = |c: char| {
        "xyzw"
            .find(c)
            .unwrap_or_else(|| panic!("bad component {c}")) as u32
    };
    if role != Role::Source {
        return 2 | components.chars().map(|c| 1 << index(c)).sum::<u32>() << 4;
    }
    match components.len() {
        1 => 2 | 2 << 2 | index(components.chars().next().unwrap()) << 4,
        4 => {
            let swizzle: u32 = components
                .chars()
                .enumerate()
                .map(|(i, c)| index(c) << (2 * i))
                .sum();
            2 | 1 << 2 | swizzle << 4
        }
        _ => panic!("sources select one or four components: {components}"),
    }
}

fn operand(text: &str, role: Role) -> Vec<u32> {
    let text = text.trim();
    if text == "null" {
        return vec![NULL];
    }
    if let Some(values) = text
        .strip_prefix("l(")
        .and_then(|rest| rest.strip_suffix(')'))
    {
        let values: Vec<u32> = values.split(',').map(literal).collect();
        let count = match values.len() {
            1 => 1,
            4 => 2,
            _ => panic!("literals hold one or four values: {text}"),
        };
        return [vec![IMMEDIATE | count], values].concat();
    }
    let (name, selected) = text.split_once('.').unwrap_or((text, ""));
    if let Some(&(_, kind, default)) = SYSTEM.iter().find(|(system, ..)| *system == name) {
        if default.is_empty() {
            return vec![kind << 12 | 1];
        }
        let selected = if selected.is_empty() {
            default
        } else {
            selected
        };
        return vec![kind << 12 | components(selected, role)];
    }
    let negate = text.starts_with('-');
    let body = text.trim_start_matches('-');
    let absolute = body.starts_with('|');
    let body = body.trim_matches('|');
    // Components follow the last bracket, whose index may name some itself.
    let split = body.rfind(']').map_or(0, |at| at + 1);
    let (name, selected) = match body[split..].split_once('.') {
        Some((_, selected)) => (&body[..body.len() - selected.len() - 1], selected),
        None => (body, ""),
    };
    // Inner indices are numbers or, as `[r0.x + 1]`, a register plus one,
    // as in SM5.1's `cb0[r0.x + 0][2]`.
    let (name, inner) = name.split_once('[').unwrap_or((name, ""));
    // A geometry shader's inputs, as `v[2][1]`, have only bracketed
    // indices: the vertex, then the register.
    let split = name
        .find(|c: char| c.is_ascii_digit())
        .or_else(|| (!inner.is_empty()).then_some(name.len()))
        .unwrap_or_else(|| panic!("register index required: {text}"));
    let kind = lookup(OPERAND_TYPES, &name[..split]);
    let (mut indices, mut token) = if split == name.len() {
        (Vec::new(), kind << 12)
    } else {
        (vec![number(&name[split..])], kind << 12 | 1 << 20)
    };
    let groups = inner.split('[').map(|group| group.trim_end_matches(']'));
    for (dimension, group) in (indices.len() as u32..).zip(groups.filter(|g| !g.is_empty())) {
        match group.split_once('+') {
            Some((register, offset)) => {
                token |= 3 << (22 + 3 * dimension);
                indices.push(number(offset));
                indices.extend(operand(register, Role::Source));
            }
            None => indices.push(number(group)),
        }
        token += 1 << 20;
    }
    // Resources and samplers name no components where they are declared;
    // views read all four elsewhere.
    let selected = match (kind, role, selected) {
        (16, ..) | (6 | 7 | 30 | 31, Role::Declaration, _) | (6, _, "") => "",
        (7 | 30 | 31, _, "") => "xyzw",
        (_, Role::Destination | Role::Declaration, "") => "xyzw",
        (_, _, selected) => selected,
    };
    if !selected.is_empty() {
        token |= components(selected, role);
    }
    let modifier = u32::from(negate) | u32::from(absolute) << 1;
    if modifier == 0 {
        return [vec![token], indices].concat();
    }
    [vec![token | EXTENDED, 1 | modifier << 6], indices].concat()
}

fn split(text: &str) -> Vec<&str> {
    let (mut parts, mut depth, mut start) = (Vec::new(), 0, 0);
    for (at, c) in text.char_indices() {
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' => depth -= 1,
            ',' if depth == 0 => {
                parts.push(text[start..at].trim());
                start = at + 1;
            }
            _ => {}
        }
    }
    parts.push(text[start..].trim());
    parts.retain(|part| !part.is_empty());
    parts
}

fn ranged(text: &str) -> Option<(Vec<u32>, u32)> {
    let (name, range) = text.trim().split_once('[')?;
    let (range, tail) = range.split_once(']').unwrap();
    let (lower, upper) = range.split_once(':').unwrap();
    let space = tail
        .split(',')
        .find_map(|item| item.trim().strip_prefix("space="))
        .map_or(0, number);
    let split = name.find(|c: char| c.is_ascii_digit()).unwrap();
    let kind = lookup(OPERAND_TYPES, &name[..split]);
    let swizzle = if kind == 8 { 2 | 1 << 2 | 0xe4 << 4 } else { 0 };
    let words = vec![
        kind << 12 | 3 << 20 | swizzle,
        number(&name[split..]),
        number(lower),
        number(upper),
    ];
    Some((words, space))
}

fn declaration(name: &str, rest: &str) -> Vec<u32> {
    let items = split(rest);
    let masked = |text: &str| operand(text, Role::Declaration);
    let semantic = |items: &[&str]| position(SEMANTICS, items[1]);
    let typed = |opcode: u32, dimension: &str| {
        let (returns, register) = rest.trim_start_matches('(').split_once(')').unwrap();
        let returns = returns.split(',').enumerate().map(|(i, kind)| {
            let kind = ["", "unorm", "snorm", "sint", "uint", "float"]
                .iter()
                .position(|&k| k == kind.trim());
            (kind.unwrap_or_else(|| panic!("bad return type in {rest}")) as u32) << (4 * i)
        });
        let head = vec![opcode | position(DIMENSIONS, dimension) << 11];
        if let Some((range, space)) = ranged(register) {
            return [head, range, vec![returns.sum(), space]].concat();
        }
        [head, masked(register), vec![returns.sum()]].concat()
    };
    match name {
        "dcl_input" => [vec![95], masked(items[0])].concat(),
        "dcl_input_sgv" => [vec![96], masked(items[0]), vec![semantic(&items)]].concat(),
        "dcl_input_siv" => [vec![97], masked(items[0]), vec![semantic(&items)]].concat(),
        "dcl_input_ps" | "dcl_input_ps_siv" | "dcl_input_ps_sgv" => {
            let (mode, rest) = INTERPOLATION
                .iter()
                .find_map(|&(words, mode)| {
                    Some((mode, rest.strip_prefix(words)?.strip_prefix(' ')?))
                })
                .unwrap_or_else(|| panic!("interpolation required: {rest}"));
            let items = split(rest);
            let opcode = match name {
                "dcl_input_ps_siv" => 100,
                "dcl_input_ps_sgv" => 99,
                _ => 98,
            };
            let tail = if opcode != 98 {
                vec![semantic(&items)]
            } else {
                vec![]
            };
            [vec![opcode | mode << 11], masked(items[0]), tail].concat()
        }
        "dcl_output" => [vec![101], masked(items[0])].concat(),
        "dcl_output_siv" => [vec![103], masked(items[0]), vec![semantic(&items)]].concat(),
        "dcl_temps" => vec![104, number(rest)],
        "dcl_inputprimitive" => {
            let kinds = [("point", 1), ("line", 2), ("triangle", 3), ("lineadj", 6)];
            vec![93 | lookup(&kinds, rest) << 11]
        }
        "dcl_outputtopology" => {
            let kinds = [("pointlist", 1), ("linestrip", 3), ("trianglestrip", 5)];
            vec![92 | lookup(&kinds, rest) << 11]
        }
        "dcl_maxout" => vec![94, number(rest)],
        "dcl_stream" => [vec![143], masked(items[0])].concat(),
        "dcl_gsinstances" => vec![206, number(rest)],
        "dcl_input_control_point_count" => vec![147 | number(rest) << 11],
        "dcl_output_control_point_count" => vec![148 | number(rest) << 11],
        "dcl_tessellator_domain" => {
            let kinds = [("domain_isoline", 1), ("domain_tri", 2), ("domain_quad", 3)];
            vec![149 | lookup(&kinds, rest) << 11]
        }
        "dcl_tessellator_partitioning" => {
            let kinds = [
                ("partitioning_integer", 1),
                ("partitioning_pow2", 2),
                ("partitioning_fractional_odd", 3),
                ("partitioning_fractional_even", 4),
            ];
            vec![150 | lookup(&kinds, rest) << 11]
        }
        "dcl_tessellator_output_primitive" => {
            let kinds = [
                ("output_point", 1),
                ("output_line", 2),
                ("output_triangle_cw", 3),
                ("output_triangle_ccw", 4),
            ];
            vec![151 | lookup(&kinds, rest) << 11]
        }
        "dcl_hs_max_tessfactor" => vec![
            152,
            literal(rest.trim_start_matches("l(").trim_end_matches(')')),
        ],
        "dcl_hs_fork_phase_instance_count" => vec![153, number(rest)],
        "dcl_indexrange" => [vec![91], masked(items[0]), vec![number(items[1])]].concat(),
        "dcl_constantbuffer" => {
            let indexing = match items[1].to_lowercase().as_str() {
                "immediateindexed" => 0,
                "dynamicindexed" => 1,
                other => panic!("bad indexing {other}"),
            };
            // SM5.1's `CB0[0:9][4], ..., space=1`: the range, size, space.
            if let Some((name, size)) = items[0].rsplit_once('[').filter(|(n, _)| n.contains(':')) {
                let (range, space) =
                    ranged(&format!("{name}{}", rest[items[0].len()..].trim_start())).unwrap();
                let size = number(size.trim_end_matches(']'));
                return [vec![89 | indexing << 11], range, vec![size, space]].concat();
            }
            let register = items[0].split('.').next().unwrap();
            [
                vec![89 | indexing << 11],
                operand(&format!("{register}.xyzw"), Role::Source),
            ]
            .concat()
        }
        "dcl_sampler" => {
            let mode = position(&["mode_default", "mode_comparison"], items[1]);
            if let Some((range, space)) = ranged(rest) {
                return [vec![90 | mode << 11], range, vec![space]].concat();
            }
            [vec![90 | mode << 11], masked(items[0])].concat()
        }
        "dcl_globalflags" => {
            let flags = rest.split('|').map(|flag| match flag.trim() {
                "refactoringAllowed" => 1 << 11,
                "enableRawAndStructuredBuffers" => 1 << 14,
                flag => panic!("unsupported flag {flag}"),
            });
            vec![106 | flags.sum::<u32>()]
        }
        "dcl_thread_group" => [vec![155], items.iter().map(|n| number(n)).collect()].concat(),
        "dcl_indexabletemp" => {
            let (array, count) = items[0].trim_end_matches(']').split_once('[').unwrap();
            let id = number(array.trim_start_matches('x'));
            vec![105, id, number(count), number(items[1])]
        }
        "dcl_uav_raw"
        | "dcl_uav_structured"
        | "dcl_tgsm_raw"
        | "dcl_tgsm_structured"
        | "dcl_resource_raw"
        | "dcl_resource_structured" => {
            let opcode = match name {
                "dcl_uav_raw" => 157,
                "dcl_uav_structured" => 158,
                "dcl_tgsm_raw" => 159,
                "dcl_tgsm_structured" => 160,
                "dcl_resource_raw" => 161,
                _ => 162,
            };
            // SM5.1's range takes any stride before its space.
            let extra = items[1..].iter().filter(|item| !item.starts_with("space="));
            let extra: Vec<u32> = extra.map(|n| number(n)).collect();
            if let Some((range, space)) = ranged(rest) {
                return [vec![opcode], range, extra, vec![space]].concat();
            }
            [vec![opcode], masked(items[0]), extra].concat()
        }
        _ => match (
            name.strip_prefix("dcl_resource_"),
            name.strip_prefix("dcl_uav_typed_"),
        ) {
            (Some(dimension), _) => typed(88, dimension),
            (_, Some(dimension)) => typed(156, dimension),
            _ => panic!("unsupported declaration {name}"),
        },
    }
}

fn instruction(line: &str) -> Vec<u32> {
    let (name, rest) = line.split_once(' ').unwrap_or((line, ""));
    let name = name.to_lowercase();
    if name.starts_with("dcl_") {
        return declaration(&name, rest.trim());
    }
    let mut controls = 0;
    let mut name = name.as_str();
    let mut extended = None;
    if let Some((base, offsets)) = name.split_once("_aoffimmi(") {
        let offsets: Vec<i32> = offsets
            .trim_end_matches(')')
            .split(',')
            .map(|v| v.trim().parse().expect("an offset"))
            .collect();
        let mut token = 1;
        for (axis, offset) in offsets.iter().enumerate() {
            token |= (*offset as u32 & 15) << (9 + axis * 4);
        }
        (name, extended) = (base, Some(token));
    }
    if let Some(flags) = name.strip_prefix("sync_") {
        for flag in flags.split('_') {
            controls |= match flag {
                "t" => 0x800,
                "g" => 0x1000,
                "ugroup" => 0x2000,
                "uglobal" => 0x4000,
                flag => panic!("bad sync flag {flag}"),
            };
        }
        name = "sync";
    }
    if let Some(base) = name.strip_suffix("_sat") {
        (name, controls) = (base, controls | 1 << 13);
    }
    if let Some(base) = name.strip_suffix("_nz") {
        (name, controls) = (base, controls | 1 << 18);
    } else if let Some(base) = name.strip_suffix("_z") {
        name = base;
    }
    let &(_, opcode, destinations) = OPCODES
        .iter()
        .find(|(key, ..)| *key == name)
        .unwrap_or_else(|| panic!("unsupported instruction {name}"));
    let mut words = vec![opcode | controls];
    if let Some(token) = extended {
        words[0] |= 1 << 31;
        words.push(token);
    }
    for (at, text) in split(rest).into_iter().enumerate() {
        // Atomic destinations name memory, selected by mask.
        let memory = (169..=177).contains(&opcode) && at == 0
            || ((178..=189).contains(&opcode) || opcode & 0x7ff == 0x401) && at == 1;
        let role = match (memory, at < destinations) {
            (true, _) => Role::Declaration,
            (_, true) => Role::Destination,
            _ => Role::Source,
        };
        words.extend(operand(text, role));
    }
    words
}

pub fn assemble(source: &str) -> Vec<u32> {
    let mut lines = source
        .lines()
        .map(|line| line.split("//").next().unwrap().trim())
        .filter(|line| !line.is_empty());
    let header = lines.next().expect("a version line");
    let version: Vec<&str> = header.split('_').collect();
    let stage = match version[0] {
        "ps" => 0,
        "vs" => 1,
        "gs" => 2,
        "hs" => 3,
        "ds" => 4,
        "cs" => 5,
        stage => panic!("unsupported stage {stage}"),
    };
    let mut body = Vec::new();
    for line in lines {
        let mut words = instruction(line);
        words[0] |= (words.len() as u32) << 24;
        body.extend(words);
    }
    let version = stage << 16 | number(version[1]) << 4 | number(version[2]);
    [vec![version, body.len() as u32 + 2], body].concat()
}
