#include "internal.h"

_Static_assert(sizeof(ThufurStreamState) == 96, "GPU stream-output counters");

@implementation MetalStreamBuffer
@end

/* Spare versions are not charged: they are bounded here and never exceed
 * what the context had charged while their readers were pending. */
#define VERSION_POOL_BYTES (16u << 20)

void version_pool_add(MetalContext *r, MetalStreamBuffer *buffer)
{
    os_unfair_lock_lock(&r->versionLock);
    if (!r->failed &&
        r->versionPoolBytes + buffer.storage.length <= VERSION_POOL_BYTES) {
        [r->versionPool addObject:buffer];
        r->versionPoolBytes += buffer.storage.length;
    }
    os_unfair_lock_unlock(&r->versionLock);
}

void version_pool_clear(MetalContext *r)
{
    os_unfair_lock_lock(&r->versionLock);
    [r->versionPool removeAllObjects];
    r->versionPoolBytes = 0;
    os_unfair_lock_unlock(&r->versionLock);
}

/* Storage for a version of `bytes`: a spare of that exact length, whose
 * contents the complete upload that follows replaces, or new memory. */
static MetalStreamBuffer *version_storage(MetalContext *r, NSUInteger bytes)
{
    MetalStreamBuffer *buffer = nil;
    os_unfair_lock_lock(&r->versionLock);
    for (NSUInteger i = r->versionPool.count; i-- > 0;) {
        if (r->versionPool[i].storage.length == bytes) {
            buffer = r->versionPool[i];
            [r->versionPool removeObjectAtIndex:i];
            r->versionPoolBytes -= bytes;
            break;
        }
    }
    os_unfair_lock_unlock(&r->versionLock);
    if (buffer) {
        return buffer;
    }
    buffer = [MetalStreamBuffer new];
    buffer.storage =
        [r->device newBufferWithLength:bytes
                               options:MTLResourceStorageModeShared];
    buffer.filled =
        [r->device newBufferWithLength:8 options:MTLResourceStorageModeShared];
    return buffer.storage && buffer.filled ? buffer : nil;
}

/* A new version of an input buffer joins the open render pass: the draws
 * already recorded keep the version they read, so nothing is submitted for
 * it. Only pressure drains, inside the reservation. */
static int reserve_buffer(MetalContext *r, uint32_t sid, MetalStreamBuffer *old,
                          uint64_t bytes)
{
    if (!old) {
        return reserve_image(r, sid, 0, bytes);
    }
    MetalResident *entry = old.cache;
    entry.busy++;
    int status;
    @try {
        status = retire_pending(r, NO);
        if (!status) {
            status = reserve_working(r, bytes);
        }
    } @finally {
        entry.busy--;
    }
    return status;
}

/* Storage stays charged until the last work that may read it retires, which
 * is the open chunk when it holds any. A replaced version then becomes a
 * spare. */
static void release_buffer(MetalContext *r, void *handle, BOOL spare)
{
    MetalStreamBuffer *buffer = (__bridge_transfer MetalStreamBuffer *)handle;
    discard_derived(r, buffer.renderView);
    buffer.renderView = nil;
    /* A placed buffer's bytes are its allocation's, charged to nothing. */
    if (buffer.segment) {
        return;
    }
    uint64_t bytes = buffer.storage.allocatedSize + buffer.filled.allocatedSize;
    MetalResident *entry = buffer.cache;
    if (entry) {
        resident_storage(r, entry.sid, bytes, 0);
        entry.buffer = nil;
        buffer.cache = nil;
    }
    r->bytes -= bytes;
    MetalPending *last =
        r->encoding.operations ? r->encoding : r->pending.lastObject;
    BOOL read = retire_resource(r, bytes, last);
    if (!spare || buffer.storageOffset || buffer.filledOffset ||
        buffer.typedViews.count) {
        return;
    }
    if (!read) {
        version_pool_add(r, buffer);
        return;
    }
    if (!last.versions) {
        last.versions = [NSMutableArray array];
    }
    [last.versions addObject:buffer];
}

