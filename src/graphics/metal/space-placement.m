#include "spaces-internal.h"

/* What placed storage takes for a surface: the depth format's planes follow
 * one another, each at its alignment. */
static NSArray<MTLTextureDescriptor *> *
placed_descriptors(uint32_t format, uint32_t width, uint32_t height,
                   uint32_t depth, uint32_t kind, uint32_t mips,
                   uint32_t samples)
{
    /* These are the guest's words, and Metal asserts on an invalid descriptor.
     */
    uint32_t largest =
        MAX(MAX(width, height), kind == THUFUR_TEXTURE_3D ? depth : 1);
    samples = samples ? samples : 1;
    if (!width || !height || !depth || width > 16384 || height > 16384 ||
        depth > 2048 || !mips ||
        mips > 32u - (uint32_t)__builtin_clz(largest) ||
        (samples != 1 && samples != 2 && samples != 4 && samples != 8) ||
        (samples > 1 && (mips != 1 || kind == THUFUR_TEXTURE_CUBE ||
                         kind == THUFUR_TEXTURE_3D))) {
        return nil;
    }
    MTLTextureDescriptor *d = [MTLTextureDescriptor new];
    d.textureType = samples > 1 ? (kind == THUFUR_TEXTURE_2D_ARRAY
                                       ? MTLTextureType2DMultisampleArray
                                       : MTLTextureType2DMultisample)
                    : kind == THUFUR_TEXTURE_3D       ? MTLTextureType3D
                    : kind == THUFUR_TEXTURE_2D_ARRAY ? MTLTextureType2DArray
                    : kind == THUFUR_TEXTURE_CUBE     ? MTLTextureType2DArray
                                                      : MTLTextureType2D;
    d.width = width;
    d.height = height;
    d.depth = kind == THUFUR_TEXTURE_3D ? depth : 1;
    d.arrayLength = thufur_texture_layers(kind, depth);
    d.mipmapLevelCount = mips;
    d.sampleCount = samples ? samples : 1;
    d.storageMode = MTLStorageModeShared;
    d.hazardTrackingMode = MTLHazardTrackingModeTracked;
    d.usage = MTLTextureUsageShaderRead | MTLTextureUsageShaderWrite |
              MTLTextureUsagePixelFormatView;
    if (thufur_depth_unit(format)) {
        uint32_t storage = thufur_depth_storage_format(format);
        d.usage = MTLTextureUsageRenderTarget | MTLTextureUsageShaderRead |
                  MTLTextureUsagePixelFormatView;
        d.pixelFormat = storage == 8 ? MTLPixelFormatDepth16Unorm
                                     : MTLPixelFormatDepth32Float;
        if (storage == 9 || storage == 10 || storage == 61 || storage == 80) {
            MTLTextureDescriptor *stencil = [d copy];
            stencil.pixelFormat = MTLPixelFormatStencil8;
            return @[ d, stencil ];
        }
        return @[ d ];
    }
    d.pixelFormat = native_color_format(thufur_surface_storage_format(format));
    if (d.pixelFormat == MTLPixelFormatInvalid) {
        return nil;
    }
    if (thufur_render_unit(format)) {
        d.usage |= MTLTextureUsageRenderTarget;
    }
    return @[ d ];
}

uint64_t place_size(void *opaque, uint32_t format, uint32_t width,
                    uint32_t height, uint32_t depth, uint32_t kind,
                    uint32_t mips, uint32_t samples, uint32_t *alignment)
{
    @autoreleasepool {
        MetalContext *r = (__bridge MetalContext *)opaque;
        uint64_t total = 0;
        NSUInteger most = 1;
        for (MTLTextureDescriptor *d in placed_descriptors(
                 format, width, height, depth, kind, mips, samples)) {
            MTLSizeAndAlign size =
                [r->device heapTextureSizeAndAlignWithDescriptor:d];
            if (!size.size) {
                return 0;
            }
            total = ((total + size.align - 1) & ~(uint64_t)(size.align - 1)) +
                    size.size;
            most = MAX(most, size.align);
        }
        if (alignment) {
            *alignment = (uint32_t)most;
        }
        return total;
    }
}

/* No clear: a placed surface may alias live contents, and D3D12 leaves its own
 * undefined until the guest initializes it. */
