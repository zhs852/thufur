/* Included by internal.h after MetalContext. */
#ifndef THUFUR_METAL_MEMORY_INTERNAL_H
#define THUFUR_METAL_MEMORY_INTERNAL_H

id<MTLBuffer> staging_buffer(MetalContext *, size_t bytes);
void staging_return(MetalContext *, id<MTLBuffer>);
int submit_staging(MetalContext *, id<MTLCommandBuffer>, id<MTLBuffer>);
int reserve_resource(MetalContext *, uint64_t oldBytes, uint64_t bytes);
int reserve_image(MetalContext *, uint32_t sid, uint64_t oldBytes,
                  uint64_t bytes);
uint64_t resident_bytes(MetalContext *, BOOL external);
void resident_storage(MetalContext *, uint32_t sid, uint64_t oldBytes,
                      uint64_t bytes);
MetalResident *resident_oldest(MetalContext *);
int resident_evict(MetalContext *, MetalResident *);
void resident_service(MetalContext *, BOOL discard);
void resident_worker(MetalContext *, BOOL enter);
int reserve_working(MetalContext *, uint64_t bytes);
int reserve_transient(MetalContext *, uint64_t bytes);
uint64_t resource_bytes(MetalContext *);
void discard_derived(MetalContext *, MetalSurface *);
BOOL derived_pinned(MetalContext *, MetalDerived *);
int reserve_authority_pool(MetalContext *, uint64_t oldBytes, uint64_t bytes);
int track_working(MetalContext *, id storage, uint64_t bytes);
int track_query(MetalContext *, id<MTLBuffer>);
id<MTLBuffer> working_buffer(MetalContext *, size_t bytes, MTLResourceOptions);
id<MTLBuffer> working_scratch(MetalContext *, __strong id<MTLBuffer> *, size_t);
void drop_scratch(MetalContext *);
void trim_scratch(MetalContext *);
id<MTLBuffer> working_input(MetalContext *, const void *, size_t bytes,
                            MTLResourceOptions);
NSMutableData *working_data(MetalContext *, size_t bytes);
void touch_derived(MetalContext *, MetalDerived *, id<MTLCommandBuffer>);
void working_end(MetalContext *, id<MTLCommandBuffer>);
MetalDerived *add_derived(MetalContext *, MetalSurface *, unsigned kind,
                          id<MTLTexture>, uint64_t bytes);
BOOL retire_resource(MetalContext *, uint64_t bytes, MetalPending *last);
void version_pool_add(MetalContext *, MetalStreamBuffer *);
void version_pool_clear(MetalContext *);
uint64_t allocated(void *opaque);
#endif
