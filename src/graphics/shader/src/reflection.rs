pub const DX_RESOURCE_GATHER: u32 = 1 << 10;
/// The resource also binds as a depth texture for hardware comparison.
pub const DX_RESOURCE_COMPARED: u32 = 1 << 7;
pub const STORAGE_BINDINGS: usize = crate::bytecode::CONSTANT_STORAGE_BASE as usize + 14;
pub const ATTRIBUTES: usize = 32;

#[repr(C)]
#[derive(Clone, Copy, Default, zerocopy::FromZeros)]
pub struct StorageBinding {
    pub index: u32,
    pub stride: u32,
    /// Zero for untyped storage; otherwise the SM5 resource return type.
    pub typed: u32,
    pub counter: u32,
    pub indexed: u32,
    pub typed_read: u32,
}

impl StorageBinding {
    /// Whether it is a typed UAV the shader only writes, which SPIR-V
    /// stores to through a texel buffer of its view's format.
    pub fn written_typed(&self) -> bool {
        self.typed != 0
            && self.typed_read == 0
            && (128..crate::bytecode::CONSTANT_STORAGE_BASE).contains(&self.index)
    }
}

/// The buffers a DX shader declares, in key order.
pub fn storage_bindings(b: &crate::dx::Bindings) -> impl Iterator<Item = StorageBinding> {
    b.buffers.iter().map(|(&index, buffer)| StorageBinding {
        index,
        stride: buffer.stride,
        typed: buffer.typed.unwrap_or(0),
        counter: buffer.counter as u32,
        indexed: u32::from(buffer.indexed),
        typed_read: u32::from(buffer.typed_read),
    })
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct TessellationInfo {
    pub input_points: u32,
    pub output_points: u32,
    pub domain: u32,
    pub partitioning: u32,
    pub output: u32,
    pub phases: u32,
    pub control_phase: u32,
    /// Per-patch point and index capacity under the declared maximum factor.
    pub patch_points: u32,
    pub patch_indices: u32,
}

#[repr(C)]
pub struct Info {
    pub slots: [u32; ATTRIBUTES],
    pub registers: [u32; ATTRIBUTES],
    pub attribute_count: u32,
    pub spill_registers: [u32; 2],
    pub output_bytes: u32,
    pub point_position: u32,
    pub point_size: u32,
    pub position_register: u32,
    pub distance_registers: [u32; 8],
    pub cull_distances: u32,
    pub coordinate_offsets: [[u32; 4]; 32],
    pub color_offsets: [u32; 7],
    pub uniform_source: [u32; 256],
    pub literal_values: [[u32; 4]; 256],
    pub uniform_count: u32,
    pub sampler_mask: u32,
    pub raw_samplers: u32,
    pub sampler_types: u32,
    pub sampler_returns: u32,
    pub boolean_mask: u32,
    pub integer_mask: u32,
    pub interface: crate::linkage::Interface,
    pub geometry: [u32; 3],
    pub inputs: crate::linkage::Interface,
    pub primitive_output: u32,
    pub layer_output: u32,
    pub viewport_output: u32,
    pub root_bound: u32,
    pub dx_resource_count: u32,
    pub dx_resources: [u32; crate::dx::RESOURCE_BINDINGS],
    pub dx_resource_indices: [u32; crate::dx::RESOURCE_BINDINGS],
    pub compute_group: [u32; 3],
    pub storage_count: u32,
    pub coherent_memory: u32,
    pub storage: [StorageBinding; STORAGE_BINDINGS],
    pub linkage_slots: u32,
    pub indexed_shapes: u32,
    pub tessellation: TessellationInfo,
    pub geometry_instances: u32,
    pub geometry_streams: u32,
    /// float4 registers in one raw output vertex.
    pub output_stride: u32,
}

/// The byte offset of `words` in the root block, which generated code reads
/// and the device's ABI asserts.
pub const ROOT_WORDS_OFFSET: u32 = 88;
