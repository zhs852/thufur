//! Clamps blit coordinates inside the source rectangle so linear filtering
//! never reads past its edges.
use rspirv::{
    binary::Assemble,
    dr::{Builder, Instruction, Operand},
    spirv::{self, Decoration, StorageClass, Word},
};

/// The fragment program's push constants: the source rectangle (x, y,
/// width, height) in texels, the target rectangle in pixels, and the
/// reciprocal of the source level's size.
pub const BLIT_CONSTANTS: u32 = 40;

pub const BLIT_SOURCE: u32 = 0;

pub(super) fn module() -> (Builder, Word) {
    let mut b = Builder::new();
    b.set_version(1, 0);
    b.capability(spirv::Capability::Shader);
    let glsl = b.ext_inst_import("GLSL.std.450");
    b.memory_model(spirv::AddressingModel::Logical, spirv::MemoryModel::GLSL450);
    (b, glsl)
}

/// A module-scope variable; rspirv's `variable` would put it in a block.
pub(super) fn global(b: &mut Builder, ty: Word, class: StorageClass) -> Word {
    let pointer = b.type_pointer(None, class, ty);
    let id = b.id();
    b.module_mut().types_global_values.push(Instruction::new(
        spirv::Op::Variable,
        Some(pointer),
        Some(id),
        vec![Operand::StorageClass(class)],
    ));
    id
}

pub(super) fn builtin(
    b: &mut Builder,
    ty: Word,
    class: StorageClass,
    which: spirv::BuiltIn,
) -> Word {
    let variable = global(b, ty, class);
    b.decorate(variable, Decoration::BuiltIn, [Operand::BuiltIn(which)]);
    variable
}

