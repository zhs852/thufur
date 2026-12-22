//! Shader slots: the tokens each holds, checked when defined, and the
//! programs they make: a legacy one for the image kinds a draw binds to its
//! samplers, a DX one as it is. Checking translates the whole program, so
//! while commands decode it runs on the pipelines' threads.
use super::{INVALID, Vulkan, builds::SMALL, context::Features, reads::Wakeup};
use crate::backend::*;
use ash::vk::ShaderStageFlags as Stages;
use std::{
    cell::LazyCell,
    collections::{HashMap, VecDeque},
    rc::Rc,
    sync::{Arc, Mutex},
};
use thufur_shader::{
    bytecode::{Opcode, Stage},
    program::{Program, Semantic},
    reflection::{StorageBinding, storage_bindings},
    spirv::{self, dx},
};

struct Defined {
    tokens: Arc<[u8]>,
    program: Arc<Program>,
    /// Which definition this is, for what is made from it.
    id: u64,
    /// The sampler types the program declares, two bits a sampler.
    declared: u32,
}

/// A program for one set of bound image kinds, with its packed constants.
pub struct Compiled {
    pub id: u64,
    /// The sampler types it was made for.
    pub types: u32,
    /// The bytes of its tokens.
    pub bytes: usize,
    pub program: Arc<Program>,
    pub constants: Vec<spirv::Constant>,
    /// A DX program's texture arguments and the sampler slots it samples
    /// with.
    pub resources: Vec<dx::Resource>,
    pub samplers: u16,
    /// The buffers a stage binds directly, in binding order.
    pub storage: Vec<StorageBinding>,
}

#[derive(Default)]
pub struct Programs {
    defined: HashMap<(u32, u32), Defined>,
    last: u64,
    compiled: HashMap<(u64, u32), Rc<Compiled>>,
    checks: Arc<Mutex<Checks>>,
    /// The definition the device waits for.
    awaited: Option<Definition>,
}

/// A stage and its tokens.
type Definition = (u32, Arc<[u8]>);

/// A program the device can run.
#[derive(Clone)]
pub struct Checked {
    pub program: Arc<Program>,
    /// A compute program's SPIR-V, which no other stage shapes.
    pub words: Vec<u32>,
}

/// The tokens of the definitions kept once checked, as a guest binds the
/// same ones again.
const KEPT: usize = 8 << 20;

/// What came of checking each definition; none while a thread checks it.
#[derive(Default)]
struct Checks {
    known: HashMap<Definition, Option<Result<Arc<Checked>, i32>>>,
    finished: VecDeque<Definition>,
    bytes: usize,
}

impl Checks {
    fn finish(&mut self, definition: Definition, checked: Result<Arc<Checked>, i32>) {
        self.bytes += definition.1.len();
        self.known.insert(definition.clone(), Some(checked));
        self.finished.push_back(definition);
        while self.bytes > KEPT && self.finished.len() > 1 {
            let oldest = self.finished.pop_front().unwrap();
            self.bytes -= oldest.1.len();
            self.known.remove(&oldest);
        }
    }
}

/// What a check asks of the device.
#[derive(Clone, Copy)]
struct Rules {
    features: Features,
    wide_views: bool,
    mutable_views: bool,
}

fn compiled(id: u64, types: u32, bytes: usize, program: Arc<Program>) -> Result<Compiled, i32> {
    let (resources, samplers) = if program.dx.is_some() {
        dx::resources(&program).map_err(|_| INVALID)?
    } else {
        (Vec::new(), 0)
    };
    Ok(Compiled {
        id,
        types,
        bytes,
        constants: spirv::constants(&program),
        storage: match &program.dx {
            Some(b) if b.root.is_none() => storage_bindings(b).collect(),
            _ => Vec::new(),
        },
        program,
        resources,
        samplers,
    })
}

/// Two bits a sampler, of the types `legacy::sampling` takes.
fn types(p: &Program) -> u32 {
    p.samplers.iter().fold(0, |types, &s| {
        types | u32::from(p.sampler_types[usize::from(s)] - 2) << (2 * s)
    })
}

impl Vulkan {
    /// A stage's program in `slot`, its samplers typed as `bound` says
    /// where bit `s` of `mask` is set and as declared elsewhere.
    pub(super) fn program(
        &self,
        stage: u32,
        slot: u32,
        bound: u32,
        mask: u32,
    ) -> Result<Rc<Compiled>, i32> {
        let mut programs = self.programs.borrow_mut();
        let defined = programs.defined.get(&(stage, slot)).ok_or(INVALID)?;
        let pick = (0..16)
            .filter(|s| mask & 1 << s != 0)
            .fold(0, |bits, s| bits | 3 << (2 * s));
        let types = if defined.program.dx.is_some() {
            0
        } else {
            defined.declared & !pick | bound & pick
        };
        let (id, tokens) = (defined.id, defined.tokens.clone());
        if let Some(compiled) = programs.compiled.get(&(id, types)) {
            return Ok(compiled.clone());
        }
        let program = if defined.program.dx.is_some() {
            defined.program.clone()
        } else {
            let tokens =
                thufur_shader::legacy::sampling(&tokens, stage, types).map_err(|_| INVALID)?;
            Program::parse(&tokens, stage).map_err(|_| INVALID)?.into()
        };
        let compiled = Rc::new(compiled(id, types, tokens.len(), program)?);
        programs.compiled.insert((id, types), compiled.clone());
        Ok(compiled)
    }

