use super::Sm5;
use crate::base::*;
use std::collections::BTreeMap;
use thufur_svga::stream::{Declaration, Layout, layout_entries};

const LIMIT: usize = 64 * 1024 * 1024;
const ENTRY: usize = 2048;
const OBJECTS: usize = thufur_driver_protocol::svga::OTABLE_MAX_BYTES / ENTRY;
const DECLARATIONS: u32 = 8192;
/// The words of an entry that describe its declarations: their count, the
/// four strides, the rasterized stream, the stride count, and the memory
/// object and offset they live at.
const FIELDS: [usize; 9] = [0, 1028, 1032, 1036, 1040, 1044, 1048, 1052, 1056];
const DEFINED: usize = 1060;

type Signature = [u32; 9];

pub struct Object {
    signature: Signature,
    declarations: Vec<Declaration>,
}

impl Object {
    fn bytes(&self) -> usize {
        self.declarations.len() * 16 + 36
    }

    fn layout(&self) -> R<Layout> {
        if !valid(&self.signature) {
            return Err(c"invalid MOB stream-output metadata");
        }
        let strides = self.signature[1..5].try_into().unwrap();
        layout_entries(&self.declarations, strides, self.signature[5])
    }
}

pub struct Binding {
    pub mob: u32,
    pub offset: u32,
    pub bytes: u32,
    pub size: u32,
    pub entry: [u8; ENTRY],
}

pub struct Declarations {
    cid: u32,
    id: u32,
    object: Option<Object>,
}

fn valid(v: &Signature) -> bool {
    let strides = &v[1..5];
    v[0] <= 512
        && v[6] <= 4
        && (v[5] < 4 || v[5] == u32::MAX)
        && strides.iter().all(|s| *s <= 2048 && s.is_multiple_of(4))
        && strides[v[6].min(4) as usize..].iter().all(|s| *s == 0)
        && v[8].is_multiple_of(4)
}

fn signature(entry: &[u8]) -> R<Signature> {
    if entry.len() != ENTRY || entry[DEFINED] != 1 {
        return Err(c"MOB stream-output object is not defined");
    }
    let values = FIELDS.map(|at| u32::from_le_bytes(entry[at..at + 4].try_into().unwrap()));
    if !valid(&values) {
        return Err(c"invalid MOB stream-output object");
    }
    Ok(values)
}

pub fn binding(entry: Option<&[u8]>, words: &[u32]) -> R<Box<Binding>> {
    let (Some(entry), &[_, mob, offset, size]) = (entry, words) else {
        return Err(c"invalid MOB stream-output binding length");
    };
    let values = signature(entry)?;
    let bytes = if mob == u32::MAX { 0 } else { values[0] * 16 };
    if offset & 3 != 0
        || size & 3 != 0
        || size < bytes
        || offset.checked_add(size).is_none()
        || mob == u32::MAX && (offset != 0 || size != 0)
    {
        return Err(c"invalid MOB stream-output binding range");
    }
    let mut binding = Box::new(Binding {
        mob,
        offset,
        bytes,
        size,
        entry: entry.try_into().unwrap(),
    });
    binding.entry[1052..1056].copy_from_slice(&mob.to_le_bytes());
    binding.entry[1056..1060].copy_from_slice(&offset.to_le_bytes());
    Ok(binding)
}

fn declaration(entry: &[u8; 16]) -> Io<Declaration> {
    let word = |at: usize| u32::from_le_bytes(entry[at..at + 4].try_into().unwrap());
    if entry[9..12] != [0; 3] {
        return Err(-libc::EINVAL);
    }
    Ok(Declaration {
        slot: word(0),
        register: word(4),
        mask: entry[8].into(),
        stream: word(12),
    })
}

impl Sm5 {
    fn declaration_bytes(&self) -> usize {
        let objects = self.contexts.values().flat_map(|c| c.streams.values());
        objects.map(Object::bytes).sum()
    }

