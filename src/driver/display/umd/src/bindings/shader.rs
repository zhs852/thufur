use super::{device, raw::*, resource};
use core::{mem::size_of, ptr};
struct Shader {
    id: u32,
    stage: u32,
    allocation: u32,
    stream: Option<u32>,
}

pub(super) extern "system" fn private_size(
    _device: D3D10DDI_HDEVICE,
    _code: *const UINT,
    _signatures: *const D3D11_1DDIARG_STAGE_IO_SIGNATURES,
) -> SIZE_T {
    size_of::<Shader>() as SIZE_T
}

pub(super) unsafe extern "system" fn create<const STAGE: u32>(
    device: D3D10DDI_HDEVICE,
    code: *const UINT,
    output: D3D10DDI_HSHADER,
    _runtime: D3D10DDI_HRTSHADER,
    _signatures: *const D3D11_1DDIARG_STAGE_IO_SIGNATURES,
) {
    // SAFETY: The runtime owns code and writable private shader storage.
    unsafe {
        if let Err(result) = create_inner(device, code, output, STAGE, None) {
            device::error(device, result);
        }
    }
}

pub(super) extern "system" fn tessellation_size(
    _device: D3D10DDI_HDEVICE,
    _code: *const UINT,
    _signatures: *const D3D11_1DDIARG_TESSELLATION_IO_SIGNATURES,
) -> SIZE_T {
    size_of::<Shader>() as SIZE_T
}

pub(super) unsafe extern "system" fn create_tessellation<const STAGE: u32>(
    device: D3D10DDI_HDEVICE,
    code: *const UINT,
    output: D3D10DDI_HSHADER,
    _runtime: D3D10DDI_HRTSHADER,
    _signatures: *const D3D11_1DDIARG_TESSELLATION_IO_SIGNATURES,
) {
    // SAFETY: The runtime retains bytecode and writable private output.
    unsafe {
        if let Err(result) = create_inner(device, code, output, STAGE, None) {
            device::error(device, result);
        }
    }
}

pub(super) unsafe extern "system" fn create_compute(
    device: D3D10DDI_HDEVICE,
    code: *const UINT,
    output: D3D10DDI_HSHADER,
    _runtime: D3D10DDI_HRTSHADER,
) {
    // SAFETY: The runtime retains this compute bytecode and private output.
    unsafe {
        if let Err(result) = create_inner(device, code, output, 6, None) {
            device::error(device, result);
        }
    }
}

