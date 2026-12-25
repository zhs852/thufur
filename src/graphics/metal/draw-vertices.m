#include "draw-internal.h"

/* A pixel the shader leaves without color keeps its target's value. Unless
 * that pixel still writes depth, stencil or memory, or counts toward an
 * occlusion query, discarding it is the same thing: only then does each
 * primitive draw twice, in order, once for the color it writes and once for
 * everything else. */
BOOL conditional_passes(MetalContext *r, MetalShader *ps,
                        const ThufurDepthStencilState *depth)
{
    if (!ps->conditionalColor) {
        return NO;
    }
    BOOL writes = r->querySelected ||
                  (depth->depth_enable && depth->depth_write) ||
                  depth->stencil_enable;
    for (unsigned i = 0; !writes && i < ps->storageCount; i++) {
        writes = thufur_storage_writable(ps->storage[i].index);
    }
    for (unsigned i = 0; !writes && i < ps->dxResourceCount; i++) {
        writes = !!(ps->dxResources[i] & THUFUR_DX_RESOURCE_WRITE);
    }
    return writes;
}

BOOL draw_conditional_passes(const MetalDraw *s)
{
    return conditional_passes(s->r, s->ps, s->depth);
}

/* Whether the line state shapes what the draw rasterizes: the lines a
 * geometry shader or tessellated domain outputs, or else its topology's. A
 * traditional draw marks its lines per primitive. D3D12 keeps line
 * antialiasing in every rasterizer state, so triangles must not pay for it. */
BOOL rasterizes_lines(MetalShader *gs, MetalShader *hull, uint32_t topology)
{
    if (gs) {
        return gs->geometry[1] == 3;
    }
    if (hull) {
        return hull->tessellation.output == 2;
    }
    return topology == 3 || topology == 4 || topology == 7 || topology == 8;
}

BOOL draw_rasterizes_lines(const MetalDraw *s)
{
    return !s->expansion ||
           rasterizes_lines(s->gs, s->hull, s->expansion->topology);
}

BOOL draw_legacy_expansion(const MetalDraw *s)
{
    return !s->empty && s->expansion->rasterize &&
           ((s->gs && s->gs->viewportOutput) || s->capture ||
            draw_conditional_passes(s) || s->polygonSlope ||
            s->raster->fill_mode[0] != THUFUR_FILL_SOLID ||
            s->raster->fill_mode[1] != THUFUR_FILL_SOLID ||
            (s->raster->lines && draw_rasterizes_lines(s) &&
             thufur_line_state_expanded(*s->raster->lines)));
}

