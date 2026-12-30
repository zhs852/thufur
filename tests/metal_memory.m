#import <Foundation/Foundation.h>
#import <objc/runtime.h>
#import <Metal/Metal.h>
#include <IOSurface/IOSurface.h>
#include <dlfcn.h>
#include <stdio.h>
#include <float.h>
#include <string.h>
#include <unistd.h>
#include "thufur/svga3d/backend.h"
#include "thufur/svga3d/renderer.h"
#include "thufur/svga3d/shaders.h"
#include "thufur/svga3d/mip-storage.h"
#include "thufur/svga3d/depth-textures.h"
#include "thufur/svga3d/state.h"
#include "thufur/svga3d/batch.h"
#include "thufur/svga3d/residency.h"
#include "thufur/svga3d/image-io.h"
#include "thufur/svga3d/async-ops.h"
#include "thufur/svga3d/stream.h"
#include "thufur/svga3d/multisample.h"
#include "thufur/svga3d/segment.h"

#define CHECK(x)                                                               \
    do {                                                                       \
        if (!(x)) {                                                            \
            fprintf(stderr, "memory:%u: %s\n", __LINE__, #x);                  \
            abort();                                                           \
        }                                                                      \
    } while (0)
static const ThufurSVGA3DBackend *backend;
static const ThufurSVGA3DRenderer *renderer;
static const ThufurSVGA3DShaders *shaders;
static const ThufurSVGA3DMipStorage *storage;
static const ThufurSVGA3DDepthTextures *depth;
static const ThufurSVGA3DState *state;
static const ThufurSVGA3DBatch *batch;
static const ThufurSVGA3DAsyncBatch *asyncBatch;
static const ThufurSVGA3DResidency *resident;
static const ThufurSVGA3DImageIO *imageIO;
static const ThufurSVGA3DImageWorkspace *workspace;
static const ThufurSVGA3DAsyncOps *asyncOps;
static const ThufurSVGA3DStream *stream;
static const ThufurSVGAMultisample *multisample;
static const ThufurSVGA3DSegment *segment;
static void *open_context(uint64_t);
static int batch_end(void *);
static void setup(void *);
static void define(void *, unsigned, unsigned, unsigned, unsigned);
static int fill(void *, uint32_t, uint32_t);
static void pixels(void *, uint32_t);
static id surface(void *, unsigned);
static id copy(void *, unsigned);

static ThufurDraw draw_record(const float *attributes, unsigned count,
                              unsigned pixel_shader, unsigned first,
                              unsigned second)
{
    ThufurDraw draw = {.target = 100,
                       .pixel_shader = pixel_shader,
                       .vertex_count = count,
                       .attribute_count = 2,
                       .attributes = attributes,
                       .slots = {0, 80},
                       .raster = {.width = 16,
                                  .height = 16,
                                  .cull_face = 1,
                                  .front_winding = 1},
                       .alpha_test = {[THUFUR_ALPHA_TEST_FUNC] = 8},
                       .blend = {0, 2, 1, 1, 0, 0, 2, 1, 1, 15},
                       .depth_attachment = UINT32_MAX,
                       .depth_stencil = {.depth_func = 8,
                                         .stencil_func = 8,
                                         .fail = 1,
                                         .depth_fail = 1,
                                         .pass = 1}};
    for (unsigned unit = 0; unit < THUFUR_SAMPLERS; unit++) {
        draw.textures[unit] = UINT32_MAX;
        draw.samplers[unit] = (ThufurSamplerState){.u = 3,
                                                   .v = 3,
                                                   .w = 3,
                                                   .min = 1,
                                                   .mag = 1,
                                                   .anisotropy = 1,
                                                   .min_lod = -FLT_MAX,
                                                   .max_lod = FLT_MAX};
    }
    draw.textures[0] = first;
    draw.textures[1] = second;
    return draw;
}

@interface NSObject (AllocationFixture)
- (instancetype)initWithStorage:(id)storage
                          bytes:(uint64_t)bytes
                  authoritative:(BOOL)authoritative
                         ledger:(id)ledger;
@end

static uint64_t authority(void *r)
{
    id context = (__bridge id)r;
    return [[context valueForKey:@"bytes"] unsignedLongLongValue] -
           [[context valueForKey:@"residentNativeBytes"] unsignedLongLongValue];
}

@interface ResidencyFixture : NSObject
@property(nonatomic) void *context;
@property(nonatomic, strong) NSThread *thread;
@property(nonatomic, strong) NSMutableArray<NSNumber *> *evicted;
@property(nonatomic, strong) NSArray<NSMutableData *> *backing;
@property(nonatomic) unsigned handoffs;
@property(nonatomic) BOOL clean;
@property(nonatomic) BOOL polled;
@property(nonatomic, strong) dispatch_semaphore_t ready;
@end
@implementation ResidencyFixture
@end

static int writeback(void *user, uint32_t sid)
{
    ResidencyFixture *f = (__bridge ResidencyFixture *)user;
    CHECK([NSThread currentThread] == f.thread && sid < f.backing.count);
    id context = (__bridge id)f.context;
    id job = [context valueForKey:@"job"];
    f.handoffs += job && [[job valueForKey:@"pressurePending"] boolValue];
    unsigned unit = sid == 2 ? 12 : 4;
    NSMutableData *backing = f.backing[sid];
    unsigned width = backing.length / (unit * 1024);
    ThufurTransferPlan plan = {
        .surface_stride = width * unit,
        .total = backing.length,
        .rects = {{.row_bytes = width * unit, .rows = 1024, .depth = 1}}};
    if (!(f.clean && sid == 2)) {
        void *pixels = workspace->acquire(f.context);
        CHECK(pixels && backing.length <= workspace->bytes);
        CHECK(imageIO->transfer(f.context, sid, 0, 0, &plan, 1, pixels,
                                backing.length, 0) == 0);
        memcpy(backing.mutableBytes, pixels, backing.length);
        workspace->release(f.context);
    }
    backend->surface_destroy(f.context, sid);
    CHECK(resident->remove(f.context, sid) == 0);
    [f.evicted addObject:@(sid)];
    return 0;
}

/* Retained host staging fills the pool without faulting every backing page.
 * Every block has a real lifetime and a matching production ledger record. */
static void pressure(void *r, NSMutableArray *blocks, uint64_t freeBytes)
{
    id context = (__bridge id)r;
    uint64_t used =
        [[context valueForKey:@"bytes"] unsignedLongLongValue] +
        [[context valueForKey:@"cpuAuthorityBytes"] unsignedLongLongValue] +
        [[context valueForKey:@"cpuOldBytes"] unsignedLongLongValue] +
        [[context valueForKey:@"derivedBytes"] unsignedLongLongValue] +
        [[context valueForKey:@"retiredBytes"] unsignedLongLongValue] +
        [[context valueForKey:@"residentExternalBytes"] unsignedLongLongValue];
    used += [[context valueForKey:@"displayPixels"] length] +
            [[context valueForKey:@"displayScratch"] allocatedSize];
    id ledger = [context valueForKey:@"allocationLedger"];
    used += [[ledger valueForKey:@"totalBytes"] unsignedLongLongValue];
    uint64_t pool = [[context valueForKey:@"budget"] unsignedLongLongValue] +
                    (768ULL << 20);
    CHECK(used + freeBytes <= pool);
    for (uint64_t remaining = pool - used - freeBytes; remaining;) {
        size_t bytes = MIN(remaining, 256ULL << 20);
        NSMutableData *data = [NSMutableData dataWithLength:bytes];
        id entry = [[NSClassFromString(@"MetalAllocation") alloc]
            initWithStorage:data
                      bytes:bytes
              authoritative:NO
                     ledger:ledger];
        CHECK(data && entry);
        [blocks addObject:data];
        remaining -= bytes;
    }
}

static void allocation_lifetimes(void)
{
    @autoreleasepool {
        void *r = open_context(32 << 20);
        id ledger = [(__bridge id)r valueForKey:@"allocationLedger"];
        @autoreleasepool {
            NSMutableData *data = [NSMutableData dataWithLength:4096];
            id entry = [[NSClassFromString(@"MetalAllocation") alloc]
                initWithStorage:data
                          bytes:4096
                  authoritative:YES
                         ledger:ledger];
            CHECK(entry);
            CHECK([[ledger valueForKey:@"totalBytes"] unsignedLongLongValue] ==
                  4096);
            CHECK([[ledger valueForKey:@"authorityBytes"]
                      unsignedLongLongValue] == 4096);
            backend->reset(r);
            CHECK([(__bridge id)r valueForKey:@"allocationLedger"] != ledger);
            CHECK([[ledger valueForKey:@"totalBytes"] unsignedLongLongValue] ==
                  4096);
        }
        CHECK([[ledger valueForKey:@"totalBytes"] unsignedLongLongValue] == 0);
        CHECK([[ledger valueForKey:@"authorityBytes"] unsignedLongLongValue] ==
              0);
        backend->destroy(r);
    }
    puts(
        "PASS allocation lifetime: exact charges survive context reset and release with storage");
}

static void wake(void *user)
{
    dispatch_semaphore_signal((__bridge dispatch_semaphore_t)user);
}

static void poll_wake(void *user)
{
    ResidencyFixture *f = (__bridge ResidencyFixture *)user;
    int result = asyncOps->poll(f.context);
    CHECK(result == 0 || result == 1);
    f.polled |= result == 0;
    dispatch_semaphore_signal(f.ready);
}

typedef struct {
    dispatch_semaphore_t finished;
    bool completed;
} ScanoutPass;

static void scanout_finished(void *opaque, bool completed)
{
    ScanoutPass *pass = opaque;
    pass->completed = completed;
    dispatch_semaphore_signal(pass->finished);
}

static IOSurfaceRef scanout_surface(unsigned width, unsigned height)
{
    size_t stride = IOSurfaceAlignProperty(kIOSurfaceBytesPerRow, width * 4);
    return IOSurfaceCreate((__bridge CFDictionaryRef) @{
        (__bridge NSString *)kIOSurfaceWidth : @(width),
        (__bridge NSString *)kIOSurfaceHeight : @(height),
        (__bridge NSString *)kIOSurfaceBytesPerElement : @4,
        (__bridge NSString *)kIOSurfaceBytesPerRow : @(stride),
        (__bridge NSString *)kIOSurfacePixelFormat : @0x42475241,
    });
}

static void scanout(void *r, uint32_t sid, IOSurfaceRef surface,
                    NSMutableData *pixels, bool alpha, bool ordered)
{
    ScanoutPass pass = {dispatch_semaphore_create(0), false};
    CHECK(resident->scanout_begin(r, sid, (void *)surface, alpha, ordered,
                                  scanout_finished, &pass) == 0);
    dispatch_semaphore_wait(pass.finished, DISPATCH_TIME_FOREVER);
    resident->scanout_wait(r);
    CHECK(pass.completed);
    CHECK(resident->scanout_read(r, (void *)surface, pixels.mutableBytes,
                                 pixels.length) == 0);
}

static void realizations(unsigned join)
{
    @autoreleasepool {
        void *r = open_context(16ULL << 20);
        ResidencyFixture *f = [ResidencyFixture new];
        f.context = r;
        f.clean = !join;
        f.thread = [NSThread currentThread];
        f.evicted = [NSMutableArray array];
        f.backing = @[
            [NSMutableData dataWithLength:4 << 20],
            [NSMutableData dataWithLength:4 << 20],
            [NSMutableData dataWithLength:6 << 20]
        ];
        if (join == 4) {
            f.backing = [f.backing
                arrayByAddingObject:[NSMutableData dataWithLength:8 << 20]];
        }
        CHECK(resident->configure(r, writeback, (__bridge void *)f) == 0);
        CHECK(resident->command(r, true) == 0);
        setup(r);
        define(r, 10, 7, 128, 128);
        CHECK(depth->prepare(r, 10, 0) == 0);
        for (unsigned sid = 0; sid < 3; sid++) {
            CHECK(resident->update(r, sid, 0) == 0);
            define(r, sid, sid == 2 ? 50 : 2, sid == 2 ? 512 : 1024, 1024);
        }
        if (join == 4) {
            CHECK(resident->update(r, 3, 0) == 0);
            define(r, 3, 2, 2048, 1024);
        }
        CHECK(fill(r, 0, 0xffff0000) == 0);
        CHECK(fill(r, 1, 0xff0000ff) == 0);
        CHECK(resident->command(r, false) == 0);
        CHECK(authority(r) < (16ULL << 20));
        CHECK(backend->allocated_bytes(r) > (16ULL << 20));
        CHECK([[(__bridge id)r valueForKey:@"bytes"] unsignedLongLongValue] >
              (16ULL << 20));
        CHECK(resident->remove(r, 0) == -1);
        if (!join) {
            CHECK(resident->command(r, true) == 0);
            CHECK(resident->update(r, 20000, 1 << 20) == 0);
            @autoreleasepool {
                NSMutableData *initial = [NSMutableData dataWithLength:1 << 20];
                memset(initial.mutableBytes, 0x5a, initial.length);
                void *handle, *data;
                uint64_t before = authority(r), filled = 80;
                CHECK(resident->buffer(r, 20000, initial.length, initial.bytes,
                                       &handle, &data) == 0);
                CHECK(!memcmp(initial.bytes, data, initial.length));
                CHECK(resident->update(r, 20000, 0) == 0);
                CHECK(authority(r) == before);
                CHECK(stream->filled(r, handle, &filled, true) == 0);
                filled = 0;
                CHECK(stream->filled(r, handle, &filled, false) == 0 &&
                      filled == 80);
                stream->release_buffer(r, handle);
            }
            CHECK(resident->remove(r, 20000) == 0);
            CHECK(resident->command(r, false) == 0);
            CHECK([[(__bridge id)r valueForKey:@"residentExternalBytes"]
                      unsignedLongLongValue] == 0);
        }
        NSMutableArray *blocks = [NSMutableArray array];
        pressure(r, blocks, 600 << 10);
        CHECK(resident->command(r, true) == 0);
        for (unsigned sid = 0; sid < f.backing.count; sid++) {
            resident->touch(r, sid);
        }
        CHECK(storage->define(r, 5, 1024, 1024, 1, 2, 2, 1, 0) == -2);
        CHECK(!surface(r, 5) && f.evicted.count == 0);
        @autoreleasepool {
            id original = surface(r, 0);
            CHECK(storage->define(r, 0, 1024, 1024, 1, 2, 2, 1, 0) == -2);
            CHECK(surface(r, 0) == original && f.evicted.count == 0);
        }
        CHECK(resident->command(r, false) == 0);
        CHECK(!copy(r, 10));
        CHECK(depth->prepare(r, 10, 0) == 0);

        CHECK(batch->begin(r) == 0);
        CHECK(resident->command(r, true) == 0);
        resident->touch(r, 1);
        CHECK(fill(r, 1, 0xff0000ff) == 0);
        CHECK(resident->command(r, false) == 0);
        @autoreleasepool {
            id record = [(__bridge id)r valueForKey:@"resident"][@1];
            id<MTLCommandBuffer> pinned = [record valueForKey:@"command"];
            CHECK(pinned && pinned.status == MTLCommandBufferStatusNotEnqueued);
        }
        resident->touch(r, 2);
        resident->touch(r, 0);
        if (join == 4) {
            resident->touch(r, 3);
        }

        const unsigned count = 12288;
        NSMutableData *attributes = [NSMutableData dataWithLength:count * 32];
        float *values = attributes.mutableBytes;
        for (unsigned i = 0; i < count; i++) {
            const float vertex[8] = {
                i % 3 == 1 ? 3 : -1, i % 3 == 2 ? 3 : -1, 0, 1, .5, .5, 0, 1};
            memcpy(values + i * 8, vertex, sizeof(vertex));
        }
        ThufurDraw draw = draw_record(values, count, 0, 0, UINT32_MAX);
        CHECK(resident->command(r, true) == 0);
        resident->touch(r, 0);
        dispatch_semaphore_t ready = dispatch_semaphore_create(0);
        f.ready = ready;
        CHECK(asyncOps->draw(r, &draw, join == 3 ? poll_wake : wake,
                             join == 3 ? (__bridge void *)f
                                       : (__bridge void *)ready) == 1);
        if (join && join != 4) {
            CHECK(dispatch_semaphore_wait(
                      ready, dispatch_time(DISPATCH_TIME_NOW,
                                           10 * NSEC_PER_SEC)) == 0);
            if (join == 2) {
                dispatch_semaphore_t discarded = dispatch_semaphore_create(0);
                dispatch_async(
                    dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
                      asyncOps->discard(r);
                      dispatch_semaphore_signal(discarded);
                    });
                CHECK(dispatch_semaphore_wait(
                          discarded, dispatch_time(DISPATCH_TIME_NOW,
                                                   10 * NSEC_PER_SEC)) == 0);
            } else {
                asyncOps->discard(r);
            }
        } else {
            int result;
            BOOL repinned = NO;
            do {
                CHECK(dispatch_semaphore_wait(
                          ready, dispatch_time(DISPATCH_TIME_NOW,
                                               10 * NSEC_PER_SEC)) == 0);
                if (join == 4 && !repinned) {
                    id job = [(__bridge id)r valueForKey:@"job"];
                    CHECK([[job valueForKey:@"pressurePending"] boolValue] &&
                          [[job valueForKey:@"pressureSid"] unsignedIntValue] ==
                              2);
                    resident->pin(r, 2, true);
                    repinned = YES;
                }
                result = asyncOps->poll(r);
            } while (result == 1);
            CHECK(result == 0 && (join != 4 || repinned));
        }
        CHECK(resident->command(r, false) == 0);
        CHECK(join != 3 || f.polled);
        CHECK(batch->finish(r) == 0);
        CHECK(f.handoffs == (join == 2 ? 0u : 1u));
        CHECK(!copy(r, 10));
        CHECK(surface(r, 0) && surface(r, 1));
        if (join == 2) {
            CHECK(f.evicted.count == 0 && surface(r, 2));
            pixels(r, 0);
        } else if (join == 4) {
            CHECK(([f.evicted isEqualToArray:@[ @3 ]] && surface(r, 2) &&
                   !surface(r, 3)));
            pixels(r, 0xffff0000);
        } else {
            CHECK([f.evicted isEqualToArray:@[ @2 ]] && !surface(r, 2));
            pixels(r, 0xffff0000);
        }
        if (!join) {
            pressure(r, blocks, 4096);
            CHECK(storage->define(r, 5, 1024, 1024, 1, 2, 2, 1, 0) == 0);
            CHECK(([f.evicted isEqualToArray:@[ @2, @1, @0 ]]));
            CHECK(*(uint32_t *)f.backing[0].bytes == 0xffff0000);
            CHECK(*(uint32_t *)f.backing[1].bytes == 0xff0000ff);
        }
        [blocks removeAllObjects];
        CHECK(batch_end(r) == 0);
        backend->destroy(r);
    }
}

