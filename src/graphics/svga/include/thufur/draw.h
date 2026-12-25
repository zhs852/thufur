#ifndef THUFUR_DRAW_H
#define THUFUR_DRAW_H
#include <stdbool.h>
#include "thufur/svga3d/renderer.h"
#include "thufur/svga3d/targets.h"
#include "thufur/shader.h"

/* The most vertices a draw plan admits. */
#define THUFUR_DRAW_VERTICES (65535 * 6)

bool thufur_sampler_valid(const ThufurSamplerState *);
/* The state as a draw applies it: MIN NONE takes MAG and drops mip
 * sampling, and only an anisotropic MIN keeps an anisotropy, of at least 1. */
ThufurSamplerState thufur_sampler_effective(ThufurSamplerState);
/* Whether a sampled view covers the layers from `face` of mip `level` that a
 * draw writes; an unset view covers the whole resource, a volume view every
 * slice of its mips. */
bool thufur_texture_view_overlaps(ThufurTextureView view, uint32_t face,
                                  uint32_t level, uint32_t layers, bool volume);

typedef struct ThufurDrawRequest {
    uint32_t count, attribute_count, constant_count[2], constants_present[2];
    uint32_t dither, scissor, cull, winding;
    uint32_t depth_range_set, output_srgb, booleans[2], flat, last_pixel;
    uint32_t fill_mode[2];
    const float *attributes;
    const uint32_t *slots, *blend, *alpha, *depth;
    const ThufurSamplerState *samplers;
    const ThufurPointState *points;
    const uint8_t *markers;
    const float (*coordinates)[4];
    const float *depth_range, *fog;
    const ThufurFogDraw *fog_formula;
    const float (*clip_planes)[4];
    uint32_t fixed_vertex, clip_disabled, alpha_to_coverage, gpu_inputs;
} ThufurDrawRequest;
typedef struct ThufurDrawPlan {
    ThufurSamplerState samplers[THUFUR_SAMPLERS];
    double near, far;
    uint32_t endpoints;
} ThufurDrawPlan;
/* All pointed-to arrays are initialized, aligned and live for this call;
 * output is writable and disjoint. Failure preserves output. */
bool thufur_draw_plan(const ThufurDrawRequest *, ThufurDrawPlan *);
/* In-place native equivalent of validated one-bit stencil state. */
void thufur_depth15_state(uint32_t state[18]);

/* Whether the views can bind together: write masks name RGBA channels, an
 * absent view sets nothing else, and no two views share a layer of a mip. */
bool thufur_color_targets_valid(
    const ThufurColorTarget colors[THUFUR_COLOR_TARGETS]);
uint32_t thufur_color_write_mask(uint32_t format, uint32_t mask);

/* The shader library's MetalFragmentParams. */
typedef struct ThufurFragmentParams {
    float values[16];
    uint32_t blend[8];
    float color[4];
    float lodBias[16];
    uint32_t samplerState[16][4];
    uint32_t addressW[16];
    float borderColor[16][4];
    float fogColor[4];
    float fogParams[4];
    float fogMatrix[4][4];
    float depthBias[4];
    float line[4], lineState[4], lineSegment[4];
    uint32_t bound[4];
    uint32_t shadow[16]; /* min filter | anisotropy << 8 | D32 encoding << 16 */
    float lodClamp[16][2];
    uint32_t bufferElements[16];
    float targets[THUFUR_COLOR_TARGETS][4]; /* sRGB, RGB/green dither
                                                scale, blend enable. */
    uint32_t multisample[2]; /* sample mask, antialiasing enable */
    float sampleDepth[2];    /* clip Z/W to viewport depth */
    float depthClamp[4];     /* Generated fragment depth bounds; ZW padding. */
    /* Sample count, alpha-to-coverage enable, also at one sample, whether a
     * pass rasterizes only a set of them. */
    uint32_t coverage[4];
    /* Call's first expanded slot, slots per primitive, primitives per
     * instance; DX primitive IDs only. */
    uint32_t primitive[4];
    /* Float offsets; record stride, first vertex, primitive width and clip W.
     */
    uint32_t spillOffsets[2][4], spillLayout[4];
    /* Per-view RGB and alpha blend: source, destination, equation. */
    uint32_t targetBlend[THUFUR_COLOR_TARGETS][4];
    uint32_t targetAlphaBlend[THUFUR_COLOR_TARGETS][4];
    /* Past what shaders read: each capture's logic operation. */
    uint32_t logic[THUFUR_COLOR_TARGETS];
} ThufurFragmentParams;
/* What a draw samples through a pixel sampler: its view's format and mip
 * levels, zero without one, and the bound surface's depth comparison, 2 for
 * encoded 32-bit depth. */
