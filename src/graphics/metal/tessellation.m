#include "draw-internal.h"

@implementation MetalTessellationBindings
@end

int sm5_tessellation_bindings(void *opaque,
                              const ThufurTessellationBindings *data,
                              void **output)
{
    @autoreleasepool {
        MetalContext *r = (__bridge MetalContext *)opaque;
        if (!r || !data || !data->shader || !output ||
            data->constant_count > 256 ||
            (data->constant_count && !data->constants) ||
            (data->resource_count && (!data->resources || !data->samplers))) {
            return -1;
        }
        @synchronized(context_lock(r)) {
            MetalShader *shader = (__bridge MetalShader *)data->shader;
            if (!shader->tessellation.domain ||
                shader->dxResourceCount != data->resource_count ||
                (shader->linkageSlots &&
                 (data->classes.count != shader->linkageSlots ||
                  !thufur_shader_structure_linkage(shader->structure,
                                                   data->classes.instances,
                                                   data->classes.count)))) {
                return -1;
            }
            MetalTessellationBindings *bindings =
                [MetalTessellationBindings new];
            bindings.shader = shader;
            MetalStorageBindings *memory = nil;
            int result = sm5_storage_bindings(shader, data->memory,
                                              data->memory_count, &memory);
            if (result) {
                return result;
            }
            bindings.memory = memory;
            if (shader->dxResourceCount) {
                bindings.images =
                    dx_shader_bindings(r, shader, data->resources,
                                       data->resource_count, data->samplers);
                if (!bindings.images) {
                    return -1;
                }
            }
            if (shader->uniformCount) {
                float values[1024];
                pack_uniforms(shader, data->constants, data->constant_count,
                              values);
                bindings.constants =
                    [NSData dataWithBytes:values
                                   length:shader->uniformCount * 16];
                if (!bindings.constants) {
                    return -3;
                }
            }
            if (shader->linkageSlots) {
                bindings.classes =
                    [NSData dataWithBytes:data->classes.instances
                                   length:data->classes.count * 8];
                if (!bindings.classes) {
                    return -3;
                }
            }
            *output = (__bridge_retained void *)bindings;
            return 0;
        }
    }
}

static int execute(MetalContext *r, id<MTLComputeCommandEncoder> compute,
                   MetalShader *shader, NSString *name, MTLSize grid)
{
    if (!grid.width || !grid.height) {
        return 0;
    }
    id<MTLComputePipelineState> pipeline = compute_pipeline(r, shader, name);
    if (!pipeline) {
        return -4;
    }
    [compute setComputePipelineState:pipeline];
    [compute dispatchThreads:grid
        threadsPerThreadgroup:MTLSizeMake(MIN(grid.width,
                                              pipeline.threadExecutionWidth),
                                          1, 1)];
    [compute memoryBarrierWithScope:MTLBarrierScopeBuffers];
    return 0;
}

static void execute_indirect(id<MTLComputeCommandEncoder> compute,
                             id<MTLComputePipelineState> pipeline,
                             id<MTLBuffer> args, NSUInteger offset,
                             NSUInteger width)
{
    [compute setComputePipelineState:pipeline];
    [compute dispatchThreadgroupsWithIndirectBuffer:args
                               indirectBufferOffset:offset
                              threadsPerThreadgroup:MTLSizeMake(width, 1, 1)];
    [compute memoryBarrierWithScope:MTLBarrierScopeBuffers];
}

static void bind_stage(id<MTLComputeCommandEncoder> compute,
                       MetalDXTable *images, MetalDXTable *memory,
                       NSData *classes, const void *constants, uint32_t bytes)
{
    dx_compute_table(compute, images, 9);
    dx_compute_table(compute, memory, 14);
    if (classes.length) {
        [compute setBytes:classes.bytes length:classes.length atIndex:15];
    }
    if (bytes) {
        [compute setBytes:constants length:bytes atIndex:0];
    }
}

/* WAIT reads counts back to size what follows. It serves raster emulation,
 * which runs on the CPU, and patches whose worst case cannot fit the transient
 * bound. The others size storage from declared bounds and keep counts on the
 * GPU. */
typedef enum MetalTessellationMode {
    TESSELLATION_WAIT,
    TESSELLATION_INDEXED,
    TESSELLATION_LIST,
} MetalTessellationMode;

enum {
    POINT_ARGS = 32,
    INDEX_ARGS = 48,
    LIST_ARGS = 64,
    ARGS_SIZE = 80,
};

enum {
    TESSELLATION_RAW,
    TESSELLATION_IDS,
    TESSELLATION_OUTPUTS,
    TESSELLATION_ARGUMENTS,
};

