use crate::svga3d::*;

pub const ID_3: u32 = 0x9000_0003;

#[derive(Clone, Copy)]
#[repr(u32)]
pub enum Register {
    Id = 0,
    Enable = 1,
    Width = 2,
    Height = 3,
    BitsPerPixel = 7,
    FramebufferStart = 13,
    VramSize = 15,
    PitchLock = 32,
}
pub const OTABLE_MAX_BYTES: usize = 16 << 20;
pub const MOB_ENTRY_BYTES: usize = 16;
pub const MOB_IDS: usize = OTABLE_MAX_BYTES / MOB_ENTRY_BYTES;
pub const SURFACE_ENTRY_BYTES: usize = 64;
/// The device's surface slots; its object table could index more, but an ID
/// past these is rejected, so running out must surface as allocation failure.
pub const SURFACE_IDS: usize = 32768;
const _: () = assert!(SURFACE_IDS <= OTABLE_MAX_BYTES / SURFACE_ENTRY_BYTES);
pub const DX_CONTEXT_ENTRY_BYTES: usize = 8;
pub const DX_CONTEXT_BYTES: usize = 8192;

#[derive(Clone, Copy)]
#[repr(u32)]
pub enum Table {
    Mob = 0,
    Surface = 1,
    DxContext = 5,
}
impl Table {
    fn entry_bytes(self) -> usize {
        match self {
            Self::Mob => MOB_ENTRY_BYTES,
            Self::Surface => SURFACE_ENTRY_BYTES,
            Self::DxContext => DX_CONTEXT_ENTRY_BYTES,
        }
    }
}

/// Validate only the existing SVGA3D header framing. Command capabilities,
/// operands and resource ownership remain the device decoder's responsibility.
pub fn framing_valid(mut data: &[u8]) -> bool {
    if data.len() & 3 != 0 {
        return false;
    }
    while !data.is_empty() {
        if data.len() < 8 {
            return false;
        }
        let bytes = u32::from_le_bytes(data[4..8].try_into().unwrap()) as usize;
        let Some(end) = bytes.checked_add(8) else {
            return false;
        };
        if bytes & 3 != 0 || end > data.len() {
            return false;
        }
        data = &data[end..];
    }
    true
}

#[derive(Clone, Copy)]
pub enum Command {
    ObjectTable {
        kind: Table,
        physical: u64,
        bytes: u32,
        paged: bool,
        valid: u32,
    },
    ReadObjectTable(Table),
    DefineSurface {
        id: u32,
        flags: u64,
        format: u32,
        levels: u32,
        dimensions: [u32; 3],
        layers: u32,
        samples: u32,
        sample_pattern: u32,
        buffer_stride: u32,
    },
    BindSurface {
        id: u32,
        mob: u32,
        pitch: u32,
    },
    DestroySurface(u32),
    /// Keeps a surface's bytes in its allocation, in the backend's layout.
    PlaceSurface(u32),
    DefineContext(u32),
    DestroyContext(u32),
    /// A traditional context, which D3D9 drives from user packets.
    DefineTraditionalContext(u32),
    DestroyTraditionalContext(u32),
    BindContext {
        id: u32,
        mob: u32,
        valid: bool,
    },
    ReadContext(u32),
    DefineMob {
        id: u32,
        physical: u64,
        bytes: u32,
    },
    DestroyMob(u32),
    EmptyMob(u32),
    FenceMob {
        id: u32,
        offset: u32,
        value: u32,
    },
    Owner {
        kind: u32,
        id: u32,
        process: u32,
    },
    Grant {
        kind: u32,
        id: u32,
        process: u32,
        access: u32,
    },
}

fn packet(command: u32, words: &[u32], output: &mut [u8]) -> Option<usize> {
    let bytes = 8 + words.len() * 4;
    if output.len() < bytes {
        return None;
    }
    output[..4].copy_from_slice(&command.to_le_bytes());
    output[4..8].copy_from_slice(&((words.len() * 4) as u32).to_le_bytes());
    for (out, word) in output[8..bytes]
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(words)
    {
        out.copy_from_slice(&word.to_le_bytes());
    }
    Some(bytes)
}

