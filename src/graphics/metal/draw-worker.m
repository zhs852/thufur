#include "internal.h"
#include "thufur/draw.h"
#include <os/lock.h>

@implementation MetalJob
@end

/* One owned host snapshot. The worker never retains decoder stack pointers or
 * reads guest memory, and the adapter pauses graphics decoding until poll.
 * A draw without a geometry stage fills the record of geometry alone. */
typedef struct {
    ThufurGeometryDraw geometry;
    ThufurVertexFetch fetch;
    ThufurRootBlock root;
    ThufurPipelineLease pipeline;
    float constants[2][256][4];
    uint32_t integers[2][64], wrap[16];
    ThufurLineState lines;
    ThufurPointState points[2];
    ThufurColorTarget colors[THUFUR_COLOR_TARGETS];
    float viewport[4], blend_color[4];
    unsigned char data[];
} DrawSnapshot;

/* A queued draw's snapshot is tens of kilobytes and dies a moment later on
 * the worker, so its storage is reused: allocating at that size for every
 * draw, and copying it into a mutable data object, cost the frontend more
 * than filling it. A packet queues hundreds of draws, so the spares are
 * bounded by their bytes rather than a few dozen: a fresh allocation also
 * faults in every page the copy touches. The capacity sits in front of the
 * bytes. */
enum { SNAPSHOT_SPARES = 1024, SNAPSHOT_HEADER = 16 };
static const size_t SNAPSHOT_SPARE_BYTES = 16 << 20;
static os_unfair_lock snapshotLock = OS_UNFAIR_LOCK_INIT;
static void *snapshotSpares[SNAPSHOT_SPARES];
static unsigned snapshotCount;
static size_t snapshotBytes;

static void *snapshot_take(size_t bytes)
{
    size_t capacity = (bytes + 16383) & ~(size_t)16383;
    void *spare = NULL;
    os_unfair_lock_lock(&snapshotLock);
    for (unsigned i = snapshotCount; i-- > 0;) {
        if (*(size_t *)snapshotSpares[i] >= bytes) {
            spare = snapshotSpares[i];
            snapshotSpares[i] = snapshotSpares[--snapshotCount];
            snapshotBytes -= *(size_t *)spare;
            break;
        }
    }
    os_unfair_lock_unlock(&snapshotLock);
    if (!spare) {
        spare = malloc(SNAPSHOT_HEADER + capacity);
        if (!spare) {
            return NULL;
        }
        *(size_t *)spare = capacity;
    }
    return (unsigned char *)spare + SNAPSHOT_HEADER;
}

static void snapshot_give(void *bytes)
{
    void *spare = (unsigned char *)bytes - SNAPSHOT_HEADER;
    os_unfair_lock_lock(&snapshotLock);
    size_t capacity = *(size_t *)spare;
    BOOL kept = snapshotCount < SNAPSHOT_SPARES && capacity <= 256 * 1024 &&
                snapshotBytes + capacity <= SNAPSHOT_SPARE_BYTES;
    if (kept) {
        snapshotSpares[snapshotCount++] = spare;
        snapshotBytes += capacity;
    }
    os_unfair_lock_unlock(&snapshotLock);
    if (!kept) {
        free(spare);
    }
}

/* A stream plan's components are read only when it has targets. */
static void copy_plan(ThufurStreamPlan *to, const ThufurStreamPlan *from)
{
    memcpy(to, from,
           from->targets ? sizeof(*from)
                         : offsetof(ThufurStreamPlan, components));
}

void geometry_copy(ThufurGeometryDraw *to, const ThufurGeometryDraw *from)
{
#define RANGE(first, end)                                                      \
    memcpy((unsigned char *)to + offsetof(ThufurGeometryDraw, first),          \
           (const unsigned char *)from + offsetof(ThufurGeometryDraw, first),  \
           (end) - offsetof(ThufurGeometryDraw, first))
    RANGE(draw, offsetof(ThufurGeometryDraw, constants));
    if (from->shader != UINT32_MAX) {
        memcpy(to->constants, from->constants, sizeof(from->constants));
    }
    RANGE(stream, offsetof(ThufurGeometryDraw, stream_plan));
    copy_plan(&to->stream_plan, &from->stream_plan);
    RANGE(capture, offsetof(ThufurGeometryDraw, additional_streams));
    for (unsigned i = 0; i < 3; i++) {
        copy_plan(&to->additional_streams[i], &from->additional_streams[i]);
    }
    RANGE(pipeline, sizeof(*from));
#undef RANGE
}