    /// What came of checking `tokens`, checked here unless `wake` can say
    /// when a thread has: none until then.
    pub(super) fn checked(
        &self,
        stage: u32,
        tokens: &[u8],
        wake: Option<Wakeup>,
    ) -> Option<Result<Arc<Checked>, i32>> {
        let checks = self.programs.borrow().checks.clone();
        let definition = (stage, Arc::from(tokens));
        let mut held = checks.lock().unwrap();
        let found = held.known.get(&definition).cloned();
        if let Some(Some(checked)) = found {
            return Some(checked);
        }
        let rules = Rules {
            features: self.context.features,
            wide_views: self.wide_views(),
            mutable_views: self.mutable_views(),
        };
        let Some(wake) = wake else {
            drop(held);
            return Some(rules.check(stage, tokens).map(Arc::new));
        };
        if found.is_none() {
            held.known.insert(definition.clone(), None);
            drop(held);
            self.builds.run(tokens.len() < SMALL, move || {
                let checked = rules.check(stage, &definition.1).map(Arc::new);
                checks.lock().unwrap().finish(definition, checked);
                wake.call();
            });
        }
        None
    }

    /// `checked` for a definition the device waits for: `checking` until a
    /// thread is done with it.
    pub(super) fn await_checked(
        &self,
        stage: u32,
        tokens: &[u8],
        wake: Option<Wakeup>,
    ) -> Option<Result<Arc<Checked>, i32>> {
        let checked = self.checked(stage, tokens, wake);
        let awaited = checked.is_none().then(|| (stage, Arc::from(tokens)));
        self.programs.borrow_mut().awaited = awaited;
        checked
    }

    /// Whether the definition the device waits for is still being checked.
    pub(super) fn checking(&self) -> bool {
        let programs = self.programs.borrow();
        programs.awaited.as_ref().is_some_and(|definition| {
            let checks = programs.checks.lock().unwrap();
            matches!(checks.known.get(definition), Some(None))
        })
    }

    /// An SM5-only stage's program, once checked.
    pub(super) fn native_program(&self, checked: &Checked, bytes: usize) -> Result<Compiled, i32> {
        let mut programs = self.programs.borrow_mut();
        programs.last += 1;
        compiled(programs.last, 0, bytes, checked.program.clone())
    }

    /// Forgets a slot's definition and what was made from it.
    fn forget(&self, stage: u32, slot: u32) {
        let Some(old) = self.programs.borrow_mut().defined.remove(&(stage, slot)) else {
            return;
        };
        self.programs
            .borrow_mut()
            .compiled
            .retain(|&(id, _), _| id != old.id);
        self.evict_pipelines(old.id);
    }

    fn install(&self, slot: u32, stage: u32, tokens: &[u8], program: Arc<Program>) {
        self.forget(stage, slot);
        let mut programs = self.programs.borrow_mut();
        programs.last += 1;
        let defined = Defined {
            tokens: tokens.into(),
            id: programs.last,
            declared: if program.dx.is_some() {
                0
            } else {
                types(&program)
            },
            program,
        };
        programs.defined.insert((stage, slot), defined);
    }

    /// Defines a shader, pending while a thread that then calls `wake`
    /// checks it.
    pub(super) fn define_shader(
        &self,
        slot: u32,
        stage: u32,
        tokens: &[u8],
        wake: Option<Wakeup>,
    ) -> Status {
        if stage > 2 {
            return Status::Failed(INVALID);
        }
        match self.await_checked(stage, tokens, wake) {
            Some(Ok(checked)) => {
                self.install(slot, stage, tokens, checked.program.clone());
                Status::Done
            }
            Some(Err(failure)) => Status::Failed(failure),
            None => Status::Pending,
        }
    }
}

