#include "draw-internal.h"

int draw_prepare_textures(MetalDraw *s)
{
    for (unsigned i = 0; i < THUFUR_PIXEL_SAMPLERS; i++) {
        if (!(s->ps->samplerMask & (1u << i))) {
            continue;
        }
        s->pixelImages[i] =
            s->bindings[i] == UINT32_MAX
                ? unbound_texture(s->r,
                                  2 + ((s->ps->declaredTypes >> (2 * i)) & 3),
                                  (s->ps->samplerReturns >> (2 * i)) & 3)
                : surface_at(s->r, s->bindings[i]);
        if (!s->pixelImages[i]) {
            return -3;
        }
    }
    const ThufurSamplerState *samplers = s->plan.samplers;
    for (unsigned i = 0; i < THUFUR_SAMPLERS; i++) {
        if (s->bindings[i] == UINT32_MAX || !(s->samplerMask & (1u << i))) {
            continue;
        }
        MetalSurface *image = surface_at(s->r, s->bindings[i]);
        if (image && thufur_sampler_srgb(&samplers[i])) {
            BOOL shared = NO;
            for (unsigned other = 0; other < i; other++) {
                shared |= (s->samplerMask & (1u << other)) &&
                          s->bindings[other] == s->bindings[i] &&
                          thufur_sampler_srgb(&samplers[other]);
            }
            /* Compatible sRGB views share current storage, including
             * GPU writes, without changing the resource's format. */
            if (!shared) {
                int status = prepare_srgb(s->r, image);
                if (status) {
                    return status;
                }
            }
        }
        if (image && samplers[i].border &&
            (samplers[i].u == 4 || samplers[i].v == 4 || samplers[i].w == 4)) {
            int status = prepare_border(s->r, surface_at(s->r, s->bindings[i]));
            if (status) {
                return status;
            }
        }
    }
    for (unsigned i = 0; i < THUFUR_PIXEL_SAMPLERS; i++) {
        if (s->ps->samplerMask & (1u << i)) {
            s->pixelImages[i] = sampling_view(
                s->pixelImages[i], 2 + ((s->ps->samplerTypes >> (2 * i)) & 3),
                samplers[i].view, samplers[i].view_format);
            if (!s->pixelImages[i] ||
                thufur_texel_type(s->pixelImages[i].format) !=
                    ((s->ps->samplerReturns >> (2 * i)) & 3)) {
                return -1;
            }
        }
    }
    return 0;
}

int draw_pack_parameters(MetalDraw *s)
{
    const ThufurSamplerState *samplers = s->plan.samplers;
    const ThufurRasterState *raster = s->raster;
    ThufurFragmentInput input = {
        .samplers = samplers,
        .blend = s->blend,
        .alpha_test = s->draw->alpha_test,
        .fog = raster->fog,
        .fog_formula = &raster->fog_formula,
        .blend_color = raster->blend_color,
        .scissor = raster->scissor_enabled && !s->vs->viewportOutput
                       ? raster->scissor
                       : NULL,
        .colors = s->mrt ? s->colors : NULL,
        .near = s->near,
        .far = s->far,
        .depth_bias = {s->depth_bias[0], s->depth_bias[1]},
        .bias_clamp = s->biasClamp,
        .target_format = s->target.format,
        .target_width = s->targetWidth,
        .target_height = s->targetHeight,
        .samples = s->rasterSamples,
        .sample_mask = raster->sample_mask,
        .alpha_to_coverage = raster->alpha_to_coverage,
        .primitive_period = raster->primitive_period,
        .dither_scale = s->ditherScale,
        .normal_mask = s->normalMask,
        .biased = s->biased,
        .clip_disabled = raster->clip_disabled,
        .uav_only = s->uavOnly,
        .sample_state_set = raster->sample_state_set,
        .antialias = s->antialias,
        .primitive_output = s->vs->primitiveOutput,
        .fetch = s->fetch != NULL,
        .capture = s->capture,
        .output_srgb = s->outputSrgb,
        .manual_srgb = s->manualSrgb,
        .dither = s->draw->dither,
        /* A pixel left without color is discarded (draw_conditional_passes). */
        .uncolored_discard = s->ps->conditionalColor && !s->mrt &&
                             !s->colorless && !s->capture &&
                             !draw_conditional_passes(s),
        .split_samples = s->rasterSamples != s->samples,
    };
    for (unsigned i = 0; i < THUFUR_PIXEL_SAMPLERS; i++) {
        MetalSurface *image = s->pixelImages[i];
        if (!image && s->bindings[i] == UINT32_MAX) {
            continue;
        }
        input.images[i] = (ThufurFragmentImage){
            .format = image.format,
            .levels = (uint32_t)sample_texture(image).mipmapLevelCount,
            .depth_compare = surface_at(s->r, s->bindings[i]).depthCompare,
            .bound = s->bindings[i] != UINT32_MAX,
        };
    }
    for (unsigned i = 0; s->mrt && i < THUFUR_COLOR_TARGETS; i++) {
        input.views[i] = s->targets.views[i].format;
    }
    if (!thufur_fragment_params(&input, &s->params)) {
        return -1;
    }

    for (unsigned i = 0; i < THUFUR_PIXEL_SAMPLERS; i++) {
        if (s->ps->samplerMask & (1u << i)) {
            unsigned min = samplers[i].min;
            id<MTLSamplerState> sampler =
                sampler_state(s->r, min, samplers[i].mag, samplers[i].u,
                              samplers[i].v, samplers[i].w, samplers[i].mip,
                              min == 3 ? samplers[i].anisotropy : 1,
                              s->params.samplerState[i][0], samplers[i].min_lod,
                              samplers[i].max_lod, 0, 0);
            if (!sampler) {
                return -3;
            }
            MetalSurface *image = s->pixelImages[i];
            id<MTLTexture> sampled = s->bindings[i] != UINT32_MAX &&
                                             thufur_sampler_srgb(&samplers[i])
                                         ? image.srgbTexture
                                         : sample_texture(image);
            s->pixelSamples[i] = sampled;
            s->pixelCoverage[i] = image.borderMask ?: sample_texture(image);
            s->pixelSamplers[i] = sampler;
        }
    }
    return 0;
}
