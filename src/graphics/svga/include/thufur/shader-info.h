#ifndef THUFUR_SHADER_INFO_H
#define THUFUR_SHADER_INFO_H

#include <stdint.h>
#include "thufur/shader.h"

enum {
    /* Low bits hold the texture kind. */
    THUFUR_DX_RESOURCE_KIND = 127,
    /* The resource also binds as a depth texture for hardware comparison. */
    THUFUR_DX_RESOURCE_COMPARED = 1u << 7,
    THUFUR_DX_RESOURCE_GATHER = 1u << 10,
    THUFUR_DX_RESOURCE_WRITE = 1u << 11,
    THUFUR_DX_RESOURCE_ATOMIC = 1u << 14,
    THUFUR_DX_RESOURCE_1D = 1u << 15,
};
enum {
    THUFUR_STORAGE_CONSTANT_BASE = 128 + 64,
    THUFUR_STORAGE_BINDINGS =
        THUFUR_STORAGE_CONSTANT_BASE + THUFUR_DX_CONSTANT_BUFFERS
};
/* counter is nonzero for a buffer with a hidden counter: 1 ordered, 2 append
 * or consume. */
typedef struct ThufurStorageBinding {
    uint32_t index, stride, typed, counter, indexed, typed_read;
} ThufurStorageBinding;

typedef struct ThufurTessellationInfo {
    uint32_t input_points, output_points, domain, partitioning, output, phases;
    uint32_t control_phase;
    uint32_t patch_points, patch_indices; /* Per-patch hull capacity. */
} ThufurTessellationInfo;

typedef struct ThufurShaderMetalInfo {
    uint32_t slots[32];
    uint32_t registers[32];
    uint32_t attribute_count;
    uint32_t spill_registers[2];
    uint32_t output_bytes;
    uint32_t point_position, point_size;
    uint32_t position_register, distance_registers[8];
    uint32_t cull_distances;
    uint32_t coordinate_offsets[32][4];
    uint32_t color_offsets[7];
    uint32_t uniform_source[256];
    uint32_t literal_values[256][4];
    uint32_t uniform_count;
    uint32_t sampler_mask, raw_samplers, sampler_types,
        sampler_returns; /* raw: legacy 2D_SHADOW */
    uint32_t boolean_mask;
    uint32_t integer_mask;
    ThufurShaderInterface interface;
    uint32_t geometry[3]; /* Input primitive, output topology, maximum emits. */
    ThufurShaderInterface inputs;
    uint32_t primitive_output;
    uint32_t layer_output, viewport_output;
    uint32_t root_bound;
    uint32_t dx_resource_count, dx_resources[THUFUR_DX_RESOURCE_BINDINGS];
    uint32_t dx_resource_indices[THUFUR_DX_RESOURCE_BINDINGS];
    uint32_t compute_group[3];
    uint32_t storage_count;
    uint32_t coherent_memory;
    ThufurStorageBinding storage[THUFUR_STORAGE_BINDINGS];
    uint32_t linkage_slots;
    uint32_t indexed_shapes;
    ThufurTessellationInfo tessellation;
    uint32_t geometry_instances;
    uint32_t geometry_streams;
    uint32_t output_stride; /* float4 registers in one raw output vertex. */
} ThufurShaderInfo;

#endif