/* Consumes the caller's reference to `old`. */
static int adopt_version(MetalContext *r, MetalStreamBuffer *old,
                         MetalStreamBuffer *buffer)
{
    MetalResident *entry = old.cache;
    if (!entry || entry.buffer != old || surface_at(r, entry.sid)) {
        return -1;
    }
    uint64_t bytes = buffer.storage.allocatedSize + buffer.filled.allocatedSize;
    int status = reserve_buffer(r, entry.sid, old, bytes);
    if (status) {
        return status;
    }
    memcpy(buffer.filled.contents, old.filled.contents, 8);
    r->bytes += bytes;
    old.cache = nil;
    entry.buffer = buffer;
    buffer.cache = entry;
    resident_storage(r, entry.sid,
                     old.storage.allocatedSize + old.filled.allocatedSize,
                     bytes);
    release_buffer(r, (__bridge void *)old, YES);
    return 0;
}

static int make_buffer(void *opaque, uint32_t sid, uint32_t bytes,
                       const void *initial, void **handle, void **data)
{
    @autoreleasepool {

        MetalContext *r = (__bridge MetalContext *)opaque;
        if (!r || !bytes || (!initial && sid == UINT32_MAX) || !handle ||
            !data) {
            return -1;
        }
        @synchronized(context_lock(r)) {
            MetalResident *entry = r->resident[@(sid)];
            if (sid != UINT32_MAX &&
                (!entry || entry.buffer || surface_at(r, sid))) {
                return -1;
            }
            int status = reserve_image(r, sid, 0, (uint64_t)bytes + 8);
            if (status) {
                return status;
            }
            MetalStreamBuffer *buffer = [MetalStreamBuffer new];
            buffer.storage =
                initial ? [r->device
                              newBufferWithBytes:initial
                                          length:bytes
                                         options:MTLResourceStorageModeShared]
                        : [r->device
                              newBufferWithLength:bytes
                                          options:MTLResourceStorageModeShared];
            buffer.filled =
                [r->device newBufferWithLength:8
                                       options:MTLResourceStorageModeShared];
            if (!buffer.storage || !buffer.filled) {
                return -3;
            }
            memset(buffer.filled.contents, 0, 8);
            status = reserve_image(r, sid, 0,
                                   buffer.storage.allocatedSize +
                                       buffer.filled.allocatedSize);
            if (status) {
                return status;
            }
            r->bytes +=
                buffer.storage.allocatedSize + buffer.filled.allocatedSize;
            if (entry) {
                entry.buffer = buffer;
                buffer.cache = entry;
                resident_storage(r, sid, 0,
                                 buffer.storage.allocatedSize +
                                     buffer.filled.allocatedSize);
            }
            *data = buffer.storage.contents;
            *handle = (__bridge_retained void *)buffer;
            return 0;
        }
    }
}

int stream_buffer(void *opaque, uint32_t bytes, const void *initial,
                  void **handle, void **data)
{
    return make_buffer(opaque, UINT32_MAX, bytes, initial, handle, data);
}

int stream_cached_buffer(void *opaque, uint32_t sid, uint32_t bytes,
                         const void *initial, void **handle, void **data)
{
    if (sid == UINT32_MAX) {
        return -1;
    }
    return make_buffer(opaque, sid, bytes, initial, handle, data);
}

/* While the draw worker runs, the version's bookkeeping queues behind the
 * draws that read the old one, so decoding goes on to fill the new storage
 * instead of waiting for them. */
int stream_replace_buffer(void *opaque, void *handle, void **replacement,
                          void **data)
{
    @autoreleasepool {

        MetalContext *r = (__bridge MetalContext *)opaque;
        MetalStreamBuffer *old = (__bridge MetalStreamBuffer *)handle;
        if (!r || !old || old.segment || !replacement || !data) {
            return -1;
        }
        NSUInteger bytes = old.storage.length;
        if (bytes <= VERSION_POOL_BYTES && atomic_load(&r->drawQueued) &&
            pthread_equal(pthread_self(), r->drawThread)) {
            MetalStreamBuffer *buffer = version_storage(r, bytes);
            if (!buffer) {
                return -3;
            }
            if (draw_queue_status(r, ^{
                  int status;
                  @synchronized(context_lock(r)) {
                      status = adopt_version(r, old, buffer);
                  }
                  return status;
                })) {
                *data = buffer.storage.contents;
                *replacement = (__bridge_retained void *)buffer;
                return 0;
            }
            version_pool_add(r, buffer);
        }
        @synchronized(context_lock(r)) {
            MetalResident *entry = old.cache;
            if (!entry || entry.buffer != old || surface_at(r, entry.sid)) {
                return -1;
            }
            int status = reserve_buffer(r, entry.sid, old, (uint64_t)bytes + 8);
            if (status) {
                return status;
            }
            MetalStreamBuffer *buffer = version_storage(r, bytes);
            if (!buffer) {
                return -3;
            }
            status = adopt_version(r, old, buffer);
            if (status) {
                return status;
            }
            *data = buffer.storage.contents;
            *replacement = (__bridge_retained void *)buffer;
            return 0;
        }
    }
}

