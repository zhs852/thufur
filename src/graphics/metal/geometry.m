#include "internal.h"
#include "thufur/device.h"

/* Whether an expanded line state shapes the draw: its line primitives or
 * wireframe faces. D3D12 keeps line antialiasing in every rasterizer state,
 * so solid triangles must not pay for it. */
static BOOL expands_lines(const ThufurRasterState *raster, uint32_t vertexCount)
{
    if (!raster->lines || !thufur_line_state_expanded(*raster->lines)) {
        return NO;
    }
    if (raster->fill_mode[0] == THUFUR_FILL_LINE ||
        raster->fill_mode[1] == THUFUR_FILL_LINE) {
        return YES;
    }
    for (uint32_t i = 0; raster->primitive_types && i < vertexCount / 3; i++) {
        if (raster->primitive_types[i] == THUFUR_PRIMITIVE_LINE ||
            raster->primitive_types[i] == THUFUR_PRIMITIVE_LINE_CONTINUE) {
            return YES;
        }
    }
    return NO;
}

void bind_vertex_textures(id<MTLComputeCommandEncoder> compute, MetalShader *vs,
                          const MetalVertexTextures *textures)
{
    if (!vs->samplerMask) {
        return;
    }
    [compute setBytes:&textures->params
               length:sizeof(textures->params)
              atIndex:9];
    for (unsigned i = 0; i < THUFUR_VERTEX_SAMPLERS; i++) {
        if (!(vs->samplerMask & (1u << i))) {
            continue;
        }
        [compute setTexture:textures->images[i] atIndex:i];
        [compute setTexture:textures->coverage[i] atIndex:i + 4];
        [compute setSamplerState:textures->samplers[i] atIndex:i];
    }
}

