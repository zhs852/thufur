//! What `dx.entryPoints` says about a shader: its signatures, resources and
//! stage properties.
use crate::module::{Constant, Definition, Metadata, Module, ValueId};
use crate::{Error, Result};

const SIGNATURE_REGISTERS: u32 = 32;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Element {
    pub id: u32,
    /// DXIL's semantic kind: 0 arbitrary, 3 position, 16 target and so on.
    pub semantic: u32,
    pub float: bool,
    /// A signed 16-bit component type, which a target reads sign-extended.
    pub short_signed: bool,
    pub interpolation: u32,
    /// The semantic index of its first row; FXC's signature, as the runtime
    /// converts it, gives each index of an array its own element.
    pub index: u32,
    pub rows: u32,
    pub columns: u32,
    pub start_row: u32,
    pub start_column: u32,
    pub stream: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    ShaderResource,
    UnorderedAccess,
    ConstantBuffer,
    Sampler,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resource {
    pub class: Class,
    pub id: u32,
    pub space: u32,
    pub lower: u32,
    pub upper: u32,
    /// 1 to 9 textures, 10 typed, 11 raw, 12 structured buffers.
    pub shape: u32,
    /// A constant buffer's bytes, or a structured buffer's stride.
    pub size: u32,
    /// 1 float, 3 signed, 4 unsigned, as a declaration's return type.
    pub returns: u32,
    pub coherent: bool,
    pub counter: bool,
    pub comparison: bool,
    pub samples: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Geometry {
    pub input: u32,
    pub max_vertices: u32,
    pub stream_mask: u32,
    pub topology: u32,
    pub instances: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tessellation {
    pub patch_function: Option<ValueId>,
    pub input_points: u32,
    pub output_points: u32,
    pub domain: u32,
    pub partitioning: u32,
    pub primitive: u32,
    pub max_factor_bits: u32,
}

#[derive(Clone, Debug, Default)]
pub struct Entry {
    /// None for a hull shader whose control points pass through.
    pub function: Option<ValueId>,
    pub inputs: Vec<Element>,
    pub outputs: Vec<Element>,
    pub patch: Vec<Element>,
    pub resources: Vec<Resource>,
    pub threads: Option<[u32; 3]>,
    pub geometry: Geometry,
    pub tessellation: Tessellation,
    pub early_depth: bool,
    pub flags: u64,
}

impl Entry {
    /// The input register past every row the signature places, which takes
    /// a pixel shader's sample index: DXIL reads it through dx.op.sampleIndex
    /// from outside the signature, and SM5 declares it as an input.
    pub fn sample_index_row(&self) -> u32 {
        self.inputs
            .iter()
            .filter(|e| e.start_row != u32::MAX)
            .map(|e| e.start_row + e.rows)
            .max()
            .unwrap_or(0)
    }
}

struct Reader<'a> {
    module: &'a Module,
}

impl Reader<'_> {
    fn node(&self, id: Option<u32>) -> Result<&[Option<u32>]> {
        match id.and_then(|id| self.module.metadata.get(id as usize)) {
            Some(Metadata::Node(operands)) => Ok(operands),
            None => Ok(&[]),
            _ => Err(Error::Malformed("metadata is not a node")),
        }
    }

    fn value(&self, id: Option<u32>) -> Result<ValueId> {
        match id.and_then(|id| self.module.metadata.get(id as usize)) {
            Some(Metadata::Value { value, .. }) => Ok(*value),
            _ => Err(Error::Malformed("metadata is not a value")),
        }
    }

    fn int(&self, id: Option<u32>) -> Result<u64> {
        match self.module.value(self.value(id)?)?.definition {
            Definition::Constant(Constant::Int(value)) => Ok(value as u64),
            Definition::Constant(Constant::Null) => Ok(0),
            _ => Err(Error::Malformed("metadata is not an integer")),
        }
    }

    fn int32(&self, id: Option<u32>) -> Result<u32> {
        Ok(self.int(id)? as u32)
    }

    /// A property list: tag and value, in pairs.
    fn pairs(&self, id: Option<u32>) -> Result<Vec<(u64, Option<u32>)>> {
        self.node(id)?
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&[tag, value]| Ok((self.int(tag)?, value)))
            .collect()
    }

    fn signature(&self, id: Option<u32>) -> Result<Vec<Element>> {
        let mut out = Vec::new();
        for element in self.node(id)? {
            let e = self.node(*element)?;
            let word = |at: usize| self.int32(e.get(at).copied().flatten());
            let index = match e.get(4).copied().flatten() {
                Some(list) => match self.node(Some(list))?.first() {
                    Some(&first) => self.int32(first)?,
                    None => 0,
                },
                None => 0,
            };
            let mut stream = 0;
            for (tag, value) in self.pairs(e.get(10).copied().flatten())? {
                if tag == 0 {
                    stream = self.int32(value)?;
                }
            }
            let (rows, start_row, start_column) = (word(6)?, word(8)?, word(9)?);
            let placed = start_row != u32::MAX;
            if placed && (start_row.saturating_add(rows) > SIGNATURE_REGISTERS || start_column > 3)
            {
                return Err(Error::Malformed("signature element"));
            }
            out.push(Element {
                id: word(0)?,
                semantic: word(3)?,
                float: matches!(word(2)?, 8..=10),
                short_signed: word(2)? == 2,
                interpolation: word(5)?,
                index,
                rows,
                columns: word(7)?,
                start_row,
                start_column,
                stream,
            });
        }
        Ok(out)
    }

    fn resource(&self, class: Class, id: Option<u32>) -> Result<Resource> {
        let r = self.node(id)?;
        let word = |at: usize| self.int32(r.get(at).copied().flatten());
        let lower = word(4)?;
        let count = word(5)?;
        let mut out = Resource {
            class,
            id: word(0)?,
            space: word(3)?,
            lower,
            upper: if count == u32::MAX {
                u32::MAX
            } else {
                lower
                    .checked_add(count.max(1) - 1)
                    .ok_or(Error::Malformed("resource range"))?
            },
            shape: 0,
            size: 0,
            returns: 5,
            coherent: false,
            counter: false,
            comparison: false,
            samples: 0,
        };
        let properties = |at: usize| self.pairs(r.get(at).copied().flatten());
        let mut read = |tags: Vec<(u64, Option<u32>)>| -> Result<()> {
            for (tag, value) in tags {
                match tag {
                    0 => out.returns = returns(self.int32(value)?),
                    1 => out.size = self.int32(value)?,
                    _ => {}
                }
            }
            Ok(())
        };
        match class {
            Class::ShaderResource => {
                read(properties(8)?)?;
                out.shape = word(6)?;
                out.samples = word(7)?;
            }
            Class::UnorderedAccess => {
                read(properties(10)?)?;
                out.shape = word(6)?;
                out.coherent = word(7)? != 0;
                out.counter = word(8)? != 0;
            }
            Class::ConstantBuffer => out.size = word(6)?,
            Class::Sampler => out.comparison = word(6)? == 1,
        }
        Ok(out)
    }
}

