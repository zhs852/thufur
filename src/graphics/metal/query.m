#include "internal.h"

@interface MetalQueryChunk : NSObject
@property(nonatomic, strong) id<MTLBuffer> buffer;
@property(nonatomic, strong) id<MTLCommandBuffer> command;
@property(nonatomic, strong) NSSet<MetalSubmission *> *owners;
@property(nonatomic) uint32_t count;
@end
@implementation MetalQueryChunk
@end

@interface MetalQuerySnapshot : NSObject
@property(nonatomic, strong) NSArray<MetalQueryChunk *> *chunks;
@property(nonatomic, strong) id<MTLBuffer> stream, statistics;
@property(nonatomic, strong) NSSet<MetalSubmission *> *statisticsOwners;
@property(nonatomic, strong) id<MTLCommandBuffer> command;
@property(nonatomic) uint64_t samples;
@property(nonatomic) bool failed;
@property(nonatomic) bool timestamp;
@end
@implementation MetalQuerySnapshot
@end

static int ready(id<MTLCommandBuffer> command)
{
    return !command || command.status == MTLCommandBufferStatusCompleted ? 0
           : command.status == MTLCommandBufferStatusError               ? -4
                                                                         : 1;
}

static uint64_t samples(MetalQueryChunk *chunk)
{
    uint64_t sum = 0;
    const uint64_t *values = chunk.buffer.contents;
    for (uint32_t i = 0; i < chunk.count; i++) {
        sum += values[i];
    }
    return sum;
}

static int chunk_ready(MetalQueryChunk *chunk)
{
    int status = ready(chunk.command);
    bool failed = status < 0;
    if (status > 0) {
        return 1;
    }
    for (MetalSubmission *owner in chunk.owners) {
        @synchronized(owner) {
            if (owner.pending) {
                return 1;
            }
            failed |= owner.failed;
        }
    }
    return failed ? -4 : 0;
}

static void cut(MetalContext *r, uint32_t slot)
{
    if (!r->queryCount[slot]) {
        return;
    }
    flush_render(r);
    MetalQueryChunk *chunk = [MetalQueryChunk new];
    chunk.buffer = r->queryBuffers[slot];
    chunk.count = r->queryCount[slot];
    chunk.command = r->pending.lastObject.command;
    chunk.owners = r->queryOwners[slot];
    r->queryOwners[slot] = nil;
    if (!r->queryChunks[slot]) {
        r->queryChunks[slot] = [NSMutableArray array];
    }
    [r->queryChunks[slot] addObject:chunk];
    r->queryBuffers[slot] = nil;
    r->queryCount[slot] = 0;
}

/* Long active intervals reclaim completed chunks without waiting. Unfinished
 * chunks stay bounded by the device's admitted DMA/work budgets. */
static void collect(MetalContext *r, uint32_t slot)
{
    MetalQueryChunk *chunk;
    while ((chunk = r->queryChunks[slot].firstObject)) {
        int status = chunk_ready(chunk);
        if (status > 0) {
            break;
        }
        r->queryFailed[slot] |= status < 0;
        if (!status) {
            r->querySamples[slot] += samples(chunk);
        }
        [r->queryChunks[slot] removeObjectAtIndex:0];
    }
}

int query_select(void *opaque, uint32_t slot)
{
    MetalContext *r = (__bridge MetalContext *)opaque;
    if (!r || (slot != UINT32_MAX && slot >= THUFUR_QUERY_CONTEXTS)) {
        return -1;
    }
    @synchronized(context_lock(r)) {
        r->querySelected = slot + 1;
        return 0;
    }
}

static int statistics_select(void *opaque, uint32_t slot, uint32_t pixel)
{
    MetalContext *r = (__bridge MetalContext *)opaque;
    if (!r || pixel > 1 ||
        (slot != UINT32_MAX && slot >= THUFUR_QUERY_CONTEXTS)) {
        return -1;
    }
    @synchronized(context_lock(r)) {
        if (slot != UINT32_MAX && !r->statisticsBuffers[slot]) {
            id<MTLBuffer> buffer =
                [r->device newBufferWithLength:sizeof(ThufurPipelineStatistics)
                                       options:MTLResourceStorageModeShared];
            if (!buffer) {
                return -3;
            }
            int status = track_query(r, buffer);
            if (status) {
                return status;
            }
            memset(buffer.contents, 0, sizeof(ThufurPipelineStatistics));
            r->statisticsBuffers[slot] = buffer;
        }
        r->statisticsSelected = slot + 1;
        r->statisticsPixel = pixel != 0;
        return 0;
    }
}

