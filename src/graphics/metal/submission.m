#include "draw-internal.h"

static void release_flush(MetalContext *, BOOL wait);
int completed(MetalContext *r, id<MTLCommandBuffer> command,
              MetalSubmission *submission)
{
    uint64_t started = r->profile ? now_ns() : 0;
    [command waitUntilCompleted];
    if (r->profile) {
        r->profileWaitNs += now_ns() - started;
        profile_gpu(command);
    }
    if (command.status != MTLCommandBufferStatusCompleted || command.error) {
        metal_report(THUFUR_REPORT_ERROR,
                     command.error.description.UTF8String ?: "incomplete",
                     /* The display error's message, GPU_COMMAND_FAILED. */
                     "A GPU command buffer failed");
        if (submission) {
            @synchronized(submission) {
                submission.failed = YES;
            }
        }
        /* A retired packet's error belongs to its token, not the packet that
         * happens to be decoding when its storage is reclaimed. */
        if (!submission || submission == r->submission) {
            r->failed = YES;
        }
        return -4;
    }
    return 0;
}

/* Ends the open run of dispatches. A barrier the run took inside it orders
 * the run before everything after it too, so the command buffer waits here
 * as a D3D12 barrier would make the next one wait. */
void chain_end(MetalContext *r)
{
    if (!r->chain) {
        return;
    }
    [r->chain endEncoding];
    r->chain = nil;
    if (r->chainBarriers) {
        r->chainBarriers = NO;
        id<MTLCommandBuffer> command = r->encoding.command;
        /* As in a barrier: a mapping still in flight keeps its own value. */
        [command encodeWaitForEvent:r->orderEvent value:r->orderValue];
        [command encodeSignalEvent:r->orderEvent value:++r->orderValue];
        [command encodeWaitForEvent:r->orderEvent value:r->orderValue];
    }
}

void clears_settle(MetalContext *r, MTLRenderPassDescriptor *pass)
{
    chain_end(r);
    MetalPending *pending = r->encoding;
    for (MetalClear *clear in pending.clears) {
        BOOL taken = NO;
        if (clear->depthAspect) {
            MTLRenderPassDepthAttachmentDescriptor *a = pass.depthAttachment;
            if (a.texture == clear->texture && !a.level && !a.slice) {
                a.loadAction = MTLLoadActionClear;
                a.clearDepth = clear->depth;
                taken = YES;
            }
        }
        for (unsigned i = 0;
             pass && !clear->depthAspect && !taken && i < THUFUR_COLOR_TARGETS;
             i++) {
            MTLRenderPassColorAttachmentDescriptor *a =
                pass.colorAttachments[i];
            if (a.texture == clear->texture && !a.level && !a.slice &&
                !a.depthPlane) {
                a.loadAction = MTLLoadActionClear;
                a.clearColor = clear->color;
                taken = YES;
            }
        }
        if (taken) {
            continue;
        }
        MTLRenderPassDescriptor *own =
            [MTLRenderPassDescriptor renderPassDescriptor];
        if (clear->depthAspect) {
            own.depthAttachment.texture = clear->texture;
            own.depthAttachment.loadAction = MTLLoadActionClear;
            own.depthAttachment.storeAction = MTLStoreActionStore;
            own.depthAttachment.clearDepth = clear->depth;
        } else {
            own.colorAttachments[0].texture = clear->texture;
            own.colorAttachments[0].loadAction = MTLLoadActionClear;
            own.colorAttachments[0].storeAction = MTLStoreActionStore;
            own.colorAttachments[0].clearColor = clear->color;
        }
        id<MTLRenderCommandEncoder> encoder =
            [pending.command renderCommandEncoderWithDescriptor:own];
        if (encoder) {
            [encoder endEncoding];
        } else {
            r->failed = YES;
        }
    }
    pending.clears = nil;
}

/* Keeps a whole clear for the pass that draws to its texture next. The batch
 * counts it as an operation now and encodes it no later than its next
 * operation or flush. */
