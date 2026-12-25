#include "spaces-internal.h"

@implementation MetalSpace
- (void)dealloc
{
    for (uint32_t i = 0; i < windowCount; i++) {
        windows[i] = nil;
        streams[i] = nil;
    }
    free((void *)windows);
    free((void *)streams);
}
@end
static uint32_t window_bits(void *opaque)
{
    MetalContext *r = (__bridge MetalContext *)opaque;
    if (@available(macOS 26.4, *)) {
        if (r && r->device.supportsPlacementSparse) {
            uint32_t bits = WINDOW_BITS_MAX;
            while (bits > 24 && (1ull << bits) > r->device.maxBufferLength) {
                bits--;
            }
            return bits;
        }
    }
    return 0;
}

static uint32_t binding_tier(void *opaque)
{
    if (!window_bits(opaque)) {
        return 0;
    }
    MetalContext *r = (__bridge MetalContext *)opaque;
    /* Tier 3 where the sampler table reaches D3D12's 2048: the heap is read
     * in place, so CBVs and UAVs take the whole table and an unpopulated
     * descriptor reads as unbound. The guest driver reports tier 2 where it
     * cannot report relaxed format casting, which OpenGL needs beside it. */
    return r && r->device.maxArgumentBufferSamplerCount >= 2048 ? 3 : 1;
}

/* DDI 0102's descriptor heaps hold 4000 samplers, each of which may be
 * unique; its other features need nothing of the host beyond tier 3. */
static uint64_t features(void *opaque)
{
    MetalContext *r = (__bridge MetalContext *)opaque;
    if (!window_bits(opaque)) {
        return 0;
    }
    uint64_t flags = THUFUR_EXT_D3D12_ATOMIC64_TYPED |
                     THUFUR_EXT_D3D12_WAVE_OPS |
                     THUFUR_EXT_D3D12_COMPUTE_DERIVATIVES;
    if (sampler_reduction(r)) {
        flags |= THUFUR_EXT_D3D12_MIN_MAX_FILTERING;
    }
    if (r->device.maxArgumentBufferSamplerCount >= SAMPLER_TABLE) {
        flags |= THUFUR_EXT_D3D12_VULKAN_COMPAT;
    }
    return flags;
}

/* Mapping updates run on their own queue, ordered by this event: a command
 * buffer begun after one waits for it, without the CPU waiting. */
API_AVAILABLE(macos(26.4))
id<MTL4CommandQueue> mapping_queue(MetalContext *r)
{
    if (!r->mappingQueue) {
        r->mappingQueue = [r->device newMTL4CommandQueue];
        r->orderEvent = [r->device newEvent];
    }
    return (id<MTL4CommandQueue>)r->mappingQueue;
}

static void *space_create(void *opaque, void *segment)
{
    @autoreleasepool {
        MetalContext *r = (__bridge MetalContext *)opaque;
        uint32_t bits = window_bits(opaque);
        if (!bits) {
            return NULL;
        }
        if (@available(macOS 26.4, *)) {
            MetalSpace *space = [MetalSpace new];
            space.segment = (__bridge MetalSegment *)segment;
            space->windowBits = bits;
            space->windowCount = 1u << (SPACE_BITS - bits);
            space->windows = (id<MTLBuffer> __strong *)calloc(
                space->windowCount, sizeof(id<MTLBuffer>));
            space->streams = (MetalStreamBuffer * __strong *)calloc(
                space->windowCount, sizeof(MetalStreamBuffer *));
            space.table = [r->device
                newBufferWithLength:space->windowCount * sizeof(uint64_t)
                            options:MTLResourceStorageModeShared];
            MTLResidencySetDescriptor *set = [MTLResidencySetDescriptor new];
            set.initialCapacity = 16;
            space.residency = [r->device newResidencySetWithDescriptor:set
                                                                 error:nil];
            MTLHeapDescriptor *spare = [MTLHeapDescriptor new];
            spare.type = MTLHeapTypePlacement;
            spare.storageMode = MTLStorageModePrivate;
            spare.size = TILE;
            spare.maxCompatiblePlacementSparsePageSize = MTLSparsePageSize64;
            space.spare = [r->device newHeapWithDescriptor:spare];
            space.views = [NSMutableDictionary dictionary];
            space->viewCapacity = 1024;
            space.viewIDs =
                [r->device newBufferWithLength:1024 * sizeof(MTLResourceID)
                                       options:MTLResourceStorageModeShared];
            space.viewParams =
                [r->device newBufferWithLength:1024 * sizeof(DXResourceParams)
                                       options:MTLResourceStorageModeShared];
            space.samplerIDs = [r->device
                newBufferWithLength:SAMPLER_TABLE * sizeof(MTLResourceID)
                            options:MTLResourceStorageModeShared];
            space.samplerParams = [r->device
                newBufferWithLength:SAMPLER_TABLE * sizeof(SamplerParams)
                            options:MTLResourceStorageModeShared];
            space.locks =
                [r->device newBufferWithLength:4096 * sizeof(uint32_t)
                                       options:MTLResourceStorageModeShared];
            space.samplers = [NSMutableArray array];
            if (!space.table || !space.residency || !space.spare ||
                !space.viewIDs || !space.viewParams || !space.samplerIDs ||
                !space.samplerParams || !space.locks) {
                return NULL;
            }
            memset(space.locks.contents, 0, space.locks.length);
            for (id<MTLAllocation> allocation in @[
                     space.segment.heap, space.table, space.spare,
                     space.viewIDs, space.viewParams, space.samplerIDs,
                     space.samplerParams, space.locks
                 ]) {
                [space.residency addAllocation:allocation];
            }
            [space.residency commit];
            [space.residency requestResidency];
            mapping_queue(r);
            [r->queue addResidencySet:space.residency];
            [(id<MTL4CommandQueue>)r->mappingQueue
                addResidencySet:space.residency];
            return (__bridge_retained void *)space;
        }
        return NULL;
    }
}

