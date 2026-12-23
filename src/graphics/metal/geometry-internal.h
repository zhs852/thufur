/* Draws and what runs beside them: geometry and its stages, captures,
 * queries, stream output and scanout. Part of internal.h,
 * which includes it after the context. */
#ifndef THUFUR_METAL_GEOMETRY_INTERNAL_H
#define THUFUR_METAL_GEOMETRY_INTERNAL_H

typedef struct MetalGeometry MetalGeometry;
typedef struct MetalVertexParams {
    float clip[4];
    uint32_t fixed, rasterSamples, rasterAntialias, layers;
} MetalVertexParams;

static inline uint32_t raster_layers(const ThufurRasterState *raster)
{
    for (unsigned i = 0; raster->colors && i < THUFUR_COLOR_TARGETS; i++) {
        if (raster->colors[i].surface != UINT32_MAX) {
            return MAX(1u, raster->colors[i].layers);
        }
    }
    return MAX(1u, raster->depth_layers);
}

typedef struct MetalVertexSampling {
    float sampling[4];
    uint32_t samplerState[4][4];
    float lodBias[4];
    uint32_t addressW[4];
    float borderColor[4][4];
    uint32_t bound[4];
    uint32_t shadow[4];
    float lodClamp[4][2];
    uint32_t bufferElements[4];
} MetalVertexSampling;
typedef struct MetalVertexTextures {
    MetalDXTable *__strong dxVertex, *__strong dxGeometry;
    MetalDXTable *__strong memoryVertex, *__strong memoryGeometry;
    NSData *__strong classesVertex, *__strong classesGeometry;
    MetalVertexSampling params;
    __strong id<MTLTexture> images[4], coverage[4];
    __strong id<MTLSamplerState> samplers[4];
} MetalVertexTextures;

typedef struct MetalPrimitive {
    MTLPrimitiveType type;
    uint32_t first, count, endpoint;
    id<MTLBuffer> outputs;
    id<MTLDepthStencilState> depth;
    MetalPipeline *program;
    MTLCullMode cull;
    MTLWinding winding;
    MTLTriangleFillMode fill;
    MTLScissorRect bounds;
    const float (*planes)[4];
} MetalPrimitive;
typedef int (^MetalPrimitiveDraw)(const MetalPrimitive *,
                                  const ThufurFragmentParams *);
typedef void (^MetalPrimitiveEncode)(id<MTLRenderCommandEncoder>,
                                     const MetalPrimitive *,
                                     const ThufurFragmentParams *);
typedef struct MetalColorCapture {
    __strong id<MTLBuffer> source;
    __strong id<MTLTexture> coverage, destination[THUFUR_COLOR_TARGETS];
    __strong id<MTLTexture> earlyCoverage;
    __strong MetalPipeline *earlyProgram;
    __strong id<MTLDepthStencilState> earlyDisabledDepth;
    uint64_t offsets[THUFUR_COLOR_TARGETS];
    uint32_t layout[8]; /* Width, height, samples, layers; target mask. */
    __strong id<MTLRenderPipelineState> program[THUFUR_COLOR_TARGETS];
    MetalSurface *__strong views[THUFUR_COLOR_TARGETS];
    __strong id<MTLCommandBuffer> command;
    /* Forced samples, which each primitive rasterizes in sets of at most
     * eight, recording per-pixel coverage in `split` before shading once. */
    __strong id<MTLBuffer> split;
    uint32_t forced;
    /* Sixteen forced samples under a logic operation that ignores order,
     * one past its number: groups of `slots` primitives share four passes,
     * each primitive's coverage in its own slot of a pixel, and apply the
     * operation atomically to `mirror`, the target's bytes, `rowBytes` a
     * row. `generation` names the group a slot holds. */
    uint32_t logic, slots, generation, writeMask, rowBytes;
    uint32_t format[2]; /* Channels and bytes a channel. */
    uint32_t channels[4];
    __strong id<MTLTexture> logicTarget;
    __strong id<MTLBuffer> mirror;
    uint64_t bytes;
    BOOL submitted, mrt, dual;
} MetalColorCapture;
int color_capture(MetalContext *, MetalSurface *, uint32_t mask,
                  const MetalTargets *, BOOL dual, BOOL early, uint32_t forced,
                  uint64_t staging, MetalColorCapture *);
int color_primitive(MetalContext *, MetalColorCapture *, MetalSurface *target,
                    MetalSurface *depth, const MetalPrimitive *,
                    const ThufurFragmentParams *, const float (*)[4],
                    MetalPrimitiveEncode);
int color_finish(MetalContext *, MetalColorCapture *, uint64_t staging);

int draw_primitives(uint32_t count, uint32_t stride, const ThufurRasterState *,
                    const float (*coordinates)[4],
                    id<MTLDepthStencilState> native,
                    id<MTLDepthStencilState> ordinary,
                    id<MTLDepthStencilState> back, BOOL twoSided,
                    ThufurFragmentParams *, MetalPipeline *program,
                    MetalPipeline *noColor, const float (*positions)[4],
                    double depthScale, const MetalGeometry *,
                    MTLScissorRect bounds, MetalPrimitiveDraw);