int draw_prepare_vertices(MetalDraw *s)
{
    const ThufurDraw *draw = s->draw;
    s->packedBytes = (size_t)s->vertexCount * s->vs->attributeCount * 16;
    BOOL directAttributes = draw->attribute_count == s->vs->attributeCount;
    for (unsigned i = 0; directAttributes && i < s->vs->attributeCount; i++) {
        directAttributes = draw->slots[i] == s->vs->slots[i];
    }

    if (s->expansion && s->expansion->fetch) {
        directAttributes = YES;
    }
    s->packed =
        directAttributes || s->packedBytes <= METAL_DRAW_VALUES * sizeof(float)
            ? nil
            : working_data(s->r, s->packedBytes);
    if (!directAttributes &&
        s->packedBytes > METAL_DRAW_VALUES * sizeof(float) && !s->packed) {
        return -3;
    }
    float *reordered = s->packed ? s->packed.mutableBytes : s->smallAttributes;
    s->values = directAttributes ? draw->attributes : reordered;
    if (s->expansion && (s->expansion->auto_buffer || s->expansion->fetch)) {
        s->values = NULL;
    } else if (!directAttributes) {
        if (!thufur_vertex_pack_attributes(
                draw->attributes, s->vertexCount, draw->attribute_count,
                draw->slots, s->vs->slots, s->vs->attributeCount, reordered)) {
            return -1;
        }
    }

    pack_uniforms(s->vs, draw->vertex_constants, draw->vertex_constant_count,
                  s->vu);
    pack_uniforms(s->ps, draw->pixel_constants, draw->pixel_constant_count,
                  s->pu);
    s->shaderDepth = s->raster->clip_disabled && s->ps->depthOutput;
    s->clip[0] = s->vs->interface.major >= 4 ? 0 : 1.f / s->width;
    s->clip[1] = s->vs->interface.major >= 4 ? 0 : -1.f / s->height;
    s->clip[2] = 1;
    s->clip[3] = 0;
    if (s->shaderDepth && !(s->gs && s->gs->viewportOutput)) {
        /* Preserve raster depth mapping without clamping a
         * shader-authored output to the viewport depth range. */
        s->clip[2] = s->far - s->near;
        s->clip[3] = s->near;
    }
    s->clip[3] += s->depthOffset;
    MetalVertexTextures vertexTextures = {.dxVertex = s->dxTables[0],
                                          .dxGeometry = s->dxTables[2],
                                          .memoryVertex = s->memoryTables[0],
                                          .memoryGeometry = s->memoryTables[2]};
    vertexTextures.classesVertex = s->classes[0];
    vertexTextures.classesGeometry = s->classes[2];
    for (unsigned i = 0; i < THUFUR_VERTEX_SAMPLERS; i++) {
        if (!(s->vs->samplerMask & (1u << i))) {
            continue;
        }
        unsigned unit = THUFUR_VERTEX_SAMPLER + i;
        unsigned kind =
            THUFUR_TEXTURE_2D + ((s->vs->samplerTypes >> (2 * i)) & 3);
        MetalSurface *image = surface_at(s->r, s->bindings[unit]);
        vertexTextures.params.bound[i] = image != nil;
        if (!image) {
            image = unbound_texture(s->r, kind,
                                    (s->vs->samplerReturns >> (2 * i)) & 3);
        }
        if (!image) {
            return -3;
        }
        image = sampling_view(image, kind, s->plan.samplers[unit].view,
                              s->plan.samplers[unit].view_format);
        if (!image || thufur_texel_type(image.format) !=
                          ((s->vs->samplerReturns >> (2 * i)) & 3)) {
            return -1;
        }
        if (!(thufur_texel_channels(image.format) & 8)) {
            vertexTextures.params.bound[i] |= 2;
        }
        ThufurSamplerState state = s->plan.samplers[unit];
        unsigned base = state.mip
                            ? MIN(state.mip_base,
                                  sample_texture(image).mipmapLevelCount - 1)
                            : 0;
        vertexTextures.params.lodBias[i] = state.lod_bias;
        vertexTextures.params.lodClamp[i][0] = state.min_lod;
        vertexTextures.params.lodClamp[i][1] = state.max_lod;
        vertexTextures.params.bufferElements[i] = state.buffer_elements;
        vertexTextures.params.samplerState[i][0] = base;
        vertexTextures.params.samplerState[i][1] = state.mag;
        vertexTextures.params.samplerState[i][2] = state.u;
        vertexTextures.params.samplerState[i][3] = state.v;
        vertexTextures.params.addressW[i] = state.w;
        vertexTextures.params.shadow[i] =
            state.compare
                ? state.min | (state.anisotropy << 8) | (state.mip << 17) |
                      (state.compare << 20) |
                      (thufur_comparison_precision(image.format) << 25)
            : image.depthCompare ? state.min | (state.mip << 17) |
                                       (image.depthCompare == 2 ? 65536 : 0)
                                 : 0;
        for (unsigned c = 0; c < 4; c++) {
            vertexTextures.params.borderColor[i][c] =
                ((state.border >> (c == 3 ? 24 : 16 - c * 8)) & 255) / 255.f;
        }
        if (image.depthCompare == 2) {
            vertexTextures.params.borderColor[i][0] =
                thufur_depth32_encode(thufur_depth32_quantize(
                    vertexTextures.params.borderColor[i][0], 1));
        }
        vertexTextures.params.sampling[3] +=
            (image.format == 29) ? (1u << i) : 0;
        vertexTextures.images[i] =
            vertexTextures.params.bound[i] && thufur_sampler_srgb(&state)
                ? image.srgbTexture
                : sample_texture(image);
        vertexTextures.coverage[i] = image.borderMask ?: sample_texture(image);
        vertexTextures.samplers[i] = sampler_state(
            s->r, state.min, state.mag, state.u, state.v, state.w, state.mip,
            state.anisotropy, base, state.min_lod, state.max_lod, 0, 0);
        if (!vertexTextures.samplers[i]) {
            return -3;
        }
    }

    s->vertexTextures = vertexTextures;
    if (s->expansion && s->expansion->fetch) {
        int status = draw_prepare_fetch(s);
        if (status || s->pulled) {
            return status;
        }
    }

    s->expandedPoints = thufur_point_state_defaults();

    int status;
    if (s->expansion) {
        BOOL legacyExpansion = draw_legacy_expansion(s);
        status = s->hull
                     ? prepare_tessellation(s, legacyExpansion)
                     : prepare_expansion(
                           s->r, s->vs, s->gs, s->expansion, s->fetch,
                           s->raster, legacyExpansion, s->values,
                           s->packedBytes, s->vu, &vertexTextures, s->clip,
                           s->rasterSamples, s->antialias, &s->geometry, NULL);
        s->vs = s->gs ?: s->domain ?: s->vs;
        if (!status && legacyExpansion) {
            status = finish(s->r, s->geometry.command);
            s->geometry.command = nil;
            if (!status) {
                s->expandedRaster = *s->raster;
                s->vertexCount = s->geometry.legacyCount;
                s->expandedMarkers =
                    working_data(s->r, s->geometry.legacyCount / 3);
                if (!s->expandedMarkers) {
                    return -3;
                }
                memset(s->expandedMarkers.mutableBytes,
                       s->geometry.primitiveWidth == 1 ? THUFUR_PRIMITIVE_POINT
                       : s->geometry.primitiveWidth == 2
                           ? THUFUR_PRIMITIVE_LINE
                           : THUFUR_PRIMITIVE_TRIANGLE,
                       s->expandedMarkers.length);
                s->expandedRaster.viewport_index = s->vs->viewportOutput;
                s->expandedRaster.primitive_types = s->expandedMarkers.bytes;
                s->expandedRaster.points =
                    s->geometry.primitiveWidth == 1 ? &s->expandedPoints : NULL;
                s->primitives = s->expandedRaster.primitive_types;
                s->raster = &s->expandedRaster;
                status = finish_geometry(
                    s->r, s->vs, s->geometry.legacyCount, s->raster, s->clip,
                    s->width, s->height, s->raster->flat,
                    s->polygonSlope || (s->geometry.primitiveWidth == 2 &&
                                        s->raster->last_pixel),
                    &s->geometry);
            }
            if (!status && s->shaderDepth && s->vs->viewportOutput &&
                s->raster->viewport_count) {
                id<MTLBuffer> mapped[] = {s->geometry.outputs,
                                          s->geometry.lineOutputs,
                                          s->geometry.polygonOutputs};
                for (unsigned i = 0; i < 3; i++) {
                    float *values = mapped[i].contents;
                    size_t stride = s->vs->outputBytes / 4;
                    for (size_t at = 0; at + stride <= mapped[i].length / 4;
                         at += stride) {
                        uint32_t index;
                        memcpy(&index, values + at + s->vs->viewportOutput - 1,
                               sizeof(index));
                        if (index >= 16) {
                            index = 0;
                        }
                        const float *view = s->raster->viewports[index];
                        float *position = values + at + s->vs->pointPosition;
                        position[2] = position[2] * (view[5] - view[4]) +
                                      position[3] * view[4];
                    }
                }
            }
            if (!status && s->expansion->capture) {
                id<MTLCommandBuffer> command = ordered_command(s->r);
                id<MTLComputeCommandEncoder> compute =
                    [command computeCommandEncoder];
                profile_name(compute, "draw-vertices");
                if (!compute) {
                    return -4;
                }
                status = stream_capture(
                    s->r, s->expansion, compute, s->geometry.raw,
                    s->geometry.arguments, s->geometry.primitiveWidth,
                    s->geometry.legacyCount, s->vs->outputStride);
                [compute endEncoding];
                s->geometry.command = command;
            }
            s->geometry.arguments = nil;
        }

    } else {
        status = prepare_geometry(
            s->r, s->vs, s->vertexCount, s->values, s->packedBytes, s->vu,
            s->raster->vertex_booleans, s->vi, s->clip, s->width, s->height,
            s->raster->flat || s->ps->spillRegisters[0] != UINT32_MAX,
            s->raster, &s->geometry, s->plan.endpoints || s->polygonSlope,
            &vertexTextures, s->rasterSamples, s->antialias);
    }
    if (status) {
        return status;
    }
    if (s->ps->spillRegisters[0] != UINT32_MAX) {
        if (!s->geometry.outputs || s->vs->pointPosition == UINT32_MAX) {
            return -1;
        }
        for (unsigned slot = 0; slot < 2; slot++) {
            unsigned reg = s->ps->spillRegisters[slot];
            if (reg >= 32) {
                return -1;
            }
            for (unsigned lane = 0; lane < 4; lane++) {
                uint32_t offset = s->vs->coordinateOffsets[reg][lane];
                if (offset >= s->vs->outputBytes / 4) {
                    return -1;
                }
                s->params.spillOffsets[slot][lane] = offset;
            }
        }
        s->params.spillLayout[0] = s->vs->outputBytes / 4;
        s->params.spillLayout[3] = s->vs->pointPosition + 3;
        s->geometry.preflight = NO;
    }
    return 0;
}
