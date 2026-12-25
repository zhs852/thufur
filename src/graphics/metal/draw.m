#include "draw-internal.h"

static int draw_impl(void *opaque, const ThufurDraw *draw,
                     const ThufurGeometryDraw *expansion, MetalFetch *fetch)
{
    @autoreleasepool {
        MetalContext *r = (__bridge MetalContext *)opaque;
        float values[3][METAL_DRAW_VALUES];
        MetalDraw state = {
            .r = r,
            .smallAttributes = values[0],
            .vu = values[1],
            .pu = values[2],
            .draw = draw,
            .raster = &draw->raster,
            .depth = &draw->depth_stencil,
            .blend = draw->blend,
            .primary = {draw->target, draw->target_face, draw->target_level},
            .vertexCount = draw->vertex_count,
            .expansion = expansion,
            .fetch = fetch};
        MetalDraw *s = &state;
        int status = draw_prepare(s);
        if (status) {
            return status;
        }
        @synchronized(context_lock(r)) {
            const char *phase = "shaders";
            r->workingDraw = r->workingScope = ++r->workingSerial;
            @try {
                if (!r->shaders[0][draw->vertex_shader] ||
                    !r->shaders[1][draw->pixel_shader]) {
                    status = -1;
                    return status;
                }
                uint32_t usedSamplers =
                    r->shaders[1][draw->pixel_shader]->samplerMask |
                    (r->shaders[0][draw->vertex_shader]->samplerMask
                     << THUFUR_VERTEX_SAMPLER);
                /* Admission observes logical depth bindings even when their
                 * sampling storage was evicted since the last command. */
                for (unsigned i = 0; i < THUFUR_SAMPLERS; i++) {
                    if (!(usedSamplers & (1u << i))) {
                        continue;
                    }
                    MetalSurface *image = surface_at(r, draw->textures[i]);
                    touch_derived(r, image.depthCopy, nil);
                }
                for (unsigned i = 0; i < THUFUR_SAMPLERS; i++) {
                    if (!(usedSamplers & (1u << i))) {
                        continue;
                    }
                    uint32_t sid = draw->textures[i];
                    MetalSurface *image = surface_at(r, sid);
                    if (image.depthPrepared && !image.sampledDepth &&
                        s->plan.samplers[i].view_format != 63 &&
                        s->plan.samplers[i].view_format != 82) {
                        status = prepare_depth(r, sid, image.depthSamplingMode);
                        if (status) {
                            return status;
                        }
                    }
                }
                phase = "admission";
                status = draw_admit(s);
                if (status || (s->empty && !r->statisticsSelected &&
                               (!s->expansion || (s->fetch && !s->gs &&
                                                  !s->expansion->capture)))) {
                    return status;
                }
                if (r->preparing) {
                    phase = "pipeline preparation";
                    status = draw_prepare_pipeline(s);
                    return status;
                }
                if (r->selectedPreparation) {
                    phase = "prepared pipeline";
                    MetalShader *vertex = s->vs;
                    status = draw_prepare_pipeline(s);
                    s->vs = vertex;
                    if (status) {
                        return status;
                    }
                }
                phase = "image bindings";
                status = dx_prepare_bindings(s);
                if (status) {
                    return status;
                }
                phase = "memory bindings";
                status = sm5_prepare_graphics(s);
                if (status) {
                    return status;
                }
                phase = "textures";
                status = draw_prepare_textures(s);
                if (status) {
                    return status;
                }
                phase = "resource ordering";
                status = sm5_order_graphics(s);
                if (status) {
                    return status;
                }
                if (s->fetch && s->fetch->state) {
                    phase = "fetch storage";
                    status = track_working(r, s->fetch->state,
                                           s->fetch->state.allocatedSize);
                    if (status) {
                        return status;
                    }
                }
                /* Allocate capture scratch before vertex/stream commands can
                 * modify authoritative state. All later allocations join this
                 * command's transient set and its admission bound. */
                if (s->capture) {
                    phase = "color capture";
                    MetalTargets colorless = {0};
                    s->captured.logic = s->forcedLogic;
                    status = color_capture(
                        r, s->target,
                        s->ps->colorOutput ? s->blend[THUFUR_BLEND_WRITE_MASK] &
                                                 (s->target.format == 32 ? 8
                                                  : s->target.format == 1 ||
                                                          s->target.format == 4
                                                      ? 7
                                                      : 15)
                                           : 0,
                        s->colorless ? &colorless
                        : s->mrt     ? &s->targets
                                     : NULL,
                        s->dualSource, s->earlyReplay, s->forcedCapture, 0,
                        &s->captured);
                    if (status) {
                        return status;
                    }
                }
                phase = "vertices";
                status = draw_prepare_vertices(s);
                if (status) {
                    return status;
                }
                if (s->expansion && !s->pulled &&
                    (s->empty || !s->expansion->rasterize ||
                     !s->geometry.outputs)) {
                    int result =
                        s->geometry.encoded
                            ? 0
                            : submit_batched(s->r, s->geometry.command);
                    if (!result && s->r->batch) {
                        MetalPending *p =
                            s->r->encoding ?: s->r->pending.lastObject;
                        s->r->stagingBytes += s->geometry.stagingBytes;
                        p.stagingBytes += s->geometry.stagingBytes;
                    }
                    status = result;
                    return status;
                }
                phase = "render pass";
                status = draw_prepare_pass(s);
                if (status || (s->raster->cull_face == 4 && !s->primitives)) {
                    return status;
                }
                phase = "parameters";
                status = draw_pack_parameters(s);
                if (!status && s->mrt) {
                    status =
                        buffer_targets_transfer(r, s->colors, &s->targets, YES);
                }
                if (!status && s->splitForced) {
                    size_t bytes = (size_t)s->targetWidth * s->targetHeight * 4;
                    s->split = bytes <= r->device.maxBufferLength
                                   ? working_buffer(
                                         r, bytes, MTLResourceStorageModeShared)
                                   : nil;
                    if (!s->split) {
                        return -3;
                    }
                    memset(s->split.contents, 0, bytes);
                }
                if (!status) {
                    phase = "render encoding";
                    status = draw_encode(s);
                }
                for (s->splitPass = 1;
                     !status && s->splitPass < 2 * s->splitSets;
                     s->splitPass++) {
                    flush_render(r);
                    status = draw_encode(s);
                }
                if (s->splitForced) {
                    flush_render(r);
                }
                if (!status && s->mrt) {
                    status =
                        buffer_targets_transfer(r, s->colors, &s->targets, NO);
                }
                return status;
            } @finally {
                if (status < 0 && !(r->probeDraw && r->deferredDraw)) {
                    fprintf(
                        stderr,
                        "thufur_metal draw_stage_error phase=%s vertex_shader=%u pixel_shader=%u result=%d\n",
                        phase, draw->vertex_shader, draw->pixel_shader, status);
                }
                id<MTLCommandBuffer> command =
                    r->encoding.operations ? r->encoding.command
                                           : r->pending.lastObject.command;
                working_end(r, command);
            }
        }
    }
}

