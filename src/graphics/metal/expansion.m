#include "draw-internal.h"
#include "thufur/pixels.h"

static void dispatch(id<MTLComputeCommandEncoder> compute,
                     id<MTLComputePipelineState> pipeline, uint32_t count)
{
    if (!count) {
        return;
    }
    [compute setComputePipelineState:pipeline];
    [compute dispatchThreads:MTLSizeMake(count, 1, 1)
        threadsPerThreadgroup:MTLSizeMake(
                                  MIN(count, pipeline.threadExecutionWidth), 1,
                                  1)];
    [compute memoryBarrierWithScope:MTLBarrierScopeBuffers];
}

int prepare_expansion(MetalContext *r, MetalShader *vs, MetalShader *gs,
                      const ThufurGeometryDraw *draw, MetalFetch *fetch,
                      const ThufurRasterState *raster, BOOL legacy,
                      const float *values, size_t packedBytes,
                      const float *uniforms,
                      const MetalVertexTextures *textures, const float clip[4],
                      uint32_t samples, BOOL antialias, MetalGeometry *geometry,
                      const MetalPrimitiveInput *source)
{
    if ((!gs && draw->rasterize && draw->raster_stream != 0) ||
        (draw->auto_buffer && !fetch)) {
        return -1;
    }
    uint32_t vertexCount = draw->draw.vertex_count;
    uint32_t stride = vs->outputStride * 16;
    uint32_t emission = gs ? gs->outputStride * 16 : stride;
    if (source && (!gs || !(source->width >= 1 && source->width <= 3) ||
                   !source->count || source->count % source->width ||
                   source->vertices.length <
                       (uint64_t)source->count * vs->outputStride * 16 ||
                   source->ids.length < (uint64_t)source->count * 4)) {
        return -1;
    }
    uint32_t topology = draw->topology;
    uint32_t input = source                           ? source->width
                     : topology == 2                  ? 1
                     : topology == 3 || topology == 4 ? 2
                     : topology == 1 || topology == 5 || topology == 6 ? 3
                     : topology == 7 || topology == 8  ? (gs ? 6 : 2)
                     : topology == 9 || topology == 10 ? (gs ? 7 : 3)
                                                       : 0;
    uint32_t inputWidth = input == 6 ? 4 : input == 7 ? 6 : input;
    uint32_t step = source ? (source->width == 1 ? 6 : 3)
                    : topology == 2 || topology >= 7 ? 6
                                                     : 3;
    if (source) {
        uint64_t vertices = (uint64_t)source->count / source->width * step;
        if (vertices > UINT32_MAX) {
            return -5;
        }
        vertexCount = (uint32_t)vertices;
    }
    if (!input ||
        (gs && (gs->geometry[0] != input ||
                !thufur_shader_link(&vs->interface, &gs->inputInterface, 0)))) {
        return -1;
    }
    if (draw->rasterize && raster->width && raster->height &&
        (gs ? !gs->outputBytes : vs->pointPosition == UINT32_MAX)) {
        return -1;
    }
    BOOL rasterize = draw->rasterize && (!gs || gs->outputBytes);
    ThufurExpansionResult admitted =
        thufur_geometry_expansion((ThufurExpansionInput){
            .vertices = vertexCount,
            .step = step,
            .input = input,
            .output = gs           ? gs->geometry[1]
                      : input == 1 ? 1
                      : input == 2 ? 3
                                   : 5,
            .maximum = gs ? gs->geometry[2] : inputWidth,
            .instances = gs ? gs->geometry[3] : 1,
            .attribute_bytes = source ? 0 : vs->attributeCount * 16,
            .vertex_bytes = source ? 0 : vs->outputBytes,
            .output_bytes = gs ? gs->outputBytes : vs->outputBytes,
            .source = source  ? THUFUR_EXPANSION_PRIMITIVES
                      : fetch ? THUFUR_EXPANSION_FETCH
                              : THUFUR_EXPANSION_ATTRIBUTES,
            .source_stride = source ? 0 : stride,
            .output_stride = gs ? gs->outputStride * 16 : stride,
        });
    if (admitted.reason) {
        return fetch ? METAL_GEOMETRY_SPLIT : -5;
    }
    ThufurExpansionPlan plan = admitted.plan;
    uint32_t legacyCount = 0;
    if (legacy) {
        ThufurLegacyExpansionResult result = thufur_geometry_legacy(
            plan, gs ? gs->outputBytes : vs->outputBytes);
        if (result.reason) {
            return fetch ? METAL_GEOMETRY_SPLIT : -5;
        }
        legacyCount = result.count;
        plan.bytes = result.bytes;
    }
    /* Tessellation already sized this expansion and encoded its stages. */
    if (fetch && !geometry->encoded &&
        plan.bytes + r->workingBytes > thufur_transient_bytes()) {
        return METAL_GEOMETRY_SPLIT;
    }
    uint32_t period = raster->primitive_period;
    if (!period || (!source && !fetch && plan.primitives % period)) {
        return -1;
    }
    NSString *names[] = {@"thufur_registers",
                         @"thufur_geometry_gather",
                         @"thufur_geometry",
                         @"thufur_geometry_count",
                         @"thufur_geometry_prefix",
                         @"thufur_geometry_compact",
                         legacy ? @"thufur_geometry_legacy"
                                : @"thufur_geometry_raster"};
    id<MTLComputePipelineState> pipelines[7];
    if (!source && shader_transform(r, vs)) {
        return -4;
    }
    unsigned pipelineCount = gs ? (rasterize ? 7 : 6) : 2;
    for (unsigned i = source ? 2 : 0; i < pipelineCount; i++) {
        pipelines[i] = compute_pipeline(r, i < 2 ? vs : gs, names[i]);
        if (!pipelines[i]) {
            return -4;
        }
    }
    id<MTLComputePipelineState> vertexList =
        gs || !rasterize
            ? nil
            : compute_pipeline(r, vs,
                               legacy ? @"thufur_vertex_list_legacy"
                                      : @"thufur_vertex_list");
    if (!gs && rasterize && !vertexList) {
        return -4;
    }
    /* Fetched GPU-only draws reuse scratch, so one draw's slices can share a
     * command buffer without holding storage for each. */
    BOOL pooled = fetch && !legacy;
    int reserved = pooled ? 0 : reserve_transient(r, plan.bytes);
    if (reserved) {
        return reserved;
    }
    size_t lengths[] = {packedBytes,
                        (size_t)vertexCount * 16,
                        (size_t)vertexCount * vs->outputBytes,
                        (size_t)vertexCount * stride,
                        (size_t)plan.primitives * inputWidth * stride,
                        (size_t)plan.emitted * emission,
                        (size_t)plan.emitted * 4,
                        (size_t)plan.invocations * 4,
                        (size_t)plan.invocations * 16,
                        (size_t)plan.invocations * 16,
                        64,
                        (size_t)plan.vertices * emission,
                        (size_t)MAX(legacy ? legacyCount : plan.vertices, 1) *
                            (gs ? gs->outputBytes : vs->outputBytes)};
    id<MTLBuffer> buffers[METAL_EXPANSION_BUFFERS] = {nil};
    if (pooled) {
        /* Larger storage kept from earlier draws must not crowd out this one.
         */
        uint64_t charged = 0;
        for (unsigned i = 0; i < METAL_EXPANSION_BUFFERS; i++) {
            id<MTLBuffer> kept = r->expansionScratch[i];
            charged +=
                kept.length >= lengths[i] ? kept.allocatedSize : lengths[i];
        }
        if (charged + r->workingBytes > thufur_transient_bytes()) {
            for (unsigned i = 0; i < METAL_EXPANSION_BUFFERS; i++) {
                r->expansionScratch[i] = nil;
            }
        }
    }
    if (source) {
        buffers[4] = source->vertices;
    }
    for (unsigned i = source ? 5 : 0; i < METAL_EXPANSION_BUFFERS; i++) {
        if (!gs && i >= 5 && i != 10 && i != 12) {
            continue;
        }
        size_t bytes = MAX(lengths[i], 16);
        buffers[i] = pooled
                         ? working_scratch(r, &r->expansionScratch[i], bytes)
                         : working_buffer(r, bytes,
                                          i == 0 || (legacy && i == 12)
                                              ? MTLResourceStorageModeShared
                                              : MTLResourceStorageModePrivate);
        if (!buffers[i]) {
            return -3;
        }
    }
    id<MTLBuffer> legacyPositions =
        legacy ? working_buffer(r, (size_t)legacyCount * 16,
                                MTLResourceStorageModeShared)
               : nil;
    if (legacy && !legacyPositions) {
        return -3;
    }
    if (!source && packedBytes && values) {
        memcpy(buffers[0].contents, values, packedBytes);
    }
    id<MTLComputePipelineState> transform =
        source  ? nil
        : fetch ? compute_pipeline(r, vs, @"thufur_transform_auto")
                : vs.transform;
    if (!source && !transform) {
        return -4;
    }
    if (source) {
        pipelines[2] = compute_pipeline(r, gs, @"thufur_geometry_tessellation");
        if (!pipelines[2]) {
            return -4;
        }
    } else if (gs && fetch) {
        pipelines[2] = compute_pipeline(r, gs, @"thufur_geometry_fetch");
        if (!pipelines[2]) {
            return -4;
        }
    }
    id<MTLCommandBuffer> command = geometry_command(r, geometry, legacy);
    if (!command) {
        return -4;
    }
    id<MTLComputeCommandEncoder> compute = [command computeCommandEncoder];
    profile_name(compute, "expansion");
    if (!compute) {
        return -4;
    }
    if (fetch && fetch->assemble) {
        fetch->assemble(compute);
        [compute memoryBarrierWithScope:MTLBarrierScopeBuffers];
    }
    if (fetch && !source) {
        int status = fetch_pull(r, draw, fetch, compute, buffers[0], 0,
                                buffers[10], 0, step, plan.width);
        if (status) {
            [compute endEncoding];
            return status;
        }
        [compute setBuffer:fetch->params offset:0 atIndex:12];
    }
    MetalVertexParams params = {.clip = {0, 0, 1, 0},
                                .rasterSamples = samples,
                                .rasterAntialias = antialias,
                                .layers = raster_layers(raster)};
    if (!source) {
        dx_compute_table(compute, textures->dxVertex, 9);
        dx_compute_table(compute, textures->memoryVertex, 14);
        if (textures->classesVertex) {
            [compute setBytes:textures->classesVertex.bytes
                       length:textures->classesVertex.length
                      atIndex:15];
        }
        bind_vertex_textures(compute, vs, textures);
        if (vs->booleanMask) {
            [compute setBytes:&raster->vertex_booleans length:4 atIndex:4];
        }
        if (vs->integerMask) {
            [compute setBytes:raster->vertex_integers length:64 * 4 atIndex:6];
        }
        if (vs->uniformCount) {
            [compute setBytes:uniforms length:vs->uniformCount * 16 atIndex:0];
        }
        [compute setBuffer:buffers[0] offset:0 atIndex:1];
        [compute setBuffer:buffers[1] offset:0 atIndex:2];
        [compute setBytes:&params length:sizeof(params) atIndex:3];
        [compute setBuffer:buffers[2] offset:0 atIndex:5];
        dispatch(compute, transform, vertexCount);
        [compute setBuffer:buffers[3] offset:0 atIndex:10];
        dispatch(compute, pipelines[0], vertexCount);
        [compute setBuffer:buffers[3] offset:0 atIndex:1];
        [compute setBuffer:buffers[4] offset:0 atIndex:2];
        uint32_t layout[] = {inputWidth, step,
                             gs || topology < 7 ? 0
                             : topology <= 8    ? 1
                                                : 2,
                             legacy ? (plan.width == 1 ? 6 : 3) : 0};
        [compute setBytes:layout length:sizeof(layout) atIndex:3];
        dispatch(compute, pipelines[1], plan.primitives * inputWidth);
    }
    id<MTLBuffer> raw = buffers[4];
    if (!gs) {
        uint32_t args[] = {plan.primitives * inputWidth, 1, 0, 0};
        if (!fetch) {
            buffers[10] =
                working_input(r, args, 16, MTLResourceStorageModeShared);
            if (!buffers[10]) {
                [compute endEncoding];
                return -3;
            }
        }
        if (rasterize) {
            memcpy(params.clip, clip, sizeof(params.clip));
            [compute setBytes:&params length:sizeof(params) atIndex:8];
            [compute setBuffer:buffers[2] offset:0 atIndex:1];
            [compute setBuffer:buffers[12] offset:0 atIndex:2];
            if (legacy) {
                [compute setBuffer:buffers[10] offset:0 atIndex:7];
                [compute setBuffer:legacyPositions offset:0 atIndex:10];
            }
            dispatch(compute, vertexList, legacy ? legacyCount : args[0]);
        }
    } else {
        float packed[1024];
        pack_uniforms(gs, &draw->constants[0][0], 256, packed);
        if (gs->uniformCount) {
            [compute setBytes:packed length:gs->uniformCount * 16 atIndex:0];
        }
        dx_compute_table(compute, textures->dxGeometry, 9);
        dx_compute_table(compute, textures->memoryGeometry, 14);
        if (textures->classesGeometry) {
            [compute setBytes:textures->classesGeometry.bytes
                       length:textures->classesGeometry.length
                      atIndex:15];
        }
        [compute setBuffer:buffers[4] offset:0 atIndex:1];
        [compute setBuffer:buffers[5] offset:0 atIndex:2];
        [compute setBuffer:buffers[6] offset:0 atIndex:3];
        [compute setBuffer:buffers[7] offset:0 atIndex:4];
        [compute setBuffer:buffers[8] offset:0 atIndex:5];
        [compute setBuffer:buffers[9] offset:0 atIndex:6];
        [compute setBuffer:buffers[10] offset:0 atIndex:7];
        if (source) {
            [compute setBuffer:source->ids offset:0 atIndex:13];
            [compute setBuffer:source->arguments offset:0 atIndex:16];
        }
        uint32_t raster[] = {period, samples, antialias, vs->outputStride};
        [compute setBytes:raster length:sizeof(raster) atIndex:8];
        dispatch(compute, pipelines[2], plan.invocations);
        dispatch(compute, pipelines[3], plan.invocations);
        [compute setBytes:&plan.invocations length:4 atIndex:8];
        [compute setComputePipelineState:pipelines[4]];
        [compute
             dispatchThreadgroups:MTLSizeMake(1, 1, 1)
            threadsPerThreadgroup:MTLSizeMake(
                                      MIN(1024,
                                          pipelines[4]
                                              .maxTotalThreadsPerThreadgroup),
                                      1, 1)];
        [compute memoryBarrierWithScope:MTLBarrierScopeBuffers];
        [compute setBuffer:buffers[11] offset:0 atIndex:5];
        dispatch(compute, pipelines[5], plan.invocations);
        raw = buffers[11];
        if (rasterize) {
            [compute setBuffer:buffers[10]
                        offset:draw->raster_stream * 16
                       atIndex:7];
            [compute setBuffer:buffers[11] offset:0 atIndex:2];
            [compute setBuffer:buffers[12] offset:0 atIndex:5];
            memcpy(params.clip, clip, sizeof(params.clip));
            [compute setBytes:&params length:sizeof(params) atIndex:8];
            if (legacy) {
                uint32_t outputStep = plan.width == 1 ? 6 : 3;
                [compute setBytes:&outputStep length:4 atIndex:11];
                [compute setBuffer:legacyPositions offset:0 atIndex:10];
            }
            dispatch(compute, pipelines[6],
                     legacy ? legacyCount : plan.vertices);
        }
    }
    int captured =
        legacy
            ? 0
            : stream_capture(r, draw, compute, raw, buffers[10], plan.width,
                             gs ? plan.vertices : plan.primitives * inputWidth,
                             emission / 16);
    if (captured) {
        [compute endEncoding];
        return captured;
    }
    int counted = query_statistics_geometry(
        r, draw, fetch, gs ?: vs, raster, compute, raw, buffers[10], &plan,
        inputWidth, gs != nil, rasterize, source != NULL,
        source ? source->arguments : nil);
    if (counted) {
        [compute endEncoding];
        return counted;
    }
    [compute endEncoding];
    geometry_encoded(r, geometry);
    geometry->outputs = rasterize ? buffers[12] : nil;
    geometry->positions = legacyPositions;
    geometry->legacyCount = legacyCount;
    geometry->raw = raw;
    geometry->arguments = buffers[10];
    geometry->argumentOffset = gs && rasterize ? draw->raster_stream * 16 : 0;
    geometry->primitiveWidth = plan.width;
    geometry->stagingBytes += pooled ? 0 : plan.bytes;
    if (!legacy) {
        r->draws++;
        r->accepted++;
    }
    return 0;
}