/// DXIL's component type as a declaration's return type.
pub(crate) fn returns(component: u32) -> u32 {
    match component {
        2 | 4 | 6 => 3,
        1 | 3 | 5 | 7 => 4,
        _ => 5,
    }
}

impl Entry {
    pub fn read(module: &Module) -> Result<Self> {
        let reader = Reader { module };
        let entries = module
            .named
            .get("dx.entryPoints")
            .ok_or(Error::Malformed("no entry point"))?;
        let entry = reader.node(entries.first().copied())?;
        let mut out = Self {
            function: match entry.first().copied().flatten() {
                Some(id) => Some(reader.value(Some(id))?),
                None => None,
            },
            ..Self::default()
        };
        let signatures = reader.node(entry.get(2).copied().flatten())?;
        out.inputs = reader.signature(signatures.first().copied().flatten())?;
        out.outputs = reader.signature(signatures.get(1).copied().flatten())?;
        out.patch = reader.signature(signatures.get(2).copied().flatten())?;
        let resources = reader.node(entry.get(3).copied().flatten())?;
        let classes = [
            Class::ShaderResource,
            Class::UnorderedAccess,
            Class::ConstantBuffer,
            Class::Sampler,
        ];
        for (at, class) in classes.into_iter().enumerate() {
            for resource in reader.node(resources.get(at).copied().flatten())? {
                out.resources.push(reader.resource(class, *resource)?);
            }
        }
        for (tag, value) in reader.pairs(entry.get(4).copied().flatten())? {
            match tag {
                0 => {
                    out.flags = reader.int(value)?;
                    out.early_depth = out.flags & 8 != 0;
                }
                1 => {
                    let g = reader.node(value)?;
                    let word = |at: usize| reader.int32(g.get(at).copied().flatten());
                    out.geometry = Geometry {
                        input: word(0)?,
                        max_vertices: word(1)?,
                        stream_mask: word(2)?,
                        topology: word(3)?,
                        instances: word(4)?,
                    };
                }
                2 => {
                    let d = reader.node(value)?;
                    out.tessellation.domain = reader.int32(d.first().copied().flatten())?;
                    out.tessellation.input_points = reader.int32(d.get(1).copied().flatten())?;
                }
                3 => {
                    let h = reader.node(value)?;
                    let word = |at: usize| reader.int32(h.get(at).copied().flatten());
                    out.tessellation = Tessellation {
                        patch_function: Some(reader.value(h.first().copied().flatten())?),
                        input_points: word(1)?,
                        output_points: word(2)?,
                        domain: word(3)?,
                        partitioning: word(4)?,
                        primitive: word(5)?,
                        // Zero, as the runtime's conversion of DXBC writes
                        // for none, is D3D's largest factor.
                        max_factor_bits: match module
                            .value(reader.value(h.get(6).copied().flatten())?)?
                            .definition
                        {
                            Definition::Constant(Constant::Float(bits)) if bits != 0 => bits as u32,
                            _ => 0x4280_0000,
                        },
                    };
                }
                4 => {
                    let t = reader.node(value)?;
                    let word = |at: usize| reader.int32(t.get(at).copied().flatten());
                    out.threads = Some([word(0)?, word(1)?, word(2)?]);
                }
                // A compute shader's wave size, 11 one size and 23 a range
                // with a preference, must allow the device's 32 lanes.
                11 | 23 => {
                    let sizes = reader.node(value)?;
                    let size = |at: usize| reader.int32(sizes.get(at).copied().flatten());
                    let low = size(0)?;
                    let high = if tag == 23 { size(1)? } else { low };
                    if !(low..=high).contains(&32) {
                        return Err(Error::Unsupported("wave size"));
                    }
                }
                _ => {}
            }
        }
        Ok(out)
    }
}
