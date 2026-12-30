use super::Sm5;
use crate::base::*;

const LIMIT: usize = thufur_shader::bytecode::CLASS_INSTANCES;
pub const MOB_BYTES: usize = 16384;
/// A stage's words in it: the count, then 256 table and 256 data words.
const STAGE_WORDS: usize = 1 + 256 + 256;
const STAGES: usize = 6;

pub type Classes = [Vec<[u32; 2]>; STAGES];

pub struct Interfaces {
    cid: u32,
    classes: Classes,
}

fn instances(count: usize) -> Io<Vec<[u32; 2]>> {
    if count > LIMIT {
        return Err(-libc::EINVAL);
    }
    let mut result = Vec::new();
    result.try_reserve_exact(count).map_err(|_| -libc::ENOMEM)?;
    result.resize(count, [0; 2]);
    Ok(result)
}

fn valid(record: [u32; 2]) -> bool {
    record[1] >> 27 == 0
}

fn decode(bytes: &[u8]) -> Io<Classes> {
    if bytes.len() != MOB_BYTES {
        return Err(-libc::EINVAL);
    }
    let word = |i: usize| u32::from_le_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap());
    let mut classes = Classes::default();
    for (stage, records) in classes.iter_mut().enumerate() {
        let first = stage * STAGE_WORDS;
        *records = instances(word(first) as usize)?;
        for (i, record) in records.iter_mut().enumerate() {
            *record = [word(first + 1 + i), word(first + 257 + i)];
            if !valid(*record) {
                return Err(-libc::EINVAL);
            }
        }
    }
    Ok(classes)
}

pub fn save(f: &mut Stream, classes: Option<&Classes>) {
    for stage in 0..STAGES {
        let records = classes.map_or(&[][..], |c| &c[stage]);
        f.put(records.len() as u64, 4);
        for record in records {
            f.put(record[0].into(), 4);
            f.put(record[1].into(), 4);
        }
    }
}

pub fn load(f: &mut Stream) -> Io<Classes> {
    let mut classes = Classes::default();
    for records in &mut classes {
        *records = instances(f.get32() as usize)?;
        for record in records {
            *record = [f.get32(), f.get32()];
            if !valid(*record) {
                return Err(-libc::EINVAL);
            }
        }
    }
    f.status().map(|()| classes)
}

impl Sm5 {
    pub fn set_interface(&mut self, cid: u32, words: [u32; 5]) -> Io {
        let [stage, count, index, table, data] = words;
        if cid == u32::MAX
            || !(1..=STAGES as u32).contains(&stage)
            || count as usize > LIMIT
            || (count == 0 && (index != 0 || data != 0))
            || (count != 0 && index >= count)
            || !valid([table, data])
        {
            return Err(-libc::EINVAL);
        }
        let records = &mut self.context_mut(cid).classes[(stage - 1) as usize];
        let count = count as usize;
        records
            .try_reserve_exact(count.saturating_sub(records.len()))
            .map_err(|_| -libc::ENOMEM)?;
        records.resize(count, [0; 2]);
        if count != 0 {
            records[index as usize] = [table, data];
        }
        Ok(())
    }

    pub fn read_interfaces(&self, cid: u32, bytes: &[u8]) -> Io<Interfaces> {
        if cid == u32::MAX {
            return Err(-libc::EINVAL);
        }
        let classes = decode(bytes)?;
        Ok(Interfaces { cid, classes })
    }

    pub fn commit_interfaces(&mut self, interfaces: Interfaces) {
        self.context_mut(interfaces.cid).classes = interfaces.classes;
    }

    pub fn interface_bytes(&self, cid: u32) -> Vec<u8> {
        let mut bytes = vec![0; MOB_BYTES];
        let mut put = |at: usize, value: u32| {
            bytes[at * 4..at * 4 + 4].copy_from_slice(&value.to_le_bytes());
        };
        if let Some(context) = self.contexts.get(&cid) {
            for (stage, records) in context.classes.iter().enumerate() {
                let first = stage * STAGE_WORDS;
                put(first, records.len() as u32);
                for (i, record) in records.iter().enumerate() {
                    put(first + 1 + i, record[0]);
                    put(first + 257 + i, record[1]);
                }
            }
        }
        bytes
    }

    /// A stage's instances for a draw or dispatch record, which borrows them
    /// until the next change to this context.
    pub fn classes(&self, cid: u32, stage: u32) -> ThufurShaderClasses {
        let records = self
            .contexts
            .get(&cid)
            .and_then(|c| c.classes.get(stage as usize))
            .map_or(&[][..], Vec::as_slice);
        ThufurShaderClasses {
            count: records.len() as u32,
            instances: if records.is_empty() {
                std::ptr::null_mut()
            } else {
                records.as_ptr().cast_mut()
            },
        }
    }
}