    pub fn read_declarations(
        &self,
        cid: u32,
        id: u32,
        entry: &[u8],
        data: &[u8],
    ) -> Io<Declarations> {
        if cid == u32::MAX || id as usize >= OBJECTS || data.len() > DECLARATIONS as usize {
            return Err(-libc::EINVAL);
        }
        let signature = signature(entry).map_err(|_| -libc::EINVAL)?;
        if signature[7] == u32::MAX {
            if !data.is_empty() {
                return Err(-libc::EINVAL);
            }
            return Ok(Declarations {
                cid,
                id,
                object: None,
            });
        }
        if data.len() != signature[0] as usize * 16 {
            return Err(-libc::EINVAL);
        }
        let mut declarations = Vec::new();
        declarations
            .try_reserve_exact(signature[0] as usize)
            .map_err(|_| -libc::ENOMEM)?;
        for entry in data.as_chunks::<16>().0 {
            declarations.push(declaration(entry)?);
        }
        let object = Object {
            signature,
            declarations,
        };
        object.layout().map_err(|_| -libc::EINVAL)?;
        let old = self.contexts.get(&cid).and_then(|c| c.streams.get(&id));
        if self.declaration_bytes() - old.map_or(0, Object::bytes) + object.bytes() > LIMIT {
            return Err(-libc::ENOSPC);
        }
        Ok(Declarations {
            cid,
            id,
            object: Some(object),
        })
    }

    pub fn commit_declarations(&mut self, declarations: Declarations) {
        let streams = &mut self.context_mut(declarations.cid).streams;
        match declarations.object {
            Some(object) => streams.insert(declarations.id, object),
            None => streams.remove(&declarations.id),
        };
    }

    pub fn remove_declarations(&mut self, cid: u32, id: u32) {
        if let Some(context) = self.contexts.get_mut(&cid) {
            context.streams.remove(&id);
        }
    }

    pub fn stream_layout(&self, cid: u32, id: u32, entry: &[u8]) -> R<Layout> {
        let object = self.contexts.get(&cid).and_then(|c| c.streams.get(&id));
        match (signature(entry), object) {
            (Ok(signature), Some(object)) if signature == object.signature => object.layout(),
            _ => Err(c"MOB stream-output declarations are not resident"),
        }
    }
}

pub fn save(f: &mut Stream, objects: Option<&BTreeMap<u32, Object>>) {
    f.put(objects.map_or(0, BTreeMap::len) as u64, 4);
    for (&id, object) in objects.into_iter().flatten() {
        f.put(id.into(), 4);
        object.signature.iter().for_each(|&v| f.put(v.into(), 4));
        for d in &object.declarations {
            [d.slot, d.register, d.mask, d.stream]
                .iter()
                .for_each(|&v| f.put(v.into(), 4));
        }
    }
}

pub fn load(f: &mut Stream, other_bytes: usize) -> Io<BTreeMap<u32, Object>> {
    let count = f.get32() as usize;
    if count > OBJECTS {
        return Err(-libc::EINVAL);
    }
    let mut objects = BTreeMap::new();
    let mut bytes = other_bytes;
    for _ in 0..count {
        let id = f.get32();
        let signature: Signature = std::array::from_fn(|_| f.get32());
        if id as usize >= OBJECTS
            || signature[0] > 512
            || signature[7] == u32::MAX
            || objects.contains_key(&id)
        {
            return Err(-libc::EINVAL);
        }
        bytes += signature[0] as usize * 16 + 36;
        if bytes > LIMIT {
            return Err(-libc::EINVAL);
        }
        let mut declarations = Vec::new();
        declarations
            .try_reserve_exact(signature[0] as usize)
            .map_err(|_| -libc::ENOMEM)?;
        for _ in 0..signature[0] {
            declarations.push(Declaration {
                slot: f.get32(),
                register: f.get32(),
                mask: f.get32(),
                stream: f.get32(),
            });
        }
        let object = Object {
            signature,
            declarations,
        };
        f.status()?;
        object.layout().map_err(|_| -libc::EINVAL)?;
        objects.insert(id, object);
    }
    Ok(objects)
}

pub fn bytes(objects: &BTreeMap<u32, Object>) -> usize {
    objects.values().map(Object::bytes).sum()
}