static NSData *draw_snapshot(MetalContext *r, const ThufurDraw *source,
                             const ThufurGeometryDraw *geometry, BOOL pulling,
                             size_t classBytes, BOOL queued,
                             const uint32_t limits[2])
{
    size_t attributes =
        pulling ? 0
                : (size_t)source->vertex_count * source->attribute_count * 16;
    size_t primitives = source->vertex_count / 3;
    size_t total = sizeof(DrawSnapshot) + attributes + classBytes +
                   (classBytes ? 7 : 0) +
                   primitives * ((source->raster.point_coordinates ? 16 : 0) +
                                 (source->raster.primitive_types ? 1 : 0));
    /* Queued draws run on the worker's own time and hold no working
     * budget; a job's draw shares its pass's. */
    NSData *storage = nil;
    DrawSnapshot *snapshot = NULL;
    if (queued) {
        snapshot = snapshot_take(total);
        if (snapshot) {
            storage = [[NSData alloc]
                initWithBytesNoCopy:snapshot
                             length:total
                        deallocator:^(void *bytes, NSUInteger length) {
                          (void)length;
                          snapshot_give(bytes);
                        }];
        }
    } else {
        NSMutableData *working = working_data(r, total);
        storage = working;
        snapshot = working.mutableBytes;
    }
    if (!storage || !snapshot) {
        return nil;
    }
    ThufurDraw *draw = &snapshot->geometry.draw;
    if (geometry) {
        geometry_copy(&snapshot->geometry, geometry);
    } else {
        *draw = *source;
    }
    /* Constants past those the stages' packing reads are not copied. */
    draw->vertex_constant_count = MIN(draw->vertex_constant_count, limits[0]);
    draw->pixel_constant_count = MIN(draw->pixel_constant_count, limits[1]);
    ThufurRasterState *raster = &draw->raster;
    unsigned char *next = snapshot->data;
    if (attributes) {
        memcpy(next, draw->attributes, attributes);
        draw->attributes = (const float *)next;
    } else {
        draw->attributes = NULL;
    }
    next += attributes;
#define COPY_POINTER(field, target, bytes)                                     \
    if (field) {                                                               \
        memcpy(target, field, bytes);                                          \
        field = (const void *)(target);                                        \
    }
    COPY_POINTER(draw->vertex_constants, snapshot->constants[0],
                 draw->vertex_constant_count * 16);
    COPY_POINTER(draw->pixel_constants, snapshot->constants[1],
                 draw->pixel_constant_count * 16);
    COPY_POINTER(raster->vertex_integers, snapshot->integers[0], 64 * 4);
    COPY_POINTER(raster->pixel_integers, snapshot->integers[1], 64 * 4);
    COPY_POINTER(raster->wrap, snapshot->wrap, sizeof(snapshot->wrap));
    COPY_POINTER(raster->lines, &snapshot->lines, sizeof(snapshot->lines));
    COPY_POINTER(raster->points, &snapshot->points[0],
                 sizeof(snapshot->points[0]));
    COPY_POINTER(raster->polygon_points, &snapshot->points[1],
                 sizeof(snapshot->points[1]));
    COPY_POINTER(raster->colors, snapshot->colors, sizeof(snapshot->colors));
    COPY_POINTER(raster->viewport, snapshot->viewport,
                 sizeof(snapshot->viewport));
    COPY_POINTER(raster->blend_color, snapshot->blend_color,
                 sizeof(snapshot->blend_color));
    COPY_POINTER(raster->point_coordinates, next, primitives * 16);
    next += raster->point_coordinates ? primitives * 16 : 0;
    COPY_POINTER(raster->primitive_types, next, primitives);
    next += raster->primitive_types ? primitives : 0;
#undef COPY_POINTER
    if (geometry) {
        if (geometry->root) {
            snapshot->root = *geometry->root;
            snapshot->geometry.root = &snapshot->root;
        }
        if (geometry->pipeline) {
            snapshot->pipeline = *geometry->pipeline;
            snapshot->geometry.pipeline = &snapshot->pipeline;
        }
        if (classBytes) {
            next = (unsigned char *)(((uintptr_t)next + 7) & ~(uintptr_t)7);
            for (unsigned stage = 0; stage < 3; stage++) {
                size_t bytes = geometry->classes[stage].count * 8;
                if (bytes) {
                    memcpy(next, geometry->classes[stage].instances, bytes);
                    snapshot->geometry.classes[stage].instances =
                        (const uint32_t (*)[2])next;
                    next += bytes;
                }
            }
        }
        if (geometry->fetch) {
            snapshot->fetch = *geometry->fetch;
            snapshot->geometry.fetch = &snapshot->fetch;
        }
    }
    return storage;
}