impl Command {
    pub fn encode(self, output: &mut [u8]) -> Option<usize> {
        match self {
            Self::Owner { kind, id, process }
                if [
                    crate::registers::OBJECT_MOB,
                    crate::registers::OBJECT_SURFACE,
                ]
                .contains(&kind) =>
            {
                packet(crate::registers::OBJECT_OWNER, &[kind, id, process], output)
            }
            Self::Grant {
                kind,
                id,
                process,
                access,
            } if [
                crate::registers::OBJECT_MOB,
                crate::registers::OBJECT_SURFACE,
            ]
            .contains(&kind)
                && [
                    crate::registers::ACCESS_NONE,
                    crate::registers::ACCESS_READ,
                    crate::registers::ACCESS_READ_WRITE,
                ]
                .contains(&access) =>
            {
                packet(
                    crate::registers::OBJECT_GRANT,
                    &[kind, id, process, access],
                    output,
                )
            }
            Self::ObjectTable {
                kind,
                physical,
                bytes,
                paged,
                valid,
            } if valid <= bytes
                && (valid as usize).is_multiple_of(kind.entry_bytes())
                && physical & 4095 == 0
                && bytes as usize <= OTABLE_MAX_BYTES
                && (bytes as usize).is_multiple_of(kind.entry_bytes()) =>
            {
                let page = physical / 4096;
                packet(
                    SVGA_3D_CMD_SET_OTABLE_BASE64,
                    &[
                        kind as u32,
                        page as u32,
                        (page >> 32) as u32,
                        bytes,
                        valid,
                        if bytes == 0 {
                            7
                        } else if paged {
                            6
                        } else {
                            3
                        },
                    ],
                    output,
                )
            }
            Self::ReadObjectTable(kind) => {
                packet(SVGA_3D_CMD_READBACK_OTABLE, &[kind as u32], output)
            }
            Self::DefineSurface {
                id,
                flags,
                format,
                levels,
                dimensions,
                layers,
                samples,
                sample_pattern,
                buffer_stride,
            } if (id as usize) < SURFACE_IDS
                && dimensions.iter().all(|&n| n != 0)
                && (1..=crate::allocation::resource::MIP_LEVELS).contains(&levels)
                && layers <= 2048
                && [1, 2, 4, 8].contains(&samples)
                && sample_pattern <= 2
                && (samples > 1 || sample_pattern == 0) =>
            {
                let payload = [
                    id,
                    flags as u32,
                    (flags >> 32) as u32,
                    format,
                    levels,
                    samples,
                    sample_pattern,
                    0,
                    0,
                    dimensions[0],
                    dimensions[1],
                    dimensions[2],
                    layers,
                    buffer_stride,
                ];
                packet(
                    if buffer_stride == 0 {
                        SVGA_3D_CMD_DEFINE_GB_SURFACE_V3
                    } else {
                        SVGA_3D_CMD_DEFINE_GB_SURFACE_V4
                    },
                    &payload[..if buffer_stride == 0 { 13 } else { 14 }],
                    output,
                )
            }
            Self::BindSurface { id, mob, pitch }
                if (id as usize) < SURFACE_IDS && ((mob as usize) < MOB_IDS || mob == u32::MAX) =>
            {
                if pitch == 0 {
                    packet(SVGA_3D_CMD_BIND_GB_SURFACE, &[id, mob], output)
                } else {
                    packet(
                        SVGA_3D_CMD_BIND_GB_SURFACE_WITH_PITCH,
                        &[id, mob, pitch],
                        output,
                    )
                }
            }
            Self::DestroySurface(id) if (id as usize) < SURFACE_IDS => {
                packet(SVGA_3D_CMD_DESTROY_GB_SURFACE, &[id], output)
            }
            Self::PlaceSurface(id) if (id as usize) < SURFACE_IDS => {
                packet(crate::registers::SURFACE_PLACE, &[id], output)
            }
            Self::DefineContext(id) if id < crate::registers::MAX_CONTEXTS => {
                packet(SVGA_3D_CMD_DX_DEFINE_CONTEXT, &[id], output)
            }
            Self::DestroyContext(id) if id < crate::registers::MAX_CONTEXTS => {
                packet(SVGA_3D_CMD_DX_DESTROY_CONTEXT, &[id], output)
            }
            Self::DefineTraditionalContext(id) if id < crate::registers::MAX_CONTEXTS => {
                packet(SVGA_3D_CMD_CONTEXT_DEFINE, &[id], output)
            }
            Self::DestroyTraditionalContext(id) if id < crate::registers::MAX_CONTEXTS => {
                packet(SVGA_3D_CMD_CONTEXT_DESTROY, &[id], output)
            }
            Self::BindContext { id, mob, valid }
                if id < crate::registers::MAX_CONTEXTS && (mob as usize) < MOB_IDS =>
            {
                packet(
                    SVGA_3D_CMD_DX_BIND_CONTEXT,
                    &[id, mob, u32::from(valid)],
                    output,
                )
            }
            Self::ReadContext(id) if id < crate::registers::MAX_CONTEXTS => {
                packet(SVGA_3D_CMD_DX_READBACK_CONTEXT, &[id], output)
            }
            Self::DefineMob {
                id,
                physical,
                bytes,
            } if (id as usize) < MOB_IDS
                && physical & 4095 == 0
                && physical / 4096 <= u64::from(u32::MAX)
                && bytes != 0 =>
            {
                packet(
                    SVGA_3D_CMD_DEFINE_GB_MOB,
                    &[id, 3, (physical / 4096) as u32, bytes],
                    output,
                )
            }
            Self::DestroyMob(id) if (id as usize) < MOB_IDS => {
                packet(SVGA_3D_CMD_DESTROY_GB_MOB, &[id], output)
            }
            Self::EmptyMob(id) if (id as usize) < MOB_IDS => {
                packet(SVGA_3D_CMD_DEFINE_GB_MOB, &[id, 7, 0, 0], output)
            }
            Self::FenceMob { id, offset, value } if (id as usize) < MOB_IDS && offset & 3 == 0 => {
                packet(SVGA_3D_CMD_GB_MOB_FENCE, &[value, id, offset], output)
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn framing_rejects_truncation_without_claiming_command_support() {
        let mut data = [0; 32];
        assert!(framing_valid(&[]));
        let n = Command::FenceMob {
            id: 7,
            offset: 4,
            value: 19,
        }
        .encode(&mut data)
        .unwrap();
        assert!(framing_valid(&data[..n]));
        for bytes in [1, 4, 7, n - 1, n - 4] {
            assert!(!framing_valid(&data[..bytes]));
        }
        data[n..n + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(framing_valid(&data[..n + 8])); // Unknown opcode, structurally complete.
        data[n + 4..n + 8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(!framing_valid(&data[..n + 8]));
    }
}