BOOL clear_defer(MetalContext *r, id<MTLTexture> texture, MTLClearColor color,
                 double depth, BOOL depthAspect)
{
    if (!r->batch || r->renderEncoder || r->encoding.renderPass) {
        return NO;
    }
    chain_end(r);
    if (reserve_operation(r)) {
        return NO;
    }
    if (!r->encoding) {
        r->encoding = [MetalPending new];
        r->encoding.command = ordered_command(r);
    }
    if (!r->encoding.command) {
        return NO;
    }
    NSMutableArray<MetalClear *> *clears =
        r->encoding.clears ?: [NSMutableArray array];
    /* A later clear of the same aspect replaces one still waiting. */
    for (NSUInteger i = clears.count; i-- > 0;) {
        if (clears[i]->texture == texture &&
            clears[i]->depthAspect == depthAspect) {
            [clears removeObjectAtIndex:i];
        }
    }
    MetalClear *clear = [MetalClear new];
    clear->texture = texture;
    clear->color = color;
    clear->depth = depth;
    clear->depthAspect = depthAspect;
    [clears addObject:clear];
    r->encoding.clears = clears;
    r->encoding.operations++;
    r->pendingOperations++;
    return YES;
}

static BOOL pass_clears(MTLRenderPassDescriptor *pass)
{
    BOOL clears = pass.depthAttachment.loadAction == MTLLoadActionClear;
    for (unsigned i = 0; i < THUFUR_COLOR_TARGETS; i++) {
        clears |= pass.colorAttachments[i].loadAction == MTLLoadActionClear;
    }
    return clears;
}

/* Close the open render pass, leaving its command buffer open for later
 * encoders. */
void end_render(MetalContext *r)
{
    chain_end(r);
    MetalPending *pending = r->encoding;
    if (!pending.draws.count && pending.renderPass &&
        pass_clears(pending.renderPass)) {
        /* A pass that took a clear and then recorded no draw still clears. */
        id<MTLRenderCommandEncoder> render = [pending.command
            renderCommandEncoderWithDescriptor:pending.renderPass];
        if (render) {
            [render endEncoding];
        } else {
            r->failed = YES;
        }
    }
    if (pending.draws.count) {
        if (pending.fetches.count) {
            /* Each fetch writes its own staging buffer and only reads guest
             * inputs. Join them at the encoder boundary before rendering. */
            id<MTLComputeCommandEncoder> compute =
                [pending.command computeCommandEncoderWithDispatchType:
                                     MTLDispatchTypeConcurrent];
            if (!compute) {
                r->failed = YES;
            } else {
                if (r->profile) {
                    compute.label = [NSString
                        stringWithFormat:@"assemble=%lu",
                                         (unsigned long)pending.fetches.count];
                }
                for (void (^assemble)(id<MTLComputeCommandEncoder>)
                         in pending.fetches) {
                    assemble(compute);
                }
                [compute endEncoding];
            }
        }
        BOOL built = YES;
        NSMutableIndexSet *left = nil;
        for (NSUInteger i = 0; i < pending.draws.count; i++) {
            id draw = pending.draws[i];
            if (draw_optional(r, draw)) {
                left = left ?: [NSMutableIndexSet indexSet];
                [left addIndex:i];
                continue;
            }
            built = draw_built(draw) && built;
        }
        if (left.count) {
            r->pipelineSkips += left.count;
            if (r->profile) {
                fprintf(stderr, "thufur_metal skipped draws=%lu of=%lu\n",
                        (unsigned long)left.count,
                        (unsigned long)pending.draws.count);
            }
        }
        id<MTLRenderCommandEncoder> render =
            built ? [pending.command
                        renderCommandEncoderWithDescriptor:pending.renderPass]
                  : nil;
        if (!render) {
            r->failed = YES;
        } else {
            r->renderPasses++;
            profile_label(r, render, pending.renderPass, pending.draws.count);
            dx_use_bindings(render, pending.indirect.array);
            for (NSUInteger i = 0; i < pending.draws.count; i++) {
                if (![left containsIndex:i]) {
                    draw_replay(pending.draws[i], render);
                }
            }
            [render endEncoding];
        }
    }
    release_later(r, pending.fetches);
    release_later(r, pending.draws);
    release_later(r, pending.indirect);
    pending.fetches = nil;
    pending.draws = nil;
    pending.indirect = nil;
    pending.renderPass = nil;
    [r->renderEncoder endEncoding];
    r->renderEncoder = nil;
    for (unsigned i = 0; i < THUFUR_COLOR_TARGETS; i++) {
        r->renderColors[i] = nil;
    }
    r->renderDepth = nil;
    r->renderStencil = nil;
    r->renderVisibility = nil;
    r->renderTables[0] = r->renderTables[1] = nil;
}

