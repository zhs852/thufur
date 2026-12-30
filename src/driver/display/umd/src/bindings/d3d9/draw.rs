use super::super::{raw::*, resource as d3d11};
use super::device::Device;
use super::resource::{self, Resource};
use crate::protocol::allocation::{self, resource as metadata};
use crate::protocol::svga3d::{SVGA_3D_CMD_DRAW_PRIMITIVES, SVGA_3D_CMD_UPDATE_GB_IMAGE};
use core::ptr;

const INVALID: u32 = u32::MAX;
const RING_BYTES: u32 = 4 << 20;

#[derive(Clone, Copy, Default)]
pub(super) enum Source {
    #[default]
    None,
    Buffer(*const Resource, u32),
    User(*const u8),
}

/// Bound indices: an index buffer, or user memory the runtime keeps valid
/// until the next draw.
#[derive(Clone, Copy)]
pub(super) enum IndexSource {
    Buffer(*const Resource),
    User(*const u8),
}

#[derive(Clone, Copy, Default)]
pub(super) struct Stream {
    source: Source,
    stride: u32,
}

pub(super) struct Declaration(Vec<D3DDDIVERTEXELEMENT>);

pub(super) struct Ring {
    resource: Resource,
    cpu: *mut u8,
    head: u32,
}

impl Ring {
    /// # Safety
    /// The device outlives this ring's allocation.
    unsafe fn new(d: &Device) -> Result<Self, HRESULT> {
        let requested = metadata::Resource {
            description: allocation::Description {
                flags: allocation::CPU_VISIBLE,
                bytes: u64::from(RING_BYTES),
                ..Default::default()
            },
            surface: metadata::Surface {
                flags: 4 | 8 | 16,
                format: super::format::BUFFER,
                levels: 1,
                dimensions: [RING_BYTES, 1, 1],
                layers: 0,
                pitch: 0,
                samples: 1,
                sample_pattern: 0,
                buffer_stride: 0,
            },
            mob: metadata::UNASSIGNED,
            id: metadata::UNASSIGNED,
        };
        // SAFETY: No runtime resource owns this internal allocation.
        unsafe {
            let allocated = d3d11::allocate(d.handle(), ptr::null_mut(), requested, None, false)?;
            let allocation = allocated.allocation;
            let cpu = match d.execute(|kernel, _| kernel.lock(allocation)) {
                Ok(cpu) => cpu,
                Err(error) => {
                    d3d11::release(d.handle(), ptr::null_mut(), allocation);
                    return Err(error);
                }
            };
            Ok(Self {
                resource: Resource::internal(allocation, allocated.metadata),
                cpu,
                head: 0,
            })
        }
    }

    /// # Safety
    /// The device still holds the ring's allocation.
    pub(super) unsafe fn release(&self, d: &Device) {
        let allocation = self.resource.allocation;
        // SAFETY: Destruction follows the device's last submission.
        unsafe {
            let _ = d.execute(|kernel, execution| {
                execution.finish(kernel)?;
                kernel.unlock(allocation)
            });
            d3d11::release(d.handle(), ptr::null_mut(), allocation);
        }
    }
}

/// # Safety
/// `data` holds `bytes` readable bytes; the runtime serializes the device.
unsafe fn upload(d: &mut Device, data: *const u8, bytes: u32) -> Result<u32, HRESULT> {
    // SAFETY: The ring's mapping covers RING_BYTES; a wrap first waits for
    // every draw that reads the ring.
    unsafe {
        if d.ring.is_none() {
            d.ring = Some(Ring::new(d)?);
        }
        let aligned = bytes.checked_add(15).ok_or(THUFUR_INVALIDARG)? & !15;
        if aligned > RING_BYTES {
            return Err(THUFUR_OUTOFMEMORY);
        }
        let ring = d.ring.as_ref().unwrap();
        let (allocation, surface, mut head) =
            (ring.resource.allocation, ring.resource.surface(), ring.head);
        if head + aligned > RING_BYTES {
            d.execute(|kernel, execution| execution.wait_allocation(kernel, allocation))?;
            head = 0;
        }
        let ring = d.ring.as_mut().unwrap();
        ptr::copy_nonoverlapping(data, ring.cpu.add(head as usize), bytes as usize);
        ring.head = head + aligned;
        d.emit(
            &[(
                SVGA_3D_CMD_UPDATE_GB_IMAGE,
                &[surface, 0, 0, head, 0, 0, bytes, 1, 1],
            )],
            &[allocation],
        )?;
        Ok(head)
    }
}

