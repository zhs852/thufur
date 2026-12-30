//! Loads build the whole context before replacing the live one so a failure
//! leaves live state untouched.
use super::{Context, SHADERS, Shader, Sm5, UAV_ENTRY, UAV_TABLE_BYTES, linkage, native_stage};
use crate::base::*;

impl Sm5 {
    pub fn state(&mut self, cid: u32, f: &mut Stream) -> Io {
        if f.loading() {
            let context = self.load(cid, f)?;
            let old = self.contexts.insert(cid, context);
            self.shader_count -= old.map_or(0, |c| c.shaders.len());
            self.shader_count += self.contexts[&cid].shaders.len();
            return Ok(());
        }
        self.read_counters(cid)?;
        let context = self.contexts.get(&cid);
        let shaders = context.map(|c| &c.shaders);
        f.put(shaders.map_or(0, |s| s.len()) as u64, 4);
        for (&id, shader) in shaders.into_iter().flatten() {
            f.put(id.into(), 4);
            f.put(shader.tokens.len() as u64, 4);
            f.write(&shader.tokens);
        }
        let uavs = context.map_or(&[][..], |c| &c.uavs);
        f.put(uavs.len() as u64, 4);
        f.write(uavs);
        linkage::save(f, context.map(|c| &c.classes));
        super::stream::save(f, context.map(|c| &c.streams));
        f.status()
    }

    fn load(&self, cid: u32, f: &mut Stream) -> Io<Context> {
        let others = || self.contexts.iter().filter(move |(id, _)| **id != cid);
        let count = f.get32() as usize;
        let held: usize = others().map(|(_, c)| c.shaders.len()).sum();
        if held + count > SHADERS {
            return Err(-libc::EINVAL);
        }
        let mut context = Context::default();
        for _ in 0..count {
            let id = f.get32();
            let bytes = f.get32() as usize;
            // A shader is as large as the guest's memory object held, so
            // only the stream itself bounds what a load allocates for one.
            if id == u32::MAX
                || context.shaders.contains_key(&id)
                || !(12..=f.remaining()).contains(&bytes)
                || !bytes.is_multiple_of(4)
            {
                return Err(-libc::EINVAL);
            }
            let mut tokens = vec![0; bytes];
            f.read(&mut tokens);
            f.status()?;
            let stage = native_stage(&tokens).ok_or(-libc::EINVAL)?;
            let compiled = self
                .api()
                .shader(stage, &tokens, None, std::ptr::null_mut());
            let shader = Shader::new(stage, &tokens, compiled.map_err(|_| -libc::EINVAL)?)?;
            context.shaders.insert(id, shader);
        }
        let bytes = f.get32() as usize;
        let held: usize = others().map(|(_, c)| c.uavs.len()).sum();
        if !bytes.is_multiple_of(UAV_ENTRY) || held + bytes > UAV_TABLE_BYTES {
            return Err(-libc::EINVAL);
        }
        context.uavs.resize(bytes, 0);
        f.read(&mut context.uavs);
        context.classes = linkage::load(f)?;
        let held = others()
            .map(|(_, c)| super::stream::bytes(&c.streams))
            .sum();
        context.streams = super::stream::load(f, held)?;
        f.status().map(|()| context)
    }
}
