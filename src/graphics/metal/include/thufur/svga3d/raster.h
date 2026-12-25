#ifndef THUFUR_SVGA3D_RASTER_H
#define THUFUR_SVGA3D_RASTER_H
#include <stdint.h>
#include "thufur/device.h"
struct ThufurPointState;
struct ThufurColorTarget;

enum {
    THUFUR_PRIMITIVE_TRIANGLE,
    THUFUR_PRIMITIVE_POINT,
    THUFUR_PRIMITIVE_LINE,
    THUFUR_PRIMITIVE_LINE_CONTINUE,
};

enum ThufurFillMode { THUFUR_FILL_SOLID, THUFUR_FILL_LINE, THUFUR_FILL_POINT };

/* A draw's viewport and rasterizer state, with the fixed-function vertex
 * state that rides the rasterizer: fog, clip planes, coordinate wrapping. */
typedef struct ThufurRasterState {
    /* Empty viewports produce no fragments. */
    uint32_t x, y, width, height; /* Top-left viewport within the target. */
    uint32_t depth_range_set;
    float depth_range[2]; /* Unset keeps [0, 1]. */
    uint32_t output_srgb; /* RGB conversion after linear blending; alpha is
                             linear. */
    uint32_t vertex_booleans, pixel_booleans;
    const uint32_t *vertex_integers, *pixel_integers; /* 16 uint4s or NULL. */
    uint32_t flat, last_pixel;
    const ThufurLineState *lines;
    uint32_t fill_mode[2]; /* Front/back: 0 solid, 1 line, 2 point; points/lines
                              ignore it. */
    /* SVGA3D FACE (none/front/back/both=1..4) and WINDING (CW/CCW=1..2). */
    uint32_t cull_face, front_winding;
    const uint8_t
        *primitive_types; /* count/3 kinds; NULL denotes all triangles.
                           * Lines use the first two vertices of each triplet;
                           * LINE resets stipple, LINE_CONTINUE retains it. */
    const float (
        *point_coordinates)[4]; /* count/3 window origin XY, size, sprite flag;
                                 * NULL uses interpolated coordinates. */
    const struct ThufurPointState
        *points; /* Expand independent points after VS. */
    const struct ThufurPointState
        *polygon_points; /* Polygon point size/sprites. */
    float fog[4];        /* RGB and enable for legacy post-shader vertex fog. */
    ThufurFogDraw fog_formula;
    const uint32_t *wrap; /* 16 pre-interpolation texture coordinate masks. */
    /* Clip-space equations; disabled planes are zero. */
    float clip_planes[6][4];
    uint32_t fixed_vertex; /* Fixed passthrough retains raw colors/fog. */
    /* NULL keeps the draw's single target. Otherwise THUFUR_COLOR_TARGETS
     * initialized views; view zero agrees with the draw's target, face and
     * level. */
    const struct ThufurColorTarget *colors;
    /* Unset keeps every sample and antialiasing. */
    uint32_t sample_state_set, sample_mask, multisample_antialias;
    uint32_t depth_face, depth_level; /* Selected depth/stencil subresource. */
    uint32_t depth_layers;            /* Zero retains one layer. */
    uint32_t clip_disabled;     /* Clamp depth and bypass user planes; XY stays
                                  bounded by the viewport. Zero enables clipping. */
    uint32_t alpha_to_coverage; /* Transparency AA: 0 normal, 1
                                   alpha-to-coverage, 2 supersampling. */
    uint32_t primitive_period; /* DX primitives per instance; zero otherwise. */
    /* DX only; NULL keeps the integer viewport and packed blend color.
     * The viewport is X, Y, width and height; x/y/width/height above hold the
     * pixel-center bounds it covers. */
    const float *viewport, *blend_color;
    uint32_t viewport_count, viewport_index;
    float viewports[16][6];
    /* The scissor every viewport shares: X, Y, width and height in top-left
     * target coordinates; empty and off-target rectangles are legal. A
     * geometry stage that selects a viewport takes that viewport's own
     * left, top, right and bottom from scissors instead. */
    uint32_t scissor_enabled, scissor[4];
    int32_t scissors[16][4];
    /* DX depth bias in minimum-resolvable units, slope scale and clamp;
     * triangles only, including wireframe. */
    float depth_bias;
    float depth_bias_slope, depth_bias_clamp;
    uint32_t forced_samples; /* DX: 0 ordinary; 1, 4, 8 or 16. */
} ThufurRasterState;
#endif
