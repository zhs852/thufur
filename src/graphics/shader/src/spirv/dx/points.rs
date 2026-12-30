use crate::bytecode::Error;
use crate::spirv::{Emitter, failure};
use rspirv::spirv::{Decoration, GlslStd450Op, StorageClass, Word};

#[derive(Clone, Copy, Default)]
pub(super) struct Points {
    array: Word,
    pub count: u32,
    pub registers: u32,
}

impl Points {
    pub fn new(e: &mut Emitter, count: u32, registers: u32) -> Self {
        let zero = e.vec4([0.; 4]);
        let length = e.uint(registers);
        let point = e.b.type_array(e.t.vec4, length);
        let initial =
            e.b.constant_composite(point, vec![zero; registers as usize]);
        let length = e.uint(count);
        let array = e.b.type_array(point, length);
        let initial = e.b.constant_composite(array, vec![initial; count as usize]);
        Self {
            array: e.private(array, initial),
            count,
            registers,
        }
    }

    pub fn fill(
        self,
        e: &mut Emitter,
        registers: impl IntoIterator<Item = u32>,
        length: u32,
    ) -> Result<(), Error> {
        let size = e.uint(length);
        let ty = e.b.type_array(e.t.vec4, size);
        for register in registers {
            let variable = e.interface(ty, StorageClass::Input);
            e.decorate(variable, Decoration::Location, &[register]);
            let values = e.load(ty, variable)?;
            for point in 0..self.count.min(length) {
                let value = e.lane(e.t.vec4, values, point)?;
                self.store(e, point, register, value)?;
            }
        }
        Ok(())
    }

    pub fn store(
        self,
        e: &mut Emitter,
        point: u32,
        register: u32,
        value: Word,
    ) -> Result<(), Error> {
        if point >= self.count || register >= self.registers {
            return Ok(());
        }
        let indexes = [e.int(point as i32), e.int(register as i32)];
        let pointer = e.chain(e.t.vec4, StorageClass::Private, self.array, &indexes)?;
        e.store(pointer, value)
    }

    pub fn at(self, e: &mut Emitter, point: Word, register: u32) -> Result<Word, Error> {
        if register >= self.registers {
            return Ok(e.vec4([0.; 4]));
        }
        let (first, last) = (e.int(0), e.int(self.count as i32 - 1));
        let point = e.glsl(e.t.int, GlslStd450Op::SClamp, &[point, first, last])?;
        let register = e.int(register as i32);
        let pointer = e.chain(
            e.t.vec4,
            StorageClass::Private,
            self.array,
            &[point, register],
        )?;
        e.load(e.t.vec4, pointer)
    }

    pub fn read(self, e: &mut Emitter, index: usize) -> Result<Word, Error> {
        let (point, register) = ((index / 32) as u32, (index % 32) as u32);
        if point >= self.count || register >= self.registers {
            return Ok(e.vec4([0.; 4]));
        }
        let indexes = [e.int(point as i32), e.int(register as i32)];
        let pointer = e.chain(e.t.vec4, StorageClass::Private, self.array, &indexes)?;
        e.load(e.t.vec4, pointer)
    }

    /// A relative read, as the parser lowers it: sources 1 and 2 add to
    /// the point and register bases in source 3's first two lanes, and the
    /// register must lie in the range its last two lanes bound.
    pub fn load(self, e: &mut Emitter, sources: &[Option<Word>; 5]) -> Result<Word, Error> {
        let uint = e.t.uint;
        let x = |e: &mut Emitter, k: usize| {
            let value = sources[k].ok_or_else(failure)?;
            let value = e.lane(e.t.float, value, 0)?;
            e.b.bitcast(uint, None, value).map_err(|_| failure())
        };
        let (point, register) = (x(e, 1)?, x(e, 2)?);
        let bases = sources[3].ok_or_else(failure)?;
        let bases = e.b.bitcast(e.t.uvec4, None, bases).map_err(|_| failure())?;
        let mut lanes = [0; 4];
        for (k, lane) in lanes.iter_mut().enumerate() {
            *lane = e.lane(uint, bases, k as u32)?;
        }
        let [point_base, register_base, start, end] = lanes;
        let point =
            e.b.i_add(uint, None, point, point_base)
                .map_err(|_| failure())?;
        let register =
            e.b.i_add(uint, None, register, register_base)
                .map_err(|_| failure())?;
        let (count, registers) = (e.uint(self.count), e.uint(self.registers));
        let tests = [
            (register, start, true),
            (register, end, false),
            (point, count, false),
            (register, registers, false),
        ];
        let mut inside = e.boolean(true);
        for (value, bound, above) in tests {
            let test = if above {
                e.b.u_greater_than_equal(e.t.boolean, None, value, bound)
            } else {
                e.b.u_less_than(e.t.boolean, None, value, bound)
            }
            .map_err(|_| failure())?;
            inside =
                e.b.logical_and(e.t.boolean, None, inside, test)
                    .map_err(|_| failure())?;
        }
        let one = e.uint(1);
        let clamp = |e: &mut Emitter, value, count| {
            let last = e.b.i_sub(uint, None, count, one).map_err(|_| failure())?;
            e.glsl(uint, GlslStd450Op::UMin, &[value, last])
        };
        let point = clamp(e, point, count)?;
        let register = clamp(e, register, registers)?;
        let pointer = e.chain(
            e.t.vec4,
            StorageClass::Private,
            self.array,
            &[point, register],
        )?;
        let value = e.load(e.t.vec4, pointer)?;
        let zero = e.vec4([0.; 4]);
        let inside = e.splat(e.t.bvec4, inside)?;
        e.select(e.t.vec4, inside, value, zero)
    }
}