impl Rules {
    /// A stage's program, refused if the device lacks what it needs or the
    /// emitter cannot translate it: neither may wait for a draw.
    fn check(&self, stage: u32, tokens: &[u8]) -> Result<Checked, i32> {
        if stage == 2 && !self.features.geometry {
            return Err(super::unsupported("geometry shaders", INVALID));
        }
        let program = Program::parse(tokens, stage).map_err(|_| INVALID)?;
        let native = stage > 2;
        if native && program.dx.is_none() {
            return Err(INVALID);
        }
        if let Some(what) = self.missing_feature(&program) {
            return Err(super::unsupported(what, INVALID));
        }
        let alone = spirv::Linkage {
            targets: if native { 0 } else { program.color_mask },
            ..Default::default()
        };
        let compute = program.stage == Stage::Compute;
        let interface = dx::Interface {
            mutable_views: compute && self.mutable_views,
            ..Default::default()
        };
        let words = if program.dx.is_some() {
            dx::translate(&program, &alone, &interface)
        } else {
            spirv::translate(&program, &alone, 0)
        }
        .map_err(|_| INVALID)?;
        Ok(Checked {
            program: program.into(),
            words: if compute { words } else { Vec::new() },
        })
    }

    /// What a DX program needs that the device lacks.
    fn missing_feature(&self, program: &Program) -> Option<&'static str> {
        let bindings = program.dx.as_ref()?;
        let features = &self.features;
        let inputs = || program.inputs.values().flatten();
        let outputs = || program.outputs.values().flatten();
        let stores = match program.stage {
            Stage::Vertex | Stage::Hull | Stage::Domain | Stage::Geometry => features.vertex_stores,
            Stage::Fragment => features.fragment_stores,
            _ => true,
        };
        let writes = || {
            bindings
                .buffers
                .range(THUFUR_DX_RESOURCES..THUFUR_STORAGE_CONSTANT_BASE)
                .next()
                .is_some()
        };
        let resources =
            LazyCell::new(|| dx::resources(program).map_or(Vec::new(), |(resources, _)| resources));
        let cube_arrays = || resources.iter().any(|r| r.shape == dx::Shape::CubeArray);
        let images = || resources.iter().any(|r| r.access != dx::Access::View);
        let typed = || storage_bindings(bindings).any(|b| b.written_typed());
        if !features.clip_distance && outputs().any(|d| d.semantic.clip_distance()) {
            Some("clip distances")
        } else if !features.cull_distance
            && outputs().any(|d| matches!(d.semantic, Semantic::Usage(14, 6 | 7)))
        {
            Some("cull distances")
        } else if !features.geometry && inputs().any(|d| d.semantic == Semantic::Usage(14, 3)) {
            Some("primitive IDs in pixel shaders")
        } else if !features.viewports && inputs().any(|d| d.semantic == Semantic::Usage(14, 10)) {
            Some("viewport indices in pixel shaders")
        } else if !features.sample_shading
            && (inputs().any(|d| d.sample || d.semantic == Semantic::Usage(14, 8))
                || program.code.iter().any(|i| {
                    matches!(
                        i.op,
                        Opcode::EvalCentroid | Opcode::EvalSampleIndex | Opcode::EvalSnapped
                    )
                }))
        {
            Some("sample-rate shading")
        } else if !features.gather_offsets
            && (program.code.iter())
                .any(|i| matches!(i.op, Opcode::Gather4Offset | Opcode::Gather4OffsetCompare))
        {
            Some("gathers at computed offsets")
        } else if !features.cube_arrays && cube_arrays() {
            Some("cube array views")
        } else if !stores && (writes() || images()) {
            Some("UAVs in this stage")
        } else if !features.storage_images && (images() || typed()) {
            Some("typed UAVs")
        } else if !features.compute_derivatives && bindings.compute_derivatives() {
            Some("compute shader derivatives")
        } else if program.code.iter().any(|i| i.op.wave())
            && !features.waves.contains(match program.stage {
                Stage::Vertex => Stages::VERTEX,
                Stage::Fragment => Stages::FRAGMENT,
                Stage::Geometry => Stages::GEOMETRY,
                Stage::Hull => Stages::TESSELLATION_CONTROL,
                Stage::Domain => Stages::TESSELLATION_EVALUATION,
                Stage::Compute => Stages::COMPUTE,
            })
        {
            Some("32-lane waves")
        } else if !self.wide_views
            && (program.code.iter()).any(|i| {
                matches!(i.op, Opcode::WideAtomic | Opcode::WideAtomicCompareExchange)
                    && i.operands[1].kind() == 10
            })
        {
            Some("64-bit image atomics")
        } else if !features.tiled
            && (program.code.iter()).any(|i| i.status.is_some() || i.lod_clamp.is_some())
        {
            Some("tiled resource feedback and level clamps")
        } else if !features.indexed_bindings
            && (dx::indexed_views(program)
                || dx::indexed_samplers(program)
                || (bindings.root.is_none()
                    && program
                        .code
                        .iter()
                        .any(|i| i.op == Opcode::ConstantLoadIndexed)))
        {
            Some("dynamically indexed shader bindings")
        } else {
            None
        }
    }
}

impl Shaders for Vulkan {
    fn define(&self, slot: u32, stage: u32, tokens: &[u8]) -> Status {
        self.define_shader(slot, stage, tokens, None)
    }

    fn destroy(&self, slot: u32, stage: u32) -> i32 {
        self.forget(stage, slot);
        0
    }
}