static void display_pins(void)
{
    @autoreleasepool {
        void *r = open_context(16ULL << 20);
        CHECK(resident->display_prepare(r) == 0);
        ResidencyFixture *f = [ResidencyFixture new];
        f.context = r;
        f.thread = [NSThread currentThread];
        f.evicted = [NSMutableArray array];
        f.backing = @[
            [NSMutableData dataWithLength:4 << 20],
            [NSMutableData dataWithLength:4 << 20]
        ];
        CHECK(resident->configure(r, writeback, (__bridge void *)f) == 0);
        CHECK(resident->command(r, true) == 0);
        for (unsigned sid = 0; sid < 2; sid++) {
            CHECK(resident->update(r, sid, 0) == 0);
            define(r, sid, 2, 1024, 1024);
        }
        CHECK(fill(r, 0, 0xff123456) == 0);
        CHECK(fill(r, 1, 0xff789abc) == 0);
        CHECK(resident->command(r, false) == 0);
        resident->pin(r, 0, true);
        NSMutableArray *blocks = [NSMutableArray array];
        pressure(r, blocks, 600 << 10);
        CHECK(resident->command(r, true) == 0);
        define(r, 10, 2, 512, 512);
        CHECK(resident->command(r, false) == 0);
        CHECK(f.evicted.count == 1 && [f.evicted[0] isEqual:@1]);
        CHECK(surface(r, 0));

        id<MTLDevice> device = [(__bridge id)r valueForKey:@"device"];
        id<MTLCommandQueue> queue = [(__bridge id)r valueForKey:@"queue"];
        id<MTLSharedEvent> gate = [device newSharedEvent];
        id<MTLCommandBuffer> waiting = [queue commandBuffer];
        [waiting encodeWaitForEvent:gate value:1];
        [waiting commit];
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 500 * NSEC_PER_MSEC),
                       dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0),
                       ^{
                         gate.signaledValue = 1;
                       });
        NSMutableData *pixels = [NSMutableData dataWithLength:4 << 20];
        IOSurfaceRef lease = scanout_surface(1024, 1024);
        NSTimeInterval before = NSDate.timeIntervalSinceReferenceDate;
        scanout(r, 0, lease, pixels, false, false);
        scanout(r, 0, lease, pixels, false, false);
        CHECK(NSDate.timeIntervalSinceReferenceDate - before < .25);
        const uint32_t *words = pixels.bytes;
        for (unsigned i = 0; i < pixels.length / 4; i++) {
            CHECK(words[i] == 0xff123456);
        }
        [waiting waitUntilCompleted];
        /* A synchronous clear would block scheduling the gate signal. */
        CHECK(batch->begin(r) == 0);
        waiting = [queue commandBuffer];
        [waiting encodeWaitForEvent:gate value:2];
        [waiting commit];
        CHECK(fill(r, 0, 0xff654321) == 0);
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 50 * NSEC_PER_MSEC),
                       dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0),
                       ^{
                         gate.signaledValue = 2;
                       });
        scanout(r, 0, lease, pixels, false, true);
        for (unsigned i = 0; i < pixels.length / 4; i++) {
            CHECK(words[i] == 0xff654321);
        }
        CFRelease(lease);
        CHECK(batch_end(r) == 0);
        resident->pin(r, 0, false);
        pressure(r, blocks, 4096);
        CHECK(resident->command(r, true) == 0);
        define(r, 11, 2, 512, 512);
        CHECK(resident->command(r, false) == 0);
        CHECK(f.evicted.count == 2 && [f.evicted[1] isEqual:@0]);
        backend->destroy(r);
    }
    puts("PASS display memory: persistent primary pins, scanout past unrelated "
         "GPU work and an ordered pass behind it");
}