int place_surface(void *opaque, void *segment, uint32_t slot, uint64_t offset,
                  uint32_t format, uint32_t width, uint32_t height,
                  uint32_t depth, uint32_t kind, uint32_t mips,
                  uint32_t samples)
{
    @autoreleasepool {
        MetalContext *r = (__bridge MetalContext *)opaque;
        MetalSegment *owner = (__bridge MetalSegment *)segment;
        if (!r || slot >= IMAGE_IDS) {
            return -1;
        }
        @synchronized(context_lock(r)) {
            NSArray<MTLTextureDescriptor *> *descriptors = placed_descriptors(
                format, width, height, depth, kind, mips, samples);
            if (!descriptors.count) {
                return -1;
            }
            MetalSurface *s = [MetalSurface new];
            s.width = width;
            s.height = height;
            s.volume = depth;
            s.kind = kind;
            s.samples = samples ? samples : 1;
            s.format = thufur_depth_unit(format)
                           ? thufur_depth_storage_format(format)
                           : format;
            uint64_t at = offset;
            NSMutableArray<id<MTLTexture>> *textures = [NSMutableArray array];
            for (MTLTextureDescriptor *d in descriptors) {
                MTLSizeAndAlign size =
                    [r->device heapTextureSizeAndAlignWithDescriptor:d];
                at = (at + size.align - 1) & ~(uint64_t)(size.align - 1);
                id<MTLTexture> texture =
                    [owner.heap newTextureWithDescriptor:d offset:at];
                if (!texture) {
                    return -3;
                }
                [textures addObject:texture];
                at += size.size;
            }
            if (thufur_depth_unit(format)) {
                s.depthTexture = textures[0];
                s.stencilTexture = textures.count > 1 ? textures[1] : nil;
            } else {
                s.texture = textures[0];
            }
            flush_render(r);
            retire_pending(r, NO);
            dx_invalidate_tables(r);
            r->surfaces[slot] = s;
            return 0;
        }
    }
}

void forget_surface(void *opaque, uint32_t slot)
{
    MetalContext *r = (__bridge MetalContext *)opaque;
    @synchronized(context_lock(r)) {
        flush_render(r);
        retire_pending(r, NO);
        dx_invalidate_tables(r);
        MetalSurface *s = r->surfaces[slot];
        if (@available(macOS 26.4, *)) {
            id<MTLResidencySet> residency = s.tiledResidency;
            [residency removeAllocation:s.texture ?: s.depthTexture];
            [residency commit];
        }
        r->surfaces[slot] = nil;
    }
}

static MTLTextureDescriptor *tiled_descriptor(uint32_t format, uint32_t width,
                                              uint32_t height, uint32_t depth,
                                              uint32_t kind, uint32_t mips,
                                              uint32_t samples)
{
    if (samples > 1 || kind == THUFUR_TEXTURE_3D) {
        return nil;
    }
    NSArray<MTLTextureDescriptor *> *descriptors =
        placed_descriptors(format, width, height, depth, kind, mips, samples);
    if (descriptors.count != 1) {
        return nil;
    }
    MTLTextureDescriptor *d = descriptors[0];
    d.storageMode = MTLStorageModePrivate;
    if (@available(macOS 26.4, *)) {
        d.placementSparsePageSize = MTLSparsePageSize64;
        return d;
    }
    return nil;
}

BOOL sparse_format(uint32_t format)
{
    @autoreleasepool {
        return tiled_descriptor(format, 64, 64, 1, THUFUR_TEXTURE_2D, 1, 1) !=
               nil;
    }
}

uint64_t space_tiling(void *opaque, uint32_t format, uint32_t width,
                      uint32_t height, uint32_t depth, uint32_t kind,
                      uint32_t mips, uint32_t samples)
{
    @autoreleasepool {
        MetalContext *r = (__bridge MetalContext *)opaque;
        MTLTextureDescriptor *d =
            tiled_descriptor(format, width, height, depth, kind, mips, samples);
        id<MTLTexture> texture =
            d ? [r->device newTextureWithDescriptor:d] : nil;
        if (!texture) {
            return 0;
        }
        MTLSize tile =
            [r->device sparseTileSizeWithTextureType:d.textureType
                                         pixelFormat:d.pixelFormat
                                         sampleCount:1
                                      sparsePageSize:MTLSparsePageSize64];
        uint64_t first = texture.firstMipmapInTail;
        uint64_t tail = first < mips ? texture.tailSizeInBytes / TILE : 0;
        return first | tail << 8 | (uint64_t)tile.width << 32 |
               (uint64_t)tile.height << 48;
    }
}

