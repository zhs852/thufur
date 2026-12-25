#ifndef THUFUR_METAL_DRAW_PRIVATE_H
#define THUFUR_METAL_DRAW_PRIVATE_H
#include "internal.h"
#include "thufur/draw.h"
#include "thufur/pixels.h"
#include "thufur/device.h"
#include "thufur/tessellation.h"

enum {
    METAL_GEOMETRY_SPLIT = 2,
    METAL_DRAW_VALUES = 1024,
};

typedef struct MetalPrimitiveInput {
    id<MTLBuffer> vertices, ids, arguments;
    uint32_t count, width; /* count bounds the arguments' vertex count. */
} MetalPrimitiveInput;

typedef struct MetalPullLayout {
    struct {
        uint64_t address;
        ThufurVertexPullFormat format;
        uint32_t offset, stride, bytes, instance, minimum;
    } elements[THUFUR_ATTRIBUTES];
    uint32_t count, topology, base_instance;
} MetalPullLayout;

typedef struct MetalFetchSpan {
    uint32_t first, count, instance, index_offset, index_width, base_vertex;
    uint32_t step, width, assembled, auto_offset, auto_stride, instances,
        index_bytes, index_base;
} MetalFetchSpan;
typedef struct MetalIndirectHeader {
    uint32_t arguments[5], primitives, topology, width, references, indexed,
        padding[2];
} MetalIndirectHeader;
typedef struct MetalIndirectState {
    MetalIndirectHeader header;
    /* indirect.metal's IndirectDrawState, its strip assemble.metal's
     * FetchStrip. */
    uint32_t history[16], run, primitives, center, cursor;
} MetalIndirectState;
_Static_assert(sizeof(MetalIndirectState) == 128, "GPU indirect state layout");
typedef struct MetalFetch {
    ThufurVertexSlice slice;
    /* The slice's counts, which a pixel shader reads, and the size of the
     * buffer that holds them with the indices assembly writes. Only a slice
     * with a GPU stage before its raster pass has the buffer (fetch_storage);
     * any other gives its pass the counts inline. */
    uint32_t counts[4];
    size_t bytes;
    id<MTLBuffer> state, indices, arguments, params;
    MetalPullLayout layout;
    __strong id<MTLBuffer> buffers[THUFUR_ATTRIBUTES];
    id<MTLBuffer> index;
    __strong MetalIndirectDraw *indirect;
    uint32_t last, stateOffset, indexOffset;
    /* Every slice of an in-range indexed list reads the guest indices. */
    BOOL direct; /* Guest topology and indices without assembly. */
    void (^assemble)(id<MTLComputeCommandEncoder>);
} MetalFetch;
typedef int (^MetalFetchDraw)(const ThufurGeometryDraw *, MetalFetch *);
int query_statistics_geometry(MetalContext *, const ThufurGeometryDraw *,
                              const MetalFetch *, MetalShader *,
                              const ThufurRasterState *,
                              id<MTLComputeCommandEncoder>, id<MTLBuffer>,
                              id<MTLBuffer>, const ThufurExpansionPlan *,
                              uint32_t, BOOL, BOOL, BOOL, id<MTLBuffer>);
int fetch_draw(MetalContext *, const ThufurGeometryDraw *, MetalFetchDraw);
int fetch_storage(MetalContext *, MetalFetch *);

/* One draw owns normalized descriptors and packed storage through preparation.
 * Deferred encoding snapshots every borrowed input it uses. */
