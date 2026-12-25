#include "draw-internal.h"
#include "thufur/sm5.h"

static BOOL sampled_target(const MetalDraw *s, unsigned unit, uint32_t surface,
                           uint32_t face, uint32_t level, uint32_t layers)
{
    if (s->bindings[unit] != surface) {
        return NO;
    }
    MetalSurface *image = surface_at(s->r, surface);
    return thufur_texture_view_overlaps(s->plan.samplers[unit].view, face,
                                        level, layers,
                                        image.kind == THUFUR_TEXTURE_3D);
}

int draw_prepare(MetalDraw *s)
{
    if (!thufur_draw_prepare(s->draw, s->expansion && s->expansion->fetch,
                             &s->plan)) {
        return -1;
    }
    s->empty = !s->raster->width || !s->raster->height;
    s->unbound = s->draw->target == UINT32_MAX;
    s->colors = s->raster->colors;
    s->mrt = s->colors != NULL;
    s->primitives = s->raster->primitive_types;
    s->point_coordinates = s->raster->point_coordinates;
    s->near = s->plan.near;
    s->far = s->plan.far;
    if ((s->draw->target >= IMAGE_IDS && !s->unbound && !s->mrt) ||
        s->draw->vertex_shader >= SHADER_SLOTS ||
        s->draw->pixel_shader >= SHADER_SLOTS) {
        return -1;
    }
    return 0;
}