static void display_transfer(void)
{
    @autoreleasepool {
        void *r = open_context(64ULL << 20);
        CHECK(resident->display_prepare(r) == 0);
        const unsigned width = 3840, height = 2160;
        NSMutableData *pixels =
            [NSMutableData dataWithLength:width * height * 4];
        IOSurfaceRef lease = scanout_surface(width, height);
        define(r, 0, 2, width, height);
        CHECK(fill(r, 0, 0x7f123456) == 0);
        scanout(r, 0, lease, pixels, false, false);
        const uint32_t *words = pixels.bytes;
        for (unsigned i = 0; i < width * height; i++) {
            CHECK(words[i] == 0xff123456);
        }
        /* A window head keeps the surface's alpha. */
        scanout(r, 0, lease, pixels, true, false);
        CHECK(words[0] == 0x7f123456);
        CHECK(fill(r, 0, 0xffabcdef) == 0);
        scanout(r, 0, lease, pixels, false, false);
        for (unsigned i = 0; i < width * height; i++) {
            CHECK(words[i] == 0xffabcdef);
        }
        backend->surface_destroy(r, 0);
        CFRelease(lease);
        backend->destroy(r);
    }
    puts("PASS 4K scanout: opaque alpha, complete rows and repeated frames");
}

static void stream_versions(void)
{
    @autoreleasepool {
        void *r = open_context(16ULL << 20);
        ResidencyFixture *f = [ResidencyFixture new];
        f.context = r;
        f.thread = [NSThread currentThread];
        f.backing = @[];
        f.evicted = [NSMutableArray array];
        CHECK(resident->configure(r, writeback, (__bridge void *)f) == 0);
        CHECK(resident->command(r, true) == 0);
        CHECK(resident->update(r, 20000, 0) == 0);
        uint32_t initial = 0x12345678;
        void *handle, *data;
        CHECK(resident->buffer(r, 20000, sizeof(initial), &initial, &handle,
                               &data) == 0);
        CHECK(stream->replace_buffer(r, handle, NULL, &data) == -1);
        id<MTLBuffer> old = [(__bridge id)handle valueForKey:@"storage"];
        id<MTLDevice> device = [(__bridge id)r valueForKey:@"device"];
        id<MTLCommandQueue> queue = [(__bridge id)r valueForKey:@"queue"];
        id<MTLSharedEvent> gate = [device newSharedEvent];
        id<MTLBuffer> result =
            [device newBufferWithLength:sizeof(initial)
                                options:MTLResourceStorageModeShared];
        id<MTLCommandBuffer> reading = [queue commandBuffer];
        [reading encodeWaitForEvent:gate value:1];
        id<MTLBlitCommandEncoder> blit = [reading blitCommandEncoder];
        [blit copyFromBuffer:old
                 sourceOffset:0
                     toBuffer:result
            destinationOffset:0
                         size:sizeof(initial)];
        [blit endEncoding];
        [reading commit];
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 500 * NSEC_PER_MSEC),
                       dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0),
                       ^{
                         gate.signaledValue = 1;
                       });
        NSTimeInterval before = NSDate.timeIntervalSinceReferenceDate;
        CHECK(stream->replace_buffer(r, handle, &handle, &data) == 0);
        CHECK(NSDate.timeIntervalSinceReferenceDate - before < .25);
        void *second = data;
        *(uint32_t *)data = 0xabcdef01;
        [reading waitUntilCompleted];
        CHECK(*(uint32_t *)result.contents == initial);
        CHECK(*(uint32_t *)data == 0xabcdef01);
        /* A version made behind an open chunk submits nothing: the chunk
         * keeps the old storage charged until it retires. */
        id context = (__bridge id)r;
        CHECK(batch->begin(r) == 0);
        define(r, 0, 1, 16, 16);
        CHECK(fill(r, 0, 0xff00ff00) == 0);
        uint64_t commands =
            [[context valueForKey:@"commands"] unsignedLongLongValue];
        CHECK(stream->replace_buffer(r, handle, &handle, &data) == 0);
        CHECK([[context valueForKey:@"commands"] unsignedLongLongValue] ==
              commands);
        CHECK([[context valueForKey:@"retiredBytes"] unsignedLongLongValue] !=
              0);
        CHECK(batch_end(r) == 0);
        CHECK([[context valueForKey:@"retiredBytes"] unsignedLongLongValue] ==
              0);
        /* The chunk's version is spare once it retires, and the next version
         * of that length takes its storage. */
        CHECK(stream->replace_buffer(r, handle, &handle, &data) == 0);
        CHECK(data == second);
        backend->surface_destroy(r, 0);
        stream->release_buffer(r, handle);
        CHECK(resident->remove(r, 20000) == 0);
        CHECK(resident->command(r, false) == 0);
        CHECK(authority(r) == 0);
        CHECK([[(__bridge id)r valueForKey:@"bytes"] unsignedLongLongValue] ==
              0);
        backend->destroy(r);
    }
    puts(
        "PASS input versions: rejected replacement, nonblocking overwrite, retained GPU bytes, no submission behind an open chunk and spare storage reused");
}