/* Run the vertex shader in compute when the draw needs its outputs. */
int prepare_geometry(MetalContext *r, MetalShader *vs, uint32_t vertexCount,
                     const float *values, size_t packedBytes,
                     const float *uniforms, uint32_t booleans,
                     const uint32_t *integers, const float clip[4],
                     uint32_t width, uint32_t height, BOOL flat,
                     const ThufurRasterState *raster, MetalGeometry *geometry,
                     BOOL endpoints, const MetalVertexTextures *textures,
                     uint32_t samples, BOOL antialias)
{
    if (vs->pointPosition == UINT32_MAX) {
        return -1;
    }
    BOOL points = raster->points && raster->primitive_types &&
                  memchr(raster->primitive_types, THUFUR_PRIMITIVE_POINT,
                         vertexCount / 3);
    BOOL polygons = raster->fill_mode[0] == THUFUR_FILL_POINT ||
                    raster->fill_mode[1] == THUFUR_FILL_POINT;
    BOOL lines = expands_lines(raster, vertexCount);
    BOOL wrapped = NO;
    for (unsigned i = 0; raster->wrap && i < 16; i++) {
        if (raster->wrap[i] > 15) {
            return -1;
        }
        for (unsigned lane = 0; lane < 4; lane++) {
            wrapped |= (raster->wrap[i] & (1U << lane)) &&
                       vs->coordinateOffsets[i][lane] != UINT32_MAX;
        }
    }
    /* Host expansion reads transformed outputs; the native vertex function
     * binds no vertex resources, so those shaders also run in compute. */
    BOOL host = points || polygons || lines || endpoints || wrapped;
    BOOL native =
        !host && !vs->samplerMask && !vs->dxResourceCount && !vs->storageCount;
    BOOL retained = !native || flat || vs->cullDistances;
    BOOL inlineAttributes = packedBytes <= 4096;
    BOOL deferred = retained && !host;
    if (retained && !deferred && defer_draw(r)) {
        return -4;
    }
    if (retained) {
        int result = shader_transform(r, vs);
        if (result) {
            return result;
        }
    }
    size_t positionBytes = (size_t)vertexCount * 16;
    size_t outputBytes = (size_t)vertexCount * vs->outputBytes;
    uint64_t staging = (inlineAttributes ? 0 : packedBytes) +
                       (retained ? positionBytes + outputBytes : 0);
    int reserved = reserve_transient(r, staging);
    if (reserved) {
        return reserved;
    }
    id<MTLBuffer> attributes =
        inlineAttributes ? nil
                         : working_input(r, values, packedBytes,
                                         MTLResourceStorageModeShared);
    if (deferred) {
        if (r->geometryPositions.length < positionBytes) {
            r->geometryPositions =
                working_buffer(r, positionBytes, MTLResourceStorageModePrivate);
        }
        if (r->geometryOutputs.length < outputBytes) {
            r->geometryOutputs =
                working_buffer(r, outputBytes, MTLResourceStorageModePrivate);
        }
    }
    if (deferred && (track_working(r, r->geometryPositions,
                                   r->geometryPositions.allocatedSize) ||
                     track_working(r, r->geometryOutputs,
                                   r->geometryOutputs.allocatedSize))) {
        return -2;
    }
    id<MTLBuffer> positions =
        !retained ? nil
        : deferred
            ? r->geometryPositions
            : working_buffer(r, positionBytes, MTLResourceStorageModeShared);
    id<MTLBuffer> outputs =
        !retained ? nil
        : deferred
            ? r->geometryOutputs
            : working_buffer(r, outputBytes, MTLResourceStorageModeShared);
    if ((!inlineAttributes && !attributes) ||
        (retained && (!positions || !outputs))) {
        return -3;
    }

    id<MTLCommandBuffer> transform = nil;
    if (retained) {
        if (!deferred) {
            memset(positions.contents, 255, positionBytes);
        }
        if (points || wrapped || polygons || lines) {
            memset(outputs.contents, 0, outputs.length);
        }
        transform = ordered_command(r);
        id<MTLComputeCommandEncoder> compute =
            [transform computeCommandEncoder];
        profile_name(compute, "geometry");
        if (!compute) {
            return -4;
        }
        [compute setComputePipelineState:vs.transform];
        dx_compute_table(compute, textures->dxVertex, 9);
        dx_compute_table(compute, textures->memoryVertex, 14);
        bind_vertex_textures(compute, vs, textures);
        if (vs->booleanMask) {
            [compute setBytes:&booleans length:sizeof(booleans) atIndex:4];
        }
        if (vs->integerMask) {
            [compute setBytes:integers length:64 * sizeof(uint32_t) atIndex:6];
        }
        if (vs->uniformCount) {
            [compute setBytes:uniforms length:vs->uniformCount * 16 atIndex:0];
        }
        if (inlineAttributes && packedBytes) {
            [compute setBytes:values length:packedBytes atIndex:1];
        } else if (!inlineAttributes) {
            [compute setBuffer:attributes offset:0 atIndex:1];
        }
        [compute setBuffer:positions offset:0 atIndex:2];
        MetalVertexParams vertex_params = {.fixed = raster->fixed_vertex,
                                           .rasterSamples = samples,
                                           .rasterAntialias = antialias,
                                           .layers = raster_layers(raster)};
        memcpy(vertex_params.clip, clip, sizeof(vertex_params.clip));
        [compute setBytes:&vertex_params
                   length:sizeof(vertex_params)
                  atIndex:3];
        [compute setBuffer:outputs offset:0 atIndex:5];
        [compute dispatchThreads:MTLSizeMake(vertexCount, 1, 1)
            threadsPerThreadgroup:MTLSizeMake(
                                      MIN(vertexCount,
                                          vs.transform.threadExecutionWidth),
                                      1, 1)];
        if (vs->cullDistances) {
            [compute memoryBarrierWithScope:MTLBarrierScopeBuffers];
            [compute setComputePipelineState:vs.cull];
            [compute dispatchThreads:MTLSizeMake(vertexCount / 3, 1, 1)
                threadsPerThreadgroup:MTLSizeMake(
                                          MIN(vertexCount / 3,
                                              vs.cull.threadExecutionWidth),
                                          1, 1)];
        }
        [compute endEncoding];
        uint64_t before = r->profileWaitNs;
        int status = 0;
        if (deferred) {
            geometry->command = transform;
        } else {
            status = finish(r, transform);
        }
        if (r->profile) {
            r->profileTransformDraws++;
            r->profileTransformVertices += vertexCount;
            r->profileTransformWaitNs += r->profileWaitNs - before;
        }
        if (status) {
            return -4;
        }
    }

    geometry->attributes = attributes;
    geometry->outputs = outputs;
    geometry->positions = positions;
    geometry->preflight = native;
    geometry->inlineAttributes = inlineAttributes;
    geometry->stagingBytes = staging;
    return finish_geometry(r, vs, vertexCount, raster, clip, width, height,
                           flat, endpoints, geometry);
}