/* Publish at chunk, resource and observation boundaries. Retained inputs belong
 * to the command buffer's completion, including adjacent transfer encoders. */
void flush_render(MetalContext *r)
{
    uint64_t cpu = r->profile ? thread_ns() : 0;
    end_render(r);
    clears_settle(r, nil);
    if (r->encoding.operations) {
        r->encoding.submission = r->submission;
        commit_command(r, r->encoding.command);
        r->commands++;
        [r->pending addObject:r->encoding];
        if (r->profile) {
            fprintf(
                stderr,
                "thufur_metal submit wall_ns=%llu cpu_ns=%llu operations=%u draws=%u render_passes=%llu commands=%llu\n",
                now_ns(), thread_ns() - cpu, r->encoding.operations,
                r->renderDraws, r->renderPasses, r->commands);
        }
    }
    r->encoding = nil;
    r->renderDraws = 0;
    release_flush(r, NO);
}

/* Holds an object for the release thread. Only the thread that owns the
 * context's encoding calls this: the worker, or the frontend once joined. */
void release_later(MetalContext *r, id object)
{
    if (object) {
        [r->garbage addObject:object];
    }
}

/* `wait` drains pending releases for callers about to account remaining bytes.
 */
static void release_flush(MetalContext *r, BOOL wait)
{
    if (r->garbage.count) {
        NSMutableArray *garbage = r->garbage;
        r->garbage = [NSMutableArray array];
        dispatch_async(r->releaseQueue, ^{
          [garbage removeAllObjects];
        });
    }
    if (wait) {
        dispatch_sync(r->releaseQueue, ^{
                      });
    }
}

/* Preserve each queue's completed prefix without holding another engine's
 * retired resources behind an unrelated pending command. */
int retire_pending(MetalContext *r, BOOL waitForFirst)
{
    BOOL blocked[THUFUR_ENGINE_COUNT] = {NO};
    for (NSUInteger i = 0; i < r->pending.count;) {
        MetalPending *p = r->pending[i];
        uint32_t engine = p.submission.engine;
        if (blocked[engine]) {
            i++;
            continue;
        }
        MTLCommandBufferStatus status = p.command.status;
        BOOL wait =
            waitForFirst && (!r->submission || engine == r->submission.engine);
        if (!wait && status != MTLCommandBufferStatusCompleted &&
            status != MTLCommandBufferStatusError) {
            blocked[engine] = YES;
            i++;
            continue;
        }
        completed(r, p.command, p.submission);
        r->pendingOperations -= p.operations;
        r->stagingBytes -= p.stagingBytes;
        r->retiredBytes -= p.retiredBytes;
        for (id<MTLBuffer> buffer in p.staging) {
            staging_return(r, buffer);
        }
        for (MetalStreamBuffer *version in p.versions) {
            version_pool_add(r, version);
        }
        [r->pending removeObjectAtIndex:i];
        if (wait) {
            waitForFirst = NO;
        }
    }
    return r->failed ? -4 : 0;
}

unsigned pending_operations(MetalContext *r)
{
    if (!r->submission || !r->copyQueue) {
        return r->pendingOperations;
    }
    unsigned count = r->encoding.operations;
    for (MetalPending *p in r->pending) {
        if (p.submission.engine == r->submission.engine) {
            count += p.operations;
        }
    }
    return count;
}

int reserve_operation(MetalContext *r)
{
    /* Start the GPU on a complete chunk while the CPU encodes the next one.
     * The independent in-flight bound still caps retained inputs/resources. */
    if (r->encoding.operations >= METAL_CHUNK_OPERATIONS) {
        flush_render(r);
        if (retire_pending(r, NO)) {
            return -4;
        }
    }
    if (pending_operations(r) >= METAL_PENDING_OPERATIONS) {
        flush_render(r);
        if (retire_pending(r, NO)) {
            return -4;
        }
        if (pending_operations(r) < METAL_PENDING_OPERATIONS) {
            return 0;
        }
        if (defer_draw(r)) {
            return -4;
        }
        uint64_t before = r->profileWaitNs;
        int status = retire_pending(r, YES);
        if (r->profile) {
            r->profileQueueStalls++;
            r->profileQueueWaitNs += r->profileWaitNs - before;
        }
        if (status) {
            return -4;
        }
    }
    return r->failed ? -4 : 0;
}