static BOOL tessellation_indexed(const MetalDraw *s)
{
    const ThufurGeometryDraw *draw = s->expansion;
    return !s->gs && draw->rasterize && !draw->capture && !draw->auto_buffer &&
           !draw->fetch->indirect && !s->r->statisticsSelected &&
           s->ps->spillRegisters[0] == UINT32_MAX && !s->raster->flat &&
           s->domain->pointPosition != UINT32_MAX && !s->domain->layerOutput &&
           !s->domain->viewportOutput && !s->domain->cullDistances;
}

/* GS storage for a list of `indices` vertices, or UINT64_MAX if it cannot fit.
 */
static uint64_t tessellation_expansion(const MetalDraw *s, uint64_t indices,
                                       uint32_t width)
{
    if (!s->gs) {
        return 0;
    }
    uint32_t step = width == 1 ? 6 : 3;
    uint64_t vertices = indices / width * step;
    if (vertices > UINT32_MAX) {
        return UINT64_MAX;
    }
    ThufurExpansionResult admitted =
        thufur_geometry_expansion((ThufurExpansionInput){
            .vertices = (uint32_t)vertices,
            .step = step,
            .input = width,
            .output = s->gs->geometry[1],
            .maximum = s->gs->geometry[2],
            .instances = s->gs->geometry[3],
            .output_bytes = s->gs->outputBytes,
            .source = THUFUR_EXPANSION_PRIMITIVES,
            .output_stride = s->gs->outputStride * 16,
        });
    return admitted.reason ? UINT64_MAX : admitted.plan.bytes;
}

/* Storage a draw's stages share: the scratch slices before the list, then the
 * domain list, raw values, IDs, outputs and indirect arguments. */
enum { STORAGE = 12 };

typedef struct MetalTessellation {
    MetalDraw *s;
    const ThufurGeometryDraw *draw;
    ThufurPatchTopology patch;
    MetalTessellationMode mode;
    uint32_t patches, vertices, width;
    size_t stride;
    uint32_t capacity[2];
    uint32_t layout[4];
    MetalVertexParams parameters;
    size_t lengths[STORAGE], offsets[STORAGE];
    id<MTLBuffer> buffers[STORAGE + 1];
    uint64_t bytes;
    size_t maxIndices, listOffset;
    BOOL rasterized;
    id<MTLComputePipelineState> domainPipeline, packPipeline, indexPipeline,
        rasterPipeline;
    uint32_t pointGroup, indexGroup;
    id<MTLBuffer> scratch, raw, ids, outputs;
} MetalTessellation;

#define RUN_GRID(shader, name, grid)                                           \
    do {                                                                       \
        result = execute(r, compute, shader, name, grid);                      \
        if (result) {                                                          \
            [compute endEncoding];                                             \
            return result;                                                     \
        }                                                                      \
    } while (0)
#define RUN(shader, name, count)                                               \
    RUN_GRID(shader, name, MTLSizeMake(count, 1, 1))

/* Chooses the mode and sizes, keeps or reserves storage, and finds the
 * pipelines the GPU-resident modes run. */