/* A placed buffer is untracked: a vertex fetch through it does not wait for
 * a placed texture's write, unlike the segment's tracked buffer. */
static void placed_buffers(void)
{
    @autoreleasepool {
        void *r = open_context(16ULL << 20);
        id<MTLDevice> device = [(__bridge id)r valueForKey:@"device"];
        id<MTLCommandQueue> queue = [(__bridge id)r valueForKey:@"queue"];
        void *cpu = NULL;
        void *placement = segment->create(r, 64ULL << 20, &cpu);
        CHECK(placement && cpu);
        void *handle = NULL, *data = NULL;
        CHECK(segment->buffer(r, placement, 1ULL << 20, 96, 0, &handle,
                              &data) == 0);
        CHECK(data == (uint8_t *)cpu + (1 << 20));
        CHECK(segment->buffer(r, placement, (64ULL << 20) - 16384, 32768, 0,
                              &(void *){NULL}, &(void *){NULL}) == -1);
        void *gpuWritten = NULL;
        CHECK(segment->buffer(r, placement, 2ULL << 20, 96, 1, &gpuWritten,
                              &(void *){NULL}) == 0);
        CHECK([[(__bridge id)gpuWritten valueForKey:@"storage"]
                  hazardTrackingMode] == MTLHazardTrackingModeTracked);
        stream->release_buffer(r, gpuWritten);
        id<MTLBuffer> view = [(__bridge id)handle valueForKey:@"storage"];
        CHECK(view.contents == data && view.length == 96);
        CHECK(view.hazardTrackingMode == MTLHazardTrackingModeUntracked);
        CHECK(stream->replace_buffer(r, handle, &(void *){NULL}, &data) == -1);
        NSError *error = nil;
        id<MTLLibrary> library = [device
            newLibraryWithSource:
                @"#include <metal_stdlib>\n"
                 "using namespace metal;\n"
                 "kernel void spin(texture2d<float, access::write> t "
                 "[[texture(0)]], uint2 g [[thread_position_in_grid]]) {\n"
                 "  float x = float(g.x);\n"
                 "  for (uint i = 0; i < 20000; i++) x = fma(x, 1.0001f, .5f);\n"
                 "  t.write(float4(x), g);\n"
                 "}\n"
                 "struct V { float4 p [[position]]; float4 c; };\n"
                 "vertex V vs(const device float4 *v [[buffer(0)]], uint i "
                 "[[vertex_id]]) { return {v[i * 2], v[i * 2 + 1]}; }\n"
                 "fragment float4 fs(V in [[stage_in]]) { return in.c; }\n"
                         options:nil
                           error:&error];
        CHECK(library);
        id<MTLComputePipelineState> spin = [device
            newComputePipelineStateWithFunction:[library
                                                    newFunctionWithName:@"spin"]
                                          error:&error];
        MTLRenderPipelineDescriptor *pipeline =
            [MTLRenderPipelineDescriptor new];
        pipeline.vertexFunction = [library newFunctionWithName:@"vs"];
        pipeline.fragmentFunction = [library newFunctionWithName:@"fs"];
        pipeline.colorAttachments[0].pixelFormat = MTLPixelFormatRGBA8Unorm;
        id<MTLRenderPipelineState> fetch =
            [device newRenderPipelineStateWithDescriptor:pipeline error:&error];
        CHECK(spin && fetch);
        MTLTextureDescriptor *written = [MTLTextureDescriptor
            texture2DDescriptorWithPixelFormat:MTLPixelFormatRGBA32Float
                                         width:1024
                                        height:1024
                                     mipmapped:NO];
        written.storageMode = MTLStorageModeShared;
        written.hazardTrackingMode = MTLHazardTrackingModeTracked;
        written.usage = MTLTextureUsageShaderWrite;
        id<MTLHeap> heap = [(__bridge id)placement valueForKey:@"heap"];
        id<MTLBuffer> tracked = [(__bridge id)placement valueForKey:@"buffer"];
        CHECK([device heapTextureSizeAndAlignWithDescriptor:written].size <=
              32ULL << 20);
        id<MTLTexture> placed = [heap newTextureWithDescriptor:written
                                                        offset:32 << 20];
        CHECK(placed);
        MTLTextureDescriptor *target = [MTLTextureDescriptor
            texture2DDescriptorWithPixelFormat:MTLPixelFormatRGBA8Unorm
                                         width:4
                                        height:4
                                     mipmapped:NO];
        target.usage = MTLTextureUsageRenderTarget;
        target.storageMode = MTLStorageModeShared;
        BOOL (^overlaps)(id<MTLBuffer>, NSUInteger, uint32_t) = ^BOOL(
            id<MTLBuffer> vertices, NSUInteger offset, uint32_t expected) {
          id<MTLCommandBuffer> writing = [queue commandBuffer];
          id<MTLComputeCommandEncoder> compute =
              [writing computeCommandEncoder];
          [compute setComputePipelineState:spin];
          [compute setTexture:placed atIndex:0];
          [compute dispatchThreads:MTLSizeMake(1024, 1024, 1)
              threadsPerThreadgroup:MTLSizeMake(16, 16, 1)];
          [compute endEncoding];
          [writing commit];
          id<MTLTexture> output = [device newTextureWithDescriptor:target];
          MTLRenderPassDescriptor *pass = [MTLRenderPassDescriptor new];
          pass.colorAttachments[0].texture = output;
          pass.colorAttachments[0].loadAction = MTLLoadActionClear;
          pass.colorAttachments[0].storeAction = MTLStoreActionStore;
          id<MTLCommandBuffer> reading = [queue commandBuffer];
          id<MTLRenderCommandEncoder> render =
              [reading renderCommandEncoderWithDescriptor:pass];
          [render setRenderPipelineState:fetch];
          [render setVertexBuffer:vertices offset:offset atIndex:0];
          [render drawPrimitives:MTLPrimitiveTypeTriangle
                     vertexStart:0
                     vertexCount:3];
          [render endEncoding];
          [reading commit];
          [reading waitUntilCompleted];
          [writing waitUntilCompleted];
          CHECK(reading.status == MTLCommandBufferStatusCompleted &&
                writing.status == MTLCommandBufferStatusCompleted);
          uint32_t pixel = 0;
          [output getBytes:&pixel
               bytesPerRow:16
                fromRegion:MTLRegionMake2D(1, 1, 1, 1)
               mipmapLevel:0];
          CHECK(pixel == expected);
          return reading.GPUEndTime < writing.GPUEndTime;
        };
        const float triangle[] = {-1, -1, 0, 1, 0,  1, 0, 1, 3, -1, 0, 1,
                                  0,  1,  0, 1, -1, 3, 0, 1, 0, 1,  0, 1};
        memcpy(data, triangle, sizeof(triangle));
        CHECK(overlaps(view, 0, 0xff00ff00));
        CHECK(!overlaps(tracked, 1 << 20, 0xff00ff00));
        for (unsigned i = 0; i < 3; i++) {
            memcpy((float *)data + i * 8 + 4, (const float[]){1, 0, 0, 1}, 16);
        }
        CHECK(overlaps(view, 0, 0xff0000ff));
        stream->release_buffer(r, handle);
        CHECK([[(__bridge id)r valueForKey:@"bytes"] unsignedLongLongValue] ==
              0);
        segment->destroy(r, placement);
        backend->destroy(r);
    }
    puts("PASS placed buffers: in-place bytes, a vertex fetch that does not "
         "wait for a placed texture's write, rejected range and replacement");
}

