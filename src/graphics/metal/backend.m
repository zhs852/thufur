#include "internal.h"

@implementation MetalSurface
@end

@implementation MetalShader
- (void)dealloc
{
    thufur_shader_structure_destroy(structure);
}
@end

@implementation MetalPipeline
@end

@implementation MetalPreparation
@end

@implementation MetalPreparedCompute
@end

@implementation MetalPending
@end

@implementation MetalClear
@end

@implementation MetalDerived
@end

@implementation MetalContext
@end

uint64_t now_ns(void)
{
    return clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
}

static void *create(uint64_t budget, uint32_t *selftest)
{
    @autoreleasepool {
        if (!selftest || !budget) {
            return NULL;
        }
        *selftest = 0;
        MetalContext *r = [MetalContext new];
        r->budget = budget;
        r->device = MTLCreateSystemDefaultDevice();
        if (budget > r->device.recommendedMaxWorkingSetSize) {
            metal_report(THUFUR_REPORT_ERROR, NULL,
                         "Graphics memory exceeds the GPU's recommended "
                         "working set");
            return NULL;
        }
        /* Float sampling, sRGB decoding and advertised S23E8 filtering use
         * hardware-filtered 32-bit float textures. */
        if (!r->device.supports32BitFloatFiltering) {
            metal_report(THUFUR_REPORT_ERROR, NULL,
                         "The GPU cannot filter 32-bit float textures");
            return NULL;
        }
        if (r->device.argumentBuffersSupport != MTLArgumentBuffersTier2) {
            metal_report(THUFUR_REPORT_ERROR, NULL,
                         "The GPU lacks tier 2 argument buffers");
            return NULL;
        }
        if (!r->device.supportsShaderBarycentricCoordinates) {
            metal_report(THUFUR_REPORT_ERROR, NULL,
                         "The GPU lacks shader barycentric coordinates");
            return NULL;
        }
        r->queue = [r->device
            newCommandQueueWithMaxCommandBufferCount:METAL_PENDING_OPERATIONS];
        r->workQueue = dispatch_queue_create(
            "moe.zhs.thufur.metal-work",
            dispatch_queue_attr_make_with_qos_class(
                DISPATCH_QUEUE_SERIAL, QOS_CLASS_USER_INITIATED, 0));
        r->drawQueue = dispatch_queue_create(
            "moe.zhs.thufur.metal-draw",
            dispatch_queue_attr_make_with_qos_class(
                DISPATCH_QUEUE_SERIAL, QOS_CLASS_USER_INTERACTIVE, 0));
        r->drawGroup = dispatch_group_create();
        r->releaseQueue = dispatch_queue_create(
            "moe.zhs.thufur.metal-release",
            dispatch_queue_attr_make_with_qos_class(DISPATCH_QUEUE_SERIAL,
                                                    QOS_CLASS_UTILITY, 0));
        r->garbage = [NSMutableArray array];
        r->drawJob = [MetalJob new];
        r->drawJob->pressure = [NSCondition new];
        r->pending = [NSMutableArray array];
        r->stagingPool = [NSMutableDictionary dictionary];
        r->versionPool = [NSMutableArray array];
        r->versionLock = OS_UNFAIR_LOCK_INIT;
        r->derived = [NSMutableArray array];
        r->allocationLedger = [MetalAllocationLedger new];
        r->resident = [NSMutableDictionary dictionary];
        r->residentMonitor = [NSObject new];
        const char *profile = getenv("THUFUR_METAL_PROFILE");
        r->profile = profile && !strcmp(profile, "1");
        metal_profiling |= r->profile;
        const char *encoders = getenv("THUFUR_METAL_ENCODER_STATUS");
        metal_encoder_status |= encoders && !strcmp(encoders, "1");
        const char *sync = getenv("THUFUR_METAL_SYNC_PIPELINES");
        r->asyncPipelines = !(sync && !strcmp(sync, "1"));
        pipeline_cache_open(r);
        r->pipelines = [NSMutableDictionary dictionary];
        r->preparations = [NSMutableDictionary dictionary];
        r->building = [NSMutableArray array];
        r->clearPipelines = [NSMutableDictionary dictionary];
        r->multisampleReads = [NSMutableDictionary dictionary];
        r->multisampleWrites = [NSMutableDictionary dictionary];
        r->multisampleDepthCopies = [NSMutableDictionary dictionary];
        r->multisamplePlaneCopies = [NSMutableDictionary dictionary];
        r->colorPipelines = [NSMutableDictionary dictionary];
        r->blitPipelines = [NSMutableDictionary dictionary];
        /* A game keeps thousands of shaders and binding tables, and a
         * driver evicts none of them; NSCache still yields to memory
         * pressure. */
        r->shaderCache = [NSCache new];
        r->shaderCache.countLimit = 4096;
        r->shaderQueue = [NSOperationQueue new];
        r->shaderQueue.name = @"Thufur Shader Compilation";
        /* A draw waits for its prefetched job after those already running;
         * the 16-job prefetch bound keeps speculative work small. */
        r->shaderQueue.maxConcurrentOperationCount = 4;
        r->pipelineQueue = [NSOperationQueue new];
        r->pipelineQueue.name = @"Thufur Pipeline Compilation";
        /* A pass's new pipelines compile side by side. Draws leave out what
         * still builds, so the builds run at the guest's pace rather than
         * below it: at utility QoS a busy Mac left a level's draws out for a
         * minute and a half. */
        r->pipelineQueue.maxConcurrentOperationCount = MAX(
            2, (NSInteger)NSProcessInfo.processInfo.activeProcessorCount - 2);
        r->pipelineQueue.qualityOfService = NSQualityOfServiceUserInitiated;
        /* Small pipelines build apart from a game's long compiles, which
         * would otherwise queue ahead of them: their draws wait. */
        r->smallPipelineQueue = [NSOperationQueue new];
        r->smallPipelineQueue.name = @"Thufur Small Pipeline Compilation";
        r->smallPipelineQueue.maxConcurrentOperationCount = 2;
        r->smallPipelineQueue.qualityOfService =
            NSQualityOfServiceUserInitiated;
        /* Work waits for compute pipelines, and render pipelines that take
         * seconds would otherwise hold every thread ahead of them. */
        r->computeQueue = [NSOperationQueue new];
        r->computeQueue.name = @"Thufur Compute Pipeline Compilation";
        r->computeQueue.maxConcurrentOperationCount = 2;
        r->computeQueue.qualityOfService = NSQualityOfServiceUserInteractive;
        r->shaderDefinitions = [NSCache new];
        r->shaderDefinitions.countLimit = 4096;
        /* A pipeline creation burst defines a hundred shaders in one packet;
         * translated one at a time on the device thread's behalf, they held
         * the packet past Windows' two-second preemption limit. */
        r->definitionQueue = [NSOperationQueue new];
        r->definitionQueue.name = @"Thufur Shader Translation";
        r->definitionQueue.maxConcurrentOperationCount = MAX(
            2, (NSInteger)NSProcessInfo.processInfo.activeProcessorCount - 2);
        r->definitionQueue.qualityOfService = NSQualityOfServiceUserInitiated;
        r->definitionsTranslating = [NSMutableSet set];
        r->definitionsFailed = [NSMutableSet set];
        r->dxTables = [NSCache new];
        r->dxTables.countLimit = 1024;
        r->workingPins = [NSMutableArray array];
        r->samplers = [NSMutableDictionary dictionary];
        r->stencilStates = [NSMutableDictionary dictionary];
        if (!r->device || !r->queue) {
            return NULL;
        }
        if (r->profile) {
            fprintf(stderr,
                    "thufur_metal create device=%s math=safe "
                    "synchronous_until_batch=1\n",
                    r->device.name.UTF8String);
        }
        return (__bridge_retained void *)r;
    }
}

