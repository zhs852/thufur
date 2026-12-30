use crate::bytecode::Error;
use crate::{dx, program::Program, validate};

pub struct Structure {
    /// A DX program; a legacy shader has neither linkage nor phases.
    program: Option<Box<Program>>,
}

impl Structure {
    pub fn new(bytes: &[u8], stage: u32) -> Result<Self, Error> {
        let program = if dx::is_program(bytes) {
            Some(Box::new(dx::parse(bytes, stage)?))
        } else {
            validate::check(&validate::Plan::new(bytes, stage)?)?;
            None
        };
        Ok(Self { program })
    }

    pub fn linkage_valid(&self, instances: &[[u32; 2]]) -> bool {
        match &self.program {
            Some(program) => program.dx.as_ref().unwrap().linkage.valid(instances),
            None => instances.is_empty(),
        }
    }

    pub fn tessellation_phase(&self, index: u32) -> u32 {
        let Some(program) = &self.program else {
            return 0;
        };
        let t = &program.dx.as_ref().unwrap().tessellation;
        t.phases.get(index as usize).map_or(0, |phase| {
            if phase.kind == crate::dx::tessellation::PhaseKind::ControlPoint {
                t.output_points
            } else {
                phase.instances
            }
        })
    }
}
