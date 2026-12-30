//! The fragment programs that move a multisample image's samples through a
//! single-sample spread image, which copies to and from buffers can reach:
//! sample s of a run's row r is the spread's row r × samples + s. A read
//! draws the spread from the image; a write draws each sample of the image
//! from the spread in its own pass, its sample mask leaving the others.
use super::blit::{builtin, global, module};
use rspirv::{
    binary::Assemble,
    dr::{Builder, Operand},
    spirv::{self, Decoration, StorageClass, Word},
};

/// The push constants: the sample count, the run's first row of the image,
/// and for a write the sample it draws and the stencil bit it sets.
pub const SAMPLE_CONSTANTS: u32 = 16;

/// What a program moves. A read of `Stencil` reads depth and stencil; a
/// write of it sets the stencil bit of the samples whose spread has it.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Samples {
    /// A texel's bits, through an unsigned view.
    Color,
    /// A normalized alpha-only view.
    Alpha,
    /// The depth's float bits, and in a read the stencil after them.
    Depth,
    Stencil,
}

struct Program {
    b: Builder,
    uint: Word,
    int: Word,
    float: Word,
    vec4: Word,
    uvec4: Word,
    ivec2: Word,
    push_uint: Word,
    block: Word,
    coord: Word,
}

impl Program {
    fn new() -> Self {
        let (mut b, _) = module();
        let uint = b.type_int(32, 0);
        let int = b.type_int(32, 1);
        let float = b.type_float(32, None);
        let uvec4 = b.type_vector(uint, 4);
        let ivec2 = b.type_vector(int, 2);
        let vec4 = b.type_vector(float, 4);
        let constants = b.type_struct([uint; 4]);
        b.decorate(constants, Decoration::Block, []);
        for member in 0..4 {
            b.member_decorate(
                constants,
                member,
                Decoration::Offset,
                [Operand::LiteralBit32(member * 4)],
            );
        }
        let block = global(&mut b, constants, StorageClass::PushConstant);
        let push_uint = b.type_pointer(None, StorageClass::PushConstant, uint);
        let coord = builtin(&mut b, vec4, StorageClass::Input, spirv::BuiltIn::FragCoord);
        Self {
            b,
            vec4,
            uint,
            int,
            float,
            uvec4,
            ivec2,
            push_uint,
            block,
            coord,
        }
    }

    fn source(&mut self, sampled: Word, multisampled: bool, binding: u32) -> (Word, Word) {
        let b = &mut self.b;
        let image = b.type_image(
            sampled,
            spirv::Dim::Dim2D,
            0,
            0,
            multisampled.into(),
            1,
            spirv::ImageFormat::Unknown,
            None,
        );
        let variable = global(b, image, StorageClass::UniformConstant);
        b.decorate(
            variable,
            Decoration::DescriptorSet,
            [Operand::LiteralBit32(0)],
        );
        b.decorate(
            variable,
            Decoration::Binding,
            [Operand::LiteralBit32(binding)],
        );
        (image, variable)
    }

    fn output(&mut self, ty: Word) -> Word {
        let variable = global(&mut self.b, ty, StorageClass::Output);
        self.b
            .decorate(variable, Decoration::Location, [Operand::LiteralBit32(0)]);
        variable
    }

    fn begin(&mut self) -> Word {
        let void = self.b.type_void();
        let function = self.b.type_function(void, []);
        let main = self
            .b
            .begin_function(void, None, spirv::FunctionControl::NONE, function)
            .unwrap();
        self.b.begin_block(None).unwrap();
        main
    }

    fn constant(&mut self, member: u32) -> Word {
        let index = self.b.constant_bit32(self.int, member);
        let at = self
            .b
            .access_chain(self.push_uint, None, self.block, [index])
            .unwrap();
        self.b.load(self.uint, None, at, None, []).unwrap()
    }

    fn pixel(&mut self) -> (Word, Word) {
        let vec4 = self.b.type_vector(self.float, 4);
        let uvec2 = self.b.type_vector(self.uint, 2);
        let vec2 = self.b.type_vector(self.float, 2);
        let fragment = self.b.load(vec4, None, self.coord, None, []).unwrap();
        let xy = self
            .b
            .vector_shuffle(vec2, None, fragment, fragment, [0, 1])
            .unwrap();
        let xy = self.b.convert_f_to_u(uvec2, None, xy).unwrap();
        let x = self.b.composite_extract(self.uint, None, xy, [0]).unwrap();
        let y = self.b.composite_extract(self.uint, None, xy, [1]).unwrap();
        (x, y)
    }

    fn at(&mut self, x: Word, y: Word) -> Word {
        let x = self.b.bitcast(self.int, None, x).unwrap();
        let y = self.b.bitcast(self.int, None, y).unwrap();
        self.b
            .composite_construct(self.ivec2, None, [x, y])
            .unwrap()
    }

    fn finish(mut self, main: Word, interface: &[Word]) -> Vec<u32> {
        self.b.ret().unwrap();
        self.b.end_function().unwrap();
        self.b
            .entry_point(spirv::ExecutionModel::Fragment, main, "main", interface);
        self.b
            .execution_mode(main, spirv::ExecutionMode::OriginUpperLeft, []);
        self.b.module().assemble()
    }
}