int drain(MetalContext *r)
{
    flush_render(r);
    for (MetalPending *p in r->pending) {
        if (r->submission && p.submission.engine != r->submission.engine) {
            continue;
        }
        MTLCommandBufferStatus status = p.command.status;
        if (status != MTLCommandBufferStatusCompleted &&
            status != MTLCommandBufferStatusError && defer_draw(r)) {
            return -4;
        }
        uint64_t started = r->profile ? now_ns() : 0;
        [p.command waitUntilCompleted];
        if (r->profile) {
            r->profileWaitNs += now_ns() - started;
        }
    }
    int result = retire_pending(r, NO);
    release_flush(r, YES);
    return result;
}

/* Spare buffers and in-flight inputs share the existing transient byte bound.
 */
static void trim_staging_pool(MetalContext *r, uint64_t bytes)
{
    if (r->stagingBytes + r->stagingPoolBytes + bytes >
        thufur_transient_bytes()) {
        [r->stagingPool removeAllObjects];
        r->stagingPoolBytes = 0;
    }
}

/* A staging buffer no command uses any more goes back to the pool while the
 * transient bound holds it. */
void staging_return(MetalContext *r, id<MTLBuffer> buffer)
{
    if (!r->failed && r->stagingBytes + r->stagingPoolBytes + buffer.length <=
                          thufur_transient_bytes()) {
        NSNumber *length = @(buffer.length);
        NSMutableArray<id<MTLBuffer>> *spares = r->stagingPool[length];
        if (!spares) {
            spares = [NSMutableArray array];
            r->stagingPool[length] = spares;
        }
        [spares addObject:buffer];
        r->stagingPoolBytes += buffer.length;
    }
}

/* The pooled length that best fits whole pages: that length itself, else the
 * smallest larger one. A pulled draw asks for a buffer each slice, so the
 * pool is kept by length rather than searched. */
static NSNumber *staging_fit(MetalContext *r, size_t pages)
{
    NSNumber *exact = @(pages);
    if (r->stagingPool[exact]) {
        return exact;
    }
    NSNumber *best = nil;
    for (NSNumber *length in r->stagingPool) {
        if (length.unsignedLongValue > pages &&
            (!best || length.unsignedLongValue < best.unsignedLongValue)) {
            best = length;
        }
    }
    return best;
}

id<MTLBuffer> staging_buffer(MetalContext *r, size_t bytes)
{
    const uint64_t limit = thufur_transient_bytes();
    if (!bytes || bytes > limit) {
        return nil;
    }
    /* Retiring walks every pending command, and each draw that assembles
     * indices asks for a buffer, so retire only when the pool has no fit or
     * the bound is reached: what retires refills the pool for later draws. */
    for (BOOL retired = NO;; retired = YES) {
        size_t rounded = (bytes + 4095) & ~(size_t)4095;
        NSNumber *fit = staging_fit(r, rounded);
        id<MTLBuffer> best = nil;
        size_t capacity = fit ? fit.unsignedLongValue : rounded;
        BOOL over = r->stagingBytes + capacity > limit;
        if ((!fit || over) && !retired) {
            if (retire_pending(r, NO)) {
                return nil;
            }
            continue;
        }
        if (over) {
            if (drain(r)) {
                return nil;
            }
            if (r->stagingBytes + capacity > limit) {
                return nil;
            }
            continue;
        }
        if (fit) {
            NSMutableArray<id<MTLBuffer>> *spares = r->stagingPool[fit];
            best = spares.lastObject;
            [spares removeLastObject];
            if (!spares.count) {
                [r->stagingPool removeObjectForKey:fit];
            }
            r->stagingPoolBytes -= capacity;
        }
        trim_staging_pool(r, capacity);
        if (reserve_working(r, capacity)) {
            return nil;
        }
        if (best) {
            return track_working(r, best, best.allocatedSize) ? nil : best;
        }
        return working_buffer(r, capacity, MTLResourceStorageModeShared);
    }
}

int submit_staging(MetalContext *r, id<MTLCommandBuffer> command,
                   id<MTLBuffer> staging)
{
    if (enqueue(r, command)) {
        return -4;
    }
    MetalPending *p =
        r->encoding.command == command ? r->encoding : r->pending.lastObject;
    if (!p.staging) {
        p.staging = [NSMutableArray array];
    }
    [p.staging addObject:staging];
    p.stagingBytes += staging.length;
    r->stagingBytes += staging.length;
    return r->batch ? 0 : drain(r);
}