static void *open_context(uint64_t budget)
{
    uint32_t selftest;
    void *r = backend->create(budget, &selftest);
    CHECK(r);
    return r;
}

/* Inspect storage identity and byte charges without extending the host ABI. */
static id surface(void *r, unsigned sid)
{
    Ivar table = class_getInstanceVariable([(__bridge id)r class], "surfaces");
    void **surfaces = (void **)((char *)r + ivar_getOffset(table));
    return (__bridge id)surfaces[sid];
}
static id copy(void *r, unsigned sid)
{
    return [[surface(r, sid) valueForKey:@"depthCopy"] valueForKey:@"texture"];
}
static uint64_t charge(void *r, unsigned sid)
{
    return [[surface(r, sid) valueForKey:@"bytes"] unsignedLongLongValue];
}
static int fill(void *r, uint32_t sid, uint32_t argb)
{
    return storage->clear(r, sid, 0, 0, 1, &argb, sizeof(argb), NULL, 0);
}
static void define(void *r, unsigned sid, unsigned format, unsigned w,
                   unsigned h)
{
    CHECK(storage->define(r, sid, w, h, 1, 2, format, 1, 0) == 0);
}
static void setup(void *r)
{
    define(r, 100, 2, 16, 16);
    const uint32_t vs[] = {0xfffe0300, 0x0200001f, 0x80000000, 0x900f0000,
                           0x0200001f, 0x80000005, 0x900f0001, 0x0200001f,
                           0x80000000, 0xe00f0000, 0x0200001f, 0x80000005,
                           0xe00f0001, 0x02000001, 0xe00f0000, 0x90e40000,
                           0x02000001, 0xe00f0001, 0x90e40001, 0xffff};
    const uint32_t ps[] = {0xffff0300, 0x0200001f, 0x80000005, 0x900f0000,
                           0x0200001f, 0x90000000, 0xa00f0800, 0x03000042,
                           0x800f0000, 0x90e40000, 0xa0e40800, 0x02000001,
                           0x800f0800, 0x80e40000, 0xffff};
    const uint32_t two[] = {
        0xffff0300, 0x0200001f, 0x80000005, 0x900f0000, 0x0200001f, 0x90000000,
        0xa00f0800, 0x0200001f, 0x90000000, 0xa00f0801, 0x03000042, 0x800f0000,
        0x90e40000, 0xa0e40800, 0x03000042, 0x800f0001, 0x90e40000, 0xa0e40801,
        0x03000002, 0x800f0800, 0x80e40000, 0x80e40001, 0xffff};
    CHECK(shaders->define(r, 0, 0, (const void *)vs, sizeof(vs)) == 0);
    CHECK(shaders->define(r, 0, 1, (const void *)ps, sizeof(ps)) == 0);
    CHECK(shaders->define(r, 1, 1, (const void *)two, sizeof(two)) == 0);
}
static int draw(void *r, unsigned first, unsigned second)
{
    const float vertices[3][8] = {{-1, -1, 0, 1, .5, .5, 0, 1},
                                  {3, -1, 0, 1, .5, .5, 0, 1},
                                  {-1, 3, 0, 1, .5, .5, 0, 1}};
    ThufurDraw request =
        draw_record(vertices[0], 3, second != UINT32_MAX, first, second);
    return renderer->draw(r, &request);
}
static void pixels(void *r, uint32_t expected)
{
    uint32_t values[16 * 16];
    CHECK(renderer->readback(r, 100, values, sizeof(values)) == 0);
    for (unsigned i = 0; i < 16 * 16; i++) {
        CHECK(values[i] == expected);
    }
}
static void full_budget(BOOL large)
{
    uint64_t budget;
    unsigned width = large ? 1024 : 65, height = large ? 1024 : 64;
    @autoreleasepool {
        void *r = open_context(large ? 1ULL << 30 : 4ULL << 20);
        setup(r);
        define(r, 0, 8, width, height);
        define(r, 1, 2, large ? 8192 : 128, large ? 8128 : 128);
        budget = backend->allocated_bytes(r);
        backend->destroy(r);
    }
    @autoreleasepool {
        void *r = open_context(budget);
        setup(r);
        define(r, 0, 8, width, height);
        define(r, 1, 2, large ? 8192 : 128, large ? 8128 : 128);
        CHECK(backend->allocated_bytes(r) == budget);
        id<MTLTexture> image = [surface(r, 1) valueForKey:@"texture"];
        CHECK(charge(r, 1) == image.allocatedSize);
        CHECK(charge(r, 0) > (uint64_t)width * height * 2);
        NSMutableData *data = [NSMutableData dataWithLength:width * height * 4];
        uint32_t *words = data.mutableBytes;
        for (unsigned i = 0; i < width * height; i++) {
            words[i] = 32768;
        }
        CHECK(state->write(r, 0, 0, data.bytes, data.length) == 0);
        CHECK(depth->prepare(r, 0, 0) == 0);
        // Plain depth is sampled where it is.
        CHECK(!copy(r, 0));
        CHECK(backend->allocated_bytes(r) == budget);
        CHECK(draw(r, 0, UINT32_MAX) == 0);
        pixels(r, 0xff808080);
        backend->reset(r);
        CHECK(backend->allocated_bytes(r) == 0);
        backend->destroy(r);
    }
    puts(
        "PASS memory: full authoritative budget, allocated padding, depth sampled in place");
}
static void scratch_first(void)
{
    @autoreleasepool {
        void *r = open_context(4 << 20);
        id context = (__bridge id)r;
        setup(r);
        // Legacy D32 keeps its words beside the depth, so sampling copies it.
        define(r, 0, 7, 64, 64);
        NSMutableData *data = [NSMutableData dataWithLength:64 * 64 * 4];
        CHECK(state->write(r, 0, 0, data.bytes, data.length) == 0);
        CHECK(depth->prepare(r, 0, 0) == 0);
        CHECK(copy(r, 0));
        @autoreleasepool {
            id device = [context valueForKey:@"device"];
            id<MTLBuffer> scratch =
                [device newBufferWithLength:1 << 20
                                    options:MTLResourceStorageModePrivate];
            CHECK([[NSClassFromString(@"MetalAllocation") alloc]
                initWithStorage:scratch
                          bytes:scratch.allocatedSize
                  authoritative:NO
                         ledger:[context valueForKey:@"allocationLedger"]]);
            [context setValue:scratch forKey:@"tessellationScratch"];
        }
        NSMutableArray *blocks = [NSMutableArray array];
        pressure(r, blocks, 4096);
        define(r, 5, 2, 128, 128);
        CHECK(![context valueForKey:@"tessellationScratch"]);
        CHECK(copy(r, 0));
        backend->destroy(r);
    }
    puts("PASS memory: idle scratch goes before derived storage");
}
static void cpu_storage(void)
{
    @autoreleasepool {
        void *r = open_context(16ULL << 20);
        setup(r);
        uint64_t base = backend->allocated_bytes(r);
        NSMutableData *original = [NSMutableData dataWithLength:8 << 20];
        CHECK(resident->cpu(r, 0, original.length) == 0);
        resident->cpu_finish(r, true);
        CHECK(backend->allocated_bytes(r) == base + original.length);
        CHECK(storage->define(r, 0, 2048, 1024, 1, 2, 2, 1, 0) == -2);
        NSMutableArray *blocks = [NSMutableArray array];
        pressure(r, blocks, 4 << 20);
        CHECK(resident->cpu(r, 8 << 20, 8 << 20) == -2);
        CHECK(resident->cpu(r, 8 << 20, 0) == 0);
        CHECK(storage->define(r, 0, 2048, 1024, 1, 2, 2, 1, 0) == -2);
        resident->cpu_finish(r, false);
        CHECK(backend->allocated_bytes(r) == base + original.length);
        [blocks removeAllObjects];
        CHECK(resident->cpu(r, 8 << 20, 0) == 0);
        define(r, 0, 2, 2048, 1024);
        original = nil;
        resident->cpu_finish(r, true);
        uint64_t converted = backend->allocated_bytes(r);
        CHECK([[(__bridge id)r valueForKey:@"cpuAuthorityBytes"]
                  unsignedLongLongValue] == 0);
        CHECK(resident->cpu(r, 0, 4 << 20) == 0);
        resident->cpu_finish(r, false);
        CHECK(backend->allocated_bytes(r) == converted);
        backend->destroy(r);
    }
    puts(
        "PASS memory: CPU authority, retained replacement bytes and rollback share the native pool");
}
static void eviction(BOOL large)
{
    uint64_t budget, colorBytes;
    unsigned size = large ? 8192 : 512;
    @autoreleasepool {
        void *r = open_context(large ? 2ULL << 30 : 16ULL << 20);
        setup(r);
        for (unsigned i = 0; i < 4; i++) {
            define(r, i, 7, size, size / 2);
        }
        define(r, 10, 2, size, size);
        colorBytes = charge(r, 10);
        budget = backend->allocated_bytes(r) + 2 * colorBytes;
        backend->destroy(r);
    }
    @autoreleasepool {
        void *r = open_context(budget);
        setup(r);
        for (unsigned i = 0; i < 4; i++) {
            define(r, i, 7, size, size / 2);
            CHECK(depth->prepare(r, i, 0) == 0);
        }
        CHECK(copy(r, 0) && copy(r, 1) && copy(r, 2) && copy(r, 3));
        NSMutableArray *blocks = [NSMutableArray array];
        if (!large) {
            pressure(r, blocks, 2 * colorBytes);
        }
        for (unsigned i = 0; i < 3; i++) {
            define(r, 10 + i, 2, size, size);
        }
        CHECK(backend->allocated_bytes(r) == budget);
        CHECK(!copy(r, 0) && !copy(r, 1) && copy(r, 2) && copy(r, 3));
        CHECK(depth->prepare(r, 0, 0) == 0);
        CHECK(copy(r, 0) && !copy(r, 1) && copy(r, 2) && copy(r, 3));
        CHECK(depth->prepare(r, 0, 0) == 0); // Refresh the newest entry.
        CHECK(depth->prepare(r, 1, 0) == 0);
        CHECK(copy(r, 0) && copy(r, 1) && !copy(r, 2) && copy(r, 3));
        id<MTLDevice> device = [(__bridge id)r valueForKey:@"device"];
        id<MTLCommandQueue> queue = [(__bridge id)r valueForKey:@"queue"];
        id<MTLSharedEvent> gate = [device newSharedEvent];
        id<MTLCommandBuffer> waiting = [queue commandBuffer];
        [waiting encodeWaitForEvent:gate value:1];
        [waiting commit];
        CHECK(batch->begin(r) == 0);
        // Unchanged depth reuses its copy; another mode converts again.
        CHECK(depth->prepare(r, 0, 1) == 0);
        id entry = [surface(r, 0) valueForKey:@"depthCopy"];
        id<MTLCommandBuffer> owner = [entry valueForKey:@"command"];
        CHECK(owner.status != MTLCommandBufferStatusCompleted);
        CHECK(depth->prepare(r, 1, 1) == 0);
        CHECK(depth->prepare(r, 3, 1) == 0);
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 100 * NSEC_PER_MSEC),
                       dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0),
                       ^{
                         CHECK(copy(r, 0) && copy(r, 1) && copy(r, 3));
                         CHECK(owner.status != MTLCommandBufferStatusCompleted);
                         gate.signaledValue = 1;
                       });
        NSTimeInterval before = NSDate.timeIntervalSinceReferenceDate;
        CHECK(depth->prepare(r, 2, 0) == 0);
        CHECK(NSDate.timeIntervalSinceReferenceDate - before >= .05);
        CHECK(batch_end(r) == 0);
        CHECK(depth->prepare(r, 0, 0) == 0);
        CHECK(draw(r, 0, UINT32_MAX) == 0);
        pixels(r, 0xff000000);
        CHECK(depth->prepare(r, 1, 0) == 0);
        CHECK(draw(r, 1, UINT32_MAX) == 0);
        pixels(r, 0xff000000);
        backend->destroy(r);
    }
    puts(
        "PASS memory: free-budget reclamation, LRU, pending pins and identical rebuild");
}
static void oversized(BOOL large)
{
    uint64_t budget;
    unsigned size = large ? 8192 : 512;
    @autoreleasepool {
        void *r = open_context(large ? 2ULL << 30 : 16ULL << 20);
        setup(r);
        define(r, 0, 7, size, size);
        define(r, 1, 7, size, size);
        budget = backend->allocated_bytes(r);
        backend->destroy(r);
    }
    @autoreleasepool {
        void *r = open_context(budget);
        setup(r);
        define(r, 0, 7, size, size);
        define(r, 1, 7, size, size);
        CHECK(depth->prepare(r, 0, 0) == 0);
        CHECK([copy(r, 0) pixelFormat] == MTLPixelFormatRG32Float);
        NSMutableArray *blocks = [NSMutableArray array];
        if (!large) {
            pressure(r, blocks, [(id<MTLTexture>)copy(r, 0) allocatedSize] / 2);
        }
        CHECK(depth->prepare(r, 1, 0) == 0);
        CHECK(!copy(r, 0));
        CHECK(fill(r, 100, 0xff00ff00) == 0);
        CHECK(draw(r, 0, 1) == -2);
        pixels(r, 0xff00ff00);
        CHECK(backend->allocated_bytes(r) == budget);
        CHECK(draw(r, 1, UINT32_MAX) == 0);
        pixels(r, 0xff000000);
        backend->destroy(r);
    }
    puts(
        "PASS memory: simultaneous RG32 copies reject before writes; drawing recovers");
}
static void destroy_sampling(void)
{
    @autoreleasepool {
        void *r = open_context(64ULL << 20);
        setup(r);
        define(r, 0, 7, 64, 64);
        CHECK(depth->prepare(r, 0, 0) == 0);
        CHECK(batch->begin(r) == 0);
        CHECK(draw(r, 0, UINT32_MAX) == 0);
        backend->surface_destroy(r, 0);
        CHECK(batch->finish(r) == 0);
        CHECK([[(__bridge id)r valueForKey:@"derivedBytes"]
                  unsignedLongLongValue] == 0);
        CHECK([[(__bridge id)r valueForKey:@"derived"] count] == 0);
        CHECK([[(__bridge id)r valueForKey:@"retiredBytes"]
                  unsignedLongLongValue] == 0);
        pixels(r, 0xff000000);
        CHECK(batch_end(r) == 0);
        backend->destroy(r);
    }
    puts(
        "PASS memory: a destroyed sampling parent releases its copies after GPU retirement");
}

