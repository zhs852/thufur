#ifndef THUFUR_METAL_SPACES_H
#define THUFUR_METAL_SPACES_H

#include "dx-bindings.h"
#include "internal.h"
#include "thufur/guest.h"
#include "thufur/svga3d/spaces.h"

/* Creating a space needs placement sparse buffers, so every path past it has
 * the newer interfaces. */
#pragma clang diagnostic ignored "-Wunguarded-availability-new"

enum {
    TILE = 65536,
    /* A window fits a 32-bit vertex and index offset. */
    WINDOW_BITS_MAX = 31,
    /* D3D12's per-process limit, in windows of the largest size. */
    SPACE_BITS = 40,
    SAMPLER_TABLE = 4096,
};

typedef struct SamplerParams {
    DXSamplerParams state;
    float border[4];
} SamplerParams;
_Static_assert(sizeof(SamplerParams) == 64, "MSL sampler layout");

@interface MetalSpace : NSObject {
  @public
    id<MTLBuffer> __strong *windows;
    MetalStreamBuffer *__strong *streams;
    NSMutableDictionary<NSArray *, MetalStreamBuffer *> *streamTargets;
    uint32_t windowBits, windowCount, viewCapacity;
}
@property(nonatomic, strong) MetalSegment *segment;
@property(nonatomic, strong) id<MTLResidencySet> residency;
@property(nonatomic, strong) id<MTLHeap> spare;
@property(nonatomic, strong) id<MTLBuffer> table, viewIDs, viewParams;
@property(nonatomic, strong) id<MTLBuffer> samplerIDs, samplerParams;
/* The lock words 64-bit atomics take, zero when free. */
@property(nonatomic, strong) id<MTLBuffer> locks;
@property(nonatomic, strong)
    NSMutableDictionary<NSNumber *, id<MTLTexture>> *views;
/* Tables the view table outgrew, which queued work and root blocks set
 * before it grew may still read; they stay resident until the space goes. */
@property(nonatomic, strong) NSMutableArray *retired;
@property(nonatomic, strong) NSMutableArray<id<MTLSamplerState>> *samplers;
@end

API_AVAILABLE(macos(26.4))
id<MTL4CommandQueue> mapping_queue(MetalContext *r);
API_AVAILABLE(macos(26.4))
id<MTLBuffer> space_window(MetalContext *r, MetalSpace *space, uint32_t index);
API_AVAILABLE(macos(26.4))
id<MTL4CommandQueue> ordered_mapping(MetalContext *r);
API_AVAILABLE(macos(26.4))
void ordered_update(MetalContext *r);
int space_view(void *opaque, void *handle, uint32_t index,
               const ThufurSpaceView *view);
uint64_t format_features(void *opaque, uint32_t format);
BOOL sparse_format(uint32_t format);
int space_sampler(void *opaque, void *handle, uint32_t index,
                  const ThufurSM5Sampler *sampler);
void space_root(void *opaque, void *handle, ThufurRootBlock *block);
uint64_t place_size(void *opaque, uint32_t format, uint32_t width,
                    uint32_t height, uint32_t depth, uint32_t kind,
                    uint32_t mips, uint32_t samples, uint32_t *alignment);
int place_surface(void *opaque, void *segment, uint32_t slot, uint64_t offset,
                  uint32_t format, uint32_t width, uint32_t height,
                  uint32_t depth, uint32_t kind, uint32_t mips,
                  uint32_t samples);
void forget_surface(void *opaque, uint32_t slot);
uint64_t space_tiling(void *opaque, uint32_t format, uint32_t width,
                      uint32_t height, uint32_t depth, uint32_t kind,
                      uint32_t mips, uint32_t samples);
int place_tiled(void *opaque, void *handle, uint32_t slot, uint32_t format,
                uint32_t width, uint32_t height, uint32_t depth, uint32_t kind,
                uint32_t mips, uint32_t samples);
int space_tiles(void *opaque, void *handle, uint32_t slot,
                const ThufurTileOp *ops, uint32_t count);
int space_barrier(void *opaque);
int space_fill(void *opaque, void *handle, uint64_t va, uint64_t bytes,
               const void *pattern, uint32_t unit);
int space_finish(void *opaque);
int space_copy_buffer(void *opaque, void *handle, uint64_t to, uint64_t from,
                      uint64_t bytes);
int space_copy_image(void *opaque, void *handle, uint32_t slot, uint32_t plane,
                     uint32_t face, uint32_t mip, const uint32_t box[6],
                     uint64_t va, uint32_t row, uint32_t image,
                     uint32_t to_image);

#endif