int draw_admit(MetalDraw *s)
{
    if (s->r->failed) {
        return -4;
    }

    if (s->mrt) {
        if (s->colors[0].surface != s->primary.surface ||
            s->colors[0].face != s->primary.face ||
            s->colors[0].level != s->primary.level ||
            target_views(s->r, s->colors, &s->targets)) {
            return -1;
        }
        if (s->targets.first == THUFUR_COLOR_TARGETS) {
            s->mrt = NO;
        } else {
            s->primary.surface = s->colors[s->targets.first].surface;
            s->primary.face = s->colors[s->targets.first].face;
            s->primary.level = s->colors[s->targets.first].level;
            s->unbound = NO;
        }
        for (unsigned i = 0; i < THUFUR_COLOR_TARGETS; i++) {
            MetalSurface *view = s->targets.views[i];
            if (view && s->colors[i].srgb && view.format != 32 &&
                !thufur_srgb_unit(view.format)) {
                return -1;
            }
        }
    }
    uint32_t attachment = s->draw->depth_attachment;
    s->ds =
        attachment != UINT32_MAX
            ? depth_view(surface_at(s->r, attachment), s->raster->depth_face,
                         s->raster->depth_level, s->raster->depth_layers)
            : nil;
    s->colorless = s->unbound;
    s->uavOnly = s->unbound && !s->ds;
    s->target = s->colorless ? s->ds
                : s->mrt
                    ? s->targets.views[s->targets.first]
                    : render_surface(surface_at(s->r, s->primary.surface),
                                     s->primary.face, s->primary.level, 0, 0);
    s->layers = s->mrt ? s->targets.volume : MAX(1u, s->target.volume);
    if (s->ds && !s->colorless) {
        s->layers = MIN(s->layers, MAX(1u, s->ds.volume));
    }
    s->vs = s->r->shaders[0][s->draw->vertex_shader];
    s->ps = s->r->shaders[1][s->draw->pixel_shader];
    s->gs = s->expansion && s->expansion->shader < SHADER_SLOTS
                ? s->r->shaders[2][s->expansion->shader]
                : nil;
    if (s->gs && s->expansion->rasterize) {
        s->gs =
            shader_geometry_stream(s->r, s->gs, s->expansion->raster_stream);
    }
    if (s->expansion) {
        const ThufurGeometryDraw *draw = s->expansion;
        if ((draw->shader != UINT32_MAX && !s->gs) ||
            (!s->gs && draw->rasterize && draw->raster_stream != 0)) {
            return -1;
        }
        const ThufurStreamPlan *plans[] = {
            &draw->stream_plan, &draw->additional_streams[0],
            &draw->additional_streams[1], &draw->additional_streams[2]};
        for (unsigned stream = 0; stream < 4; stream++) {
            if (plans[stream]->targets &&
                !((s->gs ? s->gs->geometryStreams : 1u) & (1u << stream))) {
                return -1;
            }
        }
    }
    if (s->expansion &&
        (s->expansion->tessellation[0] || s->expansion->tessellation[1])) {
        MetalTessellationBindings *hull =
            (__bridge MetalTessellationBindings *)s->expansion->tessellation[0];
        MetalTessellationBindings *domain =
            (__bridge MetalTessellationBindings *)s->expansion->tessellation[1];
        if (!hull || !domain || !hull.shader->tessellation.phases ||
            domain.shader->tessellation.phases ||
            hull.shader->tessellation.output_points !=
                domain.shader->tessellation.input_points ||
            hull.shader->tessellation.domain !=
                domain.shader->tessellation.domain ||
            s->expansion->topology !=
                hull.shader->tessellation.input_points + 10) {
            return -1;
        }
        s->hull = hull.shader;
        s->domain = domain.shader;
        if ((s->hull->tessellation.control_phase && !thufur_shader_link_control_points(&s->vs->interface,&s->hull->inputInterface)) ||
            !thufur_shader_link_control_points(s->hull->tessellation.control_phase ? &s->hull->interface : &s->vs->interface,&s->domain->inputInterface) ||
            (s->gs && !thufur_shader_link(&s->domain->interface,&s->gs->inputInterface,0))) {
            return -1;
        }
    }
    if ((s->expansion && s->expansion->shader != UINT32_MAX && !s->gs) ||
        (!s->target.texture && !s->unbound) || !s->vs || !s->ps) {
        return -1;
    }
    /* A vertex or domain shader's viewport index is for a geometry shader to
     * pass on: the viewport is read from expanded primitives, which a draw
     * without one has none of. Its layer reaches the rasterizer directly. */
    if (!s->gs && (s->domain ?: s->vs)->viewportOutput) {
        return -1;
    }
    if (s->uavOnly && !s->empty &&
        (s->vs->interface.major < 4 || s->ps->interface.major < 4)) {
        return -1;
    }
    uint32_t forced = s->raster->forced_samples;
    if (forced > 1 && !s->uavOnly && !s->ds && s->target.texture &&
        s->target.samples <= 1) {
        id<MTLTexture> texture = s->target.texture;
        MTLPixelFormat format = texture.pixelFormat;
        for (unsigned i = 0; s->mrt && i < THUFUR_COLOR_TARGETS; i++) {
            if (s->targets.views[i] && s->targets.views[i] != s->target) {
                return -1;
            }
        }
        /* A primitive shades each pixel it covers once, however many of
         * its samples. A raster order group cannot read and write the
         * target for that: Metal orders fragments by the samples they
         * cover, so two primitives splitting a pixel's samples would both
         * read it before either writes. A capture records each primitive's
         * coverage and shades its pixels once from it. */
        s->forcedCapture = forced;
        s->mrt = NO;
        /* Direct2D accumulates sixteen samples of coverage with OR or XOR
         * into an integer target. Where the operation's result does not
         * depend on the primitives' order, groups of primitives share the
         * passes that sixteen samples take, rather than each its own. */
        uint32_t op = s->blend[THUFUR_BLEND_LOGIC];
        BOOL unordered = op == 1 || op == 2 || op == 5 || op == 6 || op == 7 ||
                         op == 9 || op == 11 || op == 12 || op == 14 ||
                         op == 16;
        if (forced == 16 && unordered && !s->mrt && s->layers == 1 &&
            texture.textureType == MTLTextureType2D &&
            programmable_blending(s->r->device) &&
            s->r->device.supportsShaderBarycentricCoordinates &&
            (format == MTLPixelFormatR8Uint ||
             format == MTLPixelFormatR16Uint ||
             format == MTLPixelFormatR32Uint ||
             format == MTLPixelFormatRGBA8Uint ||
             format == MTLPixelFormatRGBA16Uint ||
             format == MTLPixelFormatRGBA32Uint)) {
            s->forcedLogic = op;
        }
    }
    if ((forced != 0 && forced != 1 && forced != 4 && forced != 8 &&
         forced != 16) ||
        (forced &&
         (s->ds || (forced > 1 && !s->uavOnly && !s->forcedCapture)))) {
        return -1;
    }
    uint32_t rasterized = forced_samples(s->r, forced);
    if (forced > 1 && s->uavOnly) {
        /* Metal runs a pixel shader without targets once per covered sample:
         * passes record the pixel's coverage, later ones commit it once. */
        s->splitForced = YES;
        s->splitSets = forced / rasterized;
    }
    MetalShader *stages[] = {s->vs, s->ps, s->gs};
    for (unsigned stage = 0; stage < 3; stage++) {
        if (stages[stage] && stages[stage]->linkageSlots) {
            const ThufurShaderClasses *classes =
                s->expansion ? &s->expansion->classes[stage] : NULL;
            if (!classes || classes->count != stages[stage]->linkageSlots ||
                !thufur_shader_structure_linkage(stages[stage]->structure,
                                                 classes->instances,
                                                 classes->count)) {
                return -1;
            }
            s->classes[stage] = [NSData dataWithBytes:classes->instances
                                               length:classes->count * 8];
            if (!s->classes[stage]) {
                return -3;
            }
        }
        if (!stages[stage] || !stages[stage]->storageCount) {
            continue;
        }
        MetalStorageBindings *bindings =
            s->expansion
                ? (__bridge MetalStorageBindings *)s->expansion->storage[stage]
                : nil;
        if (!bindings || bindings.shader != stages[stage]) {
            return -1;
        }
    }
    if (s->mrt && !s->targets.first && s->ps->colorMask == 1 &&
        !s->ps->conditionalColor && !s->colors[0].buffer &&
        !thufur_texel_type(s->target.format)) {
        BOOL single = YES;
        for (unsigned i = 1; i < THUFUR_COLOR_TARGETS; i++) {
            single &= s->targets.views[i] == nil;
        }
        if (single) {
            /* A typed alias keeps its resolved view, but a single color
             * output can use native blending without raster-order fetches. */
            memcpy(s->normalizedBlend, s->colors[0].blend,
                   sizeof(s->normalizedBlend));
            s->normalizedBlend[THUFUR_BLEND_COLOR] =
                s->blend[THUFUR_BLEND_COLOR];
            s->normalizedBlend[THUFUR_BLEND_WRITE_MASK] = s->targets.masks[0];
            s->blend = s->normalizedBlend;
            s->normalizedRaster = *s->raster;
            s->normalizedRaster.output_srgb = s->colors[0].srgb;
            s->raster = &s->normalizedRaster;
            s->mrt = NO;
        }
    }
    s->componentType = thufur_texel_type(s->target.format);
    s->dualSource = !s->colorless && thufur_blend_dual_source(s->blend);
    if (s->dualSource &&
        (s->mrt || s->componentType || s->ps->colorMask != 3)) {
        return -1;
    }
    if (s->componentType &&
        (s->ps->interface.major < 4 || s->vs->interface.major < 4 ||
         s->blend[THUFUR_BLEND_ENABLE] || s->draw->dither ||
         s->draw->alpha_test[THUFUR_ALPHA_TEST_ENABLE] ||
         s->raster->output_srgb || s->raster->fog[3] ||
         (s->raster->lines && s->raster->lines->antialias &&
          draw_rasterizes_lines(s)))) {
        return -1;
    }
    BOOL mixedTypes = NO;
    for (unsigned i = 0; s->mrt && i < THUFUR_COLOR_TARGETS; i++) {
        mixedTypes |=
            s->targets.views[i] &&
            thufur_texel_type(s->targets.views[i].format) != s->componentType;
    }
    s->samples = rasterized ?: MAX(1u, s->target.samples);
    s->rasterSamples = forced ?: s->samples;
    if (s->uavOnly && s->raster->viewport) {
        s->normalizedRaster = *s->raster;
        uint32_t bounds[4];
        for (unsigned axis = 0; axis < 2; axis++) {
            float origin = s->raster->viewport[axis];
            float extent = s->raster->viewport[axis + 2];
            if (!isfinite(origin) || !isfinite(extent) || extent < 0 ||
                origin < THUFUR_VIEWPORT_MIN ||
                origin + extent > THUFUR_VIEWPORT_MAX) {
                return -1;
            }
            bounds[axis] = MAX(0.0, ceil(origin - 0.5));
            bounds[axis + 2] =
                extent == 0
                    ? 0
                    : MAX(0.0, ceil(origin + extent - 0.5)) - bounds[axis];
        }
        s->normalizedRaster.x = bounds[0];
        s->normalizedRaster.y = bounds[1];
        s->normalizedRaster.width = bounds[2];
        s->normalizedRaster.height = bounds[3];
        s->raster = &s->normalizedRaster;
        s->empty = !bounds[2] || !bounds[3];
    }
    s->supersample = s->samples > 1 && s->raster->alpha_to_coverage == 2;
    if (s->samples > 1 && s->raster->lines && s->raster->lines->antialias) {
        s->normalizedLines = *s->raster->lines;
        s->normalizedLines.antialias = 0;
        s->normalizedRaster = *s->raster;
        s->normalizedRaster.lines = &s->normalizedLines;
        s->raster = &s->normalizedRaster;
    }
    s->antialias = forced > 1 || s->uavOnly || !s->raster->sample_state_set ||
                   s->raster->multisample_antialias;
    // A8 has no RGB channels to encode or dither.
    s->outputSrgb = !s->colorless && !s->mrt && s->raster->output_srgb &&
                    s->target.format != 32;
    if (s->outputSrgb && !s->unbound && !thufur_srgb_unit(s->target.format)) {
        return -1;
    }
    s->manualSrgb = s->outputSrgb && thufur_srgb_unit(s->target.format) == 16;
    s->srgb =
        s->outputSrgb && (s->unbound || s->target.format == 1 ||
                          s->target.format == 2 || s->target.format == 68);
    s->colorFormat =
        s->colorless ? MTLPixelFormatInvalid
        : s->srgb    ? (s->target.format == 68 ? MTLPixelFormatRGBA8Unorm_sRGB
                                               : MTLPixelFormatBGRA8Unorm_sRGB)
        : s->unbound ? MTLPixelFormatBGRA8Unorm
                     : s->target.texture.pixelFormat;
    s->ditherScale =
        !s->colorless && !s->mrt && s->draw->dither && s->target.format != 32
            ? thufur_render_scale(s->target.format)
            : 0;
    /* Capture opens a pass per primitive, so legacy lines can use
     * center samples without changing adjacent triangle coverage. */
    BOOL multisampleLines =
        !s->uavOnly && s->samples > 1 &&
        (s->raster->fill_mode[0] == THUFUR_FILL_LINE ||
         s->raster->fill_mode[1] == THUFUR_FILL_LINE ||
         (s->primitives &&
          (memchr(s->primitives, THUFUR_PRIMITIVE_LINE, s->vertexCount / 3) ||
           memchr(s->primitives, THUFUR_PRIMITIVE_LINE_CONTINUE,
                  s->vertexCount / 3))));
    if (s->colorless && multisampleLines) {
        return -1;
    }
    BOOL directTargets = s->mrt && s->ps->interface.major >= 4 &&
                         s->samples == 1 && !s->ps->conditionalColor;
    for (unsigned i = 0; directTargets && i < THUFUR_COLOR_TARGETS; i++) {
        if (s->targets.views[i]) {
            directTargets &= !s->colors[i].blend[THUFUR_BLEND_ENABLE] &&
                             !s->colors[i].srgb &&
                             !(s->draw->dither &&
                               thufur_render_scale(s->targets.views[i].format));
        }
    }
    BOOL programmable =
        multisampleLines ||
        (s->mrt && !directTargets &&
         (!s->componentType || mixedTypes || s->samples > 1)) ||
        ((s->ditherScale || s->manualSrgb) && s->blend[THUFUR_BLEND_ENABLE]);
    BOOL writes = NO;
    for (unsigned i = 0; i < s->ps->storageCount; i++) {
        writes |= thufur_storage_writable(s->ps->storage[i].index);
    }
    for (unsigned i = 0; i < s->ps->dxResourceCount; i++) {
        writes |= !!(s->ps->dxResources[i] & THUFUR_DX_RESOURCE_WRITE);
    }
    /* Conditional color preservation must execute UAV side effects once. */
    BOOL conditionalWrites = !s->colorless && s->ps->conditionalColor && writes;
    /* UNORM depth in float storage biases by its own step. The constant term
     * is a fixed window offset, folded into the vertex depth transform, and
     * Metal applies the slope term natively, so early tests stay native. A
     * clamp on the sum, an empty depth range or shader depth without
     * clipping keeps the shader-side bias, which writes depth and cancels
     * Metal's early tests. */
    BOOL unormBias =
        s->depth->depth_enable &&
        s->ds.depthTexture.pixelFormat == MTLPixelFormatDepth32Float &&
        s->ds.format != 61 && s->ds.format != 76 &&
        (s->raster->depth_bias || s->raster->depth_bias_slope != 0);
    BOOL foldedBias = unormBias && !s->raster->depth_bias_clamp &&
                      s->far != s->near &&
                      !(s->raster->clip_disabled && s->ps->depthOutput);
    BOOL shaderBias = unormBias && !foldedBias;
    /* Forced-early testing is observable only through UAV writes, ignored
     * depth outputs, occlusion counts, or a discard after depth or stencil
     * were already written; without them late tests give the same result. */
    BOOL earlyEffects = writes || s->ps->depthOutput || s->r->querySelected ||
                        (s->ps->discards &&
                         (s->depth->depth_write || s->depth->stencil_enable));
    s->earlyReplay =
        s->ps->earlyDepthStencil && earlyEffects && s->ds.depthTexture &&
        (s->samples > 1 || shaderBias ||
         (s->raster->clip_disabled && s->gs && s->gs->viewportOutput));
    /* No Metal pipeline combines a target with what is written to it. */
    BOOL logicOps = !s->mrt && s->blend[THUFUR_BLEND_LOGIC];
    for (unsigned i = 0; s->mrt && i < THUFUR_COLOR_TARGETS; i++) {
        logicOps |=
            s->targets.views[i] && s->colors[i].blend[THUFUR_BLEND_LOGIC];
    }
    s->capture = logicOps || s->earlyReplay || conditionalWrites ||
                 s->forcedCapture || (mixedTypes && !directTargets) ||
                 (programmable &&
                  (s->samples > 1 || !programmable_blending(s->r->device)));
    if (s->capture && s->r->profile) {
        fprintf(stderr,
                "thufur_metal capture early=%u conditional=%u mixed=%u "
                "programmable=%u samples=%u depth=%u format=%u writes=%u "
                "depth_output=%u query=%u discards=%u shader_bias=%u "
                "clamp=%g range=%g,%g unclipped=%u forced=%u logic=%u\n",
                s->earlyReplay, conditionalWrites, mixedTypes && !directTargets,
                programmable, s->samples,
                (unsigned)s->ds.depthTexture.pixelFormat, s->ds.format, writes,
                s->ps->depthOutput, s->r->querySelected, s->ps->discards,
                shaderBias, s->raster->depth_bias_clamp, s->near, s->far,
                s->raster->clip_disabled, s->raster->forced_samples,
                s->blend[THUFUR_BLEND_LOGIC]);
    }
    /* Capture can submit multiple primitives; defer before any target
     * write so a pending draw is safe to retry on the worker. */
    if (s->capture && defer_draw(s->r)) {
        return -4;
    }
    s->blendMode = s->splitForced     ? 5
                   : s->forcedLogic   ? 7
                   : s->forcedCapture ? 6
                   : s->capture       ? 2
                   : programmable     ? 1
                                      : 0;
    /* A test that follows the pixel program makes the GPU run the program on
     * every fragment before it knows which one is visible, so only a draw
     * whose state needs one compiles them in. The rasterizer already applies a
     * scissor that every viewport shares. */
    const ThufurLineState *lines =
        draw_rasterizes_lines(s) ? s->raster->lines : NULL;
    s->r->fragmentMasked =
        s->blendMode || s->samples > 1 || s->supersample || s->uavOnly ||
        s->draw->alpha_test[THUFUR_ALPHA_TEST_ENABLE] ||
        s->raster->alpha_to_coverage ||
        (lines && ((lines->pattern & 65535) || lines->antialias)) ||
        (s->raster->scissor_enabled && s->gs && s->gs->viewportOutput);
    static const uint32_t zeroIntegers[64] = {0};
    s->vi = s->raster->vertex_integers ?: zeroIntegers;
    s->pi = s->raster->pixel_integers ?: zeroIntegers;
    if (attachment != UINT32_MAX &&
        (attachment >= IMAGE_IDS || !s->ds.depthTexture)) {
        fprintf(
            stderr,
            "thufur_metal draw_depth_reject target=%u size=%ux%u depth=%u size=%ux%u enabled=%u write=%u\n",
            s->primary.surface, s->target.width, s->target.height, attachment,
            s->ds.width, s->ds.height, s->depth->depth_enable,
            s->depth->depth_write);
        return -1;
    }
    if (!(s->empty && attachment == UINT32_MAX) &&
        ((s->depth->depth_enable && !s->ds.depthTexture && !s->ds.depth) ||
         ((s->depth->stencil_enable || s->depth->two_sided) &&
          s->ds.format != 9 && s->ds.format != 10 && s->ds.format != 61 &&
          s->ds.format != 80))) {
        return -1;
    }
    if (s->ds && MAX(1u, s->ds.samples) != s->samples) {
        return -1;
    }

    if (s->ds.format == 10) {
        s->normalizedDepth = *s->depth;
        thufur_depth15_state((uint32_t *)&s->normalizedDepth);
        s->depth = &s->normalizedDepth;
    }

    if (s->ds && s->depth->depth_enable) {
        memcpy(s->depth_bias, s->depth->depth_bias, sizeof(s->depth_bias));
    }
    /* DX bias counts minimum resolvable differences. Metal applies the same
     * rule natively to UNORM16 and float depth; UNORM formats in float
     * storage bias by their own step, 1 / (2^n - 1), in the shader. */
    if (s->ds && s->depth->depth_enable &&
        (s->raster->depth_bias || s->raster->depth_bias_slope != 0)) {
        if (s->ds.depthTexture.pixelFormat == MTLPixelFormatDepth16Unorm ||
            s->ds.format == 61 || s->ds.format == 76) {
            s->nativeBias[0] = s->raster->depth_bias;
            s->nativeBias[1] = s->raster->depth_bias_slope;
            s->nativeBias[2] = s->raster->depth_bias_clamp;
        } else if (foldedBias) {
            s->depthOffset = s->raster->depth_bias /
                             (s->ds.format == 10 ? 32767.0f : 16777215.0f) /
                             (s->far - s->near);
            s->nativeBias[1] = s->raster->depth_bias_slope;
        } else if (s->ds.depthTexture.pixelFormat ==
                   MTLPixelFormatDepth32Float) {
            s->depth_bias[0] = s->raster->depth_bias_slope;
            s->depth_bias[1] = s->raster->depth_bias /
                               (s->ds.format == 10 ? 32767.0f : 16777215.0f);
            s->biasClamp = s->raster->depth_bias_clamp;
        } else {
            return -1;
        }
    }
    s->biased = s->depth_bias[0] != 0 || s->depth_bias[1] != 0;
    /* A sampling copy holds depth alone, and stencil is sampled from its own
     * texture, so a draw that only tests or writes stencil keeps the copy. */
    if (s->ds.depthTexture && s->depth->depth_enable && s->depth->depth_write) {
        depth_written(s->ds);
    }
    s->polygonSlope = s->depth_bias[0] != 0 &&
                      (s->raster->fill_mode[0] || s->raster->fill_mode[1]);
    uint32_t samplerTypes = 0, vertexTypes = 0, comparisons = 0;
    s->samplerMask =
        s->ps->samplerMask | (s->vs->samplerMask << THUFUR_VERTEX_SAMPLER);
    for (unsigned i = 0; i < THUFUR_SAMPLERS; i++) {
        s->bindings[i] = s->draw->textures[i];
        if (s->bindings[i] == UINT32_MAX && !(s->samplerMask & (1u << i))) {
            continue;
        }
        MetalSurface *image = surface_at(s->r, s->bindings[i]);
        BOOL stencil =
            (s->plan.samplers[i].view_format == 63 && image.format == 61) ||
            (s->plan.samplers[i].view_format == 82 && image.format == 80);
        if (stencil &&
            sampled_target(s, i, attachment, s->raster->depth_face,
                           s->raster->depth_level, s->raster->depth_layers) &&
            (s->depth->stencil_enable || s->depth->two_sided) &&
            s->depth->write_mask) {
            return -1;
        }
        uint32_t rawSamplers =
            s->ps->rawSamplers | (s->vs->rawSamplers << THUFUR_VERTEX_SAMPLER);
        if (s->bindings[i] != UINT32_MAX && (rawSamplers & (1u << i)) &&
            !image.depthTexture) {
            return -1;
        }
        for (unsigned j = 0;
             s->mrt && s->bindings[i] != UINT32_MAX && j < THUFUR_COLOR_TARGETS;
             j++) {
            if (sampled_target(s, i, s->colors[j].surface, s->colors[j].face,
                               s->colors[j].level, s->colors[j].layers)) {
                return -1;
            }
        }
        if (s->bindings[i] != UINT32_MAX &&
            (s->bindings[i] >= IMAGE_IDS ||
             sampled_target(s, i, s->primary.surface, s->primary.face,
                            s->primary.level, s->layers) ||
             image.samples > 1 ||
             (!sample_texture(image) && !image.depthPrepared &&
              !(stencil && image.stencilTexture)))) {
            fprintf(
                stderr,
                "thufur_metal draw_texture_reject target=%u sampler=%u surface=%u shader_mask=0x%x\n",
                s->primary.surface, i, s->bindings[i], s->ps->samplerMask);
            return -1;
        }
        if (image.kind == THUFUR_TEXTURE_CUBE &&
            (i < THUFUR_PIXEL_SAMPLERS ? s->ps->interface.major
                                       : s->vs->interface.major) < 4) {
            /* Legacy cube faces ignore guest addressing. */
            s->plan.samplers[i].u = s->plan.samplers[i].v =
                s->plan.samplers[i].w = 3;
        }
        if (image.depthPrepared && !stencil) {
            if (attachment == s->bindings[i] && s->depth->depth_enable &&
                s->depth->depth_write) {
                return -1;
            }
            uint32_t value = (s->plan.samplers[i].border >> 16) & 255;
            s->plan.samplers[i].border = 0xff000000 | value * 0x10101;
        }
        if (!stencil && (s->samplerMask & ~rawSamplers & (1u << i)) &&
            image.depthCompare) {
            comparisons |= 1u << i;
        }
        if (s->ps->samplerMask & (1u << i)) {
            if (s->bindings[i] != UINT32_MAX &&
                thufur_sampler_srgb(&s->plan.samplers[i]) &&
                !thufur_srgb_unit(image.format)) {
                return -1;
            }
            unsigned kind =
                s->bindings[i] == UINT32_MAX || s->ps->interface.major >= 4
                    ? (s->ps->declaredTypes >> (2 * i)) & 3
                    : image.kind - 2;
            samplerTypes |= kind << (2 * i);
        }
        if (i < THUFUR_PIXEL_SAMPLERS) {
            s->normalMask |= (image.format == 29) << i;
        }
    }
    for (unsigned i = 0; i < THUFUR_VERTEX_SAMPLERS; i++) {
        if (!(s->vs->samplerMask & (1u << i))) {
            continue;
        }
        unsigned unit = THUFUR_VERTEX_SAMPLER + i;
        MetalSurface *image = surface_at(s->r, s->bindings[unit]);
        if (image && thufur_sampler_srgb(&s->plan.samplers[unit]) &&
            !thufur_srgb_unit(image.format)) {
            return -1;
        }
        unsigned kind = image && s->vs->interface.major < 4
                            ? image.kind - 2
                            : (s->vs->declaredTypes >> (2 * i)) & 3;
        vertexTypes |= kind << (2 * i);
    }
    s->vs = shader_samplers(s->r, s->draw->vertex_shader, 0, vertexTypes);
    s->ps = shader_samplers(s->r, s->draw->pixel_shader, 1, samplerTypes);
    if (!s->vs || !s->ps || s->ps->samplerTypes != samplerTypes) {
        return -1;
    }
    // Validate current bindings before any cached pipeline can be
    // reused.
    if (!thufur_shader_link(&(s->gs ?: s->domain ?: s->vs)->interface, &s->ps->interface,
                            comparisons & 0xffff)) {
        return -4;
    }
    if (s->gs && s->gs->viewportOutput && s->raster->viewport_count) {
        s->normalizedRaster = *s->raster;
        uint32_t end[2] = {0};
        for (unsigned v = 0; v < s->raster->viewport_count; v++) {
            for (unsigned axis = 0; axis < 2; axis++) {
                end[axis] = MAX(
                    end[axis],
                    (uint32_t)MAX(0.0, ceil(s->raster->viewports[v][axis] +
                                            s->raster->viewports[v][axis + 2] -
                                            0.5)));
            }
        }
        s->normalizedRaster.x = s->normalizedRaster.y = 0;
        s->normalizedRaster.width =
            MIN(end[0],
                s->uavOnly ? THUFUR_VIEWPORT_MAX : THUFUR_TEXTURE_DIMENSION);
        s->normalizedRaster.height =
            MIN(end[1],
                s->uavOnly ? THUFUR_VIEWPORT_MAX : THUFUR_TEXTURE_DIMENSION);
        s->raster = &s->normalizedRaster;
        s->empty = !end[0] || !end[1];
    }
    s->width = s->raster->width;
    s->height = s->raster->height;
    uint32_t x = s->raster->x, y = s->raster->y;
    uint32_t limit =
        s->uavOnly ? THUFUR_VIEWPORT_MAX : THUFUR_TEXTURE_DIMENSION;
    if ((uint64_t)x + s->width > limit || (uint64_t)y + s->height > limit) {
        return -1;
    }
    BOOL mrt = s->mrt && !s->colorless;
    s->targetWidth = s->uavOnly ? MAX(1u, x + s->width)
                     : mrt      ? s->targets.width
                                : s->target.width;
    s->targetHeight = s->uavOnly ? MAX(1u, y + s->height)
                      : mrt      ? s->targets.height
                                 : s->target.height;
    /* A depth buffer smaller than the color target limits drawing to the
     * area both cover, as OpenGL and VMware's device do: Mesa binds them
     * so. D3D12's targets of different sizes draw within the smallest. */
    s->clamped =
        (mrt && s->targets.mismatched) ||
        (s->ds.depthTexture && !s->uavOnly &&
         (s->ds.width < s->targetWidth || s->ds.height < s->targetHeight));
    if (s->clamped && s->ds.depthTexture) {
        s->targetWidth = MIN(s->targetWidth, s->ds.width);
        s->targetHeight = MIN(s->targetHeight, s->ds.height);
    }
    // Attachment bounds clip coverage without changing the viewport.
    s->bounds = (MTLScissorRect){
        MIN(x, s->targetWidth), MIN(y, s->targetHeight),
        MIN((uint64_t)x + s->width, s->targetWidth) - MIN(x, s->targetWidth),
        MIN((uint64_t)y + s->height, s->targetHeight) -
            MIN(y, s->targetHeight)};
    if (s->raster->scissor_enabled && !(s->gs && s->gs->viewportOutput)) {
        const uint32_t *scissor = s->raster->scissor;
        NSUInteger endX = MIN(s->bounds.x + s->bounds.width,
                              (uint64_t)scissor[0] + scissor[2]),
                   endY = MIN(s->bounds.y + s->bounds.height,
                              (uint64_t)scissor[1] + scissor[3]);
        s->bounds.x = MIN(MAX(s->bounds.x, scissor[0]), endX);
        s->bounds.y = MIN(MAX(s->bounds.y, scissor[1]), endY);
        s->bounds.width = endX - s->bounds.x;
        s->bounds.height = endY - s->bounds.y;
    }
    /* A guest's pipeline key leaves out the viewport, scissor and depth
     * bounds, so the draws of one slot may or may not cover pixels: its
     * preparation builds what a covering draw needs, and a draw that covers
     * none asks for nothing more. */
    s->empty =
        (s->empty || !s->bounds.width || !s->bounds.height) && !s->r->preparing;
    if (s->empty &&
        (!s->expansion || (s->fetch && !s->gs && !s->expansion->capture))) {
        if (!s->r->selectedPreparation &&
            !pipeline(
                s->r, s->gs ?: s->vs, s->ps, s->blend,
                s->target.format != 1 && s->target.format != 4, s->colorFormat,
                s->componentType, s->colorless ? s->ds : nil,
                s->fetch ? 2 : s->raster->flat, s->blendMode, s->raster->flat,
                NO, s->samples, s->mrt ? &s->targets : NULL, s->supersample,
                (s->gs ?: s->vs)->layerOutput ? 3 : 0)) {
            return -4;
        }
        s->r->draws++;
        s->r->accepted++;
        return 0;
    }
    return 0;
}