int finish_geometry(MetalContext *r, MetalShader *vs, uint32_t vertexCount,
                    const ThufurRasterState *raster, const float clip[4],
                    uint32_t width, uint32_t height, BOOL flat, BOOL endpoints,
                    MetalGeometry *geometry)
{
    BOOL points = raster->points && raster->primitive_types &&
                  memchr(raster->primitive_types, THUFUR_PRIMITIVE_POINT,
                         vertexCount / 3);
    BOOL polygons = raster->fill_mode[0] == THUFUR_FILL_POINT ||
                    raster->fill_mode[1] == THUFUR_FILL_POINT;
    BOOL lines = expands_lines(raster, vertexCount);
    BOOL wrapped = NO;
    for (unsigned i = 0; raster->wrap && i < 16; i++) {
        for (unsigned lane = 0; lane < 4; lane++) {
            wrapped |= (raster->wrap[i] & (1u << lane)) &&
                       vs->coordinateOffsets[i][lane] != UINT32_MAX;
        }
    }
    BOOL retained = geometry->outputs != nil;
    id<MTLBuffer> outputs = geometry->outputs, positions = geometry->positions;
    uint64_t staging = geometry->stagingBytes;
    size_t outputBytes = (size_t)vertexCount * vs->outputBytes;
    const uint32_t zeroWrap[16] = {0};
    if ((wrapped || endpoints || polygons || lines) &&
        !thufur_geometry_wrap(outputs.contents, vertexCount,
                              vs->outputBytes / 4, vs->coordinateOffsets,
                              raster->wrap ? raster->wrap : zeroWrap,
                              raster->primitive_types)) {
        return -1;
    }
    ThufurPointLayout layout = {
        .count = vertexCount,
        .stride = vs->outputBytes / 4,
        .position = vs->outputBytes / 4 - 4,
        .native_position = vs->pointPosition,
        .point_size = vs->pointSize,
        .viewport = {raster->viewport ? raster->viewport[0] : raster->x,
                     raster->viewport ? raster->viewport[1] : raster->y,
                     raster->viewport ? raster->viewport[2] : width,
                     raster->viewport ? raster->viewport[3] : height},
        .yflip = 1,
        .clip_disabled = raster->clip_disabled,
        .viewport_index = vs->viewportOutput,
        .viewport_count = raster->viewport_count,
    };
    memcpy(layout.viewports, raster->viewports, sizeof(layout.viewports));
    memcpy(layout.clip, clip, sizeof(layout.clip));
    if (points) {
        if (raster->points->values[0]) {
            geometry->coordinates =
                working_data(r, (size_t)vertexCount / 3 * 16);
            if (!geometry->coordinates) {
                return -3;
            }
        }
        if (!thufur_point_geometry(&layout, raster->points,
                                   raster->primitive_types, outputs.contents,
                                   positions.contents,
                                   geometry->coordinates.mutableBytes)) {
            return -1;
        }
    }
    ThufurPolygonLayout polygon = {
        .points = layout, .flat = flat, .winding = raster->front_winding};
    memcpy(polygon.colors, vs->colorOffsets, sizeof(polygon.colors));
    if (polygons) {
        ThufurPointState defaults = thufur_point_state_defaults();
        const ThufurPointState *state = raster->polygon_points ?: &defaults;
        ThufurPolygonInfo info;
        if (!thufur_polygon_geometry(&polygon, state, raster->clip_planes,
                                     raster->primitive_types, outputs.contents,
                                     0, NULL, NULL, NULL, &info)) {
            return -1;
        }
        size_t bytes = (size_t)info.vertices * vs->outputBytes;
        size_t offsetBytes = ((size_t)vertexCount / 3 + 1) * 4;
        size_t coordinateBytes = MAX((size_t)info.vertices / 6 * 16, 16);
        staging += MAX(bytes, 16) + offsetBytes + coordinateBytes;
        int reserved = reserve_transient(r, staging);
        if (reserved) {
            return reserved;
        }
        geometry->polygonOutputs =
            working_buffer(r, MAX(bytes, 16), MTLResourceStorageModeShared);
        geometry->polygonOffsets = working_data(r, offsetBytes);
        geometry->polygonCoordinates = working_data(r, coordinateBytes);
        if (!geometry->polygonOutputs || !geometry->polygonOffsets ||
            !geometry->polygonCoordinates) {
            return -3;
        }
        if (!thufur_polygon_geometry(
                &polygon, state, raster->clip_planes, raster->primitive_types,
                outputs.contents, info.vertices,
                geometry->polygonOutputs.contents,
                geometry->polygonCoordinates.mutableBytes,
                geometry->polygonOffsets.mutableBytes, &info)) {
            return -1;
        }
    }
    if (lines) {
        ThufurLineLayout layout = {
            .polygon = polygon,
            .state = *raster->lines,
            .fill = {raster->fill_mode[0], raster->fill_mode[1]},
            .cull = raster->cull_face,
            .last = raster->last_pixel};
        ThufurPolygonInfo info;
        if (!thufur_line_geometry(&layout, raster->clip_planes,
                                  raster->primitive_types, outputs.contents, 0,
                                  NULL, NULL, NULL, &info)) {
            return -1;
        }
        size_t bytes = MAX((size_t)info.vertices * vs->outputBytes, 16);
        size_t offsetBytes = ((size_t)vertexCount / 3 + 1) * 4;
        size_t infoBytes =
            MAX((size_t)info.vertices / 3 * sizeof(ThufurLineInfo),
                sizeof(ThufurLineInfo));
        staging += bytes + offsetBytes + infoBytes;
        int reserved = reserve_transient(r, staging);
        if (reserved) {
            return reserved;
        }
        geometry->lineOutputs =
            working_buffer(r, bytes, MTLResourceStorageModeShared);
        geometry->lineOffsets = working_data(r, offsetBytes);
        geometry->lineInfo = working_data(r, infoBytes);
        if (!geometry->lineOutputs || !geometry->lineOffsets ||
            !geometry->lineInfo) {
            return -3;
        }
        if (!thufur_line_geometry(&layout, raster->clip_planes,
                                  raster->primitive_types, outputs.contents,
                                  info.vertices, geometry->lineOutputs.contents,
                                  geometry->lineInfo.mutableBytes,
                                  geometry->lineOffsets.mutableBytes, &info)) {
            return -1;
        }
    }
    r->draws++;
    r->accepted++;
    r->transformedBytes += retained ? outputBytes : 0;
    geometry->stagingBytes = staging;
    return 0;
}