fn vertices(primitive: u32, count: u32) -> Option<u32> {
    match primitive {
        1 => Some(count),
        2 => count.checked_mul(2),
        3 => count.checked_add(1),
        4 => count.checked_mul(3),
        5 | 6 => count.checked_add(2),
        _ => None,
    }
}

fn primitive(d3d: u32) -> Option<u32> {
    match d3d {
        1 => Some(2),
        2 => Some(3),
        3 => Some(4),
        4 => Some(1),
        5 => Some(5),
        6 => Some(6),
        _ => None,
    }
}

/// An index array: surface, byte offset and width.
type Indices = Option<(u32, u32, u32)>;

/// `first` is the first vertex a user-memory stream holds, for `count`
/// vertices; `bias` is the vertex index each index or sequence number is
/// offset by.
struct Draw<'a> {
    primitive: u32,
    primitives: u32,
    indices: Indices,
    bias: i32,
    first: u32,
    count: u32,
    extra: &'a [u32],
}

/// # Safety
/// The runtime retains every bound object; user-memory streams hold the
/// vertices the draw reads.
unsafe fn submit(d: &mut Device, draw: Draw) -> Result<(), HRESULT> {
    let Draw {
        primitive: d3d_primitive,
        primitives,
        indices,
        bias,
        first,
        count,
        extra,
    } = draw;
    if primitives == 0 {
        return Ok(());
    }
    let primitive = primitive(d3d_primitive).ok_or(THUFUR_INVALIDARG)?;
    // SAFETY: Bound objects are runtime-retained; see above.
    unsafe {
        let declaration = d.bound.declaration.ok_or(THUFUR_INVALIDARG)?;
        let elements = &(*declaration).0;
        let mut words = vec![d.context, elements.len() as u32, 1];
        let mut allocations: Vec<u32> = extra.to_vec();
        let mut uploaded: [Option<u32>; 16] = [None; 16];
        for e in elements {
            let stream = *d
                .bound
                .streams
                .get(usize::from(e.Stream))
                .ok_or(THUFUR_INVALIDARG)?;
            let (surface, base) = match stream.source {
                Source::Buffer(r, offset) => {
                    let r = r.as_ref().ok_or(THUFUR_INVALIDARG)?;
                    allocations.push(r.allocation);
                    (r.surface(), offset)
                }
                Source::User(data) => {
                    let at = match uploaded[usize::from(e.Stream)] {
                        Some(at) => at,
                        None => {
                            let bytes =
                                count.checked_mul(stream.stride).ok_or(THUFUR_INVALIDARG)?;
                            let at = upload(d, data.add((first * stream.stride) as usize), bytes)?;
                            uploaded[usize::from(e.Stream)] = Some(at);
                            at
                        }
                    };
                    let ring = d.ring.as_ref().unwrap();
                    allocations.push(ring.resource.allocation);
                    (ring.resource.surface(), at)
                }
                Source::None => return Err(THUFUR_INVALIDARG),
            };
            words.extend([
                u32::from(e.Type),
                u32::from(e.Method),
                u32::from(e.Usage),
                u32::from(e.UsageIndex),
                surface,
                base + u32::from(e.Offset),
                stream.stride,
                0,
                0,
            ]);
        }
        let (surface, offset, width) = indices.unwrap_or((INVALID, 0, 0));
        words.extend([
            primitive,
            primitives,
            surface,
            offset,
            width,
            width,
            bias as u32,
        ]);
        let bound = &d.bound;
        for target in bound.targets.iter().chain([&bound.depth]).flatten() {
            (**target).written.set(true);
            allocations.push((**target).allocation);
        }
        for texture in bound.textures.iter().flatten() {
            allocations.push((**texture).allocation);
        }
        d.emit(&[(SVGA_3D_CMD_DRAW_PRIMITIVES, &words)], &allocations)
    }
}

