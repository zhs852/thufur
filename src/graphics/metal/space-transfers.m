#include "spaces-internal.h"
#include "clear-source.h"

/* Placement resources take no automatic hazard tracking, so D3D12's barriers
 * become an order between command buffers, signalled and awaited on the GPU,
 * except inside a run of dispatches begun right after the last one, where a
 * memory barrier orders them for a tenth of the cost. */
static int barrier_now(void *opaque)
{
    @autoreleasepool {
        MetalContext *r = (__bridge MetalContext *)opaque;
        @synchronized(context_lock(r)) {
            if (@available(macOS 26.4, *)) {
                mapping_queue(r);
            }
            if (r->chain && r->chainOrder == r->orderValue &&
                !r->encoding.clears.count) {
                [r->chain memoryBarrierWithScope:MTLBarrierScopeBuffers |
                                                 MTLBarrierScopeTextures];
                r->chainBarriers = YES;
                return 0;
            }
            end_render(r);
            /* A waiting clear is work before the barrier: encoded after the
             * signal, it would run beside what waits for it. */
            clears_settle(r, nil);
            if (!r->encoding) {
                r->encoding = [MetalPending new];
                r->encoding.command = new_command(command_queue(r), @"barrier");
                r->encoding.operations++;
                r->pendingOperations++;
            }
            /* The mapping queue signals this event too, and a larger value
             * would release whatever waits for a mapping still in flight. */
            if (r->orderValue) {
                [r->encoding.command encodeWaitForEvent:r->orderEvent
                                                  value:r->orderValue];
            }
            [r->encoding.command encodeSignalEvent:r->orderEvent
                                             value:++r->orderValue];
            flush_render(r);
            r->afterBarrier = YES;
            r->barrierCommits = r->commits;
            r->barrierOrder = r->orderValue;
            return 0;
        }
    }
}

int space_finish(void *opaque)
{
    @autoreleasepool {
        MetalContext *r = (__bridge MetalContext *)opaque;
        @synchronized(context_lock(r)) {
            end_render(r);
            flush_render(r);
            id<MTLCommandBuffer> command = ordered_command(r);
            command.label = @"finish";
            [command commit];
            [command waitUntilCompleted];
            return command.status == MTLCommandBufferStatusCompleted ? 0 : -1;
        }
    }
}

static int fill_now(void *opaque, void *handle, uint64_t va, uint64_t bytes,
                    const void *pattern, uint32_t unit)
{
    @autoreleasepool {
        MetalContext *r = (__bridge MetalContext *)opaque;
        MetalSpace *space = (__bridge MetalSpace *)handle;
        if (@available(macOS 26.4, *)) {
            uint64_t mask = (1ull << space->windowBits) - 1;
            if (!bytes || !unit || unit > 16 || bytes % unit ||
                (va >> space->windowBits) !=
                    ((va + bytes - 1) >> space->windowBits)) {
                return -1;
            }
            @synchronized(context_lock(r)) {
                id<MTLBuffer> target =
                    space_window(r, space, (uint32_t)(va >> space->windowBits));
                id<MTLBuffer> source = [r->device
                    newBufferWithLength:bytes
                                options:MTLResourceStorageModeShared];
                id<MTLCommandBuffer> command = operation_command(r);
                if (!target || !source || !command) {
                    return -1;
                }
                uint8_t *contents = source.contents;
                for (uint64_t at = 0; at < bytes; at += unit) {
                    memcpy(contents + at, pattern, unit);
                }
                id<MTLBlitCommandEncoder> blit = [command blitCommandEncoder];
                [blit copyFromBuffer:source
                         sourceOffset:0
                             toBuffer:target
                    destinationOffset:va & mask
                                 size:bytes];
                [blit endEncoding];
                return submit_batched(r, command);
            }
        }
        return -1;
    }
}