pub fn blit_vertex() -> Vec<u32> {
    let (mut b, _) = module();
    let void = b.type_void();
    let int = b.type_int(32, 1);
    let float = b.type_float(32, None);
    let vec4 = b.type_vector(float, 4);
    let index = builtin(
        &mut b,
        int,
        StorageClass::Input,
        spirv::BuiltIn::VertexIndex,
    );
    let position = builtin(&mut b, vec4, StorageClass::Output, spirv::BuiltIn::Position);
    let [one, two, four] = [1, 2, 4].map(|v| b.constant_bit32(int, v));
    let [zero_f, one_f] = [0., 1.].map(|v: f32| b.constant_bit32(float, v.to_bits()));
    let function_type = b.type_function(void, []);
    let main = b
        .begin_function(void, None, spirv::FunctionControl::NONE, function_type)
        .unwrap();
    b.begin_block(None).unwrap();
    let i = b.load(int, None, index, None, []).unwrap();
    // (-1, -1), (3, -1) and (-1, 3).
    let lane = |b: &mut Builder, bits: Word| {
        let scaled = b.i_mul(int, None, bits, four).unwrap();
        let shifted = b.i_sub(int, None, scaled, one).unwrap();
        b.convert_s_to_f(float, None, shifted).unwrap()
    };
    let low = b.bitwise_and(int, None, i, one).unwrap();
    let high = b.bitwise_and(int, None, i, two).unwrap();
    let high = b.shift_right_arithmetic(int, None, high, one).unwrap();
    let x = lane(&mut b, low);
    let y = lane(&mut b, high);
    let value = b
        .composite_construct(vec4, None, [x, y, zero_f, one_f])
        .unwrap();
    b.store(position, value, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(
        spirv::ExecutionModel::Vertex,
        main,
        "main",
        [index, position],
    );
    b.module().assemble()
}

pub fn blit_fragment() -> Vec<u32> {
    let (mut b, glsl) = module();
    let void = b.type_void();
    let float = b.type_float(32, None);
    let int = b.type_int(32, 1);
    let vec2 = b.type_vector(float, 2);
    let vec4 = b.type_vector(float, 4);
    let image = b.type_image(
        float,
        spirv::Dim::Dim2D,
        0,
        0,
        0,
        1,
        spirv::ImageFormat::Unknown,
        None,
    );
    let sampled = b.type_sampled_image(image);
    let constants = b.type_struct([vec4, vec4, vec2]);
    b.decorate(constants, Decoration::Block, []);
    for (member, offset) in [0, 16, 32].into_iter().enumerate() {
        b.member_decorate(
            constants,
            member as u32,
            Decoration::Offset,
            [Operand::LiteralBit32(offset)],
        );
    }
    let block = global(&mut b, constants, StorageClass::PushConstant);
    let source = global(&mut b, sampled, StorageClass::UniformConstant);
    b.decorate(
        source,
        Decoration::DescriptorSet,
        [Operand::LiteralBit32(0)],
    );
    b.decorate(
        source,
        Decoration::Binding,
        [Operand::LiteralBit32(BLIT_SOURCE)],
    );
    let coord = builtin(&mut b, vec4, StorageClass::Input, spirv::BuiltIn::FragCoord);
    let color = global(&mut b, vec4, StorageClass::Output);
    b.decorate(color, Decoration::Location, [Operand::LiteralBit32(0)]);
    let [m0, m1, m2] = [0, 1, 2].map(|v| b.constant_bit32(int, v));
    let half = b.constant_bit32(float, 0.5f32.to_bits());
    let zero = b.constant_bit32(float, 0f32.to_bits());
    let halves = b.constant_composite(vec2, [half, half]);
    let push_vec4 = b.type_pointer(None, StorageClass::PushConstant, vec4);
    let push_vec2 = b.type_pointer(None, StorageClass::PushConstant, vec2);
    let function_type = b.type_function(void, []);
    let main = b
        .begin_function(void, None, spirv::FunctionControl::NONE, function_type)
        .unwrap();
    b.begin_block(None).unwrap();
    let member = |b: &mut Builder, pointer: Word, ty: Word, index: Word| {
        let at = b.access_chain(pointer, None, block, [index]).unwrap();
        b.load(ty, None, at, None, []).unwrap()
    };
    let rect = member(&mut b, push_vec4, vec4, m0);
    let target = member(&mut b, push_vec4, vec4, m1);
    let reciprocal = member(&mut b, push_vec2, vec2, m2);
    let halves_of = |b: &mut Builder, v: Word, lanes: [u32; 2]| {
        b.vector_shuffle(vec2, None, v, v, lanes).unwrap()
    };
    let origin = halves_of(&mut b, rect, [0, 1]);
    let size = halves_of(&mut b, rect, [2, 3]);
    let target_origin = halves_of(&mut b, target, [0, 1]);
    let target_size = halves_of(&mut b, target, [2, 3]);
    let fragment = b.load(vec4, None, coord, None, []).unwrap();
    let pixel = halves_of(&mut b, fragment, [0, 1]);
    let offset = b.f_sub(vec2, None, pixel, target_origin).unwrap();
    let scaled = b.f_mul(vec2, None, offset, size).unwrap();
    let scaled = b.f_div(vec2, None, scaled, target_size).unwrap();
    let xy = b.f_add(vec2, None, origin, scaled).unwrap();
    let low = b.f_add(vec2, None, origin, halves).unwrap();
    let end = b.f_add(vec2, None, origin, size).unwrap();
    let high = b.f_sub(vec2, None, end, halves).unwrap();
    let clamp = spirv::GlslStd450Op::FClamp as u32;
    let xy = b
        .ext_inst(vec2, None, glsl, clamp, [xy, low, high].map(Operand::IdRef))
        .unwrap();
    let uv = b.f_mul(vec2, None, xy, reciprocal).unwrap();
    let texture = b.load(sampled, None, source, None, []).unwrap();
    let value = b
        .image_sample_explicit_lod(
            vec4,
            None,
            texture,
            uv,
            spirv::ImageOperands::LOD,
            [Operand::IdRef(zero)],
        )
        .unwrap();
    b.store(color, value, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(
        spirv::ExecutionModel::Fragment,
        main,
        "main",
        [coord, color],
    );
    b.execution_mode(main, spirv::ExecutionMode::OriginUpperLeft, []);
    b.module().assemble()
}