void stream_release_buffer(void *opaque, void *handle)
{
    @autoreleasepool {

        MetalContext *r = (__bridge MetalContext *)opaque;
        if (!handle) {
            return;
        }
        @synchronized(context_lock(r)) {
            flush_render(r);
            release_buffer(r, handle, NO);
        }
    }
}

int stream_filled(void *opaque, void *handle, uint64_t *value, bool write)
{
    @autoreleasepool {

        MetalContext *r = (__bridge MetalContext *)opaque;
        MetalStreamBuffer *buffer = (__bridge MetalStreamBuffer *)handle;
        if (!r || !buffer || !value ||
            (write && *value > buffer.storage.length)) {
            return -1;
        }
        @synchronized(context_lock(r)) {
            if (drain(r)) {
                return -4;
            }
            if (write) {
                memcpy(buffer.filled.contents, value, 8);
            } else {
                memcpy(value, buffer.filled.contents, 8);
            }
            return 0;
        }
    }
}

void *stream_context(void *opaque, const ThufurStreamState *state)
{
    @autoreleasepool {

        MetalContext *r = (__bridge MetalContext *)opaque;
        if (!r || !state) {
            return NULL;
        }
        @synchronized(context_lock(r)) {
            if (reserve_resource(r, 0, sizeof(*state))) {
                return NULL;
            }
            id<MTLBuffer> buffer =
                [r->device newBufferWithBytes:state
                                       length:sizeof(*state)
                                      options:MTLResourceStorageModeShared];
            if (!buffer) {
                return NULL;
            }
            if (reserve_resource(r, 0, buffer.allocatedSize)) {
                return NULL;
            }
            r->bytes += buffer.allocatedSize;
            return (__bridge_retained void *)buffer;
        }
    }
}

void stream_release_context(void *opaque, void *handle)
{
    @autoreleasepool {

        MetalContext *r = (__bridge MetalContext *)opaque;
        id<MTLBuffer> buffer = (__bridge_transfer id<MTLBuffer>)handle;
        if (!buffer) {
            return;
        }
        @synchronized(context_lock(r)) {
            flush_render(r);
            r->bytes -= buffer.allocatedSize;
            retire_resource(r, buffer.allocatedSize, r->pending.lastObject);
        }
    }
}

int stream_state(void *opaque, void *handle, ThufurStreamState *state)
{
    @autoreleasepool {

        MetalContext *r = (__bridge MetalContext *)opaque;
        id<MTLBuffer> buffer = (__bridge id<MTLBuffer>)handle;
        if (!r || !buffer || !state) {
            return -1;
        }
        @synchronized(context_lock(r)) {
            if (drain(r)) {
                return -4;
            }
            memcpy(state, buffer.contents, sizeof(*state));
            return 0;
        }
    }
}

id<MTLComputePipelineState> stream_pipeline(MetalContext *r, NSString *name)
{
    if (!r->streamShader) {
        if (defer_draw(r)) {
            return nil;
        }
        id<MTLLibrary> library =
            builtin_library(r->device, @(thufur_stream_source()), "stream");
        if (!library) {
            return nil;
        }
        r->streamShader = [MetalShader new];
        r->streamShader.library = library;
    }
    return compute_pipeline(r, r->streamShader, name);
}

int stream_sync(void *opaque)
{
    @autoreleasepool {
        MetalContext *r = (__bridge MetalContext *)opaque;
        @synchronized(context_lock(r)) {
            return drain(r);
        }
    }
}