static void multisample_layers(void)
{
    @autoreleasepool {
        void *r = open_context(64ULL << 20);
        const uint32_t width = 8, height = 4, samples = 4;
        const struct {
            uint32_t format, unit;
            uint64_t base, layerStep, sampleStep, patch;
        } cases[] = {
            {68, 4, 0xff010000, 0x10000, 1, 0xffabcdef},
            {8, 2, 0x1234, 0x100, 1, 0x9876},
            {9, 4, 0x40000000, 0x80, 1, 0x800000ac},
            {10, 2, 0x4000, 1, 2, 0x8000},
            // D32/S8 preserves both planes and discards undefined X24 bits.
            {61, 8, 0xa5b6c7003e800000ULL, 0x8000000000ULL, 0x100000100ULL,
             0xbabece1b3f000000ULL},
            {76, 4, 0x3e800000, 0x10000, 0x100, 0x3f000000},
            {80, 4, 0x12400000, 0x1000000, 1, 0x87800000},
        };
        for (unsigned formatIndex = 0;
             formatIndex < sizeof(cases) / sizeof(cases[0]); formatIndex++) {
            uint32_t format = cases[formatIndex].format;
            CHECK(multisample->counts(r, format) & (1u << samples));
            CHECK(multisample->define(r, 0, width, height, format, samples,
                                      2) == 0);
            if (format == 61) {
                id image = surface(r, 0);
                id<MTLTexture> z = [image valueForKey:@"depthTexture"];
                id<MTLTexture> stencil = [image valueForKey:@"stencilTexture"];
                CHECK(charge(r, 0) == z.allocatedSize + stencil.allocatedSize);
            }
            uint8_t expected[1024], actual[1024], peer[1024], patch[256];
            uint32_t unit = cases[formatIndex].unit;
            size_t bytes = width * height * samples * unit;
            for (unsigned layer = 0; layer < 2; layer++) {
                for (unsigned i = 0; i < bytes / unit; i++) {
                    uint64_t word = cases[formatIndex].base +
                                    layer * cases[formatIndex].layerStep +
                                    i * cases[formatIndex].sampleStep;
                    memcpy(expected + i * unit, &word, unit);
                }
                CHECK(multisample->transfer(r, 0, layer, 0, height, expected,
                                            bytes, 1) == 0);
                if (format == 61) {
                    for (unsigned i = 0; i < bytes; i += 8) {
                        memset(expected + i + 5, 0, 3);
                    }
                }
                CHECK(multisample->transfer(r, 0, layer, 0, height, actual,
                                            bytes, 0) == 0);
                CHECK(!memcmp(expected, actual, bytes));
                if (!layer) {
                    memcpy(peer, expected, bytes);
                }
            }
            for (unsigned i = 0; i < width * samples; i++) {
                uint64_t word = cases[formatIndex].patch;
                memcpy(patch + i * unit, &word, unit);
            }
            CHECK(multisample->transfer(r, 0, 1, 1, 1, patch,
                                        width * samples * unit, 1) == 0);
            if (format == 61) {
                for (unsigned i = 0; i < width * samples * unit; i += 8) {
                    memset(patch + i + 5, 0, 3);
                }
            }
            memcpy(expected + width * samples * unit, patch,
                   width * samples * unit);
            CHECK(multisample->transfer(r, 0, 2, 0, height, actual, bytes, 1) ==
                  -1);
            CHECK(multisample->transfer(r, 0, 1, height, 1, patch,
                                        width * samples * unit, 1) == -1);
            CHECK(multisample->transfer(r, 0, 1, 0, height, actual, bytes, 0) ==
                  0);
            CHECK(!memcmp(expected, actual, bytes));
            CHECK(multisample->transfer(r, 0, 0, 0, height, actual, bytes, 0) ==
                  0);
            CHECK(!memcmp(peer, actual, bytes));
            CHECK(multisample->copy(r, 0, 0, 0, 0) == -1);
            CHECK(!multisample->copy(r, 0, 0, 0, 1));
            CHECK(!multisample->transfer(r, 0, 1, 0, height, actual, bytes, 0));
            CHECK(!memcmp(peer, actual, bytes));
            if (format == 68) {
                CHECK(!storage->define(r, 1, width * 2, height * 2, 2, 5, 68, 2,
                                       0));
                CHECK(!multisample->resolve(r, 0, 1, 1, 1, 1, 68));
                ThufurTransferPlan plan = {
                    .surface_stride = width * 4,
                    .total = width * height * 4,
                    .rects = {
                        {.row_bytes = width * 4, .rows = height, .depth = 1}}};
                uint8_t resolved[128];
                CHECK(!imageIO->transfer(r, 1, 1, 1, &plan, 1, resolved,
                                         sizeof(resolved), 0));
                for (unsigned i = 0; i < width * height; i++) {
                    for (unsigned c = 0; c < 4; c++) {
                        unsigned total = 0;
                        for (unsigned sample = 0; sample < samples; sample++) {
                            total += peer[(i * samples + sample) * 4 + c];
                        }
                        CHECK(abs((int)resolved[i * 4 + c] -
                                  (int)((total + samples / 2) / samples)) <= 1);
                    }
                }
                CHECK(
                    !multisample->define(r, 2, width, height, 70, samples, 2));
                for (unsigned i = 0; i < width * height * samples; i++) {
                    uint32_t word = i & 1 ? UINT32_MAX : 0xff000000;
                    memcpy(expected + i * 4, &word, 4);
                }
                CHECK(!multisample->transfer(r, 2, 1, 0, height, expected,
                                             bytes, 1));
                CHECK(!multisample->resolve(r, 2, 1, 1, 1, 1, 69));
                CHECK(multisample->resolve(r, 2, 1, 1, 1, 0, 69) == -1);
                CHECK(multisample->resolve(r, 2, 1, 1, 1, 1, 70) == -1);
                CHECK(!imageIO->transfer(r, 1, 1, 1, &plan, 1, resolved,
                                         sizeof(resolved), 0));
                for (unsigned i = 0; i < width * height * 4; i++) {
                    CHECK(abs((int)resolved[i] - (i % 4 == 3 ? 255 : 188)) <=
                          1);
                }
                CHECK(!multisample->transfer(r, 2, 1, 0, height, actual, bytes,
                                             0));
                CHECK(!memcmp(expected, actual, bytes));
                backend->surface_destroy(r, 2);
                backend->surface_destroy(r, 1);
            }
            backend->surface_destroy(r, 0);
            CHECK(authority(r) == 0);
        }
        for (unsigned depthIndex = 0; depthIndex < 2; depthIndex++) {
            uint32_t format = depthIndex ? 76 : 8, unit = depthIndex ? 4 : 2;
            size_t bytes = width * height * samples * unit;
            CHECK(!multisample->define(r, 0, width, height,
                                       depthIndex ? 77 : 89, samples, 2));
            CHECK(
                !multisample->define(r, 1, width, height, format, samples, 2));
            const uint32_t floats[] = {
                0x80000000, 0x7fc12345, 0x00000001, 0x3f800000,
                0x007fffff, 0x00800000, 0x3e800000, 0x40000000,
                0xbe800000, 0x7f800000, 0xff800000, 0xffc12345,
                0,          0x3f000000, 0x3f7fffff, 0x7f7fffff,
            };
            const uint16_t words[] = {0, 1, 32768, 65535};
            uint8_t expected[512], actual[512];
            for (unsigned i = 0; i < bytes / unit; i++) {
                memcpy(expected + i * unit,
                       depthIndex ? (const void *)&floats[i % (sizeof(floats) /
                                                               sizeof(*floats))]
                                  : (const void *)&words[i % 4],
                       unit);
            }
            CHECK(
                !multisample->transfer(r, 0, 1, 0, height, expected, bytes, 1));
            if (depthIndex) {
                CHECK(!multisample->transfer(r, 0, 1, 0, height, actual, bytes,
                                             0));
                CHECK(!memcmp(expected, actual, bytes));
                CHECK(!multisample->transfer(r, 1, 0, 0, height, expected,
                                             bytes, 1));
                for (unsigned i = 0; i < bytes; i += 4) {
                    uint32_t word;
                    memcpy(&word, expected + i, 4);
                    if (word > 0x3f800000u) {
                        memset(expected + i, 0, 4);
                    }
                }
                CHECK(!multisample->transfer(r, 1, 0, 0, height, actual, bytes,
                                             0));
                CHECK(!memcmp(expected, actual, bytes));
            }
            CHECK(!multisample->copy(r, 0, 1, 1, 1));
            CHECK(!multisample->transfer(r, 1, 1, 0, height, actual, bytes, 0));
            if (memcmp(expected, actual, bytes)) {
                for (unsigned i = 0; i < 4; i++) {
                    uint32_t got = 0, wanted = 0;
                    memcpy(&got, actual + i * unit, unit);
                    memcpy(&wanted, expected + i * unit, unit);
                    fprintf(stderr, "MSAA depth %u sample %u: %08x != %08x\n",
                            format, i, got, wanted);
                }
            }
            CHECK(!memcmp(expected, actual, bytes));
            CHECK(!multisample->copy(r, 1, 1, 0, 0));
            CHECK(!multisample->transfer(r, 0, 0, 0, height, actual, bytes, 0));
            CHECK(!memcmp(expected, actual, bytes));
            backend->surface_destroy(r, 0);
            backend->surface_destroy(r, 1);
            CHECK(authority(r) == 0);
        }
        const uint32_t colorFormats[] = {94, 89, 77, 58, 47};
        const uint32_t units[] = {1, 2, 4, 8, 16};
        const uint8_t pixel[] = {0xab, 0xcd, 0xef, 0x12, 0x34, 0x56,
                                 0x78, 0x9a, 0xbc, 0xde, 0xf0, 0x21,
                                 0x43, 0x65, 0x87, 0xa9};
        for (unsigned i = 0; i < 5; i++) {
            uint32_t unit = units[i];
            size_t bytes = width * height * samples * unit;
            CHECK(!multisample->define(r, 0, width, height, colorFormats[i],
                                       samples, 2));
            CHECK(!storage->clear(r, 0, 0, 1, 1, pixel, unit, NULL, 0));
            uint8_t actual[2048];
            CHECK(!multisample->transfer(r, 0, 1, 0, height, actual, bytes, 0));
            for (size_t at = 0; at < bytes; at++) {
                CHECK(actual[at] == pixel[at % unit]);
            }
            ThufurClearRect rect = {2, 1, 3, 2};
            CHECK(!storage->clear(r, 0, 0, 0, 1, pixel, unit, &rect, 1));
            CHECK(storage->clear(r, 0, 1, 0, 1, pixel, unit, NULL, 0) == -1);
            CHECK(storage->clear(r, 0, 0, 1, 2, pixel, unit, NULL, 0) == -1);
            CHECK(!multisample->transfer(r, 0, 0, 0, height, actual, bytes, 0));
            for (uint32_t y = 0; y < height; y++) {
                for (uint32_t x = 0; x < width; x++) {
                    BOOL covered = x >= 2 && x < 5 && y >= 1 && y < 3;
                    size_t at = (y * width + x) * samples * unit;
                    for (unsigned b = 0; b < samples * unit; b++) {
                        CHECK(actual[at + b] ==
                              (covered ? pixel[b % unit] : 0));
                    }
                }
            }
            backend->surface_destroy(r, 0);
            CHECK(authority(r) == 0);
        }
        backend->destroy(r);
    }
    puts(
        "PASS multisample: sample/layer bytes, raw clears, copy/resolve and atomic rejection");
}