/* The frontend decodes on while the worker encodes this draw. The adapter may
 * release its stage bindings first; the snapshot's own references outlive it.
 */
static void queue_draw(MetalContext *r, NSData *storage, BOOL traditional)
{
    const ThufurGeometryDraw *draw =
        &((const DrawSnapshot *)storage.bytes)->geometry;
    /* A traditional draw's snapshot holds only its draw record; it names
     * surfaces and shaders by slot, which every other backend call joins
     * the queue before it changes. */
    NSMutableArray *held = [NSMutableArray array];
    for (unsigned i = 0; !traditional && i < 3; i++) {
        if (draw->bindings[i]) {
            [held addObject:(__bridge id)draw->bindings[i]];
        }
        if (draw->storage[i]) {
            [held addObject:(__bridge id)draw->storage[i]];
        }
    }
    for (unsigned i = 0; !traditional && i < 2; i++) {
        if (draw->tessellation[i]) {
            [held addObject:(__bridge id)draw->tessellation[i]];
        }
    }
    draw_queue_add(r, ^{
      if (atomic_load(&r->drawFailure)) {
          return;
      }
      resident_worker(r, YES);
      r->drawRunning = YES;
      int result = traditional ? renderer_draw((__bridge void *)r, &draw->draw)
                               : geometry_draw((__bridge void *)r, draw);
      r->drawRunning = NO;
      atomic_store(&r->drawBlocked, false);
      resident_worker(r, NO);
      release_later(r, held);
      release_later(r, storage);
      if (result < 0) {
          draw_queue_fail(r, result);
      }
    });
}