static void draw_rejected(MetalContext *r, const ThufurDraw *draw, int result)
{
    fprintf(
        stderr,
        "thufur_metal draw_rejected target=%u vertex_shader=%u pixel_shader=%u result=%d\n",
        draw->target, draw->vertex_shader, draw->pixel_shader, result);
    @synchronized(context_lock(r)) {
        r->rejected++;
    }
}

/* Include the inner autorelease-pool drain and completed command/resource
 * retirement in the measured interval, not just the wait for GPU completion. */
int renderer_draw(void *opaque, const ThufurDraw *draw)
{
    __unsafe_unretained MetalContext *r = (__bridge MetalContext *)opaque;
    uint64_t started = r->profile ? now_ns() : 0;
    uint64_t cpu = r->profile ? thread_ns() : 0;
    int status = draw_impl(opaque, draw, NULL, NULL);
    profile_draw(r, started, cpu, NO, status);
    if (r->probeDraw && r->deferredDraw) {
        status = 1;
    }
    if (status < 0) {
        draw_rejected(r, draw, status);
    }
    if (r->profile) {
        uint64_t ended = now_ns();
        @synchronized(context_lock(r)) {
            r->profileDrawNs += ended - started;
            if (++r->profileCalls % 4096 == 0) {
                fprintf(
                    stderr,
                    "thufur_metal profile wall_ns=%llu calls=%llu draws=%llu "
                    "draw_ns=%llu wait_ns=%llu pipeline_hits=%llu pipeline_misses=%llu pipeline_evictions=%llu "
                    "transform_draws=%llu transform_vertices=%llu "
                    "transform_wait_ns=%llu queue_wait_ns=%llu fence_wait_ns=%llu queue_stalls=%llu "
                    "readback_wait_ns=%llu readback_ns=%llu readback_bytes=%llu "
                    "upload_wait_ns=%llu upload_ns=%llu upload_bytes=%llu "
                    "render_passes=%llu commands=%llu batch_flushes=%llu batch_flush_draws=%llu\n",
                    ended, r->profileCalls, r->draws, r->profileDrawNs,
                    r->profileWaitNs, r->pipelineHits, r->pipelineMisses,
                    r->pipelineEvictions, r->profileTransformDraws,
                    r->profileTransformVertices, r->profileTransformWaitNs,
                    r->profileQueueWaitNs, r->profileFenceWaitNs,
                    r->profileQueueStalls, r->profileReadbackWaitNs,
                    r->profileReadbackNs, r->profileReadbackBytes,
                    r->profileUploadWaitNs, r->profileUploadNs,
                    r->profileUploadBytes, r->renderPasses, r->commands,
                    r->profileBatchFlushes, r->profileBatchFlushDraws);
            }
        }
    }
    return status;
}

static int geometry_slice(void *opaque, const ThufurGeometryDraw *draw,
                          MetalFetch *fetch)
{
    MetalContext *r = (__bridge MetalContext *)opaque;
    uint64_t started = r->profile ? now_ns() : 0;
    uint64_t cpu = r->profile ? thread_ns() : 0;
    int result = draw_impl(opaque, &draw->draw, draw, fetch);
    profile_draw(r, started, cpu, YES, result);
    if (result < 0 && !(r->probeDraw && r->deferredDraw)) {
        draw_rejected(r, &draw->draw, result);
    }
    return result;
}

int geometry_draw(void *opaque, const ThufurGeometryDraw *draw)
{
    MetalContext *r = (__bridge MetalContext *)opaque;
    if (draw->pipeline && draw->pipeline->kind == 0) {
        uint64_t key =
            (uint64_t)draw->pipeline->context * THUFUR_EXT_PIPELINE_SLOTS +
            draw->pipeline->slot;
        r->selectedPreparation = r->preparations[@(key)];
        if (!r->selectedPreparation) {
            return -1;
        }
    }
    @try {
        if (r->preparing) {
            MetalFetch fetch = {0};
            return geometry_slice(opaque, draw, &fetch);
        }
        if (draw->fetch) {
            return fetch_draw(
                (__bridge MetalContext *)opaque, draw,
                ^int(const ThufurGeometryDraw *slice, MetalFetch *fetch) {
                  return geometry_slice(opaque, slice, fetch);
                });
        }
        return geometry_slice(opaque, draw, NULL);
    } @finally {
        r->selectedPreparation = nil;
    }
}