int query_select(void *, uint32_t);
id<MTLBuffer> query_statistics_buffer(MetalContext *);
int query_statistics_dispatch(MetalContext *, id<MTLComputeCommandEncoder>,
                              id<MTLBuffer>, const uint32_t *,
                              const uint32_t *);
int query_statistics_tessellation(MetalContext *, id<MTLComputeCommandEncoder>,
                                  id<MTLBuffer>, NSUInteger, uint32_t,
                                  uint32_t);
int query_read(void *, uint32_t, uint64_t *);
int query_prepare(MetalContext *, id<MTLBuffer> *);
size_t query_offset(MetalContext *);
int scanout_prepare(MetalContext *r);
int scanout_begin(void *, uint32_t sid, void *surface, bool alpha, bool ordered,
                  void (*done)(void *, bool), void *data);
void scanout_wait(void *);
int scanout_read(void *, void *surface, void *pixels, uint64_t bytes);
void geometry_copy(ThufurGeometryDraw *, const ThufurGeometryDraw *);
int stream_cached_buffer(void *, uint32_t, uint32_t, const void *, void **,
                         void **);
int draw_submit(void *, const ThufurDraw *, void (*)(void *), void *);
int sm5_counter_create(void *, uint32_t, void **);
void sm5_counter_release(void *);
int sm5_counter_reset(void *, void *, uint32_t);
int sm5_counter_read(void *, void *, uint32_t *);
int sm5_counter_copy(void *, void *, void *, uint32_t);
int renderer_draw(void *opaque, const ThufurDraw *draw);
struct MetalGeometry {
    __strong id<MTLBuffer> attributes, outputs, positions, arguments, raw,
        indices;
    uint32_t legacyCount;
    uint32_t primitiveWidth;
    __strong NSMutableData *coordinates, *polygonOffsets, *polygonCoordinates;
    __strong id<MTLBuffer> polygonOutputs;
    __strong id<MTLBuffer> lineOutputs;
    __strong NSMutableData *lineOffsets, *lineInfo;
    BOOL preflight, inlineAttributes;
    /* Private command, unless compute went into the open chunk. */
    id<MTLCommandBuffer> command;
    BOOL encoded;
    uint64_t stagingBytes;
    uint32_t argumentOffset, indexOffset;
};
id<MTLCommandBuffer> geometry_command(MetalContext *, MetalGeometry *, BOOL);
void geometry_encoded(MetalContext *, const MetalGeometry *);
int stream_buffer(void *, uint32_t, const void *, void **, void **);
int stream_replace_buffer(void *, void *, void **, void **);
void stream_release_buffer(void *, void *);
int stream_filled(void *, void *, uint64_t *, bool);
void *stream_context(void *, const ThufurStreamState *);
void stream_release_context(void *, void *);
int stream_state(void *, void *, ThufurStreamState *);
int stream_bind(void *, void *, const ThufurStreamTargets *, void *const[4]);
int stream_sync(void *);
int stream_copy_view(void *, void *, uint64_t, uint32_t, uint32_t, uint32_t,
                     uint32_t);
int stream_capture(MetalContext *, const ThufurGeometryDraw *,
                   id<MTLComputeCommandEncoder>, id<MTLBuffer>, id<MTLBuffer>,
                   uint32_t, uint32_t, uint32_t);
int geometry_draw(void *, const ThufurGeometryDraw *);
typedef struct MetalFetch MetalFetch;
int fetch_pull(MetalContext *, const ThufurGeometryDraw *, MetalFetch *,
               id<MTLComputeCommandEncoder>, id<MTLBuffer>, NSUInteger,
               id<MTLBuffer>, NSUInteger, uint32_t, uint32_t);
void bind_vertex_textures(id<MTLComputeCommandEncoder>, MetalShader *,
                          const MetalVertexTextures *);
int finish_geometry(MetalContext *, MetalShader *, uint32_t,
                    const ThufurRasterState *, const float[4], uint32_t width,
                    uint32_t height, BOOL, BOOL, MetalGeometry *);
int prepare_geometry(MetalContext *r, MetalShader *vs, uint32_t vertexCount,
                     const float *values, size_t packedBytes,
                     const float *uniforms, uint32_t booleans,
                     const uint32_t *integers, const float clip[4],
                     uint32_t width, uint32_t height, BOOL flat,
                     const ThufurRasterState *raster, MetalGeometry *geometry,
                     BOOL endpoints, const MetalVertexTextures *textures,
                     uint32_t samples, BOOL antialias);
id<MTLBuffer> table_space(MetalContext *r, size_t bytes, NSUInteger *offset);
typedef struct ThufurRootBlock ThufurRootBlock;
MetalDXTable *space_root_table(MetalContext *r, const ThufurRootBlock *block);
/* Whether a recorded draw's pipelines are built, once they all are. */
BOOL draw_built(id);
BOOL draw_optional(MetalContext *, id);
void draw_replay(id, id<MTLRenderCommandEncoder>);
#endif
