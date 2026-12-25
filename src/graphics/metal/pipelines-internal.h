/* Shaders, their functions, and the render and compute pipelines built
 * from them. Part of internal.h,
 * which includes it after the context. */
#ifndef THUFUR_METAL_PIPELINES_INTERNAL_H
#define THUFUR_METAL_PIPELINES_INTERNAL_H

BOOL sampler_reduction(MetalContext *);
id<MTLSamplerState> sampler_state(MetalContext *r, unsigned min, unsigned mag,
                                  unsigned u, unsigned v, unsigned w,
                                  unsigned mipFilter, unsigned anisotropy,
                                  unsigned base, float minLod, float maxLod,
                                  unsigned reduction, unsigned compare);
MetalPipeline *pipeline(MetalContext *r, MetalShader *vs, MetalShader *ps,
                        const uint32_t *blend, BOOL alpha,
                        MTLPixelFormat colorFormat, uint32_t componentType,
                        MetalSurface *depth, uint32_t retained,
                        uint32_t blendMode, BOOL flat, BOOL generatedDepth,
                        uint32_t samples, const MetalTargets *targets,
                        BOOL supersample, uint32_t primitiveWidth);
id<MTLDepthStencilState> depth_state(MetalContext *r,
                                     const ThufurDepthStencilState *s);
int shader_define(void *opaque, uint32_t slot, uint32_t stage,
                  const unsigned char *tokens, size_t bytes);
int shader_prefetch(void *, uint32_t stage, const unsigned char *, size_t,
                    void (*notify)(void *), void *);
int shader_acquire(void *, uint32_t slot, uint32_t stage, const uint8_t *,
                   size_t, void (*notify)(void *), void *,
                   MetalShader *__strong *);
int shader_transform(MetalContext *r, MetalShader *s);
MetalShader *shader_geometry_stream(MetalContext *, MetalShader *, uint32_t);
/* Macros an entry point's library can compile under, and the plainer
 * options a library compiles with after its pipeline failed to build. */
enum {
    MetalEntrySupersample = 1,
    MetalEntryPrimitive = 2,
    MetalEntryPlain = 4
};
/* One entry point of a shader as a function, with bit i of `constants` as
 * its function constant i. */
id<MTLFunction> shader_function(MetalContext *, MetalShader *, NSString *entry,
                                unsigned variant, uint64_t constants);
MetalShader *shader_definition(MetalContext *, NSData *);
MetalPipeline *pipeline_recipe(MetalContext *, MetalShader *, MetalShader *,
                               const MetalPipelineRecipe *);
/* A pipeline's state once it is built; nil if it could not be. */
id<MTLRenderPipelineState> pipeline_state(MetalPipeline *);
MetalShader *shader_samplers(MetalContext *r, uint32_t slot, uint32_t stage,
                             uint32_t types);
int shader_destroy(void *opaque, uint32_t slot, uint32_t stage);
int shader_submit(void *, uint32_t, uint32_t, const unsigned char *, size_t,
                  void (*)(void *), void *);
void pack_uniforms(MetalShader *s, const float *values, unsigned count,
                   float packed[1024]);
id<MTLComputePipelineState> compute_pipeline(MetalContext *, MetalShader *,
                                             NSString *);
void pipeline_cache_open(MetalContext *);
void pipeline_cache_close(MetalContext *);
NSArray<NSString *> *pipeline_cache_drawn(MetalContext *, NSString *source);
/* The constants most sources drew `entry` ("name/variant") with, as a drawn
 * record, or nil. */
NSString *pipeline_cache_usual(MetalContext *, NSString *entry);
void pipeline_cache_note_drawn(MetalContext *, NSString *source,
                               NSString *entry);
id<MTLRenderPipelineState>
render_pipeline(MetalContext *, MTLRenderPipelineDescriptor *, NSError **);
id<MTLComputePipelineState> compute_state(MetalContext *, id<MTLFunction>,
                                          NSError **);
id<MTLComputePipelineState> stream_pipeline(MetalContext *, NSString *);
#endif