static int copy_buffer_now(void *opaque, void *handle, uint64_t to,
                           uint64_t from, uint64_t bytes)
{
    @autoreleasepool {
        MetalContext *r = (__bridge MetalContext *)opaque;
        MetalSpace *space = (__bridge MetalSpace *)handle;
        if (@available(macOS 26.4, *)) {
            uint64_t mask = (1ull << space->windowBits) - 1;
            @synchronized(context_lock(r)) {
                id<MTLBuffer> target =
                    space_window(r, space, (uint32_t)(to >> space->windowBits));
                id<MTLBuffer> source = space_window(
                    r, space, (uint32_t)(from >> space->windowBits));
                id<MTLCommandBuffer> command = operation_command(r);
                if (!target || !source || !command) {
                    return -1;
                }
                id<MTLBlitCommandEncoder> blit = [command blitCommandEncoder];
                [blit copyFromBuffer:source
                         sourceOffset:from & mask
                             toBuffer:target
                    destinationOffset:to & mask
                                 size:bytes];
                [blit endEncoding];
                return submit_batched(r, command);
            }
        }
        return -1;
    }
}

static id<MTLComputePipelineState> packed_turn(MetalContext *r)
{
    if (!r->packedTurn) {
        NSError *error = nil;
        if (!r->clearLibrary) {
            r->clearLibrary =
                builtin_library(r->device, @(clear_source), "clear");
        }
        r->packedTurn = compute_state(
            r, [r->clearLibrary newFunctionWithName:@"packed16_turn"], &error);
        if (!r->packedTurn) {
            metal_report(THUFUR_REPORT_ERROR,
                         error.description.UTF8String ?: "allocation failed",
                         "Building the built-in texel turn pipeline failed");
        }
    }
    return r->packedTurn;
}

static void turn(MetalContext *r, id<MTLCommandBuffer> command,
                 id<MTLBuffer> buffer, uint32_t first, uint32_t row,
                 uint32_t image, MTLSize size, BOOL left, id<MTLFence> fence)
{
    const uint32_t layout[4] = {first, row / 2, image / 2, left};
    id<MTLComputeCommandEncoder> compute = [command computeCommandEncoder];
    [compute waitForFence:fence];
    [compute setComputePipelineState:packed_turn(r)];
    [compute setBuffer:buffer offset:0 atIndex:0];
    [compute setBytes:layout length:sizeof(layout) atIndex:1];
    [compute dispatchThreads:size
        threadsPerThreadgroup:MTLSizeMake(MIN(size.width, 64), 1, 1)];
    [compute updateFence:fence];
    [compute endEncoding];
}