static int tessellation_storage(MetalTessellation *t)
{
    MetalDraw *s = t->s;
    MetalContext *r = s->r;
    const size_t lengths[] = {s->packedBytes,
                              (size_t)t->vertices * 16,
                              (size_t)t->vertices * s->vs->outputBytes,
                              (size_t)t->vertices * s->vs->outputStride * 16,
                              (size_t)t->patches * t->patch.points * 512,
                              (size_t)t->patches *
                                  s->hull->tessellation.output_points * 512,
                              (size_t)t->patches * 512,
                              (size_t)t->patches * t->capacity[0] * 8,
                              (size_t)t->patches * t->capacity[1] * 4,
                              (size_t)t->patches * 8,
                              (size_t)t->patches * 8,
                              ARGS_SIZE};
    _Static_assert(sizeof(lengths) / sizeof(lengths[0]) == STORAGE,
                   "one length a storage slice");
    memcpy(t->lengths, lengths, sizeof(lengths));
    size_t maxPoints = (size_t)t->patches * t->capacity[0];
    t->maxIndices = (size_t)t->patches * t->capacity[1];
    size_t domainBytes = maxPoints * t->stride;
    size_t outputBytes =
        t->rasterized
            ? (t->mode == TESSELLATION_INDEXED ? maxPoints : t->maxIndices) *
                  s->domain->outputBytes
            : 0;
    size_t rawBytes = t->mode == TESSELLATION_INDEXED
                          ? domainBytes
                          : t->maxIndices * t->stride;
    size_t idBytes = t->mode == TESSELLATION_INDEXED ? 0 : t->maxIndices * 4;
    /* Domain values go in their own storage only when compaction follows. */
    size_t listBytes =
        t->mode == TESSELLATION_INDEXED ? t->maxIndices * 4 : domainBytes;
    size_t scratchBytes = 0;
    if (t->mode != TESSELLATION_WAIT) {
        for (unsigned i = 0; i < STORAGE - 1; i++) {
            t->offsets[i] = (scratchBytes + 255) & ~(size_t)255;
            scratchBytes = t->offsets[i] + MAX(t->lengths[i], 16);
        }
        t->listOffset = (scratchBytes + 255) & ~(size_t)255;
        scratchBytes = t->listOffset + MAX(listBytes, 16);
        uint64_t stage = scratchBytes + rawBytes + idBytes + outputBytes;
        uint64_t limit = thufur_transient_bytes() -
                         MIN(r->workingBytes, thufur_transient_bytes());
        uint64_t expansion = tessellation_expansion(s, t->maxIndices, t->width);
        if (expansion > limit || stage > limit - expansion) {
            uint64_t single =
                tessellation_expansion(s, t->capacity[1], t->width);
            if (t->patches > 1 && single <= limit &&
                (stage + t->patches - 1) / t->patches <= limit - single) {
                return METAL_GEOMETRY_SPLIT;
            }
            t->mode = TESSELLATION_WAIT;
        }
        /* Larger storage kept from earlier draws must not crowd out this one.
         */
        const size_t needed[] = {scratchBytes, rawBytes, idBytes, outputBytes,
                                 ARGS_SIZE};
        __strong id<MTLBuffer> *kept[] = {
            &r->tessellationScratch, &r->tessellationBuffers[TESSELLATION_RAW],
            &r->tessellationBuffers[TESSELLATION_IDS],
            &r->tessellationBuffers[TESSELLATION_OUTPUTS],
            &r->tessellationBuffers[TESSELLATION_ARGUMENTS]};
        uint64_t charged = expansion == UINT64_MAX ? 0 : expansion;
        for (unsigned i = 0; i < 5; i++) {
            charged += (*kept[i]).length >= needed[i] ? (*kept[i]).allocatedSize
                                                      : needed[i];
        }
        for (unsigned i = 0; charged > limit && i < 5; i++) {
            *kept[i] = nil;
        }
    }
    if (t->mode != TESSELLATION_WAIT) {
        t->domainPipeline = compute_pipeline(r, s->domain, @"thufur_domain");
        t->packPipeline =
            t->mode == TESSELLATION_INDEXED
                ? compute_pipeline(r, s->domain, @"thufur_domain_pack")
                : t->domainPipeline;
        t->indexPipeline = compute_pipeline(r, s->domain,
                                            t->mode == TESSELLATION_INDEXED
                                                ? @"thufur_domain_indices"
                                                : @"thufur_domain_compact");
        if (t->mode == TESSELLATION_LIST && t->rasterized) {
            t->rasterPipeline = compute_pipeline(
                r, s->domain,
                [NSString
                    stringWithFormat:@"thufur_domain%u_raster", t->width]);
            if (!t->rasterPipeline) {
                return -4;
            }
        }
        if (!t->domainPipeline || !t->packPipeline || !t->indexPipeline) {
            return -4;
        }
        t->pointGroup = (uint32_t)MIN(t->domainPipeline.threadExecutionWidth,
                                      t->packPipeline.threadExecutionWidth);
        t->indexGroup = (uint32_t)t->indexPipeline.threadExecutionWidth;
        if (t->rasterPipeline) {
            t->indexGroup = (uint32_t)MIN(
                t->indexGroup, t->rasterPipeline.threadExecutionWidth);
        }
        t->scratch = working_scratch(r, &r->tessellationScratch, scratchBytes);
        t->raw = working_scratch(r, &r->tessellationBuffers[TESSELLATION_RAW],
                                 MAX(rawBytes, 16));
        t->ids =
            idBytes ? working_scratch(
                          r, &r->tessellationBuffers[TESSELLATION_IDS], idBytes)
                    : nil;
        t->outputs = outputBytes
                         ? working_scratch(
                               r, &r->tessellationBuffers[TESSELLATION_OUTPUTS],
                               outputBytes)
                         : nil;
        t->buffers[11] = working_scratch(
            r, &r->tessellationBuffers[TESSELLATION_ARGUMENTS], ARGS_SIZE);
        if (!t->scratch || !t->raw || (idBytes && !t->ids) ||
            (outputBytes && !t->outputs) || !t->buffers[11]) {
            return -3;
        }
        for (unsigned i = 0; i < STORAGE - 1; i++) {
            t->buffers[i] = t->scratch;
        }
        return 0;
    }
    for (unsigned i = 0; i < STORAGE; i++) {
        t->bytes += MAX(t->lengths[i], 16);
    }
    if (t->patches > 1 && t->bytes > thufur_transient_bytes()) {
        return METAL_GEOMETRY_SPLIT;
    }
    int result = reserve_transient(r, t->bytes);
    if (result) {
        return result;
    }
    for (unsigned i = 0; i < STORAGE; i++) {
        t->buffers[i] = working_buffer(r, MAX(t->lengths[i], 16),
                                       i == 0 || i == 6 || i == 9
                                           ? MTLResourceStorageModeShared
                                           : MTLResourceStorageModePrivate);
        if (!t->buffers[i]) {
            return -3;
        }
    }
    memset(t->buffers[6].contents, 0, t->lengths[6]);
    return 0;
}

