/* Included by internal.h after MetalContext. */
#ifndef THUFUR_METAL_SUBMISSION_INTERNAL_H
#define THUFUR_METAL_SUBMISSION_INTERNAL_H

int completed(MetalContext *r, id<MTLCommandBuffer> command,
              MetalSubmission *submission);
int drain(MetalContext *r);
void release_later(MetalContext *r, id object);
int finish(MetalContext *r, id<MTLCommandBuffer> command);
int reserve_operation(MetalContext *r);
int retire_pending(MetalContext *r, BOOL waitForFirst);
int submit_batched(MetalContext *r, id<MTLCommandBuffer> command);
int enqueue(MetalContext *r, id<MTLCommandBuffer> command);
id<MTLCommandBuffer> operation_command(MetalContext *r);
void chain_end(MetalContext *r);
BOOL clear_defer(MetalContext *r, id<MTLTexture> texture, MTLClearColor color,
                 double depth, BOOL depthAspect);
void clears_settle(MetalContext *r, MTLRenderPassDescriptor *pass);
id context_lock(MetalContext *);
void context_join(MetalContext *);
void draw_queue_add(MetalContext *, void (^)(void));
BOOL draw_queue_status(MetalContext *, int (^)(void));
void draw_queue_fail(MetalContext *, int status);
void draw_queue_discard(MetalContext *);
int draw_queue_state(void *);
void draw_touches_flush(MetalContext *);
int operation_poll(void *);
void operation_discard(void *);
static inline BOOL defer_draw(MetalContext *r)
{
    if (r->probeDraw) {
        r->deferredDraw = YES;
        return YES;
    }
    if (r->drawRunning) {
        atomic_store(&r->drawBlocked, true);
    }
    return NO;
}
uint64_t now_ns(void);
uint64_t thread_ns(void);
void profile_gpu(id<MTLCommandBuffer> command);
extern BOOL metal_profiling;
static inline void profile_name(id<MTLCommandEncoder> encoder, const char *name)
{
    if (metal_profiling || metal_encoder_status) {
        encoder.label = @(name);
    }
}
void profile_label(MetalContext *, id<MTLRenderCommandEncoder>,
                   MTLRenderPassDescriptor *, NSUInteger draws);
void profile_draw(MetalContext *r, uint64_t started, uint64_t cpu,
                  BOOL geometry, int result);
void end_render(MetalContext *r);
void flush_render(MetalContext *r);
void commit_command(MetalContext *, id<MTLCommandBuffer>);
id<MTLCommandQueue> command_queue(MetalContext *r);
id<MTLCommandBuffer> ordered_command(MetalContext *r);
unsigned pending_operations(MetalContext *r);
#endif