id<MTLBuffer> query_statistics_buffer(MetalContext *r)
{
    if (!r->statisticsSelected) {
        return nil;
    }
    uint32_t slot = r->statisticsSelected - 1;
    if (r->submission) {
        if (!r->statisticsOwners[slot]) {
            r->statisticsOwners[slot] = [NSMutableSet set];
        }
        [r->statisticsOwners[slot] addObject:r->submission];
    }
    return r->statisticsBuffers[slot];
}

int query_read(void *opaque, uint32_t slot, uint64_t *value)
{
    MetalContext *r = (__bridge MetalContext *)opaque;
    if (!r || slot >= THUFUR_QUERY_CONTEXTS || !value) {
        return -1;
    }
    @synchronized(context_lock(r)) {
        cut(r, slot);
        if (drain(r)) {
            return -4;
        }
        collect(r, slot);
        *value = r->querySamples[slot];
        bool failed = r->queryFailed[slot];
        r->querySamples[slot] = 0;
        r->queryFailed[slot] = false;
        return failed ? -4 : 0;
    }
}

int query_prepare(MetalContext *r, uint32_t passes, id<MTLBuffer> *buffer)
{
    uint32_t slot = r->querySelected - 1;
    if (r->queryCount[slot] + passes > THUFUR_QUERY_DRAWS) {
        cut(r, slot);
    }
    collect(r, slot);
    if (!r->queryBuffers[slot]) {
        r->queryBuffers[slot] =
            [r->device newBufferWithLength:THUFUR_QUERY_DRAWS * sizeof(uint64_t)
                                   options:MTLResourceStorageModeShared];
        if (!r->queryBuffers[slot]) {
            return -3;
        }
        int status = track_query(r, r->queryBuffers[slot]);
        if (status) {
            r->queryBuffers[slot] = nil;
            return status;
        }
        memset(r->queryBuffers[slot].contents, 0,
               THUFUR_QUERY_DRAWS * sizeof(uint64_t));
    }
    *buffer = r->queryBuffers[slot];
    return 0;
}

/* Record ownership only when a draw actually reserves a visibility result.
 * A rejected pass must not attach its failure to earlier valid samples. */
size_t query_offset(MetalContext *r)
{
    uint32_t slot = r->querySelected - 1;
    if (r->submission) {
        if (!r->queryOwners[slot]) {
            r->queryOwners[slot] = [NSMutableSet set];
        }
        [r->queryOwners[slot] addObject:r->submission];
    }
    return r->queryCount[slot]++ * sizeof(uint64_t);
}

static int snapshot_take(void *opaque, uint32_t slot, void *stream, void **out)
{
    MetalContext *r = (__bridge MetalContext *)opaque;
    if (!r || !out || (slot != UINT32_MAX && slot >= THUFUR_QUERY_CONTEXTS)) {
        return -1;
    }
    @autoreleasepool {
        @synchronized(context_lock(r)) {
            MetalQuerySnapshot *snapshot = [MetalQuerySnapshot new];
            id<MTLBuffer> statistics =
                slot == UINT32_MAX ? nil : r->statisticsBuffers[slot];
            if (stream || statistics) {
                flush_render(r);
                snapshot.command = ordered_command(r);
                id<MTLBlitCommandEncoder> blit =
                    [snapshot.command blitCommandEncoder];
                if (!blit) {
                    return -4;
                }
                for (unsigned part = 0; part < 2; part++) {
                    id<MTLBuffer> source =
                        part ? statistics : (__bridge id<MTLBuffer>)stream;
                    if (!source) {
                        continue;
                    }
                    size_t bytes = part ? sizeof(ThufurPipelineStatistics)
                                        : sizeof(ThufurStreamState);
                    id<MTLBuffer> target = [r->device
                        newBufferWithLength:bytes
                                    options:MTLResourceStorageModeShared];
                    int status = target ? track_query(r, target) : -3;
                    if (status) {
                        [blit endEncoding];
                        return status;
                    }
                    [blit copyFromBuffer:source
                             sourceOffset:0
                                 toBuffer:target
                        destinationOffset:0
                                     size:bytes];
                    if (part) {
                        snapshot.statistics = target;
                        snapshot.statisticsOwners = r->statisticsOwners[slot];
                        r->statisticsOwners[slot] = nil;
                    } else {
                        snapshot.stream = target;
                    }
                }
                [blit endEncoding];
                if (enqueue(r, snapshot.command)) {
                    return -4;
                }
            }
            if (slot != UINT32_MAX) {
                cut(r, slot);
                snapshot.chunks = r->queryChunks[slot];
                snapshot.samples = r->querySamples[slot];
                snapshot.failed = r->queryFailed[slot];
                r->queryChunks[slot] = nil;
                r->querySamples[slot] = 0;
                r->queryFailed[slot] = false;
            }
            snapshot.failed |= r->failed;
            *out = (__bridge_retained void *)snapshot;
            return 0;
        }
    }
}