/* Encodes the vertex stage, the hull's phases and the tessellator, up to the
 * patches' point and index counts. */
static int tessellation_control(MetalTessellation *t,
                                id<MTLCommandBuffer> command)
{
    MetalDraw *s = t->s;
    MetalContext *r = s->r;
    const ThufurGeometryDraw *draw = t->draw;
    id<MTLBuffer> __strong *buffers = t->buffers;
    const size_t *offsets = t->offsets;
    int result = 0;
    if (t->mode != TESSELLATION_WAIT) {
        /* Scratch holds the previous slice. Clear patch constants in queue
         * order, and the inputs a GPU-counted draw may leave unwritten. */
        id<MTLBlitCommandEncoder> blit = [command blitCommandEncoder];
        if (!blit) {
            return -4;
        }
        [blit fillBuffer:t->scratch
                   range:NSMakeRange(offsets[6], t->lengths[6])
                   value:0];
        if (draw->auto_buffer || draw->fetch->indirect) {
            [blit fillBuffer:t->scratch
                       range:NSMakeRange(offsets[3], MAX(t->lengths[3], 16))
                       value:0];
            [blit fillBuffer:t->scratch
                       range:NSMakeRange(offsets[4], MAX(t->lengths[4], 16))
                       value:0];
        }
        [blit endEncoding];
    }
    id<MTLComputeCommandEncoder> compute = [command computeCommandEncoder];
    profile_name(compute, "tessellation");
    if (!compute) {
        return -4;
    }
    if (s->fetch->assemble) {
        s->fetch->assemble(compute);
        [compute memoryBarrierWithScope:MTLBarrierScopeBuffers];
    }
    result =
        fetch_pull(r, draw, s->fetch, compute, buffers[0], offsets[0],
                   buffers[11], offsets[11], t->patch.step, t->patch.points);
    if (result) {
        [compute endEncoding];
        return result;
    }
    bind_stage(compute, s->dxTables[0], s->memoryTables[0], s->classes[0],
               s->vu, s->vs->uniformCount * 16);
    [compute setBuffer:buffers[0] offset:offsets[0] atIndex:1];
    [compute setBuffer:buffers[1] offset:offsets[1] atIndex:2];
    [compute setBuffer:buffers[2] offset:offsets[2] atIndex:5];
    [compute setBuffer:s->fetch->params offset:0 atIndex:12];
    [compute setBytes:&t->parameters length:sizeof(t->parameters) atIndex:3];
    RUN(s->vs, @"thufur_transform_auto", t->vertices);
    [compute setBuffer:buffers[3] offset:offsets[3] atIndex:10];
    RUN(s->vs, @"thufur_registers", t->vertices);
    [compute setBuffer:buffers[3] offset:offsets[3] atIndex:1];
    [compute setBuffer:buffers[4] offset:offsets[4] atIndex:2];
    uint32_t gather[] = {t->patch.step, s->vs->outputStride};
    [compute setBytes:gather length:sizeof(gather) atIndex:8];
    RUN(s->hull, @"thufur_hull_gather", t->patches * t->patch.points);
    MetalTessellationBindings *hull =
        (__bridge MetalTessellationBindings *)draw->tessellation[0];
    bind_stage(compute, s->dxTables[3], s->memoryTables[3], hull.classes,
               hull.constants.bytes, (uint32_t)hull.constants.length);
    [compute setBuffer:buffers[4] offset:offsets[4] atIndex:1];
    [compute setBuffer:buffers[5] offset:offsets[5] atIndex:2];
    [compute setBuffer:buffers[6] offset:offsets[6] atIndex:3];
    [compute setBytes:t->layout length:sizeof(t->layout) atIndex:8];
    if (!s->hull->tessellation.control_phase) {
        RUN(s->hull, @"thufur_hull_copy", t->patches * t->patch.points * 32);
    }
    for (uint32_t phase = 0; phase < s->hull->tessellation.phases; phase++) {
        uint32_t instances =
            thufur_shader_tessellation_phase(s->hull->structure, phase);
        uint64_t count = (uint64_t)t->patches * instances;
        if (!instances || count > UINT32_MAX) {
            [compute endEncoding];
            return -5;
        }
        RUN(s->hull, ([NSString stringWithFormat:@"thufur_hull_%u", phase]),
            (uint32_t)count);
    }
    [compute setBuffer:buffers[7] offset:offsets[7] atIndex:4];
    [compute setBuffer:buffers[8] offset:offsets[8] atIndex:5];
    [compute setBuffer:buffers[9] offset:offsets[9] atIndex:6];
    RUN(s->hull, @"thufur_tessellate", t->patches);
    [compute setBuffer:buffers[10] offset:offsets[10] atIndex:7];
    [compute setBuffer:buffers[11] offset:offsets[11] atIndex:5];
    uint32_t grid[4] = {t->patches, t->pointGroup, t->indexGroup, 0};
    [compute setBytes:grid length:sizeof(grid) atIndex:8];
    id<MTLComputePipelineState> prefix =
        compute_pipeline(r, s->hull, @"thufur_tess_prefix");
    if (!prefix) {
        [compute endEncoding];
        return -4;
    }
    [compute setComputePipelineState:prefix];
    [compute dispatchThreadgroups:MTLSizeMake(1, 1, 1)
            threadsPerThreadgroup:MTLSizeMake(
                                      MIN(1024,
                                          prefix.maxTotalThreadsPerThreadgroup),
                                      1, 1)];
    [compute memoryBarrierWithScope:MTLBarrierScopeBuffers];
    [compute endEncoding];
    return 0;
}