static int submit(void *opaque, const ThufurDraw *source,
                  const ThufurGeometryDraw *geometry, void (*notify)(void *),
                  void *user)
{
    @autoreleasepool {
        MetalContext *r = (__bridge MetalContext *)opaque;
        size_t classBytes = 0;
        if (geometry) {
            for (unsigned stage = 0; stage < 3; stage++) {
                if (geometry->classes[stage].count >
                        THUFUR_SHADER_CLASS_INSTANCES ||
                    (geometry->classes[stage].count &&
                     !geometry->classes[stage].instances)) {
                    return -1;
                }
                classBytes += geometry->classes[stage].count * 8;
            }
        }
        /* Pulled draws, and traditional ones with their vertices expanded,
         * encode on the worker while the frontend decodes on. */
        BOOL pulled = geometry && geometry->fetch;
        BOOL traditional = !geometry && source->attributes &&
                           source->vertex_count &&
                           source->vertex_count <= THUFUR_DRAW_VERTICES;
        if (r->drawScope && !r->failed && r->batchOpen && !r.job &&
            (pulled || traditional) && !r->preparing) {
            if (source->attribute_count &&
                source->attribute_count <= THUFUR_ATTRIBUTES &&
                source->vertex_constant_count <= 256 &&
                source->pixel_constant_count <= 256) {
                /* Packing reads each stage's constants below its limit. */
                uint32_t limits[2] = {UINT32_MAX, UINT32_MAX};
                for (unsigned stage = 0; stage < 2; stage++) {
                    uint32_t id =
                        stage ? source->pixel_shader : source->vertex_shader;
                    MetalShader *shader =
                        id < SHADER_SLOTS ? r->shaders[stage][id] : nil;
                    if (shader) {
                        limits[stage] = shader->uniformLimit;
                    }
                }
                NSData *storage = draw_snapshot(r, source, geometry, pulled,
                                                classBytes, YES, limits);
                if (storage) {
                    draw_touches_flush(r);
                    queue_draw(r, storage, traditional);
                    return 0;
                }
            }
        }
        context_join(r);
        /* Backend calls are ordered by the adapter; draw owns its lock and
         * pool. */
        if (r->failed || !r->batch || r.job) {
            return -4;
        }
        uint64_t draws = r->draws, accepted = r->accepted,
                 rejected = r->rejected;
        r->probeDraw = YES;
        r->deferredDraw = NO;
        int result = geometry ? geometry_draw(opaque, geometry)
                              : renderer_draw(opaque, source);
        r->probeDraw = NO;
        if (!r->deferredDraw) {
            return result;
        }
        r->deferredDraw = NO;
        r->draws = draws;
        r->accepted = accepted;
        r->rejected = rejected;
        @autoreleasepool {
            BOOL pulling = geometry && geometry->fetch;
            if ((!pulling && !source->attributes) || !source->attribute_count ||
                source->attribute_count > THUFUR_ATTRIBUTES ||
                (!pulling && (!source->vertex_count ||
                              source->vertex_count > THUFUR_DRAW_VERTICES)) ||
                source->vertex_constant_count > 256 ||
                source->pixel_constant_count > 256) {
                return -1;
            }
            const uint32_t whole[2] = {UINT32_MAX, UINT32_MAX};
            NSData *storage = draw_snapshot(r, source, geometry, pulling,
                                            classBytes, NO, whole);
            if (!storage) {
                return -3;
            }
            MetalJob *job = [MetalJob new];
            job->done = dispatch_group_create();
            job->pressure = [NSCondition new];
            job->notify = notify;
            job->user = user;
            r.job = job;
            dispatch_group_async(job->done, r->workQueue, ^{
              @autoreleasepool {
                  const DrawSnapshot *owned = storage.bytes;
                  resident_worker(r, YES);
                  @try {
                      job->result =
                          geometry
                              ? geometry_draw(opaque, &owned->geometry)
                              : renderer_draw(opaque, &owned->geometry.draw);
                  } @finally {
                      resident_worker(r, NO);
                  }
              }
            });
            dispatch_async(r->workQueue, ^{
              notify(user);
            });
            return 1;
        }
    }
}

int draw_submit(void *opaque, const ThufurDraw *source, void (*notify)(void *),
                void *user)
{
    return submit(opaque, source, NULL, notify, user);
}

static int geometry_submit(void *opaque, const ThufurGeometryDraw *source,
                           void (*notify)(void *), void *user)
{
    return submit(opaque, &source->draw, source, notify, user);
}

EXPORT const ThufurSVGA3DAsyncGeometry *thufur_svga3d_async_geometry(void)
{
    static const ThufurSVGA3DAsyncGeometry api = {sizeof(api), geometry_submit};
    return &api;
}

int draw_queue_state(void *opaque)
{
    MetalContext *r = (__bridge MetalContext *)opaque;
    return !r || !atomic_load(&r->drawQueued) ? 0
           : atomic_load(&r->drawBlocked)     ? 2
                                              : 1;
}

int operation_poll(void *opaque)
{
    @autoreleasepool {
        MetalContext *r = (__bridge MetalContext *)opaque;
        MetalJob *job = r ? r.job : nil;
        if (!job) {
            return -1;
        }
        resident_service(r, NO);
        /* Do not acquire the rendering lock: the worker may hold it across a
         * transform/pipeline wait. The group publishes the result atomically.
         */
        if (dispatch_group_wait(job->done, DISPATCH_TIME_NOW)) {
            return 1;
        }
        int result = job->result;
        if (!job->definition) {
            r.job = nil;
        }
        return result;
    }
}

void operation_discard(void *opaque)
{
    @autoreleasepool {
        MetalContext *r = (__bridge MetalContext *)opaque;
        if (r && r->workQueue) {
            draw_queue_discard(r);
            /* A parked draw needs its frontend before the queue can be joined.
             */
            MetalJob *job = r.job;
            while (job && dispatch_group_wait(job->done, DISPATCH_TIME_NOW)) {
                resident_service(r, YES);
                dispatch_group_wait(job->done,
                                    dispatch_time(DISPATCH_TIME_NOW, 10000000));
            }
            /* Join the completion notification as well as its published result.
             */
            dispatch_sync(r->workQueue, ^{
                          });
            r.job = nil;
        }
    }
}