fn user_streams(d: &Device) -> bool {
    d.bound
        .streams
        .iter()
        .any(|s| matches!(s.source, Source::User(_)))
}

pub(super) unsafe extern "system" fn draw(
    device: HANDLE,
    args: *const D3DDDIARG_DRAWPRIMITIVE,
    _flags: *const UINT,
) -> HRESULT {
    // SAFETY: The runtime retains the device, arguments and bound objects.
    unsafe {
        ddi!((|| {
            let d = Device::of(device)?;
            let a = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            let kind = a.PrimitiveType as u32;
            let count = vertices(kind, a.PrimitiveCount).ok_or(THUFUR_INVALIDARG)?;
            if user_streams(d) {
                submit(
                    d,
                    Draw {
                        primitive: kind,
                        primitives: a.PrimitiveCount,
                        indices: None,
                        bias: 0,
                        first: a.VStart,
                        count,
                        extra: &[],
                    },
                )
            } else {
                submit(
                    d,
                    Draw {
                        primitive: kind,
                        primitives: a.PrimitiveCount,
                        indices: None,
                        bias: a.VStart as i32,
                        first: 0,
                        count: 0,
                        extra: &[],
                    },
                )
            }
        })())
    }
}

pub(super) unsafe extern "system" fn draw_indexed(
    device: HANDLE,
    args: *const D3DDDIARG_DRAWINDEXEDPRIMITIVE,
) -> HRESULT {
    // SAFETY: As for DrawPrimitive.
    unsafe {
        ddi!((|| {
            let d = Device::of(device)?;
            let a = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            let (source, width) = d.bound.index.ok_or(THUFUR_INVALIDARG)?;
            let (indices, allocation) = match source {
                IndexSource::Buffer(r) => {
                    let r = r.as_ref().ok_or(THUFUR_INVALIDARG)?;
                    (
                        Some((r.surface(), a.StartIndex * width, width)),
                        r.allocation,
                    )
                }
                IndexSource::User(data) => {
                    let kind = a.PrimitiveType as u32;
                    let count = vertices(kind, a.PrimitiveCount).ok_or(THUFUR_INVALIDARG)?;
                    let start = data.add((a.StartIndex * width) as usize);
                    let at = upload(d, start, count * width)?;
                    let ring = &d.ring.as_ref().unwrap().resource;
                    (Some((ring.surface(), at, width)), ring.allocation)
                }
            };
            if user_streams(d) {
                let first = (a.BaseVertexIndex + a.MinIndex as i32).max(0) as u32;
                submit(
                    d,
                    Draw {
                        primitive: a.PrimitiveType as u32,
                        primitives: a.PrimitiveCount,
                        indices,
                        bias: -(a.MinIndex as i32),
                        first,
                        count: a.NumVertices,
                        extra: &[allocation],
                    },
                )
            } else {
                submit(
                    d,
                    Draw {
                        primitive: a.PrimitiveType as u32,
                        primitives: a.PrimitiveCount,
                        indices,
                        bias: a.BaseVertexIndex,
                        first: 0,
                        count: 0,
                        extra: &[allocation],
                    },
                )
            }
        })())
    }
}