int place_tiled(void *opaque, void *handle, uint32_t slot, uint32_t format,
                uint32_t width, uint32_t height, uint32_t depth, uint32_t kind,
                uint32_t mips, uint32_t samples)
{
    @autoreleasepool {
        MetalContext *r = (__bridge MetalContext *)opaque;
        MetalSpace *space = (__bridge MetalSpace *)handle;
        if (!r || slot >= IMAGE_IDS) {
            return -1;
        }
        @synchronized(context_lock(r)) {
            MTLTextureDescriptor *d = tiled_descriptor(
                format, width, height, depth, kind, mips, samples);
            id<MTLTexture> texture =
                d ? [r->device newTextureWithDescriptor:d] : nil;
            if (!texture) {
                return -3;
            }
            MetalSurface *s = [MetalSurface new];
            s.width = width;
            s.height = height;
            s.volume = depth;
            s.kind = kind;
            s.samples = 1;
            if (thufur_depth_unit(format)) {
                s.format = thufur_depth_storage_format(format);
                s.depthTexture = texture;
            } else {
                s.format = format;
                s.texture = texture;
            }
            s.tiledResidency = space.residency;
            [space.residency addAllocation:texture];
            [space.residency commit];
            flush_render(r);
            retire_pending(r, NO);
            dx_invalidate_tables(r);
            r->surfaces[slot] = s;
            return 0;
        }
    }
}

/* In the order given, batching what shares a heap. A spare tile, which the GPU
 * has not touched, maps and unmaps to end earlier unmaps' live translations. */
int space_tiles(void *opaque, void *handle, uint32_t slot,
                const ThufurTileOp *ops, uint32_t count)
{
    @autoreleasepool {
        MetalContext *r = (__bridge MetalContext *)opaque;
        MetalSpace *space = (__bridge MetalSpace *)handle;
        if (!r || slot >= IMAGE_IDS || !count) {
            return count ? -1 : 0;
        }
        if (@available(macOS 26.4, *)) {
            @synchronized(context_lock(r)) {
                MetalSurface *s = r->surfaces[slot];
                id<MTLTexture> texture = s.texture ?: s.depthTexture;
                if (!texture) {
                    return -1;
                }
                id<MTL4CommandQueue> queue = ordered_mapping(r);
                MTL4UpdateSparseTextureMappingOperation *batch = calloc(
                    count, sizeof(MTL4UpdateSparseTextureMappingOperation));
                if (!batch) {
                    return -3;
                }
                uint32_t used = 0;
                const ThufurTileOp *spare = NULL;
                for (uint32_t i = 0; i < count; i++) {
                    if (ops[i].mode == THUFUR_TILE_SPARE) {
                        spare = &ops[i];
                        continue;
                    }
                    batch[used++] = (MTL4UpdateSparseTextureMappingOperation){
                        .mode = ops[i].mode == THUFUR_TILE_MAP
                                    ? MTLSparseTextureMappingModeMap
                                    : MTLSparseTextureMappingModeUnmap,
                        .textureRegion =
                            MTLRegionMake2D(ops[i].x, ops[i].y, 1, 1),
                        .textureLevel = ops[i].level,
                        .textureSlice = ops[i].slice,
                        .heapOffset = ops[i].offset / TILE,
                    };
                }
                if (used) {
                    [queue updateTextureMappings:texture
                                            heap:space.segment.heap
                                      operations:batch
                                           count:used];
                }
                if (spare) {
                    MTLRegion region =
                        MTLRegionMake2D(spare->x, spare->y, 1, 1);
                    MTL4UpdateSparseTextureMappingOperation flush[] = {
                        {.mode = MTLSparseTextureMappingModeMap,
                         .textureRegion = region,
                         .textureLevel = spare->level,
                         .textureSlice = spare->slice},
                        {.mode = MTLSparseTextureMappingModeUnmap,
                         .textureRegion = region,
                         .textureLevel = spare->level,
                         .textureSlice = spare->slice},
                    };
                    [queue updateTextureMappings:texture
                                            heap:space.spare
                                      operations:flush
                                           count:2];
                }
                free(batch);
                ordered_update(r);
                return 0;
            }
        }
        return -1;
    }
}
