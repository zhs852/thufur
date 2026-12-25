/* Surfaces: definition, uploads, reads, clears, multisampling and blits. Part
 * of internal.h, which includes it after the context. */
#ifndef THUFUR_METAL_SURFACES_INTERNAL_H
#define THUFUR_METAL_SURFACES_INTERNAL_H

enum { METAL_UNBOUND_ATOMIC = 3 };
MetalSurface *unbound_texture(MetalContext *, uint32_t kind, uint32_t type);

int multisample_state(MetalContext *, MetalSurface *, uint32_t layer,
                      uint32_t first_row, uint32_t rows, void *, size_t, BOOL);
int multisample_transfer(void *, uint32_t, uint32_t, uint32_t, uint32_t, void *,
                         size_t, uint32_t);
int multisample_read(MetalSurface *, NSDictionary *, id<MTLCommandQueue>,
                     id<MTLBuffer>, uint32_t, uint32_t, uint32_t, void *,
                     size_t);
int multisample_depth_prepare(MetalContext *, MetalSurface *);
int multisample_library(MetalContext *);
id<MTLTexture> multisample_color(MetalSurface *);
int multisample_clear(MetalContext *, MetalSurface *, uint32_t, uint32_t,
                      const void *, const ThufurClearRect *, uint32_t);
int multisample_copy(void *, uint32_t, uint32_t, uint32_t, uint32_t);
int multisample_resolve(void *, uint32_t, uint32_t, uint32_t, uint32_t,
                        uint32_t, uint32_t);
void multisample_positions(MetalContext *r, MTLRenderPassDescriptor *,
                           unsigned samples, BOOL antialias);
/* How many of `forced` samples one pass rasterizes. */
uint32_t forced_samples(MetalContext *, uint32_t forced);
void forced_positions(MTLRenderPassDescriptor *, unsigned forced,
                      unsigned samples, unsigned set);
id<MTLTexture> sample_texture(MetalSurface *s);
MetalSurface *image_plane(MetalSurface *, uint32_t format);
MetalSurface *image_region_plane(MetalSurface *, ThufurTransferPlan *,
                                 uint32_t count);
int prepare_srgb(MetalContext *r, MetalSurface *surface);
MetalSurface *render_surface(MetalSurface *, uint32_t, uint32_t, uint32_t,
                             uint32_t);
int prepare_border(MetalContext *r, MetalSurface *s);
int color_define(void *r, uint32_t sid, uint32_t w, uint32_t h, uint32_t f);
int depth_clear(void *opaque, const ThufurDepthStencilClear *c);
int depth_clear_check(void *opaque, const ThufurDepthStencilClear *c);
int depth_define(void *r, uint32_t sid, uint32_t w, uint32_t h);
int readback(void *r, uint32_t sid, void *pixels, size_t bytes);
int state_read(void *, uint32_t, uint32_t, void *, size_t);
int state_write(void *, uint32_t, uint32_t, const void *, size_t);
int read_completed(void *, uint32_t, uint32_t, uint32_t,
                   const ThufurTransferPlan *, uint32_t, void *, size_t);
int read_completed_regions(MetalSurface *, id<MTLCommandQueue>, id<MTLBuffer>,
                           NSDictionary *, uint32_t, uint32_t,
                           const ThufurTransferPlan *, uint32_t, void *,
                           size_t);
BOOL completed_regions_valid(MetalSurface *, uint32_t, uint32_t,
                             const ThufurTransferPlan *, uint32_t, size_t);
int prepare_depth(MetalContext *, uint32_t sid, uint32_t compare);
int surface_blit(void *opaque, const ThufurBlit *b);
/* The blit's pipeline for a target format; nil with the error printed. */
id<MTLRenderPipelineState> blit_pipeline(MetalContext *r,
                                         MTLPixelFormat format);
int surface_settle(void *opaque, void *segment, uint32_t sid, uint64_t offset,
                   uint64_t room, uint32_t width, uint32_t height,
                   uint32_t volume, uint32_t kind, uint32_t format,
                   uint32_t levels, uint32_t samples, uint32_t atomic_views);
int compressed_supported(void *, uint32_t);
int compressed_define(void *, uint32_t, uint32_t, uint32_t, uint32_t, uint32_t,
                      uint32_t, uint32_t);
int compressed_transfer(MetalContext *, MetalSurface *, uint32_t, uint32_t,
                        void *, size_t, BOOL);
int mip_upload(void *r, uint32_t sid, uint32_t face, uint32_t level,
               const void *pixels, size_t bytes);
int mip_upload_regions(void *, uint32_t, uint32_t, uint32_t,
                       const ThufurTransferPlan *, uint32_t, size_t,
                       ThufurUploadFill, void *);
int mip_clear(void *, uint32_t, uint32_t, uint32_t, uint32_t, const void *,
              size_t, const ThufurClearRect *, uint32_t);
int mip_read(void *r, uint32_t sid, uint32_t face, uint32_t level, void *pixels,
             size_t bytes);
int mip_read_regions(void *, uint32_t, uint32_t, uint32_t,
                     const ThufurTransferPlan *, uint32_t, void *, size_t);
MetalSurface *color_regions(MetalContext *, uint32_t, uint32_t, uint32_t,
                            const ThufurTransferPlan *, uint32_t, size_t);
void read_color_regions(id<MTLTexture>, BOOL, uint32_t, uint32_t,
                        const ThufurTransferPlan *, uint32_t, void *);
int readback_begin(void *, uint32_t, uint32_t, uint32_t,
                   const ThufurTransferPlan *, uint32_t, size_t,
                   void (*)(void *), void *);
int readback_poll(void *, const void **);
/* Surface IDs come from the guest, so UINT32_MAX and the like read as absent.
 */
static inline MetalSurface *surface_at(MetalContext *r, uint32_t sid)
{
    return sid < IMAGE_IDS ? r->surfaces[sid] : nil;
}

/* Whether a surface's texture holds other bytes than the guest's rows: the
 * packed formats' expanded pixels, and alpha the device fills in. */
static inline BOOL surface_rewritten(MetalSurface *s)
{
    return s.packedPixels || (s.format == 1 && !s.atomicViews) ||
           s.format == 4 || s.format == 6;
}
int upload(void *r, uint32_t sid, const void *pixels, size_t bytes);
static inline void depth_written(MetalSurface *s)
{
    (s.root ?: s).depthGeneration++;
}
void surface_destroy(void *opaque, uint32_t sid);
#endif