/// Moves stream 0 on by `bytes`: the second-generation draws locate their
/// first vertex in bytes, in user memory or a buffer the runtime filled.
fn offset_zero(d: &mut Device, bytes: i64) -> Result<(), HRESULT> {
    let stream = &mut d.bound.streams[0];
    stream.source = match stream.source {
        Source::User(data) => Source::User(data.wrapping_offset(bytes as isize)),
        Source::Buffer(buffer, offset) => Source::Buffer(
            buffer,
            u32::try_from(i64::from(offset) + bytes).map_err(|_| THUFUR_INVALIDARG)?,
        ),
        Source::None => return Err(THUFUR_INVALIDARG),
    };
    Ok(())
}

pub(super) unsafe extern "system" fn draw2(
    device: HANDLE,
    args: *const D3DDDIARG_DRAWPRIMITIVE2,
) -> HRESULT {
    // SAFETY: As for DrawPrimitive.
    unsafe {
        ddi!((|| {
            let d = Device::of(device)?;
            let a = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            let saved = d.bound.streams[0];
            offset_zero(d, i64::from(a.FirstVertexOffset))?;
            let kind = a.PrimitiveType as u32;
            let count = vertices(kind, a.PrimitiveCount).ok_or(THUFUR_INVALIDARG);
            let result = count.and_then(|count| {
                submit(
                    d,
                    Draw {
                        primitive: kind,
                        primitives: a.PrimitiveCount,
                        indices: None,
                        bias: 0,
                        first: 0,
                        count,
                        extra: &[],
                    },
                )
            });
            d.bound.streams[0] = saved;
            result
        })())
    }
}

pub(super) unsafe extern "system" fn draw_indexed2(
    device: HANDLE,
    args: *const D3DDDIARG_DRAWINDEXEDPRIMITIVE2,
    index_size: UINT,
    indices: *const core::ffi::c_void,
    _flags: *const UINT,
) -> HRESULT {
    // SAFETY: As for DrawPrimitive; the index data covers the draw.
    unsafe {
        ddi!((|| {
            let d = Device::of(device)?;
            let a = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            if !matches!(index_size, 2 | 4) || indices.is_null() {
                return Err(THUFUR_INVALIDARG);
            }
            let kind = a.PrimitiveType as u32;
            let count = vertices(kind, a.PrimitiveCount).ok_or(THUFUR_INVALIDARG)?;
            let bytes = count * index_size;
            let at = upload(
                d,
                indices.cast::<u8>().add(a.StartIndexOffset as usize),
                bytes,
            )?;
            let ring = d.ring.as_ref().unwrap();
            let (surface, allocation) = (ring.resource.surface(), ring.resource.allocation);
            let saved = d.bound.streams[0];
            offset_zero(d, i64::from(a.BaseVertexOffset))?;
            let result = submit(
                d,
                Draw {
                    primitive: kind,
                    primitives: a.PrimitiveCount,
                    indices: Some((surface, at, index_size)),
                    bias: -(a.MinIndex as i32),
                    first: a.MinIndex,
                    count: a.NumVertices,
                    extra: &[allocation],
                },
            );
            d.bound.streams[0] = saved;
            result
        })())
    }
}

pub(super) unsafe extern "system" fn create_declaration(
    _device: HANDLE,
    args: *mut D3DDDIARG_CREATEVERTEXSHADERDECL,
    elements: *const D3DDDIVERTEXELEMENT,
) -> HRESULT {
    // SAFETY: The runtime passes NumVertexElements elements.
    unsafe {
        let Some(a) = args.as_mut() else {
            return THUFUR_INVALIDARG;
        };
        if elements.is_null() && a.NumVertexElements != 0 {
            return THUFUR_INVALIDARG;
        }
        let elements = if a.NumVertexElements == 0 {
            Vec::new()
        } else {
            core::slice::from_raw_parts(elements, a.NumVertexElements as usize)
                .iter()
                .copied()
                .filter(|e| e.Stream != 0xff)
                .collect()
        };
        a.ShaderHandle = Box::into_raw(Box::new(Declaration(elements))).cast();
    }
    THUFUR_OK
}