static void space_destroy(void *opaque, void *handle)
{
    @autoreleasepool {
        MetalContext *r = (__bridge MetalContext *)opaque;
        @synchronized(context_lock(r)) {
            /* The mapping queue can still be using the last unmapped
             * window after all the draws have finished. */
            if (space_finish(opaque)) {
                r->failed = YES;
            }
            drain(r);
            MetalSpace *space = (__bridge_transfer MetalSpace *)handle;
            [r->queue removeResidencySet:space.residency];
            [(id<MTL4CommandQueue>)r->mappingQueue
                removeResidencySet:space.residency];
            [space.residency endResidency];
        }
    }
}

API_AVAILABLE(macos(26.4))
id<MTLBuffer> space_window(MetalContext *r, MetalSpace *space, uint32_t index)
{
    if (index >= space->windowCount) {
        return nil;
    }
    if (!space->windows[index]) {
        id<MTLBuffer> window =
            [r->device newBufferWithLength:1ull << space->windowBits
                                   options:MTLResourceStorageModePrivate
                   placementSparsePageSize:MTLSparsePageSize64];
        MetalStreamBuffer *stream = [MetalStreamBuffer new];
        if (!window || !stream) {
            return nil;
        }
        stream.storage = window;
        space->windows[index] = window;
        space->streams[index] = stream;
        ((uint64_t *)space.table.contents)[index] = window.gpuAddress;
        [space.residency addAllocation:window];
        [space.residency commit];
    }
    return space->windows[index];
}

/* The mapping queue, its next updates after the work ordered so far. The
 * render queue's barriers signal the same event, each after the value before
 * it; an update that signalled without waiting could run ahead of an earlier
 * barrier, whose signal would then set the event back. */
API_AVAILABLE(macos(26.4))
id<MTL4CommandQueue> ordered_mapping(MetalContext *r)
{
    id<MTL4CommandQueue> queue = mapping_queue(r);
    if (r->orderValue) {
        [queue waitForEvent:r->orderEvent value:r->orderValue];
    }
    return queue;
}

/* Command buffers begun from now on wait for the mapping updates queued so
 * far. */
API_AVAILABLE(macos(26.4))
void ordered_update(MetalContext *r)
{
    [mapping_queue(r) signalEvent:r->orderEvent value:++r->orderValue];
}

static int space_map(void *opaque, void *handle, uint64_t va, uint64_t offset,
                     uint64_t bytes)
{
    @autoreleasepool {
        MetalContext *r = (__bridge MetalContext *)opaque;
        MetalSpace *space = (__bridge MetalSpace *)handle;
        if (@available(macOS 26.4, *)) {
            uint64_t mask = (1ull << space->windowBits) - 1;
            if ((va | offset | bytes) & (TILE - 1) || !bytes ||
                (va >> space->windowBits) !=
                    ((va + bytes - 1) >> space->windowBits)) {
                return -1;
            }
            id<MTLBuffer> window =
                space_window(r, space, (uint32_t)(va >> space->windowBits));
            if (!window) {
                return -3;
            }
            MTL4UpdateSparseBufferMappingOperation operation = {
                MTLSparseTextureMappingModeMap,
                NSMakeRange((va & mask) / TILE, bytes / TILE), offset / TILE};
            [ordered_mapping(r) updateBufferMappings:window
                                                heap:space.segment.heap
                                          operations:&operation
                                               count:1];
            ordered_update(r);
            return 0;
        }
        return -1;
    }
}

