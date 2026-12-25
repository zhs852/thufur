#include "draw-internal.h"

int draw_prepare_programs(MetalDraw *s, uint32_t width, BOOL mixed)
{
    /* Metal's clamp mode clamps to the viewport's depth range, as D3D does
     * without depth clip; a per-primitive viewport still generates depth. */
    BOOL generatedDepth =
        s->biased || (s->raster->clip_disabled && s->vs->viewportOutput);
    uint32_t disabled[THUFUR_BLEND_COUNT];
    memcpy(disabled, s->blend, sizeof(disabled));
    disabled[THUFUR_BLEND_WRITE_MASK] = 0;
    BOOL conditional =
        draw_conditional_passes(s) && !s->mrt && !s->colorless && !s->capture;
    for (uint32_t topology = mixed ? 1 : width; topology <= (mixed ? 3 : width);
         topology++) {
        unsigned slot = topology ? topology - 1 : 2;
        s->topologyPrograms[slot] = pipeline(
            s->r, s->vs, s->ps, s->blend,
            s->target.format != 1 && s->target.format != 4, s->colorFormat,
            s->componentType, s->ds, s->pulled ? 2 : s->retained, s->blendMode,
            s->raster->flat, generatedDepth, s->samples,
            s->mrt ? &s->targets : NULL, s->supersample, topology);
        if (!s->topologyPrograms[slot]) {
            return -4;
        }
        if (s->earlyReplay) {
            s->topologyEarly[slot] = pipeline(
                s->r, s->vs, s->ps, s->blend, NO, MTLPixelFormatR8Uint, 1,
                s->ds, s->pulled ? 2 : s->retained, 3, s->raster->flat,
                generatedDepth, s->samples, NULL, s->supersample, topology);
            if (!s->topologyEarly[slot]) {
                return -4;
            }
        }
        if (conditional) {
            s->topologyNoColor[slot] = pipeline(
                s->r, s->vs, s->ps, disabled,
                s->target.format != 1 && s->target.format != 4, s->colorFormat,
                s->componentType, s->ds, s->pulled ? 2 : s->retained,
                s->blendMode, s->raster->flat, generatedDepth, s->samples, NULL,
                s->supersample, topology);
            if (!s->topologyNoColor[slot]) {
                return -4;
            }
        }
    }
    unsigned slot = width ? width - 1 : 2;
    s->program = s->topologyPrograms[slot];
    s->noColorProgram = s->topologyNoColor[slot];
    s->captured.earlyProgram = s->topologyEarly[slot];
    if (s->earlyReplay) {
        ThufurDepthStencilState state = {0};
        s->captured.earlyDisabledDepth = depth_state(s->r, &state);
        if (!s->captured.earlyDisabledDepth) {
            return -4;
        }
    }
    return 0;
}

int draw_prepare_pass(MetalDraw *s)
{
    if (s->raster->points) {
        s->point_coordinates = s->geometry.coordinates.bytes;
    }
    s->attributes = s->geometry.attributes;
    s->retained = s->raster->flat || !s->geometry.preflight;
    s->inlineAttributes = s->geometry.inlineAttributes;
    if (s->raster->cull_face == 4 && !s->primitives) {
        return 0;
    }
    if ((s->depth->stencil_enable || s->depth->two_sided) &&
        !s->ds.stencilTexture) {
        return -1;
    }
    s->native = depth_state(s->r, s->depth);
    if (!s->native) {
        return -3;
    }
    s->pointDepth = s->native;
    s->backDepth = s->native;
    if ((s->primitives || s->geometry.lineOutputs) && s->depth->two_sided) {
        ThufurDepthStencilState state = *s->depth;
        state.stencil_enable = 1;
        state.two_sided = 0;
        s->pointDepth = depth_state(s->r, &state);
        if (!s->pointDepth) {
            return -3;
        }
        if (s->geometry.lineOutputs) {
            state.stencil_func = state.back_func;
            state.fail = state.back_fail;
            state.depth_fail = state.back_depth_fail;
            state.pass = state.back_pass;
            s->backDepth = depth_state(s->r, &state);
            if (!s->backDepth) {
                return -3;
            }
        }
    }
    uint32_t width =
        s->vs->layerOutput
            ? (s->geometry.arguments ? s->geometry.primitiveWidth : 3)
            : 0;
    BOOL mixed = s->vs->layerOutput && s->primitives;
    int prepared = draw_prepare_programs(s, width, mixed);
    if (prepared) {
        return prepared;
    }
    if (s->srgb && !s->capture && prepare_srgb(s->r, s->target)) {
        return -3;
    }
    id<MTLTexture> colorTexture = s->colorless ? nil
                                  : s->srgb && !s->capture
                                      ? s->target.srgbTexture
                                      : s->target.texture;
    s->colorTextures[0] = colorTexture;
    for (unsigned i = 0; s->mrt && i < THUFUR_COLOR_TARGETS; i++) {
        s->colorTextures[i] = s->targets.views[i].texture;
    }
    return 0;
}