static int copy_image_now(void *opaque, void *handle, uint32_t slot,
                          uint32_t plane, uint32_t face, uint32_t mip,
                          const uint32_t box[6], uint64_t va, uint32_t row,
                          uint32_t image, uint32_t to_image)
{
    @autoreleasepool {
        MetalContext *r = (__bridge MetalContext *)opaque;
        MetalSpace *space = (__bridge MetalSpace *)handle;
        if (@available(macOS 26.4, *)) {
            uint64_t mask = (1ull << space->windowBits) - 1;
            @synchronized(context_lock(r)) {
                MetalSurface *surface = surface_at(r, slot);
                id<MTLTexture> texture = plane ? surface.stencilTexture
                                               : surface.depthTexture
                                                     ?: surface.texture;
                id<MTLBuffer> buffer =
                    space_window(r, space, (uint32_t)(va >> space->windowBits));
                id<MTLCommandBuffer> command = operation_command(r);
                if (!texture || !buffer || !command) {
                    return -1;
                }
                MTLOrigin origin = MTLOriginMake(box[0], box[1], box[2]);
                MTLSize size = MTLSizeMake(box[3], box[4], box[5]);
                /* Metal has no B4G4R4A4: its texels are stored turned, as
                 * D3D11's transfers store them, and turned at each copy. */
                BOOL turned = surface.format == 6 && !plane;
                uint64_t offset = va & mask;
                if (turned && (!packed_turn(r) || offset % 2 || row % 2 ||
                               image % 2 || !size.width || !size.height ||
                               !size.depth || offset / 2 > UINT32_MAX)) {
                    return -1;
                }
                id<MTLFence> fence = turned ? [r->device newFence] : nil;
                if (turned && to_image) {
                    /* Buffer copies move whole words. */
                    uint64_t start = offset & ~3ull;
                    uint64_t end = offset + (uint64_t)(size.depth - 1) * image +
                                   (uint64_t)(size.height - 1) * row +
                                   size.width * 2;
                    if (end > buffer.length) {
                        return -1;
                    }
                    end = MIN((end + 3) & ~3ull, buffer.length);
                    id<MTLBuffer> staging = [r->device
                        newBufferWithLength:end - start
                                    options:MTLResourceStorageModePrivate];
                    if (!staging) {
                        return -1;
                    }
                    id<MTLBlitCommandEncoder> copy =
                        [command blitCommandEncoder];
                    [copy copyFromBuffer:buffer
                             sourceOffset:start
                                 toBuffer:staging
                        destinationOffset:0
                                     size:end - start];
                    [copy updateFence:fence];
                    [copy endEncoding];
                    turn(r, command, staging, (uint32_t)(offset - start) / 2,
                         row, image, size, YES, fence);
                    buffer = staging;
                    offset -= start;
                }
                id<MTLBlitCommandEncoder> blit = [command blitCommandEncoder];
                if (turned && to_image) {
                    [blit waitForFence:fence];
                }
                if (to_image) {
                    [blit copyFromBuffer:buffer
                               sourceOffset:offset
                          sourceBytesPerRow:row
                        sourceBytesPerImage:image
                                 sourceSize:size
                                  toTexture:texture
                           destinationSlice:face
                           destinationLevel:mip
                          destinationOrigin:origin];
                } else {
                    [blit copyFromTexture:texture
                                     sourceSlice:face
                                     sourceLevel:mip
                                    sourceOrigin:origin
                                      sourceSize:size
                                        toBuffer:buffer
                               destinationOffset:offset
                          destinationBytesPerRow:row
                        destinationBytesPerImage:image];
                }
                if (turned && !to_image) {
                    [blit updateFence:fence];
                }
                [blit endEncoding];
                if (turned && !to_image) {
                    turn(r, command, buffer, (uint32_t)(offset / 2), row, image,
                         size, NO, fence);
                }
                return submit_batched(r, command);
            }
        }
        return -1;
    }
}

/* Work on guest memory stays in order with draws parked on the worker. */
int space_barrier(void *opaque)
{
    MetalContext *r = (__bridge MetalContext *)opaque;
    return draw_queue_status(r,
                             ^{
                               return barrier_now(opaque);
                             })
               ? 0
               : barrier_now(opaque);
}

int space_fill(void *opaque, void *handle, uint64_t va, uint64_t bytes,
               const void *pattern, uint32_t unit)
{
    MetalContext *r = (__bridge MetalContext *)opaque;
    NSData *held = [NSData dataWithBytes:pattern length:unit];
    return draw_queue_status(r,
                             ^{
                               return fill_now(opaque, handle, va, bytes,
                                               held.bytes, unit);
                             })
               ? 0
               : fill_now(opaque, handle, va, bytes, held.bytes, unit);
}

int space_copy_buffer(void *opaque, void *handle, uint64_t to, uint64_t from,
                      uint64_t bytes)
{
    MetalContext *r = (__bridge MetalContext *)opaque;
    return draw_queue_status(r,
                             ^{
                               return copy_buffer_now(opaque, handle, to, from,
                                                      bytes);
                             })
               ? 0
               : copy_buffer_now(opaque, handle, to, from, bytes);
}

int space_copy_image(void *opaque, void *handle, uint32_t slot, uint32_t plane,
                     uint32_t face, uint32_t mip, const uint32_t box[6],
                     uint64_t va, uint32_t row, uint32_t image,
                     uint32_t to_image)
{
    MetalContext *r = (__bridge MetalContext *)opaque;
    uint32_t b0 = box[0], b1 = box[1], b2 = box[2], b3 = box[3], b4 = box[4],
             b5 = box[5];
    return draw_queue_status(
               r,
               ^{
                 const uint32_t held[6] = {b0, b1, b2, b3, b4, b5};
                 return copy_image_now(opaque, handle, slot, plane, face, mip,
                                       held, va, row, image, to_image);
               })
               ? 0
               : copy_image_now(opaque, handle, slot, plane, face, mip, box, va,
                                row, image, to_image);
}