static int timestamp_take(void *opaque, void **out)
{
    MetalContext *r = (__bridge MetalContext *)opaque;
    if (!r || !out) {
        return -1;
    }
    @autoreleasepool {
        @synchronized(context_lock(r)) {
            if (r->failed) {
                return -4;
            }
            if (!r->timestampMarker) {
                id<MTLBuffer> marker = [r->device
                    newBufferWithLength:sizeof(uint32_t)
                                options:MTLResourceStorageModeShared];
                if (!marker) {
                    return -3;
                }
                int status = track_query(r, marker);
                if (status) {
                    return status;
                }
                r->timestampMarker = marker;
            }
            flush_render(r);
            MetalQuerySnapshot *snapshot = [MetalQuerySnapshot new];
            snapshot.timestamp = true;
            snapshot.command = ordered_command(r);
            id<MTLBlitCommandEncoder> blit =
                [snapshot.command blitCommandEncoder];
            if (!blit) {
                return -4;
            }
            // Empty encoders may be omitted. A real marker also timestamps idle
            // queues, without a counter-buffer pool or a CPU completion wait.
            [blit fillBuffer:r->timestampMarker
                       range:NSMakeRange(0, sizeof(uint32_t))
                       value:0];
            [blit endEncoding];
            if (enqueue(r, snapshot.command)) {
                return -4;
            }
            *out = (__bridge_retained void *)snapshot;
            return 0;
        }
    }
}

static int snapshot_poll(void *opaque, void *handle, uint64_t *value,
                         ThufurStreamState *state)
{
    (void)opaque;
    MetalQuerySnapshot *snapshot = (__bridge MetalQuerySnapshot *)handle;
    if (!snapshot || !value || !state) {
        return -1;
    }
    int status = ready(snapshot.command);
    bool failed = snapshot.failed || status < 0;
    if (status > 0) {
        return 1;
    }
    for (MetalSubmission *owner in snapshot.statisticsOwners) {
        @synchronized(owner) {
            if (owner.pending) {
                return 1;
            }
            failed |= owner.failed;
        }
    }
    if (snapshot.timestamp) {
        double time = snapshot.command.GPUEndTime * THUFUR_TIMESTAMP_HZ;
        if (failed || !isfinite(time) || time <= 0 || time >= 0x1p64) {
            return -4;
        }
        *value = (uint64_t)time;
        memset(state, 0, sizeof(*state));
        return 0;
    }
    uint64_t total = snapshot.samples;
    for (MetalQueryChunk *chunk in snapshot.chunks) {
        status = chunk_ready(chunk);
        if (status > 0) {
            return 1;
        }
        failed |= status < 0;
        if (!status) {
            total += samples(chunk);
        }
    }
    if (failed) {
        return -4;
    }
    *value = total;
    memset(state, 0, sizeof(*state));
    if (snapshot.stream) {
        memcpy(state, snapshot.stream.contents, sizeof(*state));
    }
    return 0;
}

static int statistics_poll(void *opaque, void *handle,
                           ThufurPipelineStatistics *statistics)
{
    if (!statistics) {
        return -1;
    }
    uint64_t samples = 0;
    ThufurStreamState stream = {0};
    int status = snapshot_poll(opaque, handle, &samples, &stream);
    if (status) {
        return status;
    }
    MetalQuerySnapshot *snapshot = (__bridge MetalQuerySnapshot *)handle;
    if (snapshot.statistics) {
        memcpy(statistics, snapshot.statistics.contents, sizeof(*statistics));
    } else {
        memset(statistics, 0, sizeof(*statistics));
    }
    return 0;
}

static void snapshot_release(void *opaque, void *handle)
{
    (void)opaque;
    MetalQuerySnapshot *snapshot =
        (__bridge_transfer MetalQuerySnapshot *)handle;
    (void)snapshot;
}

EXPORT const ThufurSVGA3DQuerySnapshot *thufur_svga3d_query_snapshot(void)
{
    static const ThufurSVGA3DQuerySnapshot api = {
        sizeof(api),    snapshot_take,     snapshot_poll,  snapshot_release,
        timestamp_take, statistics_select, statistics_poll};
    return &api;
}
