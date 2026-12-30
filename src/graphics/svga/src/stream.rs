use std::ffi::CStr;
use zerocopy::FromZeros;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Declaration {
    pub slot: u32,
    pub register: u32,
    pub mask: u32,
    pub stream: u32,
}

#[repr(C)]
pub struct Descriptor {
    pub count: u32,
    pub declarations: [Declaration; 64],
    pub strides: [u32; 4],
    pub raster: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, FromZeros)]
pub struct Component {
    pub source: u32,
    pub slot: u32,
    pub offset: u32,
}

/// Shared with the GPU; offsets and strides are in 32-bit words.
#[repr(C)]
#[derive(Clone, Copy, FromZeros)]
pub struct Plan {
    pub count: u32,
    pub targets: u32,
    pub strides: [u32; 4],
    pub components: [Component; 128],
}

impl Default for Plan {
    fn default() -> Self {
        Self {
            count: 0,
            targets: 0,
            strides: [0; 4],
            components: [Component::default(); 128],
        }
    }
}

pub struct Layout {
    pub plans: [Plan; 4],
    pub native: bool,
}

pub fn layout(d: Descriptor) -> Result<Layout, &'static CStr> {
    let entries = d
        .declarations
        .get(..d.count as usize)
        .ok_or(c"invalid inline stream-output declaration count")?;
    layout_entries(entries, d.strides, d.raster)
}

pub fn layout_entries(
    entries: &[Declaration],
    strides: [u32; 4],
    raster: u32,
) -> Result<Layout, &'static CStr> {
    if entries.len() > 512 || !(raster < 4 || raster == u32::MAX) {
        return Err(c"invalid stream-output declaration count or raster stream");
    }
    let mut plans = [Plan::default(); 4];
    let mut native = entries.len() > 64 || matches!(raster, 1..=3);
    let mut offsets = [0; 4];
    let mut elements = [0; 4];
    let mut seen = [[0; 32]; 4];
    let mut owners = [None; 4];
    let mut scalars = [0; 4];
    for e in entries {
        if e.slot >= 4 || e.mask == 0 || e.mask > 15 || e.stream >= 4 {
            return Err(c"invalid stream-output slot, mask or stream");
        }
        let mask = e.mask >> e.mask.trailing_zeros();
        if mask & (mask + 1) != 0 {
            return Err(c"stream-output component mask has gaps");
        }
        let slot = e.slot as usize;
        let stream = e.stream as usize;
        if owners[slot].is_some_and(|owner| owner != stream) {
            return Err(c"stream-output buffer belongs to multiple streams");
        }
        owners[slot] = Some(stream);
        scalars[stream] += e.mask.count_ones();
        if scalars[stream] > 128 {
            return Err(c"stream-output declaration exceeds 128 scalar components per stream");
        }
        native |= stream != 0 || scalars[stream] > 64;
        let plan = &mut plans[stream];
        plan.targets |= 1 << slot;
        elements[slot] += 1;
        if e.register == u32::MAX {
            if e.mask != mask {
                return Err(c"invalid stream-output gap mask");
            }
            offsets[slot] += e.mask.count_ones();
            continue;
        }
        if e.register >= 32 || seen[stream][e.register as usize] & e.mask != 0 {
            return Err(c"invalid or repeated stream-output source component");
        }
        seen[stream][e.register as usize] |= e.mask;
        for lane in 0..4 {
            if e.mask & (1 << lane) == 0 {
                continue;
            }
            let Some(output) = plan.components.get_mut(plan.count as usize) else {
                return Err(c"stream output exceeds 128 components per stream");
            };
            *output = Component {
                source: e.register * 4 + lane,
                slot: e.slot,
                offset: offsets[slot],
            };
            plan.count += 1;
            offsets[slot] += 1;
        }
    }
    for slot in 0..4 {
        let stride = strides[slot];
        if offsets[slot] > 128
            || stride > 2048
            || !stride.is_multiple_of(4)
            || stride / 4 < offsets[slot]
        {
            return Err(c"invalid stream-output buffer stride");
        }
        if let Some(stream) = owners[slot] {
            native |= offsets[slot] > 64
                || plans[stream].count > 64
                || plans[stream].targets.count_ones() > 1
                    && (elements[slot] != 1 || offsets[slot] > 4 || stride / 4 != offsets[slot]);
            plans[stream].strides[slot] = stride / 4;
        }
    }
    Ok(Layout { plans, native })
}

/// APPEND resumes the resource's retained filled size, bounded by the resource
/// end. Explicit offsets use the producer's extent without arithmetic wrap.
pub fn target_end(width: u32, offset: u32, bytes: u32) -> Result<u32, &'static CStr> {
    if offset == u32::MAX {
        return Ok(width);
    }
    if !offset.is_multiple_of(4) {
        return Err(c"stream-output target offset is not aligned");
    }
    offset
        .checked_add(bytes)
        .filter(|&end| end <= width)
        .ok_or(c"stream-output target extent exceeds its buffer")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn descriptor(entries: &[[u32; 4]], strides: [u32; 4]) -> Descriptor {
        let mut d = Descriptor {
            count: entries.len() as u32,
            declarations: [Declaration::default(); 64],
            strides,
            raster: 0,
        };
        for (e, &[slot, register, mask, stream]) in d.declarations.iter_mut().zip(entries) {
            *e = Declaration {
                slot,
                register,
                mask,
                stream,
            };
        }
        d
    }

    #[test]
    fn invalid_declarations_and_strides() {
        for entries in [
            &[[0, 32, 1, 0]][..],
            &[[4, 0, 1, 0]],
            &[[0, 0, 0, 0]],
            &[[0, 0, 5, 0]],
            &[[0, 0, 16, 0]],
            &[[0, u32::MAX, 6, 0]],
            &[[0, 0, 3, 0], [0, 0, 2, 0]],
        ] {
            assert!(layout(descriptor(entries, [16; 4])).is_err());
        }
        for stride in [12, 17, 2052] {
            assert!(layout(descriptor(&[[0, 0, 15, 0]], [stride, 0, 0, 0])).is_err());
        }
        assert!(
            layout(descriptor(&[[0, 0, 15, 0], [1, 1, 15, 0]], [32, 16, 0, 0]))
                .unwrap()
                .native
        );
        let entries: Vec<_> = (0..17).map(|r| [0, r, 15, 0]).collect();
        assert!(layout(descriptor(&entries, [272, 0, 0, 0])).unwrap().native);
        let entries = [[0, u32::MAX, 15, 0]; 17];
        assert!(layout(descriptor(&entries, [272, 0, 0, 0])).unwrap().native);
    }
}