typedef struct ThufurFragmentImage {
    uint32_t format, levels, depth_compare;
    bool bound;
} ThufurFragmentImage;
/* A draw's state as its fragment parameters take it. A null blend_color
 * takes the blend state's color, a null scissor leaves it off and null colors
 * packs one target; views holds the formats of colors' views, zero where
 * none is bound. */
typedef struct ThufurFragmentInput {
    const ThufurSamplerState *samplers;
    const uint32_t *blend, *alpha_test;
    const float *fog;
    const ThufurFogDraw *fog_formula;
    const float *blend_color;
    const uint32_t *scissor;
    const ThufurColorTarget *colors;
    ThufurFragmentImage images[THUFUR_PIXEL_SAMPLERS];
    uint32_t views[THUFUR_COLOR_TARGETS];
    double near, far;
    float depth_bias[2], bias_clamp;
    uint32_t target_format, target_width, target_height, samples, sample_mask;
    uint32_t alpha_to_coverage, primitive_period, dither_scale, normal_mask;
    bool biased, clip_disabled, uav_only, sample_state_set, antialias;
    bool primitive_output, fetch, capture, output_srgb, manual_srgb, dither;
    bool uncolored_discard, split_samples;
} ThufurFragmentInput;
/* Packs what a draw's state sets into output, leaving the rest. All
 * pointed-to arrays are initialized and live for this call. */
bool thufur_fragment_params(const ThufurFragmentInput *,
                            ThufurFragmentParams *output);

/* Validates a draw and plans its sampling and depth range. gpu_inputs is set
 * when the GPU fetches the vertices, so the draw lends no attributes. */
static inline bool thufur_draw_prepare(const ThufurDraw *draw,
                                       uint32_t gpu_inputs,
                                       ThufurDrawPlan *plan)
{
    const ThufurRasterState *raster = &draw->raster;
    if (raster->sample_state_set > 1 || raster->multisample_antialias > 1 ||
        (raster->lines && !thufur_line_state_valid(*raster->lines)) ||
        (raster->polygon_points &&
         !thufur_point_state_valid(raster->polygon_points))) {
        return false;
    }
    ThufurDrawRequest request = {
        .count = draw->vertex_count,
        .attribute_count = draw->attribute_count,
        .constant_count = {draw->vertex_constant_count,
                           draw->pixel_constant_count},
        .constants_present = {!!draw->vertex_constants,
                              !!draw->pixel_constants},
        .dither = draw->dither,
        .scissor = raster->scissor_enabled,
        .cull = raster->cull_face,
        .winding = raster->front_winding,
        .depth_range_set = raster->depth_range_set,
        .output_srgb = raster->output_srgb,
        .booleans = {raster->vertex_booleans, raster->pixel_booleans},
        .flat = raster->flat,
        .fixed_vertex = raster->fixed_vertex,
        .clip_disabled = raster->clip_disabled,
        .alpha_to_coverage = raster->alpha_to_coverage,
        .gpu_inputs = gpu_inputs,
        .last_pixel = raster->last_pixel,
        .fill_mode = {raster->fill_mode[0], raster->fill_mode[1]},
        .attributes = draw->attributes,
        .slots = draw->slots,
        .blend = draw->blend,
        .alpha = draw->alpha_test,
        .depth = &draw->depth_stencil.depth_enable,
        .samplers = draw->samplers,
        .points = raster->points ? raster->points : raster->polygon_points,
        .markers = raster->primitive_types,
        .coordinates = raster->point_coordinates,
        .depth_range = raster->depth_range,
        .fog = raster->fog,
        .fog_formula = &raster->fog_formula,
        .clip_planes = raster->clip_planes,
    };
    return thufur_draw_plan(&request, plan);
}

#endif