/* Old allocations remain charged until every preceding command has retired. */
int reserve_resource(MetalContext *r, uint64_t oldBytes, uint64_t bytes)
{
    if (!thufur_resource_fits(r->budget, resource_bytes(r), oldBytes, bytes)) {
        return -2;
    }
    flush_render(r);
    if (retire_pending(r, NO)) {
        return -4;
    }
    if (!thufur_resource_fits(r->budget, resource_bytes(r) + r->retiredBytes,
                              r->pending.count ? 0 : oldBytes, bytes)) {
        if (drain(r)) {
            return -4;
        }
    }
    return r->failed ? -4 : reserve_authority_pool(r, oldBytes, bytes);
}

int reserve_image(MetalContext *r, uint32_t sid, uint64_t oldBytes,
                  uint64_t bytes)
{
    MetalResident *entry = r->resident[@(sid)];
    if (!entry) {
        return reserve_resource(r, oldBytes, bytes);
    }
    entry.busy++;
    int status;
    @try {
        flush_render(r);
        status = oldBytes ? drain(r) : retire_pending(r, NO);
        if (!status) {
            status = reserve_working(r, bytes);
        }
    } @finally {
        entry.busy--;
    }
    return status;
}

BOOL retire_resource(MetalContext *r, uint64_t bytes, MetalPending *last)
{
    if (last && (last == r->encoding || [r->pending containsObject:last])) {
        last.retiredBytes += bytes;
        r->retiredBytes += bytes;
        return YES;
    }
    return NO;
}

int finish(MetalContext *r, id<MTLCommandBuffer> command)
{
    if (r->failed || !command) {
        return -4;
    }
    if (defer_draw(r)) {
        return -4;
    }
    // Queue order lets the next transform retire the preceding raster too.
    flush_render(r);
    commit_command(r, command);
    r->commands++;
    int status = completed(r, command, r->submission);
    return drain(r) ? -4 : status;
}

int submit_batched(MetalContext *r, id<MTLCommandBuffer> command)
{
    if (!r->batch) {
        return finish(r, command);
    }
    return enqueue(r, command);
}

int enqueue(MetalContext *r, id<MTLCommandBuffer> command)
{
    if (r->failed || !command) {
        return -4;
    }
    if (r->encoding.command == command) {
        r->encoding.operations++;
        r->pendingOperations++;
        return 0;
    }
    flush_render(r);
    if (reserve_operation(r)) {
        return -4;
    }
    commit_command(r, command);
    r->commands++;
    MetalPending *p = [MetalPending new];
    p.command = command;
    p.submission = r->submission;
    p.operations = 1;
    [r->pending addObject:p];
    r->pendingOperations++;
    return 0;
}

/* A retained draw encodes into the open chunk, so its slices and their raster
 * passes share a command buffer: queue order and Metal's hazard tracking order
 * reused scratch without a CPU wait. Results the CPU reads, and unbatched
 * draws, take a private buffer that finish() can wait for. */
id<MTLCommandBuffer> geometry_command(MetalContext *r, MetalGeometry *geometry,
                                      BOOL wait)
{
    if (geometry->command) {
        return geometry->command;
    }
    if (wait || !r->batch) {
        flush_render(r);
        geometry->encoded = NO;
        geometry->command = ordered_command(r);
        return geometry->command;
    }
    end_render(r);
    if (reserve_operation(r)) {
        return nil;
    }
    if (!r->encoding) {
        r->encoding = [MetalPending new];
        r->encoding.command = ordered_command(r);
    }
    geometry->encoded = YES;
    return r->encoding.command;
}

/* Count encoded compute at once: a flush publishes only counted operations, and
 * later allocations can flush before the draw's raster pass. */
void geometry_encoded(MetalContext *r, const MetalGeometry *geometry)
{
    if (!geometry->command) {
        r->encoding.operations++;
        r->pendingOperations++;
    }
}

id<MTLCommandBuffer> operation_command(MetalContext *r)
{
    chain_end(r);
    if (r->renderEncoder || r->encoding.renderPass) {
        flush_render(r);
    }
    clears_settle(r, nil);
    if (reserve_operation(r)) {
        return nil;
    }
    if (!r->batch) {
        return ordered_command(r);
    }
    if (!r->encoding) {
        r->encoding = [MetalPending new];
        r->encoding.command = ordered_command(r);
    }
    return r->encoding.command;
}