/* Caller holds the context lock. */
static void settle(MetalContext *r)
{
    if (r->readback) {
        dispatch_group_wait(r->readback->done, DISPATCH_TIME_FOREVER);
        r->readback = nil;
    }
    drain(r);
    [r->stagingPool removeAllObjects];
    r->stagingPoolBytes = 0;
    version_pool_clear(r);
}

static void reset(void *opaque)
{
    MetalContext *r = (__bridge MetalContext *)opaque;
    operation_discard(opaque);
    @synchronized(context_lock(r)) {
        settle(r);
        [r->derived removeAllObjects];
        r->derivedBytes = 0;
        working_end(r, nil);
        r->allocationLedger = [MetalAllocationLedger new];
        [r->resident removeAllObjects];
        r->residentPins = nil;
        r->residentNativeBytes = r->residentExternalBytes = 0;
        r->cpuAuthorityBytes = r->cpuOldBytes = r->cpuNewBytes = 0;
        r->cpuReplacing = NO;
        r->imagePixels = nil;
        r->imageScratch = nil;
        r->imageLease = NO;
        dx_invalidate_tables(r);
        dx_forget_bindings(r);
        r->unitBindings[0] = r->unitBindings[1] = nil;
        for (unsigned i = 0; i < IMAGE_IDS; i++) {
            r->surfaces[i] = nil;
        }
        for (unsigned stage = 0; stage < 3; stage++) {
            for (unsigned i = 0; i < SHADER_SLOTS; i++) {
                r->shaders[stage][i] = nil;
            }
        }
        [r->pipelines removeAllObjects];
        r->lastPipeline = nil;
        [r->preparations removeAllObjects];
        [r->building removeAllObjects];
        r->preparing = r->selectedPreparation = nil;
        [r->shaderCache removeAllObjects];
        [r->shaderDefinitions removeAllObjects];
        [r->definitionsFailed removeAllObjects];
        drop_scratch(r);
        /* The backend's own libraries and pipelines stay: the device has not
         * changed. What the guest's states keyed goes. */
        [r->samplers removeAllObjects];
        [r->stencilStates removeAllObjects];
        for (unsigned i = 0; i < THUFUR_QUERY_CONTEXTS; i++) {
            r->queryBuffers[i] = nil;
            r->statisticsBuffers[i] = nil;
            r->statisticsOwners[i] = nil;
            r->queryChunks[i] = nil;
            r->queryOwners[i] = nil;
            r->queryFailed[i] = false;
            r->queryCount[i] = r->querySamples[i] = 0;
        }
        r->querySelected = 0;
        r->statisticsSelected = 0;
        r->statisticsPixel = NO;
        r->timestampMarker = nil;
        for (unsigned i = 0;
             i < sizeof(r->unboundTextures) / sizeof(*r->unboundTextures);
             i++) {
            r->unboundTextures[i] = nil;
        }
        r->bytes = 0;
        r->failed = NO;
        r->batch = NO;
        if (r->profile) {
            fprintf(stderr, "thufur_metal reset logical_bytes=0 shaders=0\n");
        }
    }
}