int draw_begin_pass(MetalDraw *s, MetalDrawPass *pass)
{
    pass->grouped = s->r->batch;
    /* A capture encodes each primitive itself, as it runs. Other pulled and
     * DX draws encode into the open pass as they come, unless one needs an
     * assembly compute, which must run before its pass, or waits for a
     * pipeline, which builds while the pass goes on: then the pass records
     * its draws and encodes them at its end, after the computes, and keeps
     * recording until it ends. */
    BOOL recordable = pass->grouped && !s->capture && !s->splitForced &&
                      !s->geometry.encoded &&
                      (s->pulled || (!s->geometry.command &&
                                     (s->dxTables[0] || s->dxTables[1])));
    BOOL records =
        recordable && ((s->fetch && s->fetch->assemble) || !draw_ready(s));
    pass->deferred = records || (recordable && s->r->encoding.renderPass);
    if (s->capture) {
        pass->captured = s->captured;
        flush_render(s->r);
        pass->captured.command = s->geometry.command;
    } else {
        id<MTLBuffer> visibility = nil;
        if (s->r->querySelected && query_prepare(s->r, 1, &visibility)) {
            return -4;
        }
        if (s->geometry.command) {
            /* Reused GPU output is overwritten only after prior draws.
             * Compute and its raster consumer share the next buffer. */
            flush_render(s->r);
        }
        if (pass->grouped) {
            BOOL changed = pass->deferred ? !s->r->encoding.renderPass
                                          : !s->r->renderEncoder;
            for (unsigned i = 0; i < THUFUR_COLOR_TARGETS; i++) {
                changed |= s->r->renderColors[i] != s->colorTextures[i];
            }
            if (changed || s->r->renderDepth != s->ds.depthTexture ||
                s->r->renderStencil != s->ds.stencilTexture ||
                s->r->renderVisibility != visibility ||
                s->r->renderMultisampleAA != s->antialias ||
                s->r->renderWidth != s->targetWidth ||
                s->r->renderHeight != s->targetHeight ||
                s->r->renderSamples != s->samples) {
                if (s->geometry.encoded) {
                    end_render(s->r);
                } else if (s->r->renderEncoder || s->r->encoding.renderPass ||
                           !s->r->encoding.clears.count) {
                    flush_render(s->r);
                }
                /* With only clears waiting, the new pass may take them. */
                pass->deferred =
                    records || (recordable && s->r->encoding.renderPass);
            }
            /* Bound encoded operations, not just the now-fewer buffers.
             */
            if (reserve_operation(s->r)) {
                return -4;
            }
        }
        pass->command = pass->grouped ? s->r->encoding.command : nil;
        pass->render = pass->grouped ? s->r->renderEncoder : nil;
        if (!pass->render && !(pass->deferred && s->r->encoding.renderPass)) {
            MTLRenderPassDescriptor *descriptor =
                [MTLRenderPassDescriptor renderPassDescriptor];
            descriptor.renderTargetArrayLength = s->layers;
            multisample_positions(s->r, descriptor, s->samples, s->antialias);
            if (s->uavOnly || s->clamped) {
                descriptor.renderTargetWidth = s->targetWidth;
                descriptor.renderTargetHeight = s->targetHeight;
                descriptor.defaultRasterSampleCount = s->samples;
            }
            if (s->splitSets > 1) {
                forced_positions(descriptor, s->rasterSamples, s->samples,
                                 s->splitPass % s->splitSets);
            }
            descriptor.visibilityResultBuffer = visibility;
            for (unsigned i = 0; i < THUFUR_COLOR_TARGETS; i++) {
                if (s->colorTextures[i]) {
                    descriptor.colorAttachments[i].texture =
                        s->colorTextures[i];
                    descriptor.colorAttachments[i].depthPlane =
                        s->mrt ? s->targets.views[i].depthPlane
                               : s->target.depthPlane;
                    descriptor.colorAttachments[i].loadAction =
                        MTLLoadActionLoad;
                    descriptor.colorAttachments[i].storeAction =
                        MTLStoreActionStore;
                }
            }
            if (s->ds.depthTexture) {
                descriptor.depthAttachment.texture = s->ds.depthTexture;
                descriptor.depthAttachment.loadAction = MTLLoadActionLoad;
                descriptor.depthAttachment.storeAction = MTLStoreActionStore;
            }
            if (s->ds.stencilTexture) {
                descriptor.stencilAttachment.texture = s->ds.stencilTexture;
                descriptor.stencilAttachment.loadAction = MTLLoadActionLoad;
                descriptor.stencilAttachment.storeAction = MTLStoreActionStore;
            }
            /* A pass Metal is given no attachment for takes its size and
             * samples from the descriptor, as the no-output path sets them. */
            BOOL attached = s->ds.depthTexture || s->ds.stencilTexture;
            for (unsigned i = 0; i < THUFUR_COLOR_TARGETS; i++) {
                attached |= s->colorTextures[i] != nil;
            }
            if (!attached && !s->uavOnly && !s->clamped) {
                descriptor.renderTargetWidth =
                    s->targetWidth ?: MAX(1u, s->width);
                descriptor.renderTargetHeight =
                    s->targetHeight ?: MAX(1u, s->height);
                descriptor.defaultRasterSampleCount = MAX(1u, s->samples);
                static BOOL reported;
                if (metal_encoder_status && !reported) {
                    reported = YES;
                    metal_report(THUFUR_REPORT_WARNING, NULL,
                                 "A draw with targets but no attachment "
                                 "took a %lux%lu pass",
                                 (unsigned long)descriptor.renderTargetWidth,
                                 (unsigned long)descriptor.renderTargetHeight);
                }
            }
            if (s->geometry.command) {
                clears_settle(s->r, nil);
            } else {
                clears_settle(s->r, descriptor);
            }
            /* After a D3D12 barrier the pass waits for the work before it,
             * like every command buffer the context makes. */
            pass->command = s->geometry.command ?: pass->command
                                                        ?: ordered_command(s->r);
            if (!pass->deferred) {
                pass->render = [pass->command
                    renderCommandEncoderWithDescriptor:descriptor];
                if (!pass->render) {
                    return -4;
                }
                s->r->renderPasses++;
                profile_label(s->r, pass->render, descriptor, 0);
                if (metal_encoder_status) {
                    [pass->render
                        insertDebugSignpost:
                            [NSString
                                stringWithFormat:
                                    @"pass %ux%u layers %u samples %u uav %d "
                                    @"clamped %d split %d/%u",
                                    s->targetWidth, s->targetHeight, s->layers,
                                    s->samples, s->uavOnly, s->clamped,
                                    s->splitForced, s->splitPass]];
                }
                for (unsigned stage = 0; stage < 2; stage++) {
                    dx_use_bindings(pass->render, s->dxTables[stage].resources);
                }
            }
            if (pass->grouped) {
                if (s->r->encoding.command != pass->command) {
                    s->r->encoding = [MetalPending new];
                    s->r->encoding.command = pass->command;
                }
                if (pass->deferred) {
                    s->r->encoding.renderPass = descriptor;
                    s->r->encoding.fetches = [NSMutableArray array];
                    s->r->encoding.draws = [NSMutableArray array];
                }
                s->r->renderEncoder = pass->render;
                for (unsigned i = 0; i < THUFUR_COLOR_TARGETS; i++) {
                    s->r->renderColors[i] = s->colorTextures[i];
                }
                s->r->renderDepth = s->ds.depthTexture;
                s->r->renderStencil = s->ds.stencilTexture;
                s->r->renderVisibility = visibility;
                s->r->renderMultisampleAA = s->antialias;
                s->r->renderWidth = s->targetWidth;
                s->r->renderHeight = s->targetHeight;
                s->r->renderSamples = s->samples;
                s->r->renderTables[0] = s->dxTables[0];
                s->r->renderTables[1] = s->dxTables[1];
            }
        } else if (pass->render) {
            /* A draw joining the open pass adds what its tables use. */
            for (unsigned stage = 0; stage < 2; stage++) {
                if (s->dxTables[stage] &&
                    s->r->renderTables[stage] != s->dxTables[stage]) {
                    dx_use_bindings(pass->render, s->dxTables[stage].resources);
                    s->r->renderTables[stage] = s->dxTables[stage];
                }
            }
        }
        if (visibility) {
            pass->visibility = YES;
            pass->visibilityOffset = query_offset(s->r);
            [pass->render
                setVisibilityResultMode:MTLVisibilityResultModeCounting
                                 offset:pass->visibilityOffset];
        }
    }
    return 0;
}