/* Runs the domain stage from counts the GPU keeps, into the draw's indexed
 * or listed vertices, a geometry shader's input or captured output. */
static int tessellation_resident(MetalTessellation *t,
                                 id<MTLCommandBuffer> command)
{
    MetalDraw *s = t->s;
    MetalContext *r = s->r;
    const ThufurGeometryDraw *draw = t->draw;
    id<MTLBuffer> __strong *buffers = t->buffers;
    const size_t *offsets = t->offsets;
    id<MTLComputeCommandEncoder> compute = [command computeCommandEncoder];
    profile_name(compute, "tessellation");
    if (!compute) {
        return -4;
    }
    int result = query_statistics_tessellation(
        r, compute, t->scratch, offsets[9], t->patches, t->patch.points);
    if (result) {
        [compute endEncoding];
        return result;
    }
    id<MTLBuffer> values = t->mode == TESSELLATION_LIST ? t->scratch : t->raw;
    size_t valuesOffset = t->mode == TESSELLATION_LIST ? t->listOffset : 0;
    MetalTessellationBindings *domain =
        (__bridge MetalTessellationBindings *)draw->tessellation[1];
    bind_stage(compute, s->dxTables[4], s->memoryTables[4], domain.classes,
               domain.constants.bytes, (uint32_t)domain.constants.length);
    [compute setBuffer:buffers[5] offset:offsets[5] atIndex:1];
    [compute setBuffer:buffers[5] offset:offsets[5] atIndex:2];
    [compute setBuffer:buffers[6] offset:offsets[6] atIndex:3];
    [compute setBuffer:buffers[7] offset:offsets[7] atIndex:4];
    [compute setBuffer:values offset:valuesOffset atIndex:5];
    [compute setBuffer:buffers[9] offset:offsets[9] atIndex:6];
    [compute setBuffer:buffers[10] offset:offsets[10] atIndex:7];
    [compute setBytes:t->layout length:sizeof(t->layout) atIndex:8];
    [compute setBytes:t->capacity length:sizeof(t->capacity) atIndex:16];
    execute_indirect(compute, t->domainPipeline, buffers[11], POINT_ARGS,
                     t->pointGroup);
    memcpy(t->parameters.clip, s->clip, sizeof(t->parameters.clip));
    if (t->mode == TESSELLATION_INDEXED) {
        [compute setBuffer:values offset:valuesOffset atIndex:1];
        [compute setBuffer:t->outputs offset:0 atIndex:2];
        [compute setBuffer:buffers[9] offset:offsets[9] atIndex:4];
        [compute setBuffer:buffers[10] offset:offsets[10] atIndex:5];
        [compute setBytes:&t->parameters
                   length:sizeof(t->parameters)
                  atIndex:10];
        execute_indirect(compute, t->packPipeline, buffers[11], POINT_ARGS,
                         t->pointGroup);

        [compute setBuffer:t->scratch offset:t->listOffset atIndex:2];
        [compute setBuffer:buffers[8] offset:offsets[8] atIndex:3];
        execute_indirect(compute, t->indexPipeline, buffers[11], INDEX_ARGS,
                         t->indexGroup);
        [compute endEncoding];
        geometry_encoded(r, &s->geometry);
        s->geometry.indices = t->scratch;
        s->geometry.outputs = t->outputs;
        s->geometry.indexOffset = (uint32_t)t->listOffset;
        s->geometry.arguments = buffers[11];
        s->geometry.primitiveWidth = t->width;
        r->draws++;
        r->accepted++;
        return 0;
    }
    [compute setBuffer:values offset:valuesOffset atIndex:1];
    [compute setBuffer:t->raw offset:0 atIndex:2];
    [compute setBuffer:buffers[8] offset:offsets[8] atIndex:3];
    [compute setBuffer:buffers[9] offset:offsets[9] atIndex:4];
    [compute setBuffer:buffers[10] offset:offsets[10] atIndex:5];
    [compute setBuffer:t->ids offset:0 atIndex:6];
    execute_indirect(compute, t->indexPipeline, buffers[11], INDEX_ARGS,
                     t->indexGroup);
    if (s->gs) {
        [compute endEncoding];
        geometry_encoded(r, &s->geometry);
        MetalPrimitiveInput source = {.vertices = t->raw,
                                      .ids = t->ids,
                                      .arguments = buffers[11],
                                      .count = (uint32_t)t->maxIndices,
                                      .width = t->width};
        return prepare_expansion(r, s->domain, s->gs, draw, s->fetch, s->raster,
                                 NO, NULL, 0, NULL, &s->vertexTextures, s->clip,
                                 s->rasterSamples, s->antialias, &s->geometry,
                                 &source);
    }
    if (t->rasterized) {
        [compute setBuffer:t->raw offset:0 atIndex:2];
        [compute setBuffer:t->outputs offset:0 atIndex:5];
        [compute setBuffer:buffers[11] offset:0 atIndex:7];
        [compute setBytes:&t->parameters
                   length:sizeof(t->parameters)
                  atIndex:8];
        [compute setBuffer:t->ids offset:0 atIndex:13];
        execute_indirect(compute, t->rasterPipeline, buffers[11], LIST_ARGS,
                         t->indexGroup);
    }
    result = stream_capture(r, draw, compute, t->raw, buffers[11], t->width,
                            (uint32_t)t->maxIndices, s->domain->outputStride);
    if (!result) {
        ThufurExpansionPlan statisticsPlan = {
            .vertices = (uint32_t)t->maxIndices, .width = t->width};
        result = query_statistics_geometry(
            r, draw, s->fetch, s->domain, s->raster, compute, t->raw,
            buffers[11], &statisticsPlan, t->patch.points, NO, draw->rasterize,
            YES, nil);
    }
    [compute endEncoding];
    if (result) {
        return result;
    }
    geometry_encoded(r, &s->geometry);
    s->geometry.outputs = t->outputs;
    s->geometry.raw = t->raw;
    s->geometry.arguments = buffers[11];
    s->geometry.primitiveWidth = t->width;
    r->draws++;
    r->accepted++;
    return 0;
}