static void destroy(void *opaque)
{
    if (!opaque) {
        return;
    }
    MetalContext *r = (__bridge_transfer MetalContext *)opaque;
    operation_discard(opaque);
    drain(r);
    if (r->profile) {
        fprintf(
            stderr,
            "thufur_metal totals draws=%llu accepted=%llu rejected=%llu commands=%llu transformed_bytes=%llu render_passes=%llu pipeline_hits=%llu pipeline_misses=%llu pipeline_evictions=%llu\n",
            r->draws, r->accepted, r->rejected, r->commands,
            r->transformedBytes, r->renderPasses, r->pipelineHits,
            r->pipelineMisses, r->pipelineEvictions);
    }
    [r->definitionQueue waitUntilAllOperationsAreFinished];
    reset((__bridge void *)r);
    [r->pipelineQueue waitUntilAllOperationsAreFinished];
    [r->smallPipelineQueue waitUntilAllOperationsAreFinished];
    [r->computeQueue waitUntilAllOperationsAreFinished];
    pipeline_cache_close(r);
    if (r->profile) {
        fprintf(stderr, "thufur_metal close cleanup=pass\n");
    }
}

static int batch_begin_now(MetalContext *r)
{
    @synchronized(context_lock(r)) {
        if (r->failed || r->batch || retire_pending(r, NO)) {
            return -4;
        }
        r->batch = YES;
        return 0;
    }
}
static int batch_begin(void *opaque)
{
    MetalContext *r = (__bridge MetalContext *)opaque;
    if (draw_queue_status(r, ^{
          return batch_begin_now(r);
        })) {
        r->batchOpen = YES;
        return 0;
    }
    int status = batch_begin_now(r);
    r->batchOpen = !status;
    return status;
}
static int batch_finish(void *opaque)
{
    MetalContext *r = (__bridge MetalContext *)opaque;
    @synchronized(context_lock(r)) {
        if (!r->batch) {
            return -1;
        }
        uint64_t before = r->profileWaitNs;
        int status = drain(r);
        if (r->profile) {
            r->profileFenceWaitNs += r->profileWaitNs - before;
        }
        return status;
    }
}
static int batch_submit_now(MetalContext *r, BOOL pause)
{
    @autoreleasepool {
        @synchronized(context_lock(r)) {
            if (!r->batch) {
                return -1;
            }
            /* A paused packet keeps the draws recorded for its open pass:
             * nothing of them is encoded yet, so whatever encodes before the
             * next slice ends the pass first, as it would inside a slice. */
            if (pause && r->drawScope && !r->renderEncoder &&
                r->encoding.renderPass && r->encoding.draws.count) {
                r->batch = NO;
                return retire_pending(r, NO);
            }
            if (r->profile && r->renderDraws) {
                r->profileBatchFlushes++;
                r->profileBatchFlushDraws += r->renderDraws;
            }
            flush_render(r);
            r->batch = NO;
            return retire_pending(r, NO);
        }
    }
}
static int batch_leave(MetalContext *r, BOOL pause)
{
    r->batchOpen = NO;
    if (draw_queue_status(r, ^{
          return batch_submit_now(r, pause);
        })) {
        return 0;
    }
    return batch_submit_now(r, pause);
}
static int batch_submit(void *opaque)
{
    return batch_leave((__bridge MetalContext *)opaque, NO);
}
static int batch_pause(void *opaque)
{
    return batch_leave((__bridge MetalContext *)opaque, YES);
}
static int batch_poll(void *opaque)
{
    MetalContext *r = (__bridge MetalContext *)opaque;
    /* Draws still queued belong to the batch, so it has not completed. The
     * fence asks again shortly; joining them here would hold the device lock
     * that every guest register access takes while they encode. */
    if (atomic_load(&r->drawQueued)) {
        resident_service(r, NO);
        return 1;
    }
    @synchronized(context_lock(r)) {
        if (retire_pending(r, NO)) {
            return -4;
        }
        return pending_operations(r) ? 1 : 0;
    }
}
/* Retain resources and bindings; only work in flight at the failure is lost. */
static int recover(void *opaque)
{
    MetalContext *r = (__bridge MetalContext *)opaque;
    @synchronized(context_lock(r)) {
        if (!r->failed) {
            return 0;
        }
    }
    operation_discard(opaque);
    @synchronized(context_lock(r)) {
        settle(r);
        r->batch = NO;
        r->failed = NO;
        metal_report(THUFUR_REPORT_WARNING, NULL,
                     "The render backend recovered from a failed batch, "
                     "keeping %llu bytes",
                     (unsigned long long)r->bytes);
        return 1;
    }
}