int draw_end_pass(MetalDraw *s, MetalDrawPass *pass, int status)
{
    if (s->capture) {
        int result =
            color_finish(s->r, &pass->captured, s->geometry.stagingBytes);
        return result ? result : status;
    }
    if (status) {
        if (pass->grouped) {
            flush_render(s->r);
        } else {
            [pass->render endEncoding];
        }
        return status;
    }
    if (pass->grouped) {
        if (s->fetch && s->fetch->params) {
            if (!s->r->encoding.staging) {
                s->r->encoding.staging = [NSMutableArray array];
            }
            [s->r->encoding.staging addObject:s->fetch->params];
        }
        s->r->stagingBytes += s->geometry.stagingBytes;
        s->r->encoding.stagingBytes += s->geometry.stagingBytes;
        if (s->shaderAccesses.length) {
            if (!s->r->encoding.shaderAccesses) {
                s->r->encoding.shaderAccesses = [NSMutableData data];
            }
            [s->r->encoding.shaderAccesses appendData:s->shaderAccesses];
            s->r->encoding.shaderWrites |= s->shaderWrites;
        }
        s->r->renderDraws++;
        status = enqueue(s->r, pass->command);
    } else {
        [pass->render endEncoding];
        status = submit_batched(s->r, pass->command);
    }
    return status;
}