/// # Safety
/// The runtime retains bytecode and private output through shader creation.
pub(super) unsafe fn create_inner(
    device: D3D10DDI_HDEVICE,
    code: *const UINT,
    output: D3D10DDI_HSHADER,
    stage: u32,
    mut stream: Option<&mut super::stream::Descriptor>,
) -> Result<(), HRESULT> {
    // SAFETY: No caller pointer escapes; both native objects are admitted as
    // one packet group before private storage or object IDs are published.
    unsafe {
        let storage = output.pDrvPrivate.cast::<Shader>();
        if storage.is_null() || !storage.is_aligned() {
            return Err(THUFUR_INVALIDARG);
        }
        if code.is_null() && stream.is_none() {
            return Err(THUFUR_INVALIDARG);
        }
        let words = if code.is_null() {
            0
        } else {
            let kind = match stage {
                1 => 1,
                2 => 0,
                _ => stage - 1,
            };
            // Tokens need no alignment: bytecode a program embeds as bytes
            // reaches here where the program's data put it.
            let words = code.add(1).read_unaligned();
            let version = code.read_unaligned();
            if version >> 16 != kind || !matches!(version & 0xffff, 0x40 | 0x41 | 0x50) || words < 3
            {
                return Err(THUFUR_NOTIMPL);
            }
            words
        };
        let declaration_bytes = stream
            .as_ref()
            .map_or(0, |s| s.declarations.len() as u32 * 4);
        let bytecode_bytes = words.checked_mul(4).ok_or(THUFUR_OUTOFMEMORY)?;
        let allocation_bytes = bytecode_bytes
            .checked_add(declaration_bytes)
            .ok_or(THUFUR_OUTOFMEMORY)?;
        let (allocation, mob) = if words == 0 && declaration_bytes == 0 {
            (0, 0)
        } else {
            resource::internal_buffer(device, allocation_bytes)?
        };
        let mut locked = false;
        let result = device::execute(device, |kernel, execution| {
            let mut id = u32::MAX;
            if allocation != 0 {
                let data = kernel.lock(allocation)?;
                locked = true;
                if words != 0 {
                    ptr::copy_nonoverlapping(code.cast::<u8>(), data, bytecode_bytes as usize);
                }
                if let Some(stream) = stream.as_ref() {
                    ptr::copy_nonoverlapping(
                        stream.declarations.as_ptr().cast::<u8>(),
                        data.add(bytecode_bytes as usize),
                        declaration_bytes as usize,
                    );
                }
                kernel.unlock(allocation)?;
                locked = false;
                if words != 0 {
                    id = execution.object_id(device, kernel, 10)?;
                }
            }
            let stream_id = if let Some(descriptor) = stream.as_mut() {
                let stream_id = execution.object_id(device, kernel, 8)?;
                descriptor.definition[0] = stream_id;
                Some(stream_id)
            } else {
                None
            };
            let define = [id, stage, bytecode_bytes];
            let bind = [execution.context_id(), id, mob, 0];
            let mut packets: [(u32, &[u32]); 4] = [(0, &[]); 4];
            let mut count = 0;
            if words != 0 {
                packets[..2].copy_from_slice(&[(1201, &define), (1203, &bind)]);
                count = 2;
            }
            let stream_bind = [
                stream_id.unwrap_or(u32::MAX),
                mob,
                bytecode_bytes,
                declaration_bytes,
            ];
            if let Some(descriptor) = stream.as_ref() {
                packets[count] = (1273, &descriptor.definition);
                packets[count + 1] = (1275, &stream_bind);
                count += 2;
            }
            let refs = [allocation];
            execution.append_many(
                kernel,
                &packets[..count],
                if allocation == 0 { &[] } else { &refs },
            )?;
            if words != 0 {
                execution.publish_object(10, id);
            }
            if let Some(stream) = stream_id {
                execution.publish_object(8, stream);
            }
            if words != 0 {
                // Compile each shader behind its own scheduler fence instead
                // of accumulating startup compilation in one long submission.
                execution.flush(kernel)?;
            }
            Ok(Shader {
                id,
                stage,
                allocation,
                stream: stream_id,
            })
        });
        match result {
            Ok(shader) => {
                storage.write(shader);
                Ok(())
            }
            Err(error) => {
                if allocation != 0 {
                    device::execute(device, |kernel, _| {
                        kernel.free_allocation(allocation, locked)
                    })?;
                }
                Err(error)
            }
        }
    }
}

const CLASS_INSTANCES: usize = 253;

pub(super) unsafe extern "system" fn set<const STAGE: u32>(
    device: D3D10DDI_HDEVICE,
    shader: D3D10DDI_HSHADER,
) {
    // SAFETY: An ordinary bind supplies no class-instance arrays.
    unsafe { set_interfaces::<STAGE>(device, shader, 0, ptr::null(), ptr::null()) };
}