#define API(type, name, ...)                                                   \
    EXPORT const type *name(void)                                              \
    {                                                                          \
        static const type api = {sizeof(api), __VA_ARGS__};                    \
        return &api;                                                           \
    }
API(ThufurSVGA3DBackend, thufur_svga3d_backend, create, reset, destroy,
    surface_destroy, allocated)
API(ThufurSVGA3DRenderer, thufur_svga3d_renderer, upload, readback,
    renderer_draw)
API(ThufurSVGA3DShaders, thufur_svga3d_shaders, shader_define, shader_destroy)
API(ThufurSVGA3DState, thufur_svga3d_state, state_read, state_write)
API(ThufurSVGA3DQuery, thufur_svga3d_query, query_select, query_read)
API(ThufurSVGA3DFormats, thufur_svga3d_formats, color_define)
API(ThufurSVGA3DDepthStencil, thufur_svga3d_depth_stencil, depth_define,
    depth_clear)
API(ThufurSVGABlit, thufur_svga3d_blit, surface_blit)
API(ThufurSVGA3DStream, thufur_svga3d_stream, stream_buffer,
    stream_release_buffer, stream_filled, stream_context,
    stream_release_context, stream_state, stream_bind, stream_sync,
    stream_replace_buffer, stream_copy_view)
API(ThufurSVGAGeometry, thufur_svga3d_geometry, geometry_draw, dx_bindings,
    dx_release_bindings)
API(ThufurSVGA3DBatch, thufur_svga3d_batch, batch_begin, batch_finish)
API(ThufurSVGA3DAsyncBatch, thufur_svga3d_async_batch, batch_submit, batch_poll,
    batch_pause)
API(ThufurSVGA3DRecovery, thufur_svga3d_recovery, recover)
API(ThufurSVGA3DAsyncOps, thufur_svga3d_async_ops, readback_begin,
    readback_poll, draw_submit, shader_submit, operation_poll,
    operation_discard, draw_queue_state, shader_prefetch)
EXPORT uint32_t thufur_svga3d_image_capacity(void)
{
    return IMAGE_IDS;
}

static _Atomic(ThufurReport) reporter;

EXPORT void thufur_svga3d_set_report(ThufurReport report)
{
    atomic_store(&reporter, report);
}

void metal_report(int severity, const char *detail, const char *format, ...)
{
    char *message = NULL;
    va_list arguments;
    va_start(arguments, format);
    int length = vasprintf(&message, format, arguments);
    va_end(arguments);
    if (length < 0) {
        return;
    }
    ThufurReport report = atomic_load(&reporter);
    if (report) {
        report(severity, message, detail);
    } else {
        fprintf(stderr, "thufur: metal %s: %s\n",
                severity == THUFUR_REPORT_ERROR ? "error" : "warning", message);
        if (detail) {
            fprintf(stderr, "%s\n", detail);
        }
    }
    free(message);
}