int stream_copy_view(void *opaque, void *handle, uint64_t offset, uint32_t sid,
                     uint32_t width, uint32_t count, uint32_t unit)
{
    @autoreleasepool {
        MetalContext *r = (__bridge MetalContext *)opaque;
        @synchronized(context_lock(r)) {
            id<MTLBuffer> storage =
                ((__bridge MetalStreamBuffer *)handle).storage;
            MetalSurface *s = surface_at(r, sid);
            uint32_t rows = width ? count / width : 0,
                     rest = count - rows * width;
            if (!storage || !s.texture || s.samples > 1 || !count ||
                surface_rewritten(s) ||
                (thufur_texel_unit(s.format) ?: 4) != unit ||
                s.texture.width < width ||
                s.texture.height < rows + (rest != 0) ||
                offset + (uint64_t)count * unit > storage.length) {
                return -1;
            }
            size_t stride = (size_t)width * unit,
                   tail = rest ? (size_t)(width - rest) * unit : 0;
            id<MTLBuffer> zero = tail ? staging_buffer(r, tail) : nil;
            if (tail && !zero) {
                return -3;
            }
            if (zero) {
                memset(zero.contents, 0, tail);
            }
            id<MTLCommandBuffer> command = operation_command(r);
            id<MTLBlitCommandEncoder> blit = [command blitCommandEncoder];
            if (!blit) {
                return -4;
            }
            if (rows) {
                [blit copyFromBuffer:storage
                           sourceOffset:offset
                      sourceBytesPerRow:stride
                    sourceBytesPerImage:stride * rows
                             sourceSize:MTLSizeMake(width, rows, 1)
                              toTexture:s.texture
                       destinationSlice:0
                       destinationLevel:0
                      destinationOrigin:MTLOriginMake(0, 0, 0)];
            }
            if (rest) {
                [blit copyFromBuffer:storage
                           sourceOffset:offset + stride * rows
                      sourceBytesPerRow:rest * unit
                    sourceBytesPerImage:rest * unit
                             sourceSize:MTLSizeMake(rest, 1, 1)
                              toTexture:s.texture
                       destinationSlice:0
                       destinationLevel:0
                      destinationOrigin:MTLOriginMake(0, rows, 0)];
                [blit copyFromBuffer:zero
                           sourceOffset:0
                      sourceBytesPerRow:tail
                    sourceBytesPerImage:tail
                             sourceSize:MTLSizeMake(width - rest, 1, 1)
                              toTexture:s.texture
                       destinationSlice:0
                       destinationLevel:0
                      destinationOrigin:MTLOriginMake(rest, rows, 0)];
            }
            [blit endEncoding];
            return zero ? submit_staging(r, command, zero)
                        : submit_batched(r, command);
        }
    }
}