pub(super) unsafe extern "system" fn delete_declaration(device: HANDLE, handle: HANDLE) -> HRESULT {
    // SAFETY: The runtime deletes a declaration once.
    unsafe {
        if let Ok(d) = Device::of(device)
            && d.bound.declaration == Some(handle.cast_const().cast())
        {
            d.bound.declaration = None;
        }
        if !handle.is_null() {
            drop(Box::from_raw(handle.cast::<Declaration>()));
        }
    }
    THUFUR_OK
}

pub(super) unsafe extern "system" fn set_declaration(device: HANDLE, handle: HANDLE) -> HRESULT {
    // SAFETY: The runtime retains the declaration while it is set.
    unsafe {
        ddi!((|| {
            let d = Device::of(device)?;
            d.bound.declaration = (!handle.is_null()).then_some(handle.cast_const().cast());
            Ok(())
        })())
    }
}

pub(super) unsafe extern "system" fn stream(
    device: HANDLE,
    args: *const D3DDDIARG_SETSTREAMSOURCE,
) -> HRESULT {
    // SAFETY: The runtime retains the vertex buffer while it is set.
    unsafe {
        ddi!((|| {
            let d = Device::of(device)?;
            let a = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            let slot = d
                .bound
                .streams
                .get_mut(a.Stream as usize)
                .ok_or(THUFUR_INVALIDARG)?;
            *slot = Stream {
                source: if a.hVertexBuffer.is_null() {
                    Source::None
                } else {
                    Source::Buffer(resource::of(a.hVertexBuffer)? as *const _, a.Offset)
                },
                stride: a.Stride,
            };
            Ok(())
        })())
    }
}

pub(super) unsafe extern "system" fn stream_user(
    device: HANDLE,
    args: *const D3DDDIARG_SETSTREAMSOURCEUM,
    data: *const core::ffi::c_void,
) -> HRESULT {
    // SAFETY: The runtime keeps user memory valid until the next draw.
    unsafe {
        ddi!((|| {
            let d = Device::of(device)?;
            let a = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            let slot = d
                .bound
                .streams
                .get_mut(a.Stream as usize)
                .ok_or(THUFUR_INVALIDARG)?;
            *slot = Stream {
                source: Source::User(data.cast()),
                stride: a.Stride,
            };
            Ok(())
        })())
    }
}

pub(super) unsafe extern "system" fn indices(
    device: HANDLE,
    args: *const D3DDDIARG_SETINDICES,
) -> HRESULT {
    // SAFETY: The runtime retains the index buffer while it is set.
    unsafe {
        ddi!((|| {
            let d = Device::of(device)?;
            let a = args.as_ref().ok_or(THUFUR_INVALIDARG)?;
            d.bound.index = if a.hIndexBuffer.is_null() {
                None
            } else {
                if !matches!(a.Stride, 2 | 4) {
                    return Err(THUFUR_INVALIDARG);
                }
                Some((
                    IndexSource::Buffer(resource::of(a.hIndexBuffer)? as *const _),
                    a.Stride,
                ))
            };
            Ok(())
        })())
    }
}

pub(super) unsafe extern "system" fn indices_user(
    device: HANDLE,
    size: UINT,
    data: *const core::ffi::c_void,
) -> HRESULT {
    // SAFETY: The runtime keeps user memory valid until the next draw.
    unsafe {
        ddi!((|| {
            let d = Device::of(device)?;
            d.bound.index = if data.is_null() {
                None
            } else {
                if !matches!(size, 2 | 4) {
                    return Err(THUFUR_INVALIDARG);
                }
                Some((IndexSource::User(data.cast()), size))
            };
            Ok(())
        })())
    }
}

pub(super) unsafe extern "system" fn frequency(
    _device: HANDLE,
    args: *const D3DDDIARG_SETSTREAMSOURCEFREQ,
) -> HRESULT {
    // SAFETY: The runtime retains the argument; instancing is not reported.
    match unsafe { args.as_ref() } {
        Some(a) if a.Divider <= 1 => THUFUR_OK,
        _ => THUFUR_NOTIMPL,
    }
}