static int batch_end(void *r)
{
    int status = asyncBatch->submit(r);
    if (status) {
        return status;
    }
    while ((status = asyncBatch->poll(r)) > 0) {
        usleep(200);
    }
    return status;
}

int main(int argc, const char **argv)
{
    CHECK(argc == 2 || (argc == 3 && !strcmp(argv[2], "--large-memory")));
    BOOL large = argc == 3 && !strcmp(argv[2], "--large-memory");
    printf("Memory regression mode: %s\n",
           large ? "maximum-size/full-pool" : "small");
    void *library = dlopen(argv[1], RTLD_NOW | RTLD_LOCAL);
    CHECK(library);
#define LOAD(name, type, symbol)                                               \
    do {                                                                       \
        type (*entry)(void) = (type (*)(void))dlsym(library, symbol);          \
        CHECK(entry);                                                          \
        name = entry();                                                        \
        CHECK(name);                                                           \
    } while (0)
    LOAD(backend, const ThufurSVGA3DBackend *, "thufur_svga3d_backend");
    LOAD(renderer, const ThufurSVGA3DRenderer *, "thufur_svga3d_renderer");
    LOAD(shaders, const ThufurSVGA3DShaders *, "thufur_svga3d_shaders");
    LOAD(storage, const ThufurSVGA3DMipStorage *, "thufur_svga3d_mip_storage");
    LOAD(depth, const ThufurSVGA3DDepthTextures *,
         "thufur_svga3d_depth_textures");
    LOAD(state, const ThufurSVGA3DState *, "thufur_svga3d_state");
    LOAD(batch, const ThufurSVGA3DBatch *, "thufur_svga3d_batch");
    LOAD(asyncBatch, const ThufurSVGA3DAsyncBatch *,
         "thufur_svga3d_async_batch");
    LOAD(resident, const ThufurSVGA3DResidency *, "thufur_svga3d_residency");
    LOAD(imageIO, const ThufurSVGA3DImageIO *, "thufur_svga3d_image_io");
    LOAD(workspace, const ThufurSVGA3DImageWorkspace *,
         "thufur_svga3d_image_workspace");
    LOAD(asyncOps, const ThufurSVGA3DAsyncOps *, "thufur_svga3d_async_ops");
    LOAD(stream, const ThufurSVGA3DStream *, "thufur_svga3d_stream");
    LOAD(multisample, const ThufurSVGAMultisample *,
         "thufur_svga3d_multisample");
    LOAD(segment, const ThufurSVGA3DSegment *, "thufur_svga3d_segment");
    allocation_lifetimes();
    full_budget(large);
    scratch_first();
    multisample_layers();
    stream_versions();
    placed_buffers();
    cpu_storage();
    eviction(large);
    oversized(large);
    destroy_sampling();
    realizations(NO);
    realizations(YES);
    realizations(2);
    realizations(3);
    realizations(4);
    display_pins();
    display_transfer();
    puts(
        "PASS realizations: shared-pool LRU, command/GPU pins, frontend worker writeback and joining a parked draw");
    dlclose(library);
    return 0;
}