/* Waits for the tessellator's counts, then runs the domain stage into storage
 * of exactly that size, for raster emulation or what the transient bound
 * cannot hold at its worst. */
static int tessellation_waited(MetalTessellation *t,
                               id<MTLCommandBuffer> command, BOOL legacy)
{
    MetalDraw *s = t->s;
    MetalContext *r = s->r;
    const ThufurGeometryDraw *draw = t->draw;
    id<MTLBuffer> __strong *buffers = t->buffers;
    int result = finish(r, command);
    s->geometry.command = nil;
    if (result) {
        return result;
    }
    const uint32_t (*counts)[2] = buffers[9].contents;
    uint32_t points = 0, indices = 0, maximumPoints = 0, maximumIndices = 0;
    for (uint32_t i = 0; i < t->patches; i++) {
        if (counts[i][0] > t->capacity[0] || counts[i][1] > t->capacity[1]) {
            return -4;
        }
        points += counts[i][0];
        indices += counts[i][1];
        maximumPoints = MAX(maximumPoints, counts[i][0]);
        maximumIndices = MAX(maximumIndices, counts[i][1]);
    }
    uint32_t count = indices;
    uint32_t width = t->width;
    BOOL expand = s->gs && count;
    MetalShader *producer = count ? s->domain : s->gs ?: s->domain;
    if (!count && s->gs) {
        width = s->gs->geometry[1] == 1 ? 1 : s->gs->geometry[1] == 3 ? 2 : 3;
    }
    uint32_t legacyCount = count / width * (width == 1 ? 6 : 3);
    if (legacy && count &&
        thufur_geometry_legacy(
            (ThufurExpansionPlan){
                .vertices = count,
                .width = width,
                .bytes = MAX((uint64_t)count * producer->outputBytes, 16)},
            producer->outputBytes)
            .reason) {
        return t->patches > 1 ? METAL_GEOMETRY_SPLIT : -5;
    }
    size_t rawBytes = MAX((size_t)count * t->stride, 16);
    size_t outputBytes = expand ? 0
                                : MAX((size_t)(legacy ? legacyCount : count) *
                                          producer->outputBytes,
                                      MAX(producer->outputBytes, 16));
    size_t positionBytes =
        legacy && !expand ? MAX((size_t)legacyCount * 16, 16) : 0;
    size_t domainBytes = MAX((size_t)points * t->stride, 16);
    uint64_t extra = rawBytes + outputBytes + MAX((size_t)count * 4, 16) +
                     positionBytes + domainBytes + 4 * sizeof(ThufurStreamDraw);
    if (t->patches > 1 && extra + r->workingBytes > thufur_transient_bytes()) {
        // VS/HS have only read resources; query/SO/raster writes start below.
        // A smaller patch slice can retain the existing transient bound.
        return METAL_GEOMETRY_SPLIT;
    }
    result = reserve_transient(r, extra);
    if (result) {
        return result;
    }
    buffers[12] = working_buffer(r, domainBytes, MTLResourceStorageModePrivate);
    id<MTLBuffer> raw =
        working_buffer(r, rawBytes, MTLResourceStorageModePrivate);
    id<MTLBuffer> outputs =
        expand ? nil
               : working_buffer(r, outputBytes,
                                legacy ? MTLResourceStorageModeShared
                                       : MTLResourceStorageModePrivate);
    id<MTLBuffer> ids = working_buffer(r, MAX((size_t)count * 4, 16),
                                       MTLResourceStorageModePrivate);
    id<MTLBuffer> positions =
        positionBytes
            ? working_buffer(r, positionBytes, MTLResourceStorageModeShared)
            : nil;
    if (!buffers[12] || !raw || (!expand && !outputs) || !ids ||
        (positionBytes && !positions)) {
        return -3;
    }
    command = ordered_command(r);
    id<MTLComputeCommandEncoder> compute = [command computeCommandEncoder];
    profile_name(compute, "tessellation");
    if (!compute) {
        return -4;
    }
    result = query_statistics_tessellation(r, compute, buffers[9], 0,
                                           t->patches, t->patch.points);
    if (result) {
        [compute endEncoding];
        return result;
    }
    MetalTessellationBindings *domain =
        (__bridge MetalTessellationBindings *)draw->tessellation[1];
    bind_stage(compute, s->dxTables[4], s->memoryTables[4], domain.classes,
               domain.constants.bytes, (uint32_t)domain.constants.length);
    [compute setBuffer:buffers[5] offset:0 atIndex:1];
    [compute setBuffer:buffers[5] offset:0 atIndex:2];
    [compute setBuffer:buffers[6] offset:0 atIndex:3];
    [compute setBuffer:buffers[7] offset:0 atIndex:4];
    [compute setBuffer:buffers[12] offset:0 atIndex:5];
    [compute setBuffer:buffers[9] offset:0 atIndex:6];
    [compute setBuffer:buffers[10] offset:0 atIndex:7];
    [compute setBytes:t->layout length:sizeof(t->layout) atIndex:8];
    [compute setBytes:t->capacity length:sizeof(t->capacity) atIndex:16];
    RUN_GRID(s->domain, @"thufur_domain",
             MTLSizeMake(maximumPoints, t->patches, 1));
    [compute setBuffer:buffers[12] offset:0 atIndex:1];
    [compute setBuffer:buffers[8] offset:0 atIndex:3];
    [compute setBuffer:buffers[9] offset:0 atIndex:4];
    [compute setBuffer:buffers[10] offset:0 atIndex:5];
    [compute setBuffer:raw offset:0 atIndex:2];
    [compute setBuffer:ids offset:0 atIndex:6];
    RUN_GRID(s->domain, @"thufur_domain_compact",
             MTLSizeMake(maximumIndices, t->patches, 1));
    if (expand) {
        [compute endEncoding];
        s->geometry.command = command;
        s->geometry.stagingBytes += t->bytes + extra;
        MetalPrimitiveInput source = {.vertices = raw,
                                      .ids = ids,
                                      .arguments = buffers[11],
                                      .count = count,
                                      .width = width};
        return prepare_expansion(r, s->domain, s->gs, draw, s->fetch, s->raster,
                                 legacy, NULL, 0, NULL, &s->vertexTextures,
                                 s->clip, s->rasterSamples, s->antialias,
                                 &s->geometry, &source);
    }
    if (t->rasterized) {
        memcpy(t->parameters.clip, s->clip, sizeof(t->parameters.clip));
        [compute setBuffer:raw offset:0 atIndex:2];
        [compute setBuffer:outputs offset:0 atIndex:5];
        [compute setBuffer:buffers[11] offset:0 atIndex:7];
        [compute setBytes:&t->parameters
                   length:sizeof(t->parameters)
                  atIndex:8];
        [compute setBuffer:ids offset:0 atIndex:13];
        if (legacy) {
            uint32_t step = width == 1 ? 6 : 3;
            [compute setBuffer:positions offset:0 atIndex:10];
            [compute setBytes:&step length:4 atIndex:11];
        }
        RUN(s->domain,
            ([NSString stringWithFormat:@"thufur_domain%u_%@", width,
                                        legacy ? @"legacy" : @"raster"]),
            legacy ? legacyCount : count);
    }
    result = legacy || s->gs
                 ? 0
                 : stream_capture(r, draw, compute, raw, buffers[11], width,
                                  count, s->domain->outputStride);
    if (!result && !s->gs) {
        ThufurExpansionPlan statisticsPlan = {.vertices = count,
                                              .width = width};
        result = query_statistics_geometry(
            r, draw, s->fetch, s->domain, s->raster, compute, raw, buffers[11],
            &statisticsPlan, t->patch.points, NO, draw->rasterize, YES, nil);
    }
    [compute endEncoding];
    if (result) {
        return result;
    }
    s->geometry.outputs = outputs;
    s->geometry.positions = positions;
    s->geometry.legacyCount = legacyCount;
    s->geometry.raw = raw;
    s->geometry.arguments = buffers[11];
    s->geometry.command = command;
    s->geometry.primitiveWidth = width;
    s->geometry.stagingBytes += t->bytes + extra;
    if (!legacy) {
        r->draws++;
        r->accepted++;
    }
    return 0;
}