pub(super) unsafe extern "system" fn set_interfaces<const STAGE: u32>(
    device: D3D10DDI_HDEVICE,
    shader: D3D10DDI_HSHADER,
    count: UINT,
    instances: *const UINT,
    data: *const D3D11DDIARG_POINTERDATA,
) {
    // SAFETY: The runtime retains the shader and complete class arrays through
    // this serialized DDI. No borrowed pointers escape packet construction.
    unsafe {
        let result = (|| {
            if count as usize > CLASS_INSTANCES
                || count != 0
                    && (instances.is_null()
                        || data.is_null()
                        || !instances.is_aligned()
                        || !data.is_aligned())
            {
                return Err(THUFUR_INVALIDARG);
            }
            let mut id = u32::MAX;
            let mut allocation = 0;
            let mut stream = None;
            if let Some(shader) = shader.pDrvPrivate.cast::<Shader>().as_ref() {
                if shader.stage != STAGE {
                    return Err(THUFUR_INVALIDARG);
                }
                id = shader.id;
                allocation = shader.allocation;
                stream = shader.stream;
            } else if count != 0 {
                return Err(THUFUR_INVALIDARG);
            }
            let mut classes = Vec::new();
            classes
                .try_reserve_exact(count as usize)
                .map_err(|_| THUFUR_OUTOFMEMORY)?;
            for index in 0..count {
                let pointer = &*data.add(index as usize);
                if pointer.uReserved() != 0 {
                    return Err(THUFUR_INVALIDARG);
                }
                let packed = pointer.uCBOffset()
                    | pointer.uCBID() << 12
                    | pointer.uBaseSamp() << 16
                    | pointer.uBaseTex() << 20;
                classes.push([
                    STAGE,
                    count,
                    index,
                    instances.add(index as usize).read(),
                    packed,
                ]);
            }
            device::execute(device, |kernel, execution| {
                let stage = (STAGE - 1) as usize;
                let refs = [allocation];
                let shader = [id, STAGE];
                let descriptor = [stream.unwrap_or(u32::MAX)];
                let clear = [STAGE, 0, 0, u32::MAX, 0];
                let mut head: [(u32, &[u32]); 3] = [(0, &[]); 3];
                head[0] = (1150, &shader);
                let mut length = 1;
                if STAGE == 3 {
                    head[length] = (1206, &descriptor);
                    length += 1;
                }
                if count == 0 && execution.shader_classes[stage] != 0 {
                    head[length] = (1274, &clear);
                    length += 1;
                }
                let mut packets = Vec::new();
                if count != 0 {
                    packets
                        .try_reserve_exact(length + classes.len())
                        .map_err(|_| THUFUR_OUTOFMEMORY)?;
                    packets.extend_from_slice(&head[..length]);
                    packets.extend(classes.iter().map(|words| (1274, words.as_slice())));
                }
                execution.append_many(
                    kernel,
                    if count == 0 {
                        &head[..length]
                    } else {
                        &packets
                    },
                    if allocation == 0 { &[] } else { &refs },
                )?;
                if STAGE == 3 {
                    execution.stream_output = stream;
                }
                execution.shaders[stage] = allocation;
                execution.shader_classes[stage] = count;
                Ok(())
            })
        })();
        if let Err(result) = result {
            device::error(device, result);
        }
    }
}

pub(super) unsafe extern "system" fn destroy(device: D3D10DDI_HDEVICE, shader: D3D10DDI_HSHADER) {
    // SAFETY: This published shader remains live through its destruction DDI.
    unsafe {
        let shader = shader.pDrvPrivate.cast::<Shader>().read();
        let result = device::execute(device, |kernel, execution| {
            let stream = [shader.stream.unwrap_or(u32::MAX)];
            let code = [shader.id];
            let mut packets: [(u32, &[u32]); 2] = [(0, &[]); 2];
            let mut count = 0;
            if shader.stream.is_some() {
                packets[count] = (1205, &stream);
                count += 1;
            }
            if shader.id != u32::MAX {
                packets[count] = (1202, &code);
                count += 1;
            }
            if shader.allocation != 0 {
                execution.append_many_owned(
                    kernel,
                    &packets[..count],
                    &[shader.allocation],
                    super::execution::Owned::Allocation(shader.allocation),
                    &[],
                )?;
                execution.release_shader(shader.allocation);
                if shader.id != u32::MAX {
                    execution.release_object(10, shader.id);
                }
            } else {
                execution.append_many(kernel, &packets[..count], &[])?;
            }
            if let Some(stream) = shader.stream {
                execution.release_object(8, stream);
                if execution.stream_output == Some(stream) {
                    execution.stream_output = None;
                }
            }
            if execution.shaders[(shader.stage - 1) as usize] == shader.allocation {
                execution.shaders[(shader.stage - 1) as usize] = 0;
            }
            Ok(())
        });
        if let Err(result) = result {
            device::error(device, result);
        }
    }
}