typedef struct MetalDraw {
    MetalContext *r;
    /* The caller's record, borrowed through preparation. Its raster state,
     * depth and stencil state and blend equation are read through the
     * pointers below, which admission may turn to a normalized copy. */
    const ThufurDraw *draw;
    const ThufurRasterState *raster;
    const ThufurDepthStencilState *depth;
    const uint32_t *blend;
    const ThufurGeometryDraw *expansion;
    MetalFetch *fetch;
    /* All that encoding reads of expansion, so a deferred draw copies less. */
    const ThufurVertexFetch *vertices;
    uint32_t topology;

    ThufurDrawPlan plan;
    uint32_t normalizedBlend[THUFUR_BLEND_COUNT];
    /* The color image drawn to: the record's, or the first bound of several.
     */
    struct {
        uint32_t surface, face, level;
    } primary;
    uint32_t vertexCount; /* The record's, or what legacy expansion emits. */
    ThufurRasterState normalizedRaster, expandedRaster;
    ThufurLineState normalizedLines;
    ThufurDepthStencilState normalizedDepth;
    ThufurPointState expandedPoints;
    NSMutableData *expandedMarkers;
    const ThufurColorTarget *colors;
    const uint8_t *primitives;
    const float (*point_coordinates)[4];
    double near, far;
    BOOL empty, unbound, mrt, colorless, uavOnly, clamped, dualSource,
        supersample, antialias, splitForced;
    /* Forced samples without targets: per-pixel coverage, which passes over
     * each set record, then commit. */
    id<MTLBuffer> split;
    uint32_t splitPass, splitSets;
    /* Forced samples on a single-sample target, which a capture takes. */
    uint32_t forcedCapture;
    /* Its logic operation, one past, when that ignores primitive order. */
    uint32_t forcedLogic;
    BOOL outputSrgb, manualSrgb, srgb, capture, biased, polygonSlope;
    BOOL shaderDepth, retained, inlineAttributes, pulled;
    MetalTargets targets;
    MetalSurface *target, *ds;
    MetalShader *vs, *ps, *gs, *hull, *domain;
    MetalDXTable *__strong dxTables[5];
    MetalDXTable *__strong memoryTables[5];
    NSData *__strong classes[3];
    uint32_t samples;       /* Of one pass. */
    uint32_t rasterSamples; /* What shaders see. */
    uint32_t componentType, layers, ditherScale, blendMode;
    MTLPixelFormat colorFormat;
    const uint32_t *vi, *pi;
    float depth_bias[2], biasClamp, nativeBias[3], depthOffset;
    uint32_t bindings[THUFUR_SAMPLERS], normalMask, samplerMask;
    uint32_t width, height, targetWidth, targetHeight;
    MTLScissorRect bounds;
    MetalSurface *__strong pixelImages[THUFUR_PIXEL_SAMPLERS];

    size_t packedBytes;
    NSMutableData *packed;
    /* Each holds METAL_DRAW_VALUES floats on draw_impl's stack. */
    float *smallAttributes, *vu, *pu, clip[4];
    const float *values;
    MetalGeometry geometry;
    MetalColorCapture captured;
    MetalVertexTextures vertexTextures;
    id<MTLBuffer> attributes, statistics;
    id<MTLDepthStencilState> native, pointDepth, backDepth;
    MetalPipeline *program, *noColorProgram;
    MetalPipeline *topologyPrograms[3], *topologyNoColor[3], *topologyEarly[3];
    __strong id<MTLTexture> colorTextures[THUFUR_COLOR_TARGETS];
    ThufurFragmentParams params;
    NSData *shaderAccesses;
    BOOL shaderWrites;
    BOOL earlyReplay;
    __strong id<MTLTexture> pixelSamples[16], pixelCoverage[16];
    __strong id<MTLSamplerState> pixelSamplers[16];
} MetalDraw;

BOOL draw_uses_pulling(const MetalDraw *);
BOOL conditional_passes(MetalContext *, MetalShader *ps,
                        const ThufurDepthStencilState *);
BOOL draw_conditional_passes(const MetalDraw *);
BOOL rasterizes_lines(MetalShader *gs, MetalShader *hull, uint32_t topology);
BOOL draw_rasterizes_lines(const MetalDraw *);
BOOL draw_legacy_expansion(const MetalDraw *);
int draw_prepare_programs(MetalDraw *, uint32_t width, BOOL mixed);
int draw_prepare_pipeline(MetalDraw *);

int prepare_tessellation(MetalDraw *, BOOL legacy);
int prepare_expansion(MetalContext *, MetalShader *, MetalShader *,
                      const ThufurGeometryDraw *, MetalFetch *,
                      const ThufurRasterState *, BOOL, const float *, size_t,
                      const float *, const MetalVertexTextures *,
                      const float[4], uint32_t, BOOL, MetalGeometry *,
                      const MetalPrimitiveInput *);
int dx_prepare_bindings(MetalDraw *);
int sm5_prepare_graphics(MetalDraw *);
void dx_use_bindings(id<MTLRenderCommandEncoder>, NSArray<id<MTLResource>> *);
void dx_use_writes(id<MTLRenderCommandEncoder>, NSArray<id<MTLResource>> *);
int sm5_order_graphics(MetalDraw *);

typedef struct MetalDrawPass {
    MetalColorCapture captured;
    id<MTLRenderCommandEncoder> render;
    id<MTLCommandBuffer> command;
    BOOL grouped;
    BOOL deferred;
    uint64_t visibilityOffset;
    BOOL visibility;
} MetalDrawPass;

int draw_prepare(MetalDraw *);
int draw_admit(MetalDraw *);
int draw_prepare_textures(MetalDraw *);
int draw_prepare_vertices(MetalDraw *);
int draw_prepare_fetch(MetalDraw *);
int draw_prepare_pass(MetalDraw *);
int draw_pack_parameters(MetalDraw *);
int draw_begin_pass(MetalDraw *, MetalDrawPass *);
int draw_end_pass(MetalDraw *, MetalDrawPass *, int);
int draw_encode(MetalDraw *);
BOOL draw_ready(const MetalDraw *);
#endif