#undef RUN
#undef RUN_GRID

int prepare_tessellation(MetalDraw *s, BOOL legacy)
{
    MetalContext *r = s->r;
    const ThufurGeometryDraw *draw = s->expansion;
    ThufurPatchTopology patch = thufur_patch_topology(draw->topology);
    if (!s->fetch || !patch.points || !s->hull || !s->domain) {
        return -1;
    }
    if (defer_draw(r)) {
        return -4;
    }
    MetalTessellation t = {
        .s = s,
        .draw = draw,
        .patch = patch,
        .patches = s->fetch->slice.primitives * s->fetch->slice.instances,
        .vertices = s->vertexCount,
        .width = s->hull->tessellation.output == 1   ? 1
                 : s->hull->tessellation.output == 2 ? 2
                                                     : 3,
        .stride = (size_t)s->domain->outputStride * 16,
        .capacity = {s->hull->tessellation.patch_points,
                     s->hull->tessellation.patch_indices},
        .layout = {s->fetch->slice.primitives, s->rasterSamples, s->antialias,
                   draw->fetch->primitive_offset},
        .parameters = {.clip = {0, 0, 1, 0},
                       .rasterSamples = s->rasterSamples,
                       .rasterAntialias = s->antialias},
        .mode = legacy                    ? TESSELLATION_WAIT
                : tessellation_indexed(s) ? TESSELLATION_INDEXED
                                          : TESSELLATION_LIST,
        .rasterized = draw->rasterize && !s->gs,
        .pointGroup = 1,
        .indexGroup = 1,
    };
    int result = shader_transform(r, s->vs);
    if (result) {
        return result;
    }
    if (t.rasterized && s->domain->pointPosition == UINT32_MAX) {
        return -1;
    }
    result = tessellation_storage(&t);
    if (result) {
        return result;
    }
    id<MTLCommandBuffer> command =
        geometry_command(r, &s->geometry, t.mode == TESSELLATION_WAIT);
    if (!command) {
        return -4;
    }
    result = tessellation_control(&t, command);
    if (result) {
        return result;
    }
    return t.mode == TESSELLATION_WAIT
               ? tessellation_waited(&t, command, legacy)
               : tessellation_resident(&t, command);
}
