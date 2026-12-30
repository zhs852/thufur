/* Native scanout: a GPU pass from a primary into a host surface. For a
 * completed primary it runs on the display queue, behind nothing, since the
 * primary's writer has retired, and the render queue waits on an event for it,
 * so that work submitted later orders after it. An ordered pass, for a primary
 * whose writer may still be queued, runs on the render queue in submission
 * order. The CPU never waits for it here. */
#include "internal.h"
#include "scanout-source.h"
#include <IOSurface/IOSurface.h>

/* Called with the context lock held, once a display mode is committed. */
int scanout_prepare(MetalContext *r)
{
    if (r->displayScanout) {
        return 0;
    }
    NSError *error = nil;
    id<MTLLibrary> library =
        builtin_library(r->device, @(scanout_source), "scanout");
    id<MTLFunction> function = [library newFunctionWithName:@"display_scanout"];
    id<MTLComputePipelineState> pipeline =
        function ? [r->device newComputePipelineStateWithFunction:function
                                                            error:&error]
                 : nil;
    id<MTLFunction> window =
        [library newFunctionWithName:@"display_scanout_window"];
    id<MTLComputePipelineState> windowPipeline =
        window ? [r->device newComputePipelineStateWithFunction:window
                                                          error:&error]
               : nil;
    if (!pipeline || !windowPipeline) {
        metal_report(THUFUR_REPORT_ERROR,
                     error.description.UTF8String ?: "allocation failed",
                     "Building the built-in scanout pipeline failed");
        return -3;
    }
    r->displayScanout = pipeline;
    r->displayScanoutWindow = windowPipeline;
    r->displayPasses = dispatch_group_create();
    r->displayEvent = [r->device newSharedEvent];
    return r->displayEvent ? 0 : -3;
}

static BOOL scanout_encode(MetalContext *r, id<MTLCommandBuffer> command,
                           id<MTLTexture> source, id<MTLTexture> target,
                           bool alpha, void (*done)(void *, bool), void *data,
                           id<MTLSharedEvent> event, uint64_t serial)
{
    id<MTLComputeCommandEncoder> encoder = [command computeCommandEncoder];
    if (!encoder) {
        return NO;
    }
    id<MTLComputePipelineState> pipeline =
        alpha ? r->displayScanoutWindow : r->displayScanout;
    [encoder setComputePipelineState:pipeline];
    [encoder setTexture:source atIndex:0];
    [encoder setTexture:target atIndex:1];
    NSUInteger width = pipeline.threadExecutionWidth;
    NSUInteger height = pipeline.maxTotalThreadsPerThreadgroup / width;
    [encoder dispatchThreads:MTLSizeMake(target.width, target.height, 1)
        threadsPerThreadgroup:MTLSizeMake(width, height, 1)];
    [encoder endEncoding];
    dispatch_group_t passes = r->displayPasses;
    dispatch_group_enter(passes);
    /* Signaled here, not encoded, so a failed pass releases the queue. */
    [command addCompletedHandler:^(id<MTLCommandBuffer> completed) {
      event.signaledValue = serial;
      done(data, completed.status == MTLCommandBufferStatusCompleted &&
                     !completed.error);
      dispatch_group_leave(passes);
    }];
    return YES;
}

int scanout_begin(void *opaque, uint32_t sid, void *surface, bool alpha,
                  bool ordered, void (*done)(void *, bool), void *data)
{
    @autoreleasepool {
        MetalContext *r = (__bridge MetalContext *)opaque;
        /* Surface definitions and destruction belong to the frontend. A
         * worker may read this dictionary, but does not mutate it. */
        MetalSurface *s = r ? surface_at(r, sid) : nil;
        IOSurfaceRef lease = surface;
        if (!s || !lease || !done || !r->displayScanout ||
            s.kind != THUFUR_TEXTURE_2D || !s.texture ||
            (s.texture.pixelFormat != MTLPixelFormatBGRA8Unorm &&
             s.texture.pixelFormat != MTLPixelFormatRGBA8Unorm) ||
            IOSurfaceGetWidth(lease) != s.width ||
            IOSurfaceGetHeight(lease) != s.height) {
            return -1;
        }
        MTLTextureDescriptor *d = [MTLTextureDescriptor
            texture2DDescriptorWithPixelFormat:MTLPixelFormatBGRA8Unorm
                                         width:s.width
                                        height:s.height
                                     mipmapped:NO];
        d.usage = MTLTextureUsageShaderWrite;
        id<MTLTexture> target = [r->device newTextureWithDescriptor:d
                                                          iosurface:lease
                                                              plane:0];
        if (!target) {
            return -3;
        }
        if (ordered) {
            /* Behind the rendering queue's work, which later work follows. */
            @synchronized(context_lock(r)) {
                flush_render(r);
                id<MTLCommandBuffer> command = ordered_command(r);
                if (!scanout_encode(r, command, s.texture, target, alpha, done,
                                    data, nil, 0)) {
                    return -3;
                }
                commit_command(r, command);
                return 0;
            }
        }
        id<MTLCommandBuffer> command = new_command(r->displayQueue, @"scanout");
        id<MTLCommandBuffer> order = new_command(r->queue, @"scanout order");
        id<MTLSharedEvent> event = r->displayEvent;
        uint64_t serial = r->displaySerial + 1;
        if (!order || !scanout_encode(r, command, s.texture, target, alpha,
                                      done, data, event, serial)) {
            return -3;
        }
        r->displaySerial = serial;
        [command commit];
        [order encodeWaitForEvent:event value:serial];
        [order commit];
        return 0;
    }
}

void scanout_wait(void *opaque)
{
    MetalContext *r = (__bridge MetalContext *)opaque;
    if (r && r->displayPasses) {
        dispatch_group_wait(r->displayPasses, DISPATCH_TIME_FOREVER);
    }
}

int scanout_read(void *opaque, void *surface, void *pixels, uint64_t bytes)
{
    (void)opaque;
    IOSurfaceRef lease = surface;
    size_t row = IOSurfaceGetWidth(lease) * 4;
    size_t height = IOSurfaceGetHeight(lease);
    if (bytes != row * height ||
        IOSurfaceLock(lease, kIOSurfaceLockReadOnly, NULL)) {
        return -1;
    }
    const uint8_t *base = IOSurfaceGetBaseAddress(lease);
    size_t stride = IOSurfaceGetBytesPerRow(lease);
    for (size_t y = 0; y < height; y++) {
        memcpy((uint8_t *)pixels + y * row, base + y * stride, row);
    }
    IOSurfaceUnlock(lease, kIOSurfaceLockReadOnly, NULL);
    return 0;
}
