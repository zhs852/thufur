use super::{COMPUTE, GRAPHICS, Placed, word64};
use crate::base::*;
use thufur_driver_protocol::dx12::ROOT_WORDS;

impl State {
    pub fn d3d12_save(&mut self, f: &mut Stream) -> Io {
        let e = self.ext();
        let mut out = vec![e.d3d12.spaces.len() as u32];
        for (&id, s) in &e.d3d12.spaces {
            out.extend([id, s.placed.len() as u32, s.windows.len() as u32]);
            for (&surface, p) in &s.placed {
                let (slot, flags) = self
                    .surface_ids
                    .get(&surface)
                    .map_or((u32::MAX, 0), |&slot| (slot, self.surface(slot).flags));
                out.extend([surface, slot, flags]);
                out.extend([p.va as u32, (p.va >> 32) as u32]);
                out.extend([p.bytes as u32, (p.bytes >> 32) as u32]);
                out.extend([p.offset as u32, (p.offset >> 32) as u32]);
                out.extend(p.words);
            }
            for (&index, &slot) in &s.windows {
                out.extend([index, slot]);
            }
            out.push(s.views.len() as u32);
            for (&index, v) in &s.views {
                out.extend([index, v.slot, v.format, v.dimension, v.first_mip, v.mips]);
                out.extend([v.first_layer, v.layers, v.plane, v.mapping]);
                out.extend(v.params);
            }
            out.push(s.samplers.len() as u32);
            for (&index, v) in &s.samplers {
                out.extend([index, v.u, v.v, v.w, v.mip, v.min, v.mag]);
                out.extend([v.lod_bias, v.min_lod, v.max_lod].map(f32::to_bits));
                out.extend([v.anisotropy, v.compare]);
                out.extend(v.border.map(f32::to_bits));
                out.extend([v.reduction, v.flags]);
            }
        }
        out.push(e.d3d12.roots.len() as u32);
        for (&context, roots) in &e.d3d12.roots {
            out.push(context);
            for root in roots.iter() {
                for heap in root.heaps {
                    out.extend([heap as u32, (heap >> 32) as u32]);
                }
                // The view words are set again by each draw that needs them.
                out.extend(&root.words[..ROOT_WORDS]);
            }
        }
        out.push(e.d3d12.predicated.len() as u32);
        out.extend(e.d3d12.predicated.iter().copied());
        out.push(e.d3d12.streams.len() as u32);
        for (&context, streams) in &e.d3d12.streams {
            out.push(context);
            for value in streams.runs.iter().flatten() {
                out.extend([*value as u32, (*value >> 32) as u32]);
            }
        }
        f.put(out.len() as u64, 8);
        for word in out {
            f.put(word.into(), 4);
        }
        f.status()
    }

    pub fn d3d12_load(&mut self, f: &mut Stream) -> Io {
        let invalid = -libc::EINVAL;
        let count = f.get(8);
        if count > (f.remaining() / 4) as u64 {
            return Err(invalid);
        }
        let mut words = Vec::new();
        for _ in 0..count {
            words.push(f.get32());
        }
        f.status()?;
        let mut words = words.into_iter();
        let mut next = move || words.next().ok_or(invalid);
        let wide = |low: u32, high: u32| word64(low, high);
        for _ in 0..next()? {
            let space = next()?;
            let handle = self.d3d12_space(space).map_err(|_| invalid)?;
            let (placed, windows) = (next()?, next()?);
            for _ in 0..placed {
                let (id, slot) = (next()?, next()?);
                let flags = next()?;
                let (va, bytes) = (wide(next()?, next()?), wide(next()?, next()?));
                let offset = wide(next()?, next()?);
                let mut record = [0; 7];
                for word in &mut record {
                    *word = next()?;
                }
                if !self.surface_reserve(slot) {
                    return Err(invalid);
                }
                self.d3d12_surface_make(
                    space,
                    id,
                    slot,
                    flags,
                    Placed {
                        va,
                        bytes,
                        offset: u64::MAX,
                        words: record,
                        tiling: self.d3d12_tiling(flags, record).map_err(|_| invalid)?,
                    },
                    offset,
                )
                .map_err(|_| invalid)?;
            }
            for _ in 0..windows {
                let (index, slot) = (next()?, next()?);
                if !self.surface_reserve(slot) {
                    return Err(invalid);
                }
                self.d3d12_window_make(handle, space, index, slot)
                    .map_err(|_| invalid)?;
            }
            for _ in 0..next()? {
                let index = next()?;
                let view = ThufurSpaceView {
                    slot: next()?,
                    format: next()?,
                    dimension: next()?,
                    first_mip: next()?,
                    mips: next()?,
                    first_layer: next()?,
                    layers: next()?,
                    plane: next()?,
                    mapping: next()?,
                    params: [next()?, next()?, next()?, next()?],
                };
                self.d3d12_set_view(space, index, view)
                    .map_err(|_| invalid)?;
            }
            for _ in 0..next()? {
                let index = next()?;
                let float = f32::from_bits;
                let sampler = ThufurSM5Sampler {
                    u: next()?,
                    v: next()?,
                    w: next()?,
                    mip: next()?,
                    min: next()?,
                    mag: next()?,
                    lod_bias: float(next()?),
                    min_lod: float(next()?),
                    max_lod: float(next()?),
                    anisotropy: next()?,
                    compare: next()?,
                    border: [
                        float(next()?),
                        float(next()?),
                        float(next()?),
                        float(next()?),
                    ],
                    reduction: next()?,
                    flags: next()?,
                };
                self.spaces()
                    .sampler(handle, index, &sampler)
                    .map_err(|_| invalid)?;
                let s = self.ext_mut().d3d12.spaces.entry(space).or_default();
                s.samplers.insert(index, sampler);
            }
        }
        for _ in 0..next()? {
            let context = next()?;
            let space = self
                .ext()
                .contexts
                .get(context as usize)
                .map(|c| c.space)
                .ok_or(invalid)?;
            for which in [GRAPHICS, COMPUTE] {
                let heaps = [wide(next()?, next()?), wide(next()?, next()?)];
                let mut root_words = [0; ROOT_WORDS];
                for word in &mut root_words {
                    *word = next()?;
                }
                let root = self
                    .d3d12_root(context, space, which)
                    .map_err(|_| invalid)?;
                super::set_heaps(root, heaps).map_err(|_| invalid)?;
                root.words[..ROOT_WORDS].copy_from_slice(&root_words);
            }
        }
        for _ in 0..next()? {
            let context = next()?;
            self.ext_mut().d3d12.predicated.insert(context);
        }
        for _ in 0..next()? {
            let context = next()?;
            let mut runs = [[0; 3]; 4];
            for value in runs.iter_mut().flatten() {
                *value = wide(next()?, next()?);
            }
            let space = self
                .ext()
                .contexts
                .get(context as usize)
                .map(|c| c.space)
                .ok_or(invalid)?;
            // The cursor the targets bound came back with the context.
            let streams = self.d3d12_streams(space, runs).map_err(|_| invalid)?;
            self.ext_mut().d3d12.streams.insert(context, streams);
        }
        Ok(())
    }
}