int stream_capture(MetalContext *r, const ThufurGeometryDraw *draw,
                   id<MTLComputeCommandEncoder> compute, id<MTLBuffer> vertices,
                   id<MTLBuffer> arguments, uint32_t width, uint32_t maximum,
                   uint32_t stride)
{
    if (!draw->capture) {
        return 0;
    }
    id<MTLBuffer> state = (__bridge id<MTLBuffer>)draw->stream;
    id<MTLComputePipelineState> count =
                                    stream_pipeline(r, @"thufur_stream_count"),
                                capture = stream_pipeline(
                                    r, @"thufur_stream_capture");
    if (!state || !count || !capture) {
        return -4;
    }
    /* Written and read inside this encoder. Allocating through the working
     * set here could publish the chunk with the encoder still open. */
    if (!r->streamSpan) {
        r->streamSpan =
            [r->device newBufferWithLength:4 * sizeof(ThufurStreamDraw)
                                   options:MTLResourceStorageModePrivate];
    }
    id<MTLBuffer> span = r->streamSpan;
    if (!span) {
        return -3;
    }
    const ThufurStreamPlan *plans[] = {
        &draw->stream_plan, &draw->additional_streams[0],
        &draw->additional_streams[1], &draw->additional_streams[2]};
    for (unsigned stream = 0; stream < 4; stream++) {
        if (!plans[stream]->targets) {
            continue;
        }
        if ((stream + 1) * 16 > arguments.length) {
            return -1;
        }
        [compute setBytes:plans[stream]
                   length:sizeof(*plans[stream])
                  atIndex:0];
        [compute setBuffer:state offset:0 atIndex:1];
        [compute setBytes:&draw->stream_targets
                   length:sizeof(draw->stream_targets)
                  atIndex:2];
        [compute setBuffer:arguments offset:stream * 16 atIndex:3];
        [compute setBuffer:span
                    offset:stream * sizeof(ThufurStreamDraw)
                   atIndex:4];
        uint32_t params[] = {width, stream, stride, 0};
        [compute setBytes:params length:sizeof(params) atIndex:5];
        for (unsigned i = 0; i < 4; i++) {
            MetalStreamBuffer *buffer =
                (__bridge MetalStreamBuffer *)draw->stream_buffers[i];
            if ((draw->stream_targets.mask & (1u << i)) &&
                (!buffer ||
                 buffer.storageOffset + draw->stream_targets.lengths[i] >
                     buffer.storage.length)) {
                return -1;
            }
            [compute setBuffer:buffer.filled ?: state
                        offset:buffer.filled ? buffer.filledOffset : 0
                       atIndex:10 + i];
        }
        [compute setComputePipelineState:count];
        [compute dispatchThreads:MTLSizeMake(1, 1, 1)
            threadsPerThreadgroup:MTLSizeMake(1, 1, 1)];
        [compute memoryBarrierWithScope:MTLBarrierScopeBuffers];
        [compute setBuffer:vertices offset:0 atIndex:1];
        for (unsigned i = 0; i < 4; i++) {
            MetalStreamBuffer *buffer =
                (__bridge MetalStreamBuffer *)draw->stream_buffers[i];
            [compute setBuffer:buffer.storage ?: state
                        offset:buffer.storage ? buffer.storageOffset : 0
                       atIndex:10 + i];
        }
        [compute setComputePipelineState:capture];
        if (maximum) {
            [compute dispatchThreads:MTLSizeMake(maximum, 1, 1)
                threadsPerThreadgroup:MTLSizeMake(
                                          MIN(maximum,
                                              capture.threadExecutionWidth),
                                          1, 1)];
        }
        [compute memoryBarrierWithScope:MTLBarrierScopeBuffers];
    }
    return 0;
}

int stream_bind(void *opaque, void *handle, const ThufurStreamTargets *targets,
                void *const handles[4])
{
    @autoreleasepool {

        MetalContext *r = (__bridge MetalContext *)opaque;
        id<MTLBuffer> state = (__bridge id<MTLBuffer>)handle;
        if (!r || !state || !targets || !handles || targets->mask > 15) {
            return -1;
        }
        @synchronized(context_lock(r)) {
            for (unsigned i = 0; i < 4; i++) {
                if (!(targets->mask & (1u << i))) {
                    continue;
                }
                MetalStreamBuffer *buffer =
                    (__bridge MetalStreamBuffer *)handles[i];
                if (!buffer ||
                    buffer.storageOffset + targets->lengths[i] >
                        buffer.storage.length ||
                    (targets->offsets[i] != UINT32_MAX &&
                     targets->offsets[i] > targets->lengths[i])) {
                    return -1;
                }
            }
            id<MTLComputePipelineState> pipeline =
                stream_pipeline(r, @"thufur_stream_bind");
            if (!pipeline) {
                return -4;
            }
            id<MTLCommandBuffer> command = operation_command(r);
            id<MTLComputeCommandEncoder> compute =
                [command computeCommandEncoder];
            profile_name(compute, "stream");
            if (!compute) {
                return -4;
            }
            [compute setComputePipelineState:pipeline];
            [compute setBytes:targets length:sizeof(*targets) atIndex:0];
            [compute setBuffer:state offset:0 atIndex:1];
            for (unsigned i = 0; i < 4; i++) {
                MetalStreamBuffer *buffer =
                    (__bridge MetalStreamBuffer *)handles[i];
                [compute setBuffer:buffer ? buffer.filled : state
                            offset:buffer ? buffer.filledOffset : 0
                           atIndex:10 + i];
            }
            [compute dispatchThreads:MTLSizeMake(1, 1, 1)
                threadsPerThreadgroup:MTLSizeMake(1, 1, 1)];
            [compute endEncoding];
            return submit_batched(r, command);
        }
    }
}