/// Draws a run of rows of an image's samples into the spread, a single-sample
/// image as wide as the texels: one bound at binding 0, and for `Stencil`
/// its stencil at binding 1.
pub fn sample_read(kind: Samples) -> Vec<u32> {
    let mut p = Program::new();
    let sampled = if kind == Samples::Color {
        p.uint
    } else {
        p.float
    };
    let (image, source) = p.source(sampled, true, 0);
    let stencil = (kind == Samples::Stencil).then(|| p.source(p.uint, true, 1));
    let output = p.output(if kind == Samples::Alpha {
        p.vec4
    } else {
        p.uvec4
    });
    let main = p.begin();
    let (x, y) = p.pixel();
    let samples = p.constant(0);
    let first = p.constant(1);
    let b = &mut p.b;
    let row = b.u_div(p.uint, None, y, samples).unwrap();
    let row = b.i_add(p.uint, None, row, first).unwrap();
    let sample = b.u_mod(p.uint, None, y, samples).unwrap();
    let at = p.at(x, row);
    let b = &mut p.b;
    let fetch = |b: &mut Builder, image: Word, variable: Word, ty: Word| {
        let loaded = b.load(image, None, variable, None, []).unwrap();
        b.image_fetch(
            ty,
            None,
            loaded,
            at,
            Some(spirv::ImageOperands::SAMPLE),
            [Operand::IdRef(sample)],
        )
        .unwrap()
    };
    let value = if kind == Samples::Color {
        fetch(b, image, source, p.uvec4)
    } else if kind == Samples::Alpha {
        fetch(b, image, source, p.vec4)
    } else {
        let depth = fetch(b, image, source, p.vec4);
        let depth = b.composite_extract(p.float, None, depth, [0]).unwrap();
        let depth = b.bitcast(p.uint, None, depth).unwrap();
        let zero = b.constant_bit32(p.uint, 0);
        let stencil = stencil.map_or(zero, |(image, variable)| {
            let value = fetch(b, image, variable, p.uvec4);
            b.composite_extract(p.uint, None, value, [0]).unwrap()
        });
        b.composite_construct(p.uvec4, None, [depth, stencil, zero, zero])
            .unwrap()
    };
    p.b.store(output, value, None, []).unwrap();
    let interface = [p.coord, output];
    p.finish(main, &interface)
}

/// Draws one sample of a run of rows of an image from the spread bound at
/// binding 0: its color, its depth, or, for `Stencil`, one stencil bit,
/// where samples without it are discarded.
pub fn sample_write(kind: Samples) -> Vec<u32> {
    let mut p = Program::new();
    let (scalar, vector) = if kind == Samples::Alpha {
        (p.float, p.vec4)
    } else {
        (p.uint, p.uvec4)
    };
    let (image, source) = p.source(scalar, false, 0);
    let one = p.b.constant_bit32(p.uint, 1);
    let masks = p.b.type_array(p.int, one);
    let mask = builtin(
        &mut p.b,
        masks,
        StorageClass::Output,
        spirv::BuiltIn::SampleMask,
    );
    let output = match kind {
        Samples::Color | Samples::Alpha => Some(p.output(vector)),
        Samples::Depth => Some(builtin(
            &mut p.b,
            p.float,
            StorageClass::Output,
            spirv::BuiltIn::FragDepth,
        )),
        Samples::Stencil => None,
    };
    let main = p.begin();
    let (x, y) = p.pixel();
    let samples = p.constant(0);
    let first = p.constant(1);
    let sample = p.constant(2);
    let bit = p.constant(3);
    let b = &mut p.b;
    let row = b.i_sub(p.uint, None, y, first).unwrap();
    let row = b.i_mul(p.uint, None, row, samples).unwrap();
    let row = b.i_add(p.uint, None, row, sample).unwrap();
    let at = p.at(x, row);
    let b = &mut p.b;
    let zero = b.constant_bit32(p.int, 0);
    let loaded = b.load(image, None, source, None, []).unwrap();
    let value = b
        .image_fetch(
            vector,
            None,
            loaded,
            at,
            Some(spirv::ImageOperands::LOD),
            [Operand::IdRef(zero)],
        )
        .unwrap();
    let selected = b.shift_left_logical(p.uint, None, one, sample).unwrap();
    let selected = b.bitcast(p.int, None, selected).unwrap();
    let output_int = b.type_pointer(None, StorageClass::Output, p.int);
    let first_mask = b.access_chain(output_int, None, mask, [zero]).unwrap();
    b.store(first_mask, selected, None, []).unwrap();
    match kind {
        Samples::Color | Samples::Alpha => b.store(output.unwrap(), value, None, []).unwrap(),
        Samples::Depth => {
            let word = b.composite_extract(p.uint, None, value, [0]).unwrap();
            let depth = b.bitcast(p.float, None, word).unwrap();
            b.store(output.unwrap(), depth, None, []).unwrap();
        }
        Samples::Stencil => {
            let word = b.composite_extract(p.uint, None, value, [1]).unwrap();
            let shifted = b.shift_right_logical(p.uint, None, word, bit).unwrap();
            let set = b.bitwise_and(p.uint, None, shifted, one).unwrap();
            let none = b.constant_bit32(p.uint, 0);
            let bool_type = b.type_bool();
            let clear = b.i_equal(bool_type, None, set, none).unwrap();
            let (discard, merge) = (b.id(), b.id());
            b.selection_merge(merge, spirv::SelectionControl::NONE)
                .unwrap();
            b.branch_conditional(clear, discard, merge, []).unwrap();
            b.begin_block(Some(discard)).unwrap();
            b.kill().unwrap();
            b.begin_block(Some(merge)).unwrap();
        }
    }
    if kind == Samples::Depth {
        p.b.execution_mode(main, spirv::ExecutionMode::DepthReplacing, []);
    }
    let mut interface = vec![p.coord, mask];
    interface.extend(output);
    p.finish(main, &interface)
}