/* Plain unmap leaves touched translations live until the same window maps
 * something, so an unmap also maps and unmaps `spare`, a page of the window
 * with nothing mapped. Mapping past the guest's range instead panicked the
 * kernel. */
static int space_unmap(void *opaque, void *handle, uint64_t va, uint64_t bytes,
                       uint64_t spare)
{
    @autoreleasepool {
        MetalContext *r = (__bridge MetalContext *)opaque;
        MetalSpace *space = (__bridge MetalSpace *)handle;
        if (@available(macOS 26.4, *)) {
            uint64_t mask = (1ull << space->windowBits) - 1;
            uint32_t index = (uint32_t)(va >> space->windowBits);
            if ((va | bytes) & (TILE - 1) || !bytes ||
                index != ((va + bytes - 1) >> space->windowBits)) {
                return -1;
            }
            /* A window never created has nothing mapped. */
            if (index >= space->windowCount || !space->windows[index]) {
                return 0;
            }
            NSRange page = NSMakeRange((spare & mask) / TILE, 1);
            MTL4UpdateSparseBufferMappingOperation operations[] = {
                {MTLSparseTextureMappingModeUnmap,
                 NSMakeRange((va & mask) / TILE, bytes / TILE), 0},
                {MTLSparseTextureMappingModeMap, page, 0},
                {MTLSparseTextureMappingModeUnmap, page, 0},
            };
            /* A window with no free page keeps the translations until it has.
             */
            [ordered_mapping(r)
                updateBufferMappings:space->windows[index]
                                heap:space.spare
                          operations:operations
                               count:spare == UINT64_MAX ? 1 : 3];
            ordered_update(r);
            return 0;
        }
        return -1;
    }
}

static void *space_stream(void *opaque, void *handle, uint64_t va)
{
    MetalSpace *space = (__bridge MetalSpace *)handle;
    MetalContext *r = (__bridge MetalContext *)opaque;
    if (@available(macOS 26.4, *)) {
        uint32_t index = (uint32_t)(va >> space->windowBits);
        return space_window(r, space, index)
                   ? (__bridge void *)space->streams[index]
                   : NULL;
    }
    return NULL;
}

static void *space_stream_target(void *opaque, void *handle, uint64_t va,
                                 uint64_t filled)
{
    MetalSpace *space = (__bridge MetalSpace *)handle;
    MetalContext *r = (__bridge MetalContext *)opaque;
    if (@available(macOS 26.4, *)) {
        NSArray *key = @[ @(va), @(filled) ];
        MetalStreamBuffer *target = space->streamTargets[key];
        if (target) {
            return (__bridge void *)target;
        }
        id<MTLBuffer> storage =
            space_window(r, space, (uint32_t)(va >> space->windowBits));
        id<MTLBuffer> counter =
            space_window(r, space, (uint32_t)(filled >> space->windowBits));
        target = [MetalStreamBuffer new];
        if (!storage || !counter || !target) {
            return NULL;
        }
        const uint64_t mask = (1ull << space->windowBits) - 1;
        target.storage = storage;
        target.storageOffset = va & mask;
        target.filled = counter;
        target.filledOffset = filled & mask;
        if (!space->streamTargets) {
            space->streamTargets = [NSMutableDictionary new];
        }
        space->streamTargets[key] = target;
        return (__bridge void *)target;
    }
    return NULL;
}

EXPORT const ThufurSVGA3DSpaces *thufur_svga3d_spaces(void)
{
    static const ThufurSVGA3DSpaces api = {
        sizeof(api),     window_bits,       binding_tier,        features,
        format_features, space_create,      space_destroy,       space_map,
        space_unmap,     space_stream,      space_stream_target, space_view,
        space_sampler,   space_root,        place_surface,       surface_settle,
        place_size,      forget_surface,    space_barrier,       space_fill,
        space_finish,    space_copy_buffer, space_copy_image,    space_tiling,
        place_tiled,     space_tiles};
    return &api;
}
